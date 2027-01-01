# pyright: strict
"""Lint orchestrator for clud: pyrighter, stringly/py-lint ratchets, repo guards,
and `soldr lint` for Ruff, shellcheck, rustfmt, Clippy and Dylint."""

from __future__ import annotations

import os
import re
import shutil
import sys
from collections.abc import Mapping
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path

import tomllib

from ci import process

ROOT = Path(__file__).resolve().parent.parent
FP_CACHE_FILE = ROOT / ".cache" / "soldr-lint-fp.json"
FP_EXCLUDES: tuple[str, ...] = (
    ".cache",
    ".git",
    "target",
    "target.soldr-*",
    ".venv",
    "venv",
    ".ruff_cache",
    ".pytest_cache",
    "__pycache__",
    ".ci-build",
    ".ci-lint",
    "dist",
    "dist-debuginfo",
    ".clud",
    ".tmp",
    ".tmplog",
    "logs",
    ".extern-repos",
    "dylints/clud_dylints/target",
)


def _fp_base_cmd(zccache: str, cache_file: Path = FP_CACHE_FILE) -> list[str]:
    return [zccache, "fp", "--cache-file", str(cache_file)]


def fp_check(cache_file: Path = FP_CACHE_FILE, root: Path = ROOT) -> int | None:
    """Return 1 on cache hit (skip), 0 on miss (run), or None if zccache is unavailable."""
    zccache = shutil.which("zccache")
    if zccache is None:
        return None
    cache_file.parent.mkdir(parents=True, exist_ok=True)
    cmd = [*_fp_base_cmd(zccache, cache_file), "check", "--root", str(root)]
    for pattern in FP_EXCLUDES:
        cmd.extend(["--exclude", pattern])
    result = process.run(cmd, cwd=root, capture_output=True, text=True, timeout=30)
    if result.returncode in (0, 1):
        return result.returncode
    return None


def fp_mark(success: bool, cache_file: Path = FP_CACHE_FILE, root: Path = ROOT) -> None:
    """Record the lint outcome in the client-side `zccache fp` cache."""
    zccache = shutil.which("zccache")
    if zccache is None:
        return
    cache_file.parent.mkdir(parents=True, exist_ok=True)
    action = "mark-success" if success else "mark-failure"
    process.run(
        [*_fp_base_cmd(zccache, cache_file), action],
        cwd=root,
        capture_output=True,
        text=True,
        timeout=30,
    )


def basedpyright_threads(cpu_count: int | None = None) -> int:
    """Bounded worker threads for basedpyright (PY-006): min(cpu_count, 8)."""
    cores = cpu_count if cpu_count is not None else (os.cpu_count() or 2)
    return max(1, min(cores, 8))


def parse_linter(text: str) -> str:
    return str(tomllib.loads(text).get("linter", ""))


def _ci_lint_pin() -> str:
    linter = parse_linter((ROOT / "ci.toml").read_text(encoding="utf-8"))
    match = re.fullmatch(r"(?:forge-ci|zackees)/ci\.yml@[0-9a-f]{40}", linter)
    if match is None:
        raise RuntimeError(f"ci.toml linter pin must be forge-ci/ci.yml@<sha>, got {linter!r}")
    return linter


def _find_local_ci_lint() -> Path | None:
    candidates: list[Path] = []
    env_root = os.environ.get("CI_LINT_ROOT")
    if env_root:
        candidates.append(Path(env_root))
    candidates.extend(
        [
            ROOT / ".ci-lint",
            ROOT.parent / "forge-ci" / "ci.yml2",
            ROOT.parent / "forge-ci" / "ci.yml",
            ROOT.parent / "ci.yml",
        ]
    )
    for candidate in candidates:
        if (candidate / "ci_lint" / "__init__.py").is_file():
            return candidate
    return None


def _run_with_env(
    cmd: list[str],
    extra_env: Mapping[str, str] | None = None,
    *,
    timeout: int | float = 600,
    capture: bool = False,
) -> process.CompletedProcess[str]:
    from ci.env import clean_env

    env = clean_env()
    if extra_env:
        env = {**env, **extra_env}
    return process.run(cmd, cwd=ROOT, env=env, timeout=timeout, capture_output=capture, text=True)


def run(cmd: list[str], *, timeout: int | float = 600) -> int:
    return _run_with_env(cmd, timeout=timeout).returncode


