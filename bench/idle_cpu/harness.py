"""Launch idle mock-agent sessions and report their CPU and daemon event cost.

Run with ``python -m bench.idle_cpu.harness``. This module intentionally stays
outside pytest: the default sample is 60 seconds, while unit tests cover the
report math without creating processes.

``--mode daemon`` (the default) measures detached, daemon-managed subprocess
sessions. ``--mode pty`` measures the foreground PTY pump instead: each session
is ``clud --pty`` running inside a pseudo-terminal, so clud sees a real TTY on
stdin and stdout exactly as it does in an interactive launch (#691).
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import sys
import tempfile
import time
from collections.abc import Callable
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from typing import TypeVar

import psutil
from running_process import (
    PIPE,
    PseudoTerminalProcess,
    RunningProcess,
    terminate_process_tree,
)

from ci.ci_types import EnvDict
from ci.platforms import EXE_SUFFIX, IS_WINDOWS

from .report import (
    BenchMode,
    IdleReportWire,
    ProcessRole,
    ProcessSample,
    assemble_report,
    budget_violations,
    parse_baseline_totals,
)

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_BASELINE_DIR = ROOT / "bench" / "idle_cpu"
MODES = tuple(mode.to_wire() for mode in BenchMode)
# Startup work (skill sync, hook install, first paint) must finish before the
# window opens, or the PTY sample measures launch cost instead of idle cost.
PTY_SETTLE_SECS = 5.0

T = TypeVar("T")


def parse_bench_mode(text: str) -> BenchMode:
    try:
        return BenchMode(text)
    except ValueError:
        raise ValueError(f"--mode must be one of {', '.join(MODES)}") from None


@dataclass(frozen=True)
class ProcessIdentity:
    """A PID paired with the creation time needed to detect PID reuse."""

    pid: int
    create_time: float


def _binary_name(name: str) -> str:
    return f"{name}{EXE_SUFFIX}"


def _target_dirs() -> list[Path]:
    dirs: list[Path] = []
    if target := os.environ.get("CARGO_BUILD_TARGET"):
        dirs.append(ROOT / "target" / target / "debug")
    if IS_WINDOWS:
        dirs.extend(
            [
                ROOT / "target" / "x86_64-pc-windows-msvc" / "debug",
                ROOT / "target" / "aarch64-pc-windows-msvc" / "debug",
            ]
        )
    dirs.append(ROOT / "target" / "debug")
    return dirs


def _find_binary(name: str, env_name: str) -> Path | None:
    if configured := os.environ.get(env_name):
        candidate = Path(configured)
        if candidate.is_file():
            return candidate
    for directory in _target_dirs():
        candidate = directory / _binary_name(name)
        if candidate.is_file():
            return candidate
    return None


def _ensure_binary(name: str, env_name: str) -> Path:
    if binary := _find_binary(name, env_name):
        return binary
    result = RunningProcess.run(
        ["soldr", "cargo", "build", "-p", name], cwd=ROOT, check=False, timeout=1800
    )
    if result.returncode != 0:
        raise RuntimeError(f"soldr cargo build -p {name} failed with {result.returncode}")
    if binary := _find_binary(name, env_name):
        return binary
    raise RuntimeError(f"{name} binary not found after build")


@dataclass(frozen=True)
class LaunchedSession:
    process: RunningProcess
    session_id: str


class PidRoleMap(dict[int, ProcessRole]):
    """Mapping from PID to benchmark process role."""


class SampleMap(dict[int, ProcessSample]):
    """Mapping from PID to its `ProcessSample`."""


def parse_daemon_pid(raw: str) -> int:
    pid = json.loads(raw)["pid"]
    if isinstance(pid, bool) or not isinstance(pid, int):
        raise RuntimeError(f"daemon.json missing integer pid: {pid!r}")
    return pid


def parse_session_pids(raw: str) -> PidRoleMap:
    """Roles of the client processes a daemon session record names."""
    metadata = json.loads(raw)
    roles = PidRoleMap()
    for key, role in (
        ("root_pid", ProcessRole.CLIENT_ROOT),
        ("worker_pid", ProcessRole.CLIENT_WORKER),
    ):
        pid = metadata.get(key)
        if isinstance(pid, int):
            roles.setdefault(pid, role)
    return roles


def _read_json(path: Path, parse: Callable[[str], T], timeout: float = 10.0) -> T:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if path.is_file():
            try:
                return parse(path.read_text(encoding="utf-8"))
            except (FileNotFoundError, json.JSONDecodeError, PermissionError):
                pass
        time.sleep(0.05)
    raise RuntimeError(f"timed out waiting for valid JSON at {path}")


def _read_session_id(proc: RunningProcess, timeout: float = 10.0) -> str:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            line = proc.get_next_stderr_line(timeout=min(0.1, deadline - time.monotonic()))
        except TimeoutError:
            line = ""
        if isinstance(line, str) and "daemon session" in line:
            return line.strip().rsplit(" ", 1)[-1]
        if isinstance(line, str) and "running in background" in line and "session " in line:
            return line.strip().split("session ", 1)[-1].split(" running")[0]
        if proc.poll() is not None:
            raise RuntimeError(f"clud exited while starting a session: {line!r}")
    raise RuntimeError("timed out waiting for detached session id")


def _start_daemon(clud_binary: Path, env: dict[str, str], state_dir: Path, workdir: Path) -> int:
    result = RunningProcess.run(
        [str(clud_binary), "daemon", "restart"],
        cwd=workdir,
        env=env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=30,
        check=False,
    )
    if result.returncode != 0:
        raise RuntimeError(f"daemon restart failed: {result.stderr.strip()}")
    return _read_json(state_dir / "daemon.json", parse_daemon_pid)


def _launch_session(
    clud_binary: Path, env: dict[str, str], index: int, sleep_ms: int, workdir: Path
) -> LaunchedSession:
    proc = RunningProcess(
        [
            str(clud_binary),
            "--detach",
            "--codex",
            "-p",
            f"idle CPU benchmark session {index}",
            "--",
            "--mock-sleep-ms",
            str(sleep_ms),
        ],
        cwd=workdir,
        env=env,
        capture=True,
        stderr=PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    return LaunchedSession(process=proc, session_id=_read_session_id(proc))


def _launch_pty_session(
    clud_binary: Path, env: dict[str, str], index: int, sleep_ms: int, workdir: Path
) -> PseudoTerminalProcess:
    """Start one foreground ``clud --pty`` session inside a pseudo-terminal.

    ``capture=True`` keeps the host side draining the PTY master, so clud's
    output writer never blocks on a full kernel buffer during the window.
    """
    return PseudoTerminalProcess(
        [
            str(clud_binary),
            "--pty",
            "-p",
            f"idle CPU benchmark session {index}",
            "--",
            "--mock-sleep-ms",
            str(sleep_ms),
        ],
        cwd=workdir,
        env=env,
        capture=True,
        rows=40,
        cols=120,
    )


def _is_backend(process: psutil.Process) -> bool:
    try:
        name = process.name().lower()
    except (psutil.AccessDenied, psutil.NoSuchProcess):
        return False
    return name.startswith("claude") or name.startswith("mock-agent")


def parse_helper_role(cmdline: list[str]) -> ProcessRole:
    return ProcessRole.DAEMON if "__daemon" in cmdline else ProcessRole.PTY_HELPER


def _pty_child_role(process: psutil.Process) -> ProcessRole:
    """Role for a process below the foreground clud.

    The foreground session starts the daemon (`clud __daemon`) as its own
    child; report it as `daemon` so its cost lands in `daemon_cpu_seconds`
    rather than inflating the pump's `client_cpu_seconds`.
    """
    if _is_backend(process):
        return ProcessRole.PTY_BACKEND
    try:
        return parse_helper_role(process.cmdline())
    except (psutil.AccessDenied, psutil.NoSuchProcess):
        return ProcessRole.PTY_HELPER


def _pty_roles(pid: int, timeout: float = 20.0) -> PidRoleMap:
    """Map the foreground clud PID and its descendants to report roles.

    Waits until the backend child exists, so a session is only sampled once
    clud has actually entered the pump.
    """
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            children = psutil.Process(pid).children(recursive=True)
        except psutil.NoSuchProcess as error:
            raise RuntimeError(f"clud PID {pid} exited before its backend started") from error
        if any(_is_backend(child) for child in children):
            roles = PidRoleMap({pid: ProcessRole.PTY_CLIENT})
            for child in children:
                roles[child.pid] = _pty_child_role(child)
            return roles
        time.sleep(0.1)
    raise RuntimeError(f"timed out waiting for clud PID {pid} to start its backend")


def _count_event_lines(state_dir: Path) -> int:
    return sum(
        len(path.read_text(encoding="utf-8").splitlines())
        for path in (state_dir / "daemon-events.jsonl", state_dir / "daemon-events.jsonl.1")
        if path.is_file()
    )


def _sample(pids: list[int]) -> SampleMap:
    sample = SampleMap()
    for pid in pids:
        try:
            proc = psutil.Process(pid)
            cpu = proc.cpu_times()
            try:
                switches = proc.num_ctx_switches()
                context_switches: int | None = switches.voluntary + switches.involuntary
            except (psutil.AccessDenied, AttributeError):
                context_switches = None
            sample[pid] = ProcessSample(
                cpu_seconds=cpu.user + cpu.system,
                ctx_switches=context_switches,
                create_time=proc.create_time(),
            )
        except (psutil.AccessDenied, psutil.NoSuchProcess):
            continue
    return sample


def _process_identity(pid: int) -> ProcessIdentity | None:
    try:
        process = psutil.Process(pid)
        return ProcessIdentity(pid=pid, create_time=process.create_time())
    except (psutil.AccessDenied, psutil.NoSuchProcess):
        return None


def _identity_matches(identity: ProcessIdentity) -> bool:
    return _process_identity(identity.pid) == identity


def _kill_tree(identity: ProcessIdentity) -> None:
    if not _identity_matches(identity):
        return
    if IS_WINDOWS:
        terminate_process_tree(identity.pid)
        return
    try:
        process = psutil.Process(identity.pid)
    except psutil.NoSuchProcess:
        return
    try:
        children = process.children(recursive=True)
    except psutil.NoSuchProcess:
        return
    for child in children:
        try:
            child.kill()
        except psutil.NoSuchProcess:
            pass
    try:
        process.kill()
    except psutil.NoSuchProcess:
        pass


def _wait_gone(identities: list[ProcessIdentity], timeout: float = 15.0) -> list[int]:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        alive = [identity.pid for identity in identities if _identity_matches(identity)]
        if not alive:
            return []
        time.sleep(0.1)
    return [identity.pid for identity in identities if _identity_matches(identity)]


def _head() -> str:
    result = RunningProcess.run(
        ["git", "rev-parse", "HEAD"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=True,
        timeout=30,
    )
    return result.stdout.strip()


def _discard_reused_pids(before: SampleMap, after: SampleMap) -> SampleMap:
    """Drop a t1 PID when it belongs to a process created after t0."""
    return SampleMap(
        {
            pid: sample
            for pid, sample in after.items()
            if pid not in before or sample.create_time == before[pid].create_time
        }
    )


def _isolated_env(temp_dir: Path, mock_dir: Path, state_dir: Path) -> EnvDict:
    """Environment for benchmark launches, sandboxed away from the real HOME.

    A dev build of clud rewrites per-user state at launch -- skills, hooks and
    the `~/.clud/state/rm-shim/rm` shim. Pointed at the developer's real HOME,
    a benchmark run would replace the installed clud's shim with the dev
    build's, and the installed `clud-cmd-scan` hook then refuses every shell
    command until the shim is restored. Mirrors the `mock_env` fixture in
    tests/integration/conftest.py.
    """
    home = temp_dir / "home"
    home.mkdir()
    env = EnvDict(os.environ)
    env["PATH"] = str(mock_dir) + os.pathsep + env.get("PATH", "")
    env["HOME"] = str(home)
    env["USERPROFILE"] = str(home)
    env["LOCALAPPDATA"] = str(home / "local-app-data")
    env["XDG_STATE_HOME"] = str(home / ".local" / "state")
    env["XDG_CACHE_HOME"] = str(home / ".cache")
    env["CLUD_HOOK_HOME"] = str(home)
    env["SOLDR_BROKER_AUTOSPAWN"] = "0"
    env["CLUD_DAEMON_STATE_DIR"] = str(state_dir)
    env["CLUD_SESSION_DB"] = str(temp_dir / "sessions.redb")
    env["CLUD_SESSION_LOCK"] = str(temp_dir / "sessions.lock")
    env["CLUD_NO_UNLOCK"] = "1"
    env.pop("VIRTUAL_ENV", None)
    return env


def run_harness(  # noqa: C901
    sessions: int, window_secs: float, mode: BenchMode = BenchMode.DAEMON
) -> IdleReportWire:
    """Perform one fully cleaned-up benchmark sample and return its report."""
    if sessions < 1:
        raise ValueError("--sessions must be at least 1")
    if window_secs <= 0:
        raise ValueError("--window-secs must be positive")

    clud_binary = _ensure_binary("clud", "CLUD_TEST_BINARY")
    mock_agent = _ensure_binary("mock-agent", "CLUD_TEST_MOCK_AGENT_BINARY")
    tracked_processes: list[ProcessIdentity] = []
    launchers: list[RunningProcess] = []
    terminals: list[PseudoTerminalProcess] = []

    with tempfile.TemporaryDirectory(prefix="clud-idle-cpu-", ignore_cleanup_errors=True) as temp:
        temp_dir = Path(temp)
        state_dir = temp_dir / "state"
        mock_dir = temp_dir / "mock-agent"
        mock_dir.mkdir()
        for backend in ("claude", "codex"):
            target = mock_dir / _binary_name(backend)
            shutil.copy2(mock_agent, target)
            if not IS_WINDOWS:
                target.chmod(0o755)
        env = _isolated_env(temp_dir, mock_dir, state_dir)
        # clud installs per-repo hook config into its launch directory; a
        # scratch directory keeps a dev build from rewriting this checkout's
        # .claude/settings.json and .codex/hooks.json.
        workdir = temp_dir / "workspace"
        workdir.mkdir()

        try:
            roles = PidRoleMap()
            sleep_ms = int((window_secs + 30) * 1000)
            if mode is BenchMode.PTY:
                for index in range(sessions):
                    terminal = _launch_pty_session(clud_binary, env, index + 1, sleep_ms, workdir)
                    terminals.append(terminal)
                    if terminal.pid is None:
                        raise RuntimeError("clud PTY session did not report a PID")
                    for pid, role in _pty_roles(terminal.pid).items():
                        roles[pid] = role
                        identity = _process_identity(pid)
                        if identity is not None:
                            tracked_processes.append(identity)
                time.sleep(PTY_SETTLE_SECS)
            else:
                daemon_pid = _start_daemon(clud_binary, env, state_dir, workdir)
                daemon_identity = _process_identity(daemon_pid)
                if daemon_identity is None:
                    raise RuntimeError(f"daemon PID {daemon_pid} exited before sampling began")
                tracked_processes.append(daemon_identity)
                roles[daemon_pid] = ProcessRole.DAEMON
                for index in range(sessions):
                    launched = _launch_session(clud_binary, env, index + 1, sleep_ms, workdir)
                    launchers.append(launched.process)
                    session_file = state_dir / "sessions" / f"{launched.session_id}.json"
                    for pid, role in _read_json(session_file, parse_session_pids).items():
                        if pid not in roles:
                            roles[pid] = role
                            identity = _process_identity(pid)
                            if identity is not None:
                                tracked_processes.append(identity)

            before = _sample(list(roles))
            event_lines_before = _count_event_lines(state_dir)
            time.sleep(window_secs)
            after = _discard_reused_pids(before, _sample(list(roles)))
            return assemble_report(
                head=_head(),
                timestamp=datetime.now(UTC).isoformat(),
                sessions=sessions,
                window_secs=window_secs,
                roles=roles,
                before=before,
                after=after,
                event_lines_before=event_lines_before,
                event_lines_after=_count_event_lines(state_dir),
                mode=mode,
            )
        finally:
            for launcher in launchers:
                if launcher.poll() is None:
                    launcher.kill()
            for terminal in terminals:
                if terminal.poll() is None:
                    terminal.kill()
                terminal.close()
            for identity in reversed(tracked_processes):
                _kill_tree(identity)
            if survivors := _wait_gone(tracked_processes):
                raise RuntimeError(f"benchmark leaked processes: {survivors}")


def _baseline_name(mode: BenchMode, sessions: int) -> str:
    prefix = "baseline_pty" if mode is BenchMode.PTY else "baseline"
    return f"{prefix}_n{sessions}.json"


def _parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=MODES, default="daemon")
    parser.add_argument("--sessions", type=int, default=1)
    parser.add_argument("--window-secs", type=float, default=60.0)
    parser.add_argument("--json", type=Path, help="write JSON here instead of stdout")
    parser.add_argument(
        "--budget", action="store_true", help="compare against a baseline and fail on excess"
    )
    parser.add_argument("--baseline", type=Path, help="baseline JSON (defaults by session count)")
    return parser.parse_args()


def main() -> int:
    args = _parse_args()
    mode = parse_bench_mode(args.mode)
    report = run_harness(args.sessions, args.window_secs, mode)
    payload = json.dumps(report, indent=2, sort_keys=True) + "\n"
    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(payload, encoding="utf-8")
        print(args.json)
    else:
        print(payload, end="")

    budget_enabled = args.budget or os.environ.get("CLUD_BENCH_BUDGET") == "1"
    if not budget_enabled:
        return 0
    baseline_path = args.baseline or DEFAULT_BASELINE_DIR / _baseline_name(mode, args.sessions)
    baseline = parse_baseline_totals(baseline_path.read_text(encoding="utf-8"))
    if violations := budget_violations(report["totals"], baseline):
        print("idle CPU budget failed:", *violations, sep="\n  ", file=sys.stderr)
        return 1
    print(f"idle CPU budget passed against {baseline_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
