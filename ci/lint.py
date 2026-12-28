"""Lint orchestrator for clud: basedpyright and the repo guards, and `soldr lint`
for Ruff, shellcheck, rustfmt, Clippy and Dylint."""

from __future__ import annotations

import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from ci import process  # noqa: E402


def run(cmd: list[str], *, timeout: int | float = 600) -> int:
    from ci.env import clean_env

    return process.run(cmd, cwd=ROOT, env=clean_env(), timeout=timeout).returncode


# `soldr lint` steps that need no compile, by their `--only` names. soldr rejects
# a name that matches no planned step, so a renamed step fails instead of passing.
STATIC_TOOL_STEPS = ("python: ruff format", "python: ruff check", "shell: shellcheck")


def static_tools_argv(soldr: str, *, fmt: bool) -> list[str]:
    """Only the no-compile steps of `soldr lint`; `fmt` adds rustfmt."""
    steps = (*STATIC_TOOL_STEPS, "fmt") if fmt else STATIC_TOOL_STEPS
    only = [arg for step in steps for arg in ("--only", step)]
    return [soldr, "lint", "rust", "--check", "--host-only", *only]


def rust_lint_argv(soldr: str, host_only: bool) -> list[str]:
    """Ruff, shellcheck, rustfmt, Clippy and Dylint through `soldr lint` (#2370).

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

    `--static-only` skips Clippy and Dylint. `--attested-rustfmt` drops rustfmt
    from such a run, for the `py-static` lane whose sibling `rust` lane covers
    it. `--within-soldr-lint` means one `soldr lint` runs every tool step, so
    only basedpyright and the repo guards are left: Cargo.toml's `extra` and
    CI's one `lint` job, which runs those first, before any Rust toolchain
    exists, then a single `soldr lint rust --check --cross-dylint` for
    everything else on every declared target.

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
    within_soldr_lint = "--within-soldr-lint" in argv

    from ci.env import activate

    activate()

    from ci.auto_release_workflow_spec import main as check_auto_release_workflow_spec
    from ci.banned_cross_tools import main as check_banned_cross_tools
    from ci.banned_empty_harnesses import main as check_banned_empty_harnesses
    from ci.banned_home_dir import main as check_banned_home_dir
    from ci.banned_hook_paths import main as check_banned_hook_paths
    from ci.banned_imports import main as check_banned_imports
    from ci.banned_legacy_deletion import main as check_banned_legacy_deletion
    from ci.banned_python3 import main as check_banned_python3
    from ci.banned_skill_sources import main as check_banned_skill_sources
    from ci.banned_untyped_json import main as check_untyped_json
    from ci.banned_wheel_writes import main as check_banned_wheel_writes
    from ci.ci_workflow_spec import main as check_ci_workflow_spec
    from ci.env import soldr_path
    from ci.fetch_fallbacks import main as check_fetch_fallbacks
    from ci.harness_budget import main as check_harness_budget
    from ci.indirect_launch_ratchet import main as check_indirect_launch_ratchet
    from ci.installer_workflow_spec import main as check_installer_workflow_spec
    from ci.python_process_timeouts import main as check_python_process_timeouts
    from ci.swallowed_stdio_ratchet import main as check_swallowed_stdio_ratchet

    soldr = soldr_path()
    if soldr is None and not (static_only and within_soldr_lint):
        print("lint: install soldr (./install) to run the linters", file=sys.stderr)
        return 1

    # Ordered cheapest-first (GEN-036) so the common failure reds out soonest:
    # Ruff and shellcheck (~2s), basedpyright (~10s), repo source greps, and only
    # then a compile.
    if static_only and soldr and not within_soldr_lint:
        fmt = "--attested-rustfmt" not in argv
        if run_soldr_lint(static_tools_argv(soldr, fmt=fmt)) != 0:
            return 1
    if run([sys.executable, "-m", "basedpyright"]) != 0:  # ci-lint: allow GEN-039 needs .venv
        return 1
    if check_untyped_json() != 0:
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
    # #3548 (GEN-043f): enforce machine-checked typed workflow plan specs.
    if check_ci_workflow_spec(["--check"]) != 0:
        return 1
    if check_auto_release_workflow_spec(["--check"]) != 0:
        return 1
    if check_installer_workflow_spec(["--check"]) != 0:
        return 1
    # #3554: explicit timeouts on production Python process spawns and bounded
    # asyncio subprocess communication / stderr capture.
    if check_python_process_timeouts() != 0:
        return 1
    # #3554: zero-slack ratchet for swallowed child stdio across Python, shell,
    # GitHub Actions workflows, and Rust allow-reason comments.
    if check_swallowed_stdio_ratchet([]) != 0:
        return 1
    # #3554: zero-slack ratchet for indirect shell launches and ToolManifest
    # boundary enforcement under `crates/clud-bin/src/tools/`.
    if check_indirect_launch_ratchet([]) != 0:
        return 1
    if static_only or soldr is None:
        return 0
    return 1 if run_soldr_lint(rust_lint_argv(soldr, host_only)) != 0 else 0


# Cargo.toml's `[workspace.metadata.soldr.lint] extra` runs `bash lint
# --static-only --within-soldr-lint` so a bare host `soldr lint` covers the static
# half of CI's `lint` job. This run already did them, so its soldr child tells that extra to
# stand down instead of repeating them; the hosted job sets the same marker.
STATIC_DONE_ENV = "CLUD_LINT_STATIC_DONE"


def run_soldr_lint(argv: list[str]) -> int:
    from ci.env import clean_env

    env = {**clean_env(), STATIC_DONE_ENV: "1"}
    return process.run(argv, cwd=ROOT, env=env, timeout=1800).returncode


if __name__ == "__main__":
    sys.exit(main())