def run_py_lint() -> int:
    """Run strict zero-baseline `ci-lint py lint` (PY-002..PY-005, GATE-020)."""
    rules = "PY-002,PY-003,PY-004,PY-005"
    local_root = _find_local_ci_lint()
    if local_root is not None:
        has_safety = (local_root / "ci_lint" / "rules" / "py_safety.py").is_file()
        selected_rules = rules if has_safety else "PY-002,PY-003"
        existing_py = os.environ.get("PYTHONPATH", "")
        py_path = f"{local_root}{os.pathsep}{existing_py}" if existing_py else str(local_root)
        return _run_with_env(
            [
                sys.executable,
                "-m",
                "ci_lint",
                "py",
                "lint",
                "--root",
                ".",
                "--rules",
                selected_rules,
            ],
            extra_env={"PYTHONPATH": py_path},
        ).returncode
    if shutil.which("ci-lint"):
        return run(["ci-lint", "py", "lint", "--root", ".", "--rules", rules])
    return run(
        [
            "uvx",
            "--from",
            f"git+https://github.com/{_ci_lint_pin()}",
            "ci-lint",
            "py",
            "lint",
            "--root",
            ".",
            "--rules",
            rules,
        ]
    )


# `soldr lint` steps that need no compile, by their `--only` names. soldr rejects
# a name that matches no planned step, so a renamed step fails instead of passing.
STATIC_TOOL_STEPS = ("python: ruff format", "python: ruff check", "shell: shellcheck")


def static_tools_argv(soldr: str, *, fmt: bool) -> list[str]:
    """Only the no-compile steps of `soldr lint`; `fmt` adds rustfmt."""
    steps = (*STATIC_TOOL_STEPS, "fmt") if fmt else STATIC_TOOL_STEPS
    only = [arg for step in steps for arg in ("--only", step)]
    return [soldr, "lint", "--check", *only]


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
    return [*argv, "--host-only" if host_only else "--cross-dylint"]


def _run_repo_guards() -> int:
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
    from ci.env_access_ratchet import main as check_env_access_ratchet
    from ci.env_flag_boundary import main as check_env_flag_boundary
    from ci.fetch_fallbacks import main as check_fetch_fallbacks
    from ci.harness_budget import main as check_harness_budget
    from ci.indirect_launch_ratchet import main as check_indirect_launch_ratchet
    from ci.installer_workflow_spec import main as check_installer_workflow_spec
    from ci.python_process_timeouts import main as check_python_process_timeouts
    from ci.swallowed_stdio_ratchet import main as check_swallowed_stdio_ratchet

    checks = (
        check_untyped_json,
        check_banned_imports,
        check_banned_legacy_deletion,
        # #637: soldr owns Apple/MSVC cross builds.
        check_banned_cross_tools,
        # #847: bundled skills have exactly one source of truth.
        check_banned_skill_sources,
        # The interpreter is `python` everywhere; clud's shim normalizes it.
        check_banned_python3,
        # #1836: the user's home is resolved only in home.rs.
        check_banned_home_dir,
        # #1334: committed hook configs resolve clud helpers from PATH.
        check_banned_hook_paths,
        # #1545: ci/wheel_rewrite.py is the only wheel writer.
        check_banned_wheel_writes,
        # #2449: every published-metadata fetch ends with a GitHub fallback.
        check_fetch_fallbacks,
        # #1714: a cargo target with no tests must not build a test harness.
        check_banned_empty_harnesses,
        # #1726: cap workspace test harness count.
        check_harness_budget,
        # #3548 (GEN-043f): enforce machine-checked typed workflow plan specs.
        lambda: check_ci_workflow_spec(["--check"]),
        lambda: check_auto_release_workflow_spec(["--check"]),
        lambda: check_installer_workflow_spec(["--check"]),
        # #3554: explicit timeouts on production Python process spawns and bounded
        # asyncio subprocess communication / stderr capture.
        check_python_process_timeouts,
        # #3554: zero-slack ratchet for swallowed child stdio across Python, shell,
        # GitHub Actions workflows, and Rust allow-reason comments.
        lambda: check_swallowed_stdio_ratchet([]),
        # #3554: zero-slack ratchet for indirect shell launches and ToolManifest
        # boundary enforcement under `crates/clud-bin/src/tools/`.
        lambda: check_indirect_launch_ratchet([]),
        # #3552: canonical boolean env-flag parsing lives only in env_flag.rs and
        # src/clud/_env.py; raw env access may not grow relative to the merge base.
        lambda: check_env_flag_boundary([]),
        lambda: check_env_access_ratchet([]),
    )
    for check in checks:
        if check() != 0:
            return 1
    return 0


