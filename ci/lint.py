"""Lint orchestrator for clud: ruff + basedpyright + shellcheck + repo guards,
then `soldr lint` for rustfmt, Clippy and Dylint."""

from __future__ import annotations

import os
import re
import shutil
import sys
from pathlib import Path, PurePosixPath

ROOT = Path(__file__).resolve().parent.parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from ci import process  # noqa: E402

_SHELL_SKIPPED_PARTS = frozenset(
    {"tests", "fixtures", "vendor", "_vender", "node_modules", "target"}
)
_SHELL_SHEBANG = re.compile(rb"^#!\s*(?:/\S*/env\s+(?:-\S+\s+)*)?(?:/\S*/)?(?:ba|da|k)?sh(?:\s|$)")


def tracked_shell_scripts(root: Path = ROOT) -> list[str]:
    """Tracked `.sh`/`.bash` and extensionless POSIX shell scripts (GATE-021)."""
    listed = process.run(
        ["git", "ls-files", "-z"],
        cwd=root,
        capture_output=True,
        text=True,
        check=False,
    )
    if listed.returncode != 0:
        return []
    scripts: list[str] = []
    for rel in listed.stdout.strip("\0").split("\0"):
        if not rel:
            continue
        posix = PurePosixPath(rel)
        if _SHELL_SKIPPED_PARTS & set(posix.parts[:-1]):
            continue
        full = root / rel
        if full.is_symlink() or not full.is_file():
            continue
        if posix.suffix in {".sh", ".bash"}:
            scripts.append(rel)
        elif not posix.suffix:
            try:
                with full.open("rb") as handle:
                    if _SHELL_SHEBANG.match(handle.readline(128)):
                        scripts.append(rel)
            except OSError:
                continue
    return sorted(scripts)


def _run_with_venv_path(cmd: list[str]) -> int:
    from ci.env import clean_env

    env = clean_env()
    bin_dir = str(Path(sys.executable).parent)
    current = env.get("PATH", "")
    env["PATH"] = f"{bin_dir}{os.pathsep}{current}" if current else bin_dir
    resolved = shutil.which(cmd[0], path=env["PATH"])
    argv = [resolved, *cmd[1:]] if resolved else cmd
    return process.run(argv, cwd=ROOT, env=env).returncode


def run(cmd: list[str]) -> int:
    from ci.env import clean_env

    return process.run(cmd, cwd=ROOT, env=clean_env()).returncode


def rust_lint_argv(soldr: str, host_only: bool) -> list[str]:
    """rustfmt, Clippy and Dylint through `soldr lint` (#2370).

    `soldr lint rust` reads `[workspace.metadata.soldr].targets`, prepares each
    sysroot and runs Clippy with warnings denied on every workspace target, once
    per triple, so a Linux host type-checks the Windows and macOS `cfg` code
    the native lanes build (#1441). It is the same path the edit loop's bare
    `soldr lint` takes, so the two share one warm cache instead of each
    rebuilding the graph under different flags. `--check` fails on unformatted
    code instead of rewriting it.
    """
    argv = [soldr, "lint", "rust", "--check"]
    return [*argv, "--host-only"] if host_only else argv


