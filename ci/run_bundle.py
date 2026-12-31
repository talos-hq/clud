"""Execute a prebuilt CI bundle on a native runner. Compiles nothing.

This is the exec-side counterpart to `ci.bundle`. It replaces the cargo-driven
orchestration in `ci/test.py` for CI only -- `bash test` still goes through
`ci/test.py` locally, where a toolchain and a `target/` tree exist.

The whole job of this module is to reconstruct the environment the existing
tests already look for, so that no test has to learn a new convention and no
test falls back to building from source:

  CLUD_TEST_BINARY / _BLOCK_BAD_CMD_BINARY / _MOCK_AGENT_BINARY
      checked first by every Python consumer (tests/test_hello.py:58-60,
      tests/integration/conftest.py:181-200, tests/test_hook_stdin.py:36-48)
  CARGO_TARGET_DIR
      read at *runtime* by crates/clud-bin/tests/integration/common/mod.rs:33, so the
      Rust harnesses in pty_pump.rs / pty_behavior.rs / orphan_reap.rs resolve
      mock-agent without a source change
  CLUD_TEST_BIN_DIR
      runtime override for the CARGO_BIN_EXE_* paths that symbols.rs:35,
      telemetry_endpoint.rs:33 and the ctrlc probes bake in at compile time

Design: docs/architecture/ci.md
"""

from __future__ import annotations

import argparse
import importlib.util
import io
import math
import os
import re
import shlex
import shutil
import sys
import threading
import time
import xml.etree.ElementTree as ET
from collections import Counter
from collections.abc import Mapping, Sequence
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path
from typing import TextIO

from running_process import PseudoTerminalProcess, RunningProcess
from running_process.pty import KEYBOARD_INTERRUPT_EXIT_CODES

from ci import harness_plan, process
from ci import platforms as host_platform
from ci.aliases import materialize as materialize_aliases
from ci.bundle import BundleManifest, parse_manifest
from ci.ci_types import EnvDict
from ci.pytest_shard import SHARD_OPTION, applied_marker
from src.clud import _env as clud_env

ROOT = Path(__file__).resolve().parent.parent

_PYTEST_NO_TESTS_COLLECTED = 5

# The value `ci/` and CI jobs give `PYTEST_DISABLE_PLUGIN_AUTOLOAD`.
_AUTOLOAD_DISABLED = "1"

# pytest's documented exit codes. Anything outside this set did not come from
# pytest deciding something -- it came from the process dying.
_PYTEST_EXIT_MEANINGS = {
    0: "all tests passed",
    1: "failure status (a failed test or abrupt exit; inspect the progress log)",
    2: "interrupted (Ctrl-C, or an internal KeyboardInterrupt)",
    3: "internal error in pytest itself",
    4: "pytest usage error (bad arguments)",
    _PYTEST_NO_TESTS_COLLECTED: "no tests collected",
}

# Windows NTSTATUS codes a test process realistically dies on. Reported as a
# large unsigned exit code rather than a signal, so a POSIX-shaped check for a
# negative return sees nothing wrong.
_NTSTATUS_MEANINGS = {
    0xC0000005: "EXCEPTION_ACCESS_VIOLATION",
    0xC000001D: "EXCEPTION_ILLEGAL_INSTRUCTION",
    0xC00000FD: "EXCEPTION_STACK_OVERFLOW",
    0xC0000374: "STATUS_HEAP_CORRUPTION",
    0xC0000409: "STATUS_STACK_BUFFER_OVERRUN",
    0xC000013A: "STATUS_CONTROL_C_EXIT",
}


def describe_pytest_exit(returncode: int) -> str:
    """Say what a pytest exit code means, especially when it is not pytest's.

    Issue #994: the Windows lane exited 1 with no `FAILED` line and no pytest
    summary -- "the process died rather than a test failing" -- and the log
    said only `Process completed with exit code 1`. A reader cannot tell a
    crash from a hang from an ordinary failure, so every occurrence costs a
    fresh diagnosis.

    An exit code carries more than that if it is read. A negative value is a
    POSIX signal; a large unsigned one is an NTSTATUS; and codes outside
    pytest's documented set did not come from pytest at all.
    """
    if returncode < 0:
        signum = -returncode
        name = _POSIX_SIGNAL_NAMES.get(signum, f"signal {signum}")
        return (
            f"exit {returncode}: killed by {name} -- the process crashed or was "
            f"killed, so any missing summary is expected rather than a clue"
        )

    unsigned = returncode & 0xFFFFFFFF
    if unsigned in _NTSTATUS_MEANINGS:
        return (
            f"exit {returncode} (0x{unsigned:08X}): {_NTSTATUS_MEANINGS[unsigned]} "
            f"-- a Windows crash, not a test result"
        )

    if returncode in _PYTEST_EXIT_MEANINGS:
        return f"exit {returncode}: {_PYTEST_EXIT_MEANINGS[returncode]}"

    return (
        f"exit {returncode}: not one of pytest's documented codes (0-5), so "
        f"this did not come from pytest deciding anything -- suspect the "
        f"process dying, a wrapper, or a timeout killer"
    )