@dataclass(frozen=True)
class Captured:
    returncode: int
    output: str


def run_captured(cmd: list[str], *, timeout: int | float = 600) -> Captured:
    """Run like `run`, but hand back the output instead of streaming it."""
    done = _run_with_env(cmd, timeout=timeout, capture=True)
    streams = (str(done.stdout or ""), str(done.stderr or ""))
    # Each stream arrives without its final newline.
    return Captured(done.returncode, "".join(f"{text.rstrip()}\n" for text in streams if text))


def _run_python_checks() -> bool:
    """Type check beside the ratchets and repo guards; neither needs the other.

    The type check's output is held back and printed in one block after the
    guards', so the two never interleave. Either one failing fails the run.
    """
    with ThreadPoolExecutor(max_workers=1) as pool:
        # The argv stays a literal inside the call: ci-lint's GEN-004 reads it
        # there to prove that the lint job runs the type checker.
        types = pool.submit(
            lambda: run_captured(
                [
                    sys.executable,
                    "-m",
                    "pyrighter",  # ci-lint: allow GEN-039 needs .venv
                    "--threads",
                    str(basedpyright_threads()),
                    "--baselinemode",
                    "lock",
                ]
            )
        )
        guards_ok = (
            run([sys.executable, ".github/scripts/lint_stringly.py"]) == 0
            and run_py_lint() == 0
            and _run_repo_guards() == 0
        )
        checked = types.result()
    sys.stdout.write(checked.output)
    sys.stdout.flush()
    return checked.returncode == 0 and guards_ok


def _run_lint_steps(
    argv: list[str],
    soldr: str | None,
    *,
    static_only: bool,
    host_only: bool,
    within_soldr_lint: bool,
) -> int:
    # Ordered cheapest-first (GEN-036) so the common failure reds out soonest:
    # Ruff and shellcheck (~2s), pyrighter (parallel --threads), Python
    # stringly/PY-002..005 ratchets, repo source greps, and only then a compile.
    if static_only and soldr and not within_soldr_lint:
        fmt = "--attested-rustfmt" not in argv
        if run_soldr_lint(static_tools_argv(soldr, fmt=fmt)) != 0:
            return 1
    if not _run_python_checks():
        return 1
    if static_only or soldr is None:
        return 0
    return 1 if run_soldr_lint(rust_lint_argv(soldr, host_only)) != 0 else 0


def main(argv: list[str] | None = None) -> int:
    """Run the lint suite.

    `--static-only` skips Clippy and Dylint. `--attested-rustfmt` drops rustfmt
    from such a run, for the `py-static` lane whose sibling `rust` lane covers
    it. `--within-soldr-lint` means one `soldr lint` runs every tool step, so
    only pyrighter, Python policy ratchets, and the repo guards are left.
    `--no-cache` bypasses client-side `zccache fp` fingerprint caching.

    `bash lint` (local, no flags) runs everything.
    """
    argv = list(sys.argv[1:] if argv is None else argv)
    static_only = "--static-only" in argv
    host_only = "--host-only" in argv
    within_soldr_lint = "--within-soldr-lint" in argv
    no_cache = "--no-cache" in argv

    from ci.env import activate, soldr_path

    activate()

    soldr = soldr_path()
    if soldr is None and not (static_only and within_soldr_lint):
        print("lint: install soldr (./install) to run the linters", file=sys.stderr)
        return 1

    use_fp = (not no_cache) and (not static_only) and (not host_only) and (not within_soldr_lint)
    fp_active = False
    if use_fp:
        fp_status = fp_check()
        if fp_status == 1:
            print("lint: up to date (zccache fp cache hit)", flush=True)
            return 0
        fp_active = fp_status == 0

    rc = _run_lint_steps(
        argv,
        soldr,
        static_only=static_only,
        host_only=host_only,
        within_soldr_lint=within_soldr_lint,
    )
    if fp_active:
        fp_mark(success=(rc == 0))
    return rc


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
