"""Test orchestrator for clud: cargo test + pytest.

Default mode runs unit coverage. `--integration` runs only integration tests;
`--full` runs both.

Every mode builds clud from the working tree and prints which binary the
pytest lanes will run. Pass `--use-installed-clud` to test the wheel already
in `.venv/Scripts` instead — useful for verifying a release artifact, and
never the default, because a silent swap makes source changes vanish from a
run that still reports pass/fail (issue #726).
"""

from __future__ import annotations

import sys
from dataclasses import dataclass
from pathlib import Path

from ci import platforms as host_platform
from ci import process, tracked_files
from ci.aliases import materialize as materialize_aliases
from ci.ci_types import EnvDict
from ci.run_bundle import PYTEST_WORKERS_ENV, pytest_xdist_args
from src.clud import _env as clud_env

ROOT = Path(__file__).resolve().parent.parent

# pytest exit code 5 = no tests collected (all deselected by marker).
# This is acceptable when no integration tests exist yet.
_PYTEST_NO_TESTS_COLLECTED = 5


@dataclass(frozen=True)
class SuiteSelection:
    unit: bool
    integration: bool
    pytest_args: list[str]


def _select_suites(argv: list[str]) -> SuiteSelection:
    full = "--full" in argv
    integration = "--integration" in argv or full
    unit = not integration or full
    pytest_args = [a for a in argv if a not in ("--integration", "--full", "--use-installed-clud")]
    return SuiteSelection(unit=unit, integration=integration, pytest_args=pytest_args)


def _use_installed_clud(argv: list[str]) -> bool:
    """Should the integration lane run the *installed* wheel instead of a build?

    Issue #726. This used to be implicit — `--integration` without `--unit`
    silently ran `.venv/Scripts/clud.exe` and skipped building clud entirely,
    so local source changes were absent from the run with no warning. That is
    the worst shape for a testing footgun: the suite still builds something,
    still reports pass/fail, and "my change did nothing" is indistinguishable
    from a real negative result.

    The behaviour came from #161 ("Speed up CI with setup-soldr shims"), which
    wired it into the per-platform `*-integration-test.yml` workflows. Those
    workflows no longer exist — #611 replaced them, and CI now drives pytest
    through `ci/run_bundle.py`, which never imports this module. So the
    optimisation has had no CI consumer for some time and only ever affected
    developers, for whom it is the wrong default.

    Verifying an installed wheel is still a legitimate thing to want, so it
    stays available — just spelled out rather than inferred.
    """
    return "--use-installed-clud" in argv


def _pytest_ok(returncode: int) -> bool:
    return returncode in (0, _PYTEST_NO_TESTS_COLLECTED)


def run(cmd: list[str], *, env: dict[str, str] | None = None, timeout: int | float = 1800) -> int:
    from ci.env import clean_env

    return process.run(
        cmd, cwd=ROOT, env=env if env is not None else clean_env(), timeout=timeout
    ).returncode


def _cargo(subcommand: list[str], *, env: dict[str, str] | None = None) -> list[str]:
    """Return the cargo argv for the configured CI environment."""
    from ci.env import cargo_argv, clean_env

    return cargo_argv(subcommand, env=env if env is not None else clean_env())


def _binary_name(name: str) -> str:
    return host_platform.exe_name(name)


def _target_debug_dirs(env: dict[str, str]) -> list[Path]:
    dirs: list[Path] = []
    target = env.get("CARGO_BUILD_TARGET")
    if target:
        dirs.append(ROOT / "target" / target / "debug")
    dirs.append(ROOT / "target" / "debug")
    return dirs


def _find_target_binary(name: str, env: dict[str, str]) -> Path | None:
    binary = _binary_name(name)
    for directory in _target_debug_dirs(env):
        candidate = directory / binary
        if candidate.is_file():
            return candidate
    return None


def _installed_script(name: str) -> Path | None:
    candidate = Path(sys.executable).parent / _binary_name(name)
    if candidate.is_file():
        return candidate
    return None