# Named from a fixed table rather than `signal.Signals`, which is the *host's*
# signal set. A negative exit code can only have come from a POSIX runner, but
# the log may well be read on Windows -- where `SIGKILL` does not exist, so the
# host enum would render the most common CI kill as a bare "signal 9". The
# number means the same thing wherever it is interpreted, so the name should
# too.
_POSIX_SIGNAL_NAMES = {
    1: "SIGHUP",
    2: "SIGINT",
    3: "SIGQUIT",
    4: "SIGILL",
    6: "SIGABRT",
    8: "SIGFPE",
    9: "SIGKILL",
    11: "SIGSEGV",
    13: "SIGPIPE",
    14: "SIGALRM",
    15: "SIGTERM",
    24: "SIGXCPU",
    25: "SIGXFSZ",
}


def _pytest_ok(returncode: int) -> bool:
    return returncode in (0, _PYTEST_NO_TESTS_COLLECTED)


def _bin_dir(bundle: Path, manifest: BundleManifest) -> Path:
    return bundle / "target" / manifest["profile_dir"]


def _exe(name: str, manifest: BundleManifest) -> str:
    return f"{name}.exe" if host_platform.is_windows_target(manifest["target"]) else name


def bundle_env(bundle: Path, manifest: BundleManifest) -> EnvDict:
    bin_dir = _bin_dir(bundle, manifest)
    env = EnvDict(os.environ)
    env.pop("VIRTUAL_ENV", None)
    env.setdefault("PYTHONUTF8", "1")
    env["RUST_BACKTRACE"] = "1"
    if host_platform.is_windows_target(manifest["target"]):
        # Args tests call Clap directly, bypassing main.rs::parse_args and
        # its 4 MiB Windows parser thread. Give libtest the same stack budget.
        env.setdefault("RUST_MIN_STACK", str(4 * 1024 * 1024))
    env["CARGO_TARGET_DIR"] = str((bundle / "target").resolve())
    env["CLUD_TEST_BIN_DIR"] = str(bin_dir.resolve())
    env["CLUD_TEST_BINARY"] = str((bin_dir / _exe("clud", manifest)).resolve())
    # #1551: the helper names are aliases of `clud`, made here so the suites
    # can resolve `clud-cmd-scan` / `clud-shim` as siblings of it.
    aliases = materialize_aliases(bin_dir / _exe("clud", manifest))
    guard = aliases.get("clud-block-bad-cmd")
    if guard is not None:
        env["CLUD_TEST_BLOCK_BAD_CMD_BINARY"] = str(guard)
    env["CLUD_TEST_MOCK_AGENT_BINARY"] = str((bin_dir / _exe("mock-agent", manifest)).resolve())
    return env


def stage_wheel(bundle: Path) -> None:
    """Put the bundled wheel where `ci.build_wheel.latest_wheel()` looks.

    tests/integration/test_trampoline.py:27-44 hard-`fail`s (not skips) when
    dist/ has no wheel, so this is required coverage, not a nicety.
    """
    src = bundle / "dist"
    if not src.is_dir():
        return
    dest = ROOT / "dist"
    dest.mkdir(parents=True, exist_ok=True)
    for wheel in src.glob("*.whl"):
        shutil.copy2(wheel, dest / wheel.name)


def install_wheel(bundle: Path, env: dict[str, str]) -> int:
    """Install the bundled wheel and smoke-test its console scripts.

    The old `_integration-test.yml` got this for free because it ran
    `ci.build_wheel --dev`, which installs and then calls
    `verify_installed_scripts` (ci/build_wheel.py:115-174). The exec runner does
    not build, so the install + smoke test is done explicitly here to keep that
    coverage.
    """
    from ci.build_wheel import install_wheel as do_install
    from ci.build_wheel import latest_wheel

    wheel = latest_wheel()
    print(f"installing bundled wheel: {wheel.name}", flush=True)
    return do_install(wheel, env=env)


# Makes `require_pty_or_skip!` fail instead of skip (tests/integration/common/mod.rs).
REQUIRE_PTY_ENV = "CLUD_REQUIRE_PTY"
# Load scale factor shared with `tests/_timeouts.py` and Rust `test_env::scaled`.
TIMEOUT_SCALE_ENV = "CLUD_TEST_TIMEOUT_SCALE"
# Override worker count for pytest-xdist (`0`/`1`/`off`/`false`/`none` disables, `auto`, or N).
PYTEST_WORKERS_ENV = "CLUD_PYTEST_WORKERS"
MAX_LINUX_PYTEST_WORKERS = 8
MAX_NON_LINUX_PYTEST_WORKERS = 4
# Mirrors `pyproject.toml` `[tool.pytest.ini_options]` `timeout` / `faulthandler_timeout`.
BASE_PYTEST_TIMEOUT_SECS = 90
BASE_FAULTHANDLER_TIMEOUT_SECS = 80
MAX_SCALED_PYTEST_TIMEOUT_SECS = 600
MAX_SCALED_FAULTHANDLER_TIMEOUT_SECS = 540
# Upper bound on one PTY test. Each runs in its own pseudo-terminal (see
# `run_terminal_test`), so a hang costs this much and names the test instead
# of swallowing the rest of the harness.
TERMINAL_TEST_TIMEOUT_SECS = 60.0
# How long one read waits for output before re-checking whether the child exited.
TERMINAL_READ_TIMEOUT_SECS = 0.05
# After exit, output still in transit is complete once the stream has been quiet
# this long. ConPTY never sends EOF, so EOF alone cannot end the drain.
TERMINAL_DRAIN_QUIET_SECS = 0.1
# Bound on that drain, for a surviving descendant that keeps writing to the PTY.
TERMINAL_DRAIN_LIMIT_SECS = 2.0