def main(argv: list[str] | None = None) -> int:  # noqa: C901
    """Run the lint suite.

    `--static-only` skips Clippy and Dylint. CI's one `lint` job runs the suite in two
    halves: these platform-independent checks (ruff, basedpyright, shellcheck,
    repo guards) first, before any Rust toolchain exists, then a single
    `soldr lint rust --check --cross-dylint` for fmt, Clippy and Dylint on every
    declared target.

    `bash lint` (local, no flags) runs everything.
    Clippy runs on the host and then on every target `Cargo.toml` declares
    under `[workspace.metadata.soldr].targets`, so Windows and macOS `cfg`
    code fails here, not in a native lane (#2370). `--host-only` skips the
    cross targets for a fast edit loop; `--windows` is accepted and ignored,
    since the declared targets already include it.
    """
    argv = list(sys.argv[1:] if argv is None else argv)
    static_only = "--static-only" in argv
    host_only = "--host-only" in argv
    skip_python_tools = "--skip-python-tools" in argv

    from ci.env import activate

    activate()

    from ci.banned_cross_tools import main as check_banned_cross_tools
    from ci.banned_empty_harnesses import main as check_banned_empty_harnesses
    from ci.banned_home_dir import main as check_banned_home_dir
    from ci.banned_hook_paths import main as check_banned_hook_paths
    from ci.banned_imports import main as check_banned_imports
    from ci.banned_legacy_deletion import main as check_banned_legacy_deletion
    from ci.banned_python3 import main as check_banned_python3
    from ci.banned_skill_sources import main as check_banned_skill_sources
    from ci.banned_wheel_writes import main as check_banned_wheel_writes
    from ci.fetch_fallbacks import main as check_fetch_fallbacks
    from ci.harness_budget import main as check_harness_budget

    # Ordered cheapest-first (GEN-036) so the common failure reds out soonest:
    # Ruff check + format (~1s), basedpyright (~3s), shellcheck -S info (~1s),
    # repo source greps, and only then a cargo/soldr process.
    if not skip_python_tools:
        if run([sys.executable, "-m", "ruff", "check", "src", "tests", "ci"]) != 0:
            return 1
        # The complexity ratchet (zackees/ci.yml#229, PY-004) covers every tracked
        # Python file, not just the three trees above: bench/, installer/ and the
        # bundled tool assets carry C901 noqa baselines too.
        if run([sys.executable, "-m", "ruff", "check", "--select", "C901", "."]) != 0:
            return 1
        if run([sys.executable, "-m", "ruff", "format", "--check", "src", "tests", "ci"]) != 0:
            return 1
        if run([sys.executable, "-m", "basedpyright"]) != 0:
            return 1
    shell_scripts = tracked_shell_scripts(ROOT)
    if shell_scripts and _run_with_venv_path(["shellcheck", "-S", "info", *shell_scripts]) != 0:
        return 1
    if check_banned_imports() != 0:
        return 1
    if check_banned_legacy_deletion() != 0:
        return 1
    # #637: soldr owns Apple/MSVC cross builds. Static-only by nature (it reads
    # .github/ and ci/), so it belongs in the platform-independent half that CI's
    # `lint` job runs before its Rust half.
    if check_banned_cross_tools() != 0:
        return 1
    # #847: bundled skills have exactly one source of truth. Another source
    # grep, same tier as the two above — no toolchain, no compile.
    if check_banned_skill_sources() != 0:
        return 1
    # The interpreter is `python` everywhere; clud's shim makes that name work
    # on Linux, macOS and Windows; the versioned name does not exist on Windows.
    if check_banned_python3() != 0:
        return 1
    # #1836: the user's home is resolved only in home.rs; a second resolver
    # disagreed with it on Windows in #1829.
    if check_banned_home_dir() != 0:
        return 1
    # #1334: committed hook configs must resolve clud's helpers from PATH,
    # never a machine-local binary or a `target/` build output.
    if check_banned_hook_paths() != 0:
        return 1
    # #1545: ci/wheel_rewrite.py is the only wheel writer, so no rewriter can
    # drop the scripts' exec bits again.
    if check_banned_wheel_writes() != 0:
        return 1
    # #2449: every published-metadata fetch ends with a GitHub fallback, so a
    # lost Pages domain degrades instead of breaking every installed clud.
    if check_fetch_fallbacks() != 0:
        return 1
    # #1714: a cargo target with no tests must not build a test harness; each
    # one is a full, uncached compile and link on every CI run.
    if check_banned_empty_harnesses() != 0:
        return 1
    # #1726: the `clud` package builds two harnesses, its lib unit tests and
    # the one `integration` target; each extra one links the whole workspace.
    if check_harness_budget() != 0:
        return 1
    # `--attested-rustfmt`: another `soldr lint` covers formatting (the hosted
    # job's next step, the `rust` attestation lane, or the `soldr lint` whose
    # `extra` this run is), so nothing Rust is left for a static-only run.
    if static_only and "--attested-rustfmt" in argv:
        return 0
    from ci.env import soldr_path

    soldr = soldr_path()
    if soldr is None:
        print("lint: install soldr (./install) to run the Rust lints", file=sys.stderr)
        return 1
    rust_argv = rust_lint_argv(soldr, host_only or static_only)
    if static_only:
        rust_argv += ["--only", "fmt"]
    return 1 if run_soldr_lint(rust_argv) != 0 else 0


# Cargo.toml's `[workspace.metadata.soldr.lint] extra` runs `bash lint
# --static-only --attested-rustfmt` so a bare host `soldr lint` covers the static
# half of CI's `lint` job. This run already did them, so its soldr child tells that extra to
# stand down instead of repeating them; the hosted job sets the same marker.
STATIC_DONE_ENV = "CLUD_LINT_STATIC_DONE"


def run_soldr_lint(argv: list[str]) -> int:
    from ci.env import clean_env

    env = {**clean_env(), STATIC_DONE_ENV: "1"}
    return process.run(argv, cwd=ROOT, env=env).returncode


if __name__ == "__main__":
    sys.exit(main())