def _prepare_pytest_binaries(
    env: dict[str, str],
    *,
    prefer_installed_clud: bool,
) -> EnvDict | None:
    installed_clud = _installed_script("clud") if prefer_installed_clud else None
    packages = (
        ["mock-agent"] if installed_clud is not None else ["clud", "mock-agent", "daemon-stub"]
    )
    cmd = _cargo(["build", *[arg for package in packages for arg in ("-p", package)]], env=env)
    if run(cmd, env=env) != 0:
        return None

    clud_binary = installed_clud or _find_target_binary("clud", env)
    # #1551: `clud-block-bad-cmd` is an argv[0] alias of `clud`, not a binary
    # of its own; link it beside the `clud` under test.
    block_guard_binary = (
        materialize_aliases(clud_binary).get("clud-block-bad-cmd") if clud_binary else None
    )
    mock_agent_binary = _find_target_binary("mock-agent", env)
    if clud_binary is None or block_guard_binary is None or mock_agent_binary is None:
        missing = [
            name
            for name, binary in (
                ("clud", clud_binary),
                ("clud-block-bad-cmd", block_guard_binary),
                ("mock-agent", mock_agent_binary),
            )
            if binary is None
        ]
        print(f"missing built pytest binaries: {', '.join(missing)}", file=sys.stderr)
        return None

    # Issue #726: say which binary is under test, always. The failure this
    # prevents is silent — a run against a stale installed wheel looks exactly
    # like a run against your working tree.
    origin = "installed wheel" if installed_clud is not None else "freshly built"
    print(f"[ci.test] clud under test: {clud_binary}  ({origin})", file=sys.stderr)

    pytest_env = EnvDict(env)
    pytest_env["CLUD_TEST_BINARY"] = str(clud_binary)
    pytest_env["CLUD_TEST_BLOCK_BAD_CMD_BINARY"] = str(block_guard_binary)
    pytest_env["CLUD_TEST_MOCK_AGENT_BINARY"] = str(mock_agent_binary)
    return pytest_env


def _tracked_files_changed(before: tracked_files.Snapshot | None, *, during: str) -> bool:
    """Report tracked checkout files a suite modified (#1426); False if none."""
    if before is None:
        return False
    after = tracked_files.snapshot(ROOT)
    if after is None:
        return False
    changed = tracked_files.changed_paths(before, after)
    if changed:
        print(tracked_files.describe(changed, during=during), file=sys.stderr)
    return bool(changed)


def _marked_test_env(env: dict[str, str]) -> EnvDict:
    """Mark spawned clud binaries so their forensic logs stay test-only."""
    marked = EnvDict(env)
    marked["CLUD_INTEGRATION_TESTS"] = "1"
    return marked


HOST_TIER_FLAG = "--host"
TIER_ENV_VAR = "CLUD_TEST_TIER"
# A library test that needs a built binary is named `tier1_*` (#2356).
RUST_TIER1_PREFIX = "tier1_"
# #3714: the source ratchets Tier 0 borrows from the `integration` harness. They
# only read source files; the other categories spawn a built clud (Tier 1).
GUARDS_FILTER = "guards::"
# #2356: Tier 0 runs no workspace binary. Every binary variable points here,
# so a test that runs one without the `daemon` marker fails loudly instead of
# reaching the host's installed clud or its daemon.
TIER0_ABSENT_BINARY = "tier0-builds-no-binary--mark-the-test-daemon"
_BINARY_ENV_VARS = (
    "CLUD_TEST_BINARY",
    "CLUD_TEST_BLOCK_BAD_CMD_BINARY",
    "CLUD_TEST_MOCK_AGENT_BINARY",
)


def host_tier_env(env: dict[str, str]) -> EnvDict:
    """Tier 0 environment: every test-binary variable names a missing file."""
    tier0 = EnvDict(env)
    # tests/conftest.py skips importing `daemon` modules under this flag:
    # some resolve their binary at import time, before markers deselect.
    tier0[TIER_ENV_VAR] = "0"
    missing = str(ROOT / "target" / TIER0_ABSENT_BINARY)
    for name in _BINARY_ENV_VARS:
        tier0[name] = missing
    return tier0


def _run_cargo_tests(args: list[str], env: dict[str, str]) -> int:
    # `--workspace` in every step keeps one feature unification, so a later
    # step does not rebuild the dependencies for a second feature set.
    return run(_cargo(["test", "--workspace", *args], env=env), env=env)


def run_host_tier(env: dict[str, str], pytest_args: list[str]) -> int:
    """Tier 0 (#2356): library tests, source guards and pytest.

    It runs no workspace binary and starts no daemon. Cargo links the `clud`
    package's binaries into `target/` as a side effect of selecting the
    `integration` target for its guards (#3714); nothing here executes them.
    The other integration categories and `daemon`-marked Python tests do spawn
    a built clud; they are Tier 1 and run under `bash test` or bosn.
    """
    library_tests = ["--lib", "--", "--skip", RUST_TIER1_PREFIX]
    if host_platform.is_windows():
        library_tests += ["--test-threads=1"]
    tracked_before = tracked_files.snapshot(ROOT)
    if _run_cargo_tests(library_tests, env) != 0:
        return 1
    if _tracked_files_changed(tracked_before, during="the Rust library tests"):
        return 1
    guards = ["--test", "integration", "--", GUARDS_FILTER]
    if _run_cargo_tests(guards, host_tier_env(env)) != 0:
        return 1
    return 0 if _pytest_ok(run_host_python(env, pytest_args)) else 1