def timeout_scale(env: Mapping[str, str]) -> float:
    """The load multiplier from `CLUD_TEST_TIMEOUT_SCALE`; invalid means 1.0."""
    try:
        value = float(env.get(TIMEOUT_SCALE_ENV, "1"))
    except ValueError:
        return 1.0
    return value if math.isfinite(value) and value > 0 else 1.0


def pytest_timeout_args(env: Mapping[str, str]) -> list[str]:
    """Scale pytest's outer timeout & faulthandler with `CLUD_TEST_TIMEOUT_SCALE`.

    Inner test helpers stretch their waits via `CLUD_TEST_TIMEOUT_SCALE` (6x on
    loaded Dell runners, 3x on Windows), so leaving `pyproject.toml`'s 90s
    per-test kill switch and 80s faulthandler unscaled aborts healthy slow
    tests mid-wait with `os._exit(1)`. Skip `--timeout` when plugin autoloading
    is disabled because `pytest-timeout` is not loaded in that mode.
    """
    factor = timeout_scale(env)
    if factor <= 1.0 or env.get("PYTEST_DISABLE_PLUGIN_AUTOLOAD") == _AUTOLOAD_DISABLED:
        return []
    timeout_secs = min(
        round(BASE_PYTEST_TIMEOUT_SECS * factor),
        MAX_SCALED_PYTEST_TIMEOUT_SECS,
    )
    faulthandler_secs = min(
        round(BASE_FAULTHANDLER_TIMEOUT_SECS * factor),
        MAX_SCALED_FAULTHANDLER_TIMEOUT_SECS,
    )
    return [
        "--timeout",
        str(timeout_secs),
        "-o",
        f"faulthandler_timeout={faulthandler_secs}",
    ]


def _has_explicit_xdist_flag(extra: Sequence[str]) -> bool:
    for arg in extra:
        if arg in ("-n", "--numprocesses"):
            return True
        if arg.startswith("--numprocesses="):
            return True
        if arg.startswith("-n") and len(arg) > 2:
            return True
    return False


def _available_cpus() -> int:
    sched_getaffinity = getattr(os, "sched_getaffinity", None)
    if host_platform.is_linux() and sched_getaffinity is not None:
        try:
            count = len(sched_getaffinity(0))
            if count > 0:
                return count
        except OSError:
            pass
    return os.cpu_count() or 1


def _default_pytest_workers() -> int:
    cpus = _available_cpus()
    cap = MAX_LINUX_PYTEST_WORKERS if host_platform.is_linux() else MAX_NON_LINUX_PYTEST_WORKERS
    return min(cpus, cap)


@dataclass(frozen=True)
class _WorkersOverride:
    """Parsed `CLUD_PYTEST_WORKERS` override."""

    recognized: bool
    worker_spec: str | None = None


_WORKERS_OFF_WORDS: frozenset[str] = frozenset({"none"})
_WORKERS_AUTO_WORDS: frozenset[str] = frozenset({"auto"})
_PYTEST_AUTOLOAD_OFF: frozenset[str] = frozenset({"1"})


def _parse_workers_override(raw: str) -> _WorkersOverride:
    """Parse `CLUD_PYTEST_WORKERS` into a recognized override or fallback."""
    cleaned = raw.strip().lower()
    if not cleaned:
        return _WorkersOverride(False)
    if cleaned in _WORKERS_OFF_WORDS or clud_env.is_off_value(cleaned):
        return _WorkersOverride(True, None)
    if cleaned in _WORKERS_AUTO_WORDS:
        return _WorkersOverride(True, "auto")
    try:
        parsed = int(cleaned)
    except ValueError:
        return _WorkersOverride(False)
    if parsed > 1:
        return _WorkersOverride(True, str(parsed))
    if parsed in (0, 1):
        return _WorkersOverride(True, None)
    return _WorkersOverride(False)


def _resolve_pytest_workers(env: Mapping[str, str]) -> str | None:
    raw = env.get(PYTEST_WORKERS_ENV)
    if raw is not None:
        override = _parse_workers_override(raw)
        if override.recognized:
            return override.worker_spec
    workers = _default_pytest_workers()
    return str(workers) if workers > 1 else None


def pytest_xdist_args(
    env: Mapping[str, str], extra: Sequence[str] = (), *, serial_on_windows: bool = False
) -> list[str]:
    """Return pytest-xdist worker flags for `run_pytest` and `ci/test.py` (#3565)."""
    if env.get("PYTEST_DISABLE_PLUGIN_AUTOLOAD") in _PYTEST_AUTOLOAD_OFF:
        return []
    if _has_explicit_xdist_flag(extra):
        return []
    # Windows integration exercises real Job Object cleanup against a fixed
    # deadline. Avoid competing process trees unless explicitly requested.
    if serial_on_windows and host_platform.is_windows() and not env.get(PYTEST_WORKERS_ENV):
        return []
    if importlib.util.find_spec("xdist") is None:
        return []
    workers = _resolve_pytest_workers(env)
    if workers is None:
        return []
    # Windows installer tests mutate one user profile across several modules.
    dist = "loadgroup" if host_platform.is_windows() else "worksteal"
    return ["-n", workers, "--dist", dist]


# Optional env override for the POSIX split-harness worker pool size (#3567).
SPLIT_HARNESS_WORKERS_ENV = "CLUD_SPLIT_HARNESS_WORKERS"
MAX_SPLIT_HARNESS_WORKERS = 6
_OUTPUT_LOCK = threading.Lock()


def split_harness_workers(env: Mapping[str, str]) -> int:
    """Bounded worker count for concurrent POSIX split-harness runs."""
    raw = env.get(SPLIT_HARNESS_WORKERS_ENV, "").strip()
    if raw:
        try:
            parsed = int(raw)
        except ValueError:
            parsed = 0
        if parsed >= 1:
            return parsed
    return min(os.cpu_count() or 1, MAX_SPLIT_HARNESS_WORKERS)


def run_in_terminal(
    argv: list[str],
    env: dict[str, str],
    timeout: float | None = None,
    *,
    output_sink: TextIO | None = None,
) -> int:
    """Run `argv` inside a pseudo-terminal, echoing its output as it arrives.

    Inside the pseudo-terminal the harness's stdin and stdout are a console on
    Windows and a TTY on POSIX, exactly as when a user launches clud, so the
    PTY canary is expected to pass and `CLUD_REQUIRE_PTY=1` turns any failure
    into a red test instead of a skip. When `output_sink` is provided, output
    is buffered there instead of writing live to `sys.stdout`.
    """
    effective_timeout = (
        TERMINAL_TEST_TIMEOUT_SECS * timeout_scale(env) if timeout is None else timeout
    )
    child_env = dict(env)
    child_env[REQUIRE_PTY_ENV] = "1"
    sink = sys.stdout if output_sink is None else output_sink
    terminal = PseudoTerminalProcess(argv, cwd=ROOT, env=child_env, capture=True, rows=50, cols=200)
    deadline = time.monotonic() + effective_timeout
    try:
        while time.monotonic() < deadline:
            try:
                sink.write(terminal.read_text(timeout=TERMINAL_READ_TIMEOUT_SECS))
                sink.flush()
            except TimeoutError:
                # ConPTY keeps its output pipe open after the child exits, so
                # EOF may never come on Windows: an exited child is the end.
                if terminal.poll() is not None:
                    _echo_remaining(terminal, output_sink=output_sink)
                    break
            except EOFError:
                break
        else:
            message = (
                f"::error::{shlex.join(argv)} did not finish within "
                f"{effective_timeout:.0f}s inside the pseudo-terminal"
            )
            with _OUTPUT_LOCK:
                print(message, file=sys.stderr, flush=True)
            terminal.kill()
            return 1
        return _exit_code(terminal)
    finally:
        terminal.close()


def _exit_code(terminal: PseudoTerminalProcess) -> int:
    """The exit code, without `wait()`'s 2 s drain when exit is already known.

    `wait()` spends that drain awaiting an EOF ConPTY does not send, and discards
    what it collects. An EOF can still precede exit, so that case does wait.
    """
    code = terminal.poll()
    if code is None:
        return terminal.wait(timeout=30)
    if code in KEYBOARD_INTERRUPT_EXIT_CODES:
        raise KeyboardInterrupt  # What `wait()` does, so Ctrl+C still stops the run.
    return code


def _echo_remaining(terminal: PseudoTerminalProcess, *, output_sink: TextIO | None = None) -> None:
    """Echo output still in transit after exit, until it goes quiet or EOF."""
    sink = sys.stdout if output_sink is None else output_sink
    now = time.monotonic()
    limit = now + TERMINAL_DRAIN_LIMIT_SECS
    quiet_at = now + TERMINAL_DRAIN_QUIET_SECS
    while (now := time.monotonic()) < min(limit, quiet_at):
        try:
            text = terminal.read_text(timeout=TERMINAL_READ_TIMEOUT_SECS)
        except TimeoutError:
            continue
        except EOFError:
            return
        sink.write(text)
        sink.flush()
        quiet_at = time.monotonic() + TERMINAL_DRAIN_QUIET_SECS


def list_tests(harness: Path, env: dict[str, str]) -> list[str]:
    """Names of the tests in a libtest harness (`--list --format terse`)."""
    result = process.run(
        [str(harness), "--list", "--format", "terse"],
        cwd=ROOT,
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
    )
    return [
        line.removesuffix(": test")
        for line in (result.stdout or "").splitlines()
        if line.endswith(": test")
    ]


def dump_traces(name: str, trace_dir: Path, *, stream: TextIO | None = None) -> None:
    """Print the mock-agent stage traces a failed or hung PTY test left (#1310)."""
    out = sys.stdout if stream is None else stream
    flush = stream is None
    logs = sorted(trace_dir.glob("*.log")) if trace_dir.is_dir() else []
    if not logs:
        print(
            f"[pty-trace] {name}: no mock-agent trace (child never started?)",
            file=out,
            flush=flush,
        )
        return
    for log in logs:
        print(f"[pty-trace] {name}: {log.name}", file=out, flush=flush)
        for line in log.read_text(encoding="utf-8", errors="replace").splitlines():
            print(f"[pty-trace]   {line}", file=out, flush=flush)