def run_host_python(env: dict[str, str], pytest_args: list[str]) -> int:
    """Run Tier 0 Python tests independently of the Rust worker in the queue."""
    tier0_env = host_tier_env(env)
    pytest_cmd = [
        sys.executable,
        "-m",
        "pytest",
        "-m",
        "not integration and not daemon",
        *pytest_xdist_args(tier0_env, pytest_args),
        *pytest_args,
    ]
    return run(pytest_cmd, env=tier0_env)


def main(argv: list[str] | None = None) -> int:
    from ci.env import activate, suite_env

    # Preserve caller's worker-count override across `suite_env()` scrubbing.
    raw_workers = clud_env.snapshot().get(PYTEST_WORKERS_ENV)
    activate()
    env = suite_env()
    if raw_workers is not None:
        env[PYTEST_WORKERS_ENV] = raw_workers

    argv = list(sys.argv[1:] if argv is None else argv)
    if argv[:1] == ["--host-python"]:
        return run_host_python(env, argv[1:])
    if HOST_TIER_FLAG in argv:
        return run_host_tier(env, [a for a in argv if a != HOST_TIER_FLAG])
    return _run_suites(env, argv)


def _run_suites(env: dict[str, str], argv: list[str]) -> int:
    selected = _select_suites(argv)
    run_unit = selected.unit
    run_integration = selected.integration
    pytest_args = selected.pytest_args

    # Rust and Python tests need workspace binaries on disk, but
    # `cargo test --no-run` only compiles test binaries, not workspace bins.
    # Build them once up front and pass their paths into pytest so module
    # collection does not trigger extra cargo builds.
    pytest_env = _prepare_pytest_binaries(
        env,
        # #726: opt-in only. This was `run_integration and not run_unit`, which
        # silently ran the installed wheel for a bare `--integration`.
        prefer_installed_clud=_use_installed_clud(argv),
    )
    if pytest_env is None:
        return 1
    if run_unit:
        # Integration-test crates spawn a normally compiled clud binary, so
        # `cfg(test)` cannot identify those child processes. Propagate the
        # marker through Cargo's test environment as the runtime half of the
        # test-log isolation contract.
        rust_test_env = _marked_test_env(env)
        if (
            run(
                _cargo(["test", "--workspace", "--no-run"], env=rust_test_env),
                env=rust_test_env,
            )
            != 0
        ):
            return 1
        cargo_test = _cargo(["test", "--workspace"], env=rust_test_env)
        if host_platform.is_windows():
            cargo_test += ["--", "--test-threads=1"]
        # #1426: a Rust test once rewrote the checkout's committed hook
        # configs. Taken after `--no-run` so a Cargo.lock refresh by the
        # build is not blamed on the tests.
        tracked_before = tracked_files.snapshot(ROOT)
        if run(cargo_test, env=rust_test_env) != 0:
            return 1
        if _tracked_files_changed(tracked_before, during="the Rust test suite"):
            return 1

        # Python unit tests (skip integration by default)
        pytest_cmd = [
            sys.executable,
            "-m",
            "pytest",
            "-m",
            "not integration",
            *pytest_xdist_args(pytest_env, pytest_args),
            *pytest_args,
        ]
        if not _pytest_ok(run(pytest_cmd, env=pytest_env)):
            return 1

    # Integration tests (only when requested). `-v` prints each test name
    # before it runs so a hang in CI is pinned to the exact test rather than
    # appearing as silent dead air.
    if run_integration:
        int_env = _marked_test_env(pytest_env)
        # Disable the Windows exe-unlock dance for every clud subprocess
        # spawned by tests. See #37: the rename+copy+GC pattern appears to
        # keep stdout/stderr pipe handles alive on Windows CI, which wedges
        # process.run in a pipe-EOF wait. Tests don't need hot-reload
        # protection, so this is strictly safer for the test harness.
        int_env["CLUD_NO_UNLOCK"] = "1"
        # NOT setting CLUD_USE_RUNTIME_CACHE here, deliberately. #333 wants a
        # soak lane for the runtime-cache re-exec hop, but measuring it first
        # showed the hop breaks **31 integration tests** on Windows: the
        # non-Unix branch of `reexec_from_cached_binary` spawns-and-waits
        # instead of `execv`, so it does not preserve the PID, and clud's
        # identity model keys off PIDs throughout. See
        # `runtime_cache.rs::reexec_from_cached_binary` and #333.
        int_cmd = [
            sys.executable,
            "-m",
            "pytest",
            "-m",
            "integration",
            "-v",
            *pytest_xdist_args(int_env, pytest_args, serial_on_windows=True),
            *pytest_args,
        ]
        rc = process.run(int_cmd, cwd=ROOT, env=int_env, timeout=1800).returncode
        if not _pytest_ok(rc):
            return 1

    return 0


if __name__ == "__main__":
    sys.exit(main())