def run_terminal_test(
    argv: list[str], name: str, env: dict[str, str], *, capture_output: bool = False
) -> int:
    """Run one PTY test in its own pseudo-terminal, with mock-agent traces.

    #1310: one hung PTY test used to hold the whole harness until its
    timeout, and the kill discarded every earlier failure message. One test
    per terminal bounds each hang and keeps each verdict and message.
    When `capture_output` is True (concurrent POSIX runs), output is captured
    to a per-test log under `logs/` and flushed atomically on completion so
    parallel PTY workers never interleave.
    """
    slug = name.replace("::", "__")
    trace_dir = LOG_DIR / "pty-trace" / slug
    test_env = dict(env)
    test_env["MOCK_AGENT_TRACE_DIR"] = str(trace_dir)
    test_env["CLUD_PTY_PUMP_TRACE"] = "1"
    if not capture_output:
        rc = run_in_terminal([*argv, "--nocapture"], test_env)
        if rc != 0:
            dump_traces(name, trace_dir)
        return rc

    buf = io.StringIO()
    started = time.monotonic()
    rc = run_in_terminal([*argv, "--nocapture"], test_env, output_sink=buf)
    elapsed = time.monotonic() - started
    log_path = rust_harness_log_path(f"pty-{slug}")
    log_path.parent.mkdir(parents=True, exist_ok=True)
    log_path.write_text(buf.getvalue(), encoding="utf-8", errors="replace")
    if rc != 0:
        dump_traces(name, trace_dir, stream=buf)
    with _OUTPUT_LOCK:
        if rc != 0:
            sys.stdout.write(buf.getvalue())
            sys.stdout.flush()
        else:
            print(f"test {name} ... ok ({elapsed:.2f}s)", flush=True)
    return rc


_RUST_TEST_FAILED = re.compile(r"^test (\S+) \.\.\. FAILED\s*$")


def rust_harness_log_path(name: str) -> Path:
    """Where Rust harness output is teed; uploaded by `_run-tests.yml` and `_build-target.yml`."""
    return LOG_DIR / f"rust-{name}.log"


def describe_harness_exit(returncode: int) -> str:
    """Describe a Rust harness exit code, naming POSIX signals and Windows NTSTATUS crashes."""
    if returncode < 0:
        signum = -returncode
        name = _POSIX_SIGNAL_NAMES.get(signum, f"signal {signum}")
        return f"exit {returncode}: killed by {name}"
    unsigned = returncode & 0xFFFFFFFF
    if unsigned in _NTSTATUS_MEANINGS:
        return f"exit {returncode} (0x{unsigned:08X}): {_NTSTATUS_MEANINGS[unsigned]}"
    return f"exit {returncode}"


def _summary_failure_name(line: str) -> str | None:
    if not line.startswith("    ") or line.startswith("    ---- "):
        return None
    name = line.strip()
    return name if name and " " not in name else None


def parse_failed_rust_tests(text: str) -> list[str]:
    """Extract failing test names from libtest output even when interleaved or truncated (#3195)."""
    failed: dict[str, None] = {}
    in_failures_list = False
    for line in text.splitlines():
        match = _RUST_TEST_FAILED.match(line)
        if match is not None:
            failed.setdefault(match.group(1), None)
            continue
        if line == "failures:":
            in_failures_list = True
            continue
        if not in_failures_list:
            continue
        if not line.strip() or line.startswith("test result:"):
            in_failures_list = False
        elif (name := _summary_failure_name(line)) is not None:
            failed.setdefault(name, None)
    return list(failed)


def _report_harness_failure(label: str, returncode: int, log_path: Path) -> str:
    """Emit a top-level CI error naming every failed Rust test (or the exit + log if none)."""
    try:
        text = log_path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        text = ""
    failed_tests = parse_failed_rust_tests(text)
    if failed_tests:
        names = ", ".join(failed_tests)
        print(f"::error::failing Rust tests in {label}: {names}", file=sys.stderr)
        return f"{label} (rc={returncode}: {names})"
    detail = describe_harness_exit(returncode)
    print(
        f"::error::{label} failed with no FAILED test line ({detail}); inspect {log_path.name}",
        file=sys.stderr,
    )
    return f"{label} ({detail}; see {log_path.name})"


@dataclass(frozen=True)
class _SplitLogEntry:
    run: harness_plan.HarnessRun
    log_name: str


@dataclass(frozen=True)
class _SplitLogNames:
    """Resolved per-run log filenames for `run_split_harness`."""

    harness_name: str
    entries: tuple[_SplitLogEntry, ...]

    def for_run(self, run: harness_plan.HarnessRun) -> str:
        for entry in self.entries:
            if entry.run == run:
                return entry.log_name
        return f"{self.harness_name}-{run.category}"


def _split_log_names(harness_name: str, runs: Sequence[harness_plan.HarnessRun]) -> _SplitLogNames:
    counts = Counter(run.category for run in runs if not run.terminal)
    seen: Counter[str] = Counter()
    entries: list[_SplitLogEntry] = []
    for run in runs:
        if run.terminal:
            continue
        seen[run.category] += 1
        suffix = f"-{seen[run.category]}" if counts[run.category] > 1 else ""
        entries.append(_SplitLogEntry(run=run, log_name=f"{harness_name}-{run.category}{suffix}"))
    return _SplitLogNames(harness_name=harness_name, entries=tuple(entries))


def _run_split_entry(
    argv: list[str],
    harness_name: str,
    run: harness_plan.HarnessRun,
    log_name: str | None,
    env: dict[str, str],
    *,
    buffered: bool,
) -> str | None:
    run_argv = run.argv(argv)
    if run.terminal:
        rc = run_terminal_test(run_argv, run.tests[0], env, capture_output=buffered)
        return run.tests[0] if rc != 0 else None

    log_path = rust_harness_log_path(log_name or f"{harness_name}-{run.category}")
    label = f"{harness_name}:{run.category}"
    if not buffered:
        print(f"+ {harness_name}: {run.category} ({len(run.tests)} tests)", flush=True)
        rc = run_streamed(run_argv, env, log_path)
        return _report_harness_failure(label, rc, log_path) if rc != 0 else None

    started = time.monotonic()
    rc = run_streamed(run_argv, env, log_path, echo=False)
    elapsed = time.monotonic() - started
    try:
        output = log_path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        output = ""
    with _OUTPUT_LOCK:
        print(
            f"+ {harness_name}: {run.category} ({len(run.tests)} tests) [{elapsed:.2f}s]",
            flush=True,
        )
        if output:
            sys.stdout.write(output)
            sys.stdout.flush()
        return _report_harness_failure(label, rc, log_path) if rc != 0 else None


def _run_split_serial(
    argv: list[str],
    harness_name: str,
    runs: Sequence[harness_plan.HarnessRun],
    log_names: _SplitLogNames,
    env: dict[str, str],
) -> list[str]:
    failed: list[str] = []
    for run in runs:
        failure = _run_split_entry(
            argv, harness_name, run, log_names.for_run(run), env, buffered=False
        )
        if failure is not None:
            failed.append(failure)
    return failed


def _run_split_concurrent(
    argv: list[str],
    harness_name: str,
    runs: Sequence[harness_plan.HarnessRun],
    log_names: _SplitLogNames,
    env: dict[str, str],
    workers: int,
) -> list[str]:
    failed: list[str] = []
    with ThreadPoolExecutor(max_workers=workers) as pool:
        futures = [
            pool.submit(
                _run_split_entry,
                argv,
                harness_name,
                run,
                log_names.for_run(run),
                env,
                buffered=True,
            )
            for run in runs
        ]
        for future in futures:
            failure = future.result()
            if failure is not None:
                failed.append(failure)
    return failed


def run_split_harness(argv: list[str], env: dict[str, str]) -> int:
    """Run the integration harness one category per process (#1726, #3567).

    Windows stays strictly serial (shared ConPTY/console state). On POSIX,
    non-reaper categories (`api`, `cli`, `diagnostics`, `signals`, and each
    per-test `pty` process) execute concurrently in a bounded worker pool with
    buffered per-worker output, followed by a strictly serial `reaper` phase.
    """
    from ci.platforms import is_windows

    harness_name = Path(argv[0]).name
    names = list_tests(Path(argv[0]), env)
    if not names:
        print(f"::error::{argv[0]} listed no tests", file=sys.stderr)
        return 1

    runs = harness_plan.split_runs(names)
    log_names = _split_log_names(harness_name, runs)
    workers = 1 if is_windows() else split_harness_workers(env)
    if workers <= 1:
        failed = _run_split_serial(argv, harness_name, runs, log_names, env)
    else:
        partitioned = harness_plan.partition_runs(runs)
        failed = _run_split_concurrent(
            argv, harness_name, partitioned.concurrent, log_names, env, workers
        )
        failed.extend(_run_split_serial(argv, harness_name, partitioned.serial, log_names, env))
    if failed:
        print(f"::error::failing integration tests: {', '.join(failed)}", file=sys.stderr)
        return 1
    return 0


def run_harnesses(bundle: Path, manifest: BundleManifest, env: dict[str, str]) -> int:
    """Run every `cargo test --no-run` harness binary shipped in the bundle."""
    tests_dir = bundle / "tests"
    harnesses = sorted(tests_dir.glob("*"))
    if not harnesses:
        print("bundle contains no test harnesses", file=sys.stderr)
        return 1

    failures: list[str] = []
    for harness in harnesses:
        if not harness.is_file():
            continue
        # #3602 (CMP-06): pass `--quiet` to Rust libtest harnesses so passing
        # tests print compact progress dots instead of 6,500+ verbose `... ok`
        # lines (>85% log reduction) while preserving `failures:` and
        # `test result:` summaries parsed by `suite_check.py`.
        argv = [str(harness), "--quiet"]
        # Mirrors ci/test.py:138-139 -- the Rust suite is not parallel-safe on
        # Windows (shared console/PTY state).
        from ci.platforms import is_windows

        if is_windows():
            argv += ["--test-threads=1"]
        print(f"::group::{harness.name}", flush=True)
        if harness_plan.is_split(harness):
            rc = run_split_harness(argv, env)
            print("::endgroup::", flush=True)
            if rc != 0:
                failures.append(f"{harness.name} (rc={rc})")
        else:
            log_path = rust_harness_log_path(harness.name)
            rc = run_streamed(argv, env, log_path)
            print("::endgroup::", flush=True)
            if rc != 0:
                failures.append(_report_harness_failure(harness.name, rc, log_path))

    if failures:
        print(f"::error::failing Rust harnesses: {', '.join(failures)}", file=sys.stderr)
        return 1
    return 0


LOG_DIR = ROOT / "logs"


def pytest_log_path(suite: str) -> Path:
    """Where `run_pytest` tees the suite's output; uploaded by `_run-tests.yml`."""
    return LOG_DIR / f"pytest-{suite}.log"


def pytest_junit_path(suite: str) -> Path:
    """Where pytest writes its own junit XML report.

    Same `logs/` dir `_run-tests.yml` already uploads, so no workflow change.
    """
    return LOG_DIR / f"pytest-{suite}.xml"


def pytest_progress_path(suite: str) -> Path:
    """A flushed test-start/finish journal that survives an abrupt pytest exit."""
    return LOG_DIR / f"pytest-{suite}-progress.jsonl"


def run_streamed(argv: list[str], env: dict[str, str], log_path: Path, *, echo: bool = True) -> int:
    """Run `argv`, echoing each output line as it arrives and teeing it to a file.

    #1168: when the Windows integration job wedged past the 20-minute ceiling,
    the cancelled step's log was empty -- GitHub keeps no log for a cancelled
    step -- so nothing named the test that hung. The step's own stdout cannot
    survive that. A file can: `_run-tests.yml` uploads `logs/` with
    `if: always()`, which does run on cancellation, so the partial output
    (including any faulthandler stack dump, which lands on stderr and is
    merged in here) reaches the artifact even though the log did not.

    running-process streams the child's stdout and stderr as one line
    sequence, so the tee sees output in arrival order with no buffering of
    its own; `flush=True` on the echo and `PYTHONUNBUFFERED` on the child
    close the other two buffers between pytest and the file.
    """
    log_path.parent.mkdir(parents=True, exist_ok=True)
    child_env = dict(env)
    child_env["PYTHONUNBUFFERED"] = "1"
    proc = RunningProcess(argv, cwd=ROOT, env=child_env)
    with log_path.open("w", encoding="utf-8", errors="replace") as log:
        for line in proc.line_iter(timeout=None):
            if echo:
                print(line, flush=True)
            log.write(line + "\n")
            log.flush()
    code = proc.wait()
    return code if isinstance(code, int) else 1


def run_pytest(
    marker: str,
    env: dict[str, str],
    extra: list[str],
    *,
    suite: str,
    serial_on_windows: bool = False,
) -> int:
    """Run pytest, teed to a log and also writing its own junit XML report.

    #1178: the Windows tee stopped at 27%, and pytest returned status 1 five
    seconds later with no summary. Exit 1 alone does not prove sessionfinish
    ran. JUnit XML covers ordinary test failures, while the separately
    flushed progress journal names the active test if pytest exits abruptly.
    """
    argv = [
        sys.executable,
        "-m",
        "pytest",
        "-m",
        marker,
        "-p",
        "ci.pytest_progress",
        f"--junitxml={pytest_junit_path(suite)}",
        "-o",
        "junit_logging=all",
        "--durations=25",
        *pytest_timeout_args(env),
        *pytest_xdist_args(env, extra, serial_on_windows=serial_on_windows),
        *extra,
    ]
    child_env = dict(env)
    child_env["CLUD_PYTEST_PROGRESS_LOG"] = str(pytest_progress_path(suite))
    return run_streamed(argv, child_env, pytest_log_path(suite))


def report_pytest_exit(returncode: int, *, allow_empty: bool = True) -> bool:
    """Print what the exit code means, and say whether it counts as success.

    #994: `Process completed with exit code 1` is the whole story a reader
    gets today, and it reads the same whether pytest failed a test, crashed,
    or was killed. One line of interpretation is the difference between
    "is this mine?" costing a log download and costing nothing.
    """
    ok = _pytest_ok(returncode) and (allow_empty or returncode != _PYTEST_NO_TESTS_COLLECTED)
    if not ok:
        print(f"::error::pytest {describe_pytest_exit(returncode)}", file=sys.stderr)
    return ok


def required_harness_result(returncode: int, report: Path) -> bool:
    """A required harness lane needs actual executed tests, not setup alone."""
    if not report_pytest_exit(returncode, allow_empty=False):
        return False
    try:
        cases = ET.parse(report).getroot().iter("testcase")
        executed = sum(case.find("skipped") is None for case in cases)
    except (OSError, ET.ParseError):
        print("::error::required harness suite has no valid JUnit report", file=sys.stderr)
        return False
    if not executed:
        print("::error::required harness suite executed zero tests", file=sys.stderr)
        return False
    print(f"required harness suite executed {executed} tests", flush=True)
    return True


@dataclass(frozen=True)
class Shard:
    """Which half(ves) of the unit suite one job runs."""

    rust: bool
    python: bool
    #: `"<k>/<n>"` for a pytest shard, `None` for the whole pytest suite.
    spec: str | None = None


_SHARD_PYTHON = re.compile(r"py(\d+)of(\d+)")


def parse_shard(name: str) -> Shard:
    """`all` (default) | `rust` | `py<k>of<n>`.

    The Linux x64 unit lane is split into independent jobs (see
    `ci/pytest_shard.py`): `rust` runs the Rust harnesses, `py1of3`..`py3of3`
    each run a share of the pytest suite. `all` is the whole suite in one job.
    The macOS x64 integration lane also takes `py<k>of<n>`; `rust` is unit-only.
    """
    if name == "all":
        return Shard(rust=True, python=True)
    if name == "rust":
        return Shard(rust=True, python=False)
    match = _SHARD_PYTHON.fullmatch(name)
    if match is not None:
        number, count = int(match.group(1)), int(match.group(2))
        if count >= 1 and 1 <= number <= count:
            return Shard(rust=False, python=True, spec=f"{number}/{count}")
    raise ValueError(f"unknown unit shard {name!r}: expected all, rust or py<k>of<n>")


def run_unit_suite(
    bundle: Path,
    manifest: BundleManifest,
    env: dict[str, str],
    shard: Shard,
    pytest_args: list[str],
) -> int:
    """Run the parts of the unit suite `shard` selects; 0 on success."""
    if shard.rust and run_harnesses(bundle, manifest, env) != 0:
        return 1
    if not shard.python:
        return 0
    rc = run_pytest("not integration", env, shard_pytest_args(shard, pytest_args), suite="unit")
    return 0 if report_pytest_exit(rc) and shard_filter_held(shard, "unit") else 1


def shard_pytest_args(shard: Shard, pytest_args: list[str]) -> list[str]:
    """`pytest_args`, preceded by the shard plugin when `shard` is a real split."""
    if shard.spec is None:
        return list(pytest_args)
    return ["-p", "ci.pytest_shard", SHARD_OPTION, shard.spec, *pytest_args]


def shard_filter_held(shard: Shard, suite: str) -> bool:
    """False, with an error, if a shard's run did not filter its collection.

    A shard that silently ran the whole suite still passes, doubles the lane's
    cost and hides that the split is broken; fail it instead.
    """
    if shard.spec is None or shard_was_applied(shard.spec, suite):
        return True
    print(
        f"::error::pytest shard {shard.spec} did not filter the collection "
        f"(no '{applied_marker(shard.spec)}' line in {pytest_log_path(suite)})",
        file=sys.stderr,
    )
    return False


def shard_was_applied(spec: str, suite: str = "unit") -> bool:
    """Did the shard plugin announce that it filtered this run's collection?"""
    try:
        text = pytest_log_path(suite).read_text(encoding="utf-8", errors="replace")
    except OSError:
        return False
    return applied_marker(spec) in text


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run a prebuilt CI test bundle")
    parser.add_argument("--bundle", type=Path, required=True)
    parser.add_argument("--suite", choices=("unit", "integration", "harness"), required=True)
    parser.add_argument(
        "--shard",
        default="all",
        help="all (default) | rust (unit only) | py<k>of<n>; see ci/pytest_shard.py",
    )
    parser.add_argument("pytest_args", nargs="*")
    args = parser.parse_args(argv)
    shard = parse_shard(args.shard)
    if args.suite in ("integration", "harness") and not shard.python:
        parser.error("--shard rust applies to the unit suite only")

    bundle = args.bundle.resolve()
    manifest = parse_manifest((bundle / "manifest.json").read_text(encoding="utf-8"))
    env = bundle_env(bundle, manifest)
    stage_wheel(bundle)

    if args.suite == "unit":
        return run_unit_suite(bundle, manifest, env, shard, args.pytest_args)

    if args.suite == "harness":
        # #1323: real Claude Code on `mock-agent serve`. The fixture runs the
        # bundle's own clud and mock-agent; `_run-tests.yml` installs the
        # pinned Claude Code for this suite only.
        env = env.copy()
        bin_dir = Path(env["CLUD_TEST_MOCK_AGENT_BINARY"]).parent
        env["CLUD_HARNESS_CLUD"] = str(bin_dir / _exe("clud", manifest))
        env["CLUD_HARNESS_MOCK_AGENT"] = str(bin_dir / _exe("mock-agent", manifest))
        env["CLUD_REAL_CLAUDE_TESTS"] = "1"
        rc = run_pytest(
            "real_claude",
            env,
            ["-v", "tests/harness", *shard_pytest_args(shard, args.pytest_args)],
            suite="harness",
        )
        return (
            0
            if required_harness_result(rc, pytest_junit_path("harness"))
            and shard_filter_held(shard, "harness")
            else 1
        )

    if install_wheel(bundle, env) != 0:
        return 1
    env = env.copy()
    # Point the integration suite at the *installed console scripts*, not the
    # raw bundle binaries. ci/test.py:74-87,130-131 did this deliberately
    # (`prefer_installed_clud`) so integration exercises the packaged
    # trampoline path rather than a bare target/ binary. mock-agent is not
    # part of the wheel, so it keeps pointing into the bundle.
    installed = Path(sys.executable).parent / _exe("clud", manifest)
    if installed.is_file():
        env["CLUD_TEST_BINARY"] = str(installed)
        guard = materialize_aliases(installed).get("clud-block-bad-cmd")
        if guard is not None:
            env["CLUD_TEST_BLOCK_BAD_CMD_BINARY"] = str(guard)
    env["CLUD_INTEGRATION_TESTS"] = "1"
    # See ci/test.py:154-159 (#37): the Windows exe-unlock rename+copy+GC dance
    # keeps stdout/stderr pipe handles alive on Windows CI and wedges
    # process.run in a pipe-EOF wait. Tests do not need hot-reload
    # protection.
    env["CLUD_NO_UNLOCK"] = "1"
    # `-v` prints each test name before it runs, so a hang is pinned to an exact
    # test rather than showing up as silent dead air before the job timeout.
    rc = run_pytest(
        "integration",
        env,
        ["-v", *shard_pytest_args(shard, args.pytest_args)],
        suite="integration",
        serial_on_windows=True,
    )
    return 0 if report_pytest_exit(rc) and shard_filter_held(shard, "integration") else 1


if __name__ == "__main__":
    sys.exit(main())
