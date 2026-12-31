"""Old session vs. upgraded daemon: checkout presence must give up (#1981).

A real `clud` session holds a checkout-presence connection to its daemon.
The daemon is then replaced by a *newer* build, which refuses this older
client for the rest of its life. Before #1981 the session's presence thread
retried twice a second forever, each attempt scanning the whole process
table, so every pre-upgrade session burned about 25% of a core.

The newer daemon is a stand-in that publishes a higher `version` in
`daemon.json` and counts the connections it receives. That count is exactly
the number of reconnect probes, because presence is the only part of an
idle session that probes the daemon.
"""

from __future__ import annotations

import contextlib
import json
import sys
import time
from dataclasses import dataclass
from pathlib import Path

import psutil
import pytest

from tests import process
from tests._timeouts import scaled_deadline, scaled_float

from ._daemon_helpers import managed_env

pytestmark = pytest.mark.integration

# Four of the old 500 ms retry intervals with no new probe: presence gave up
# (wide enough for busy Windows xdist workers without false-failing on a late probe).
_SETTLE_SECS = 2.0
# Four of the old 500 ms retry intervals, plus margin.
_QUIET_WINDOW_SECS = 3.0
# An idle session in a busy CI container stays far below this. The pre-fix
# loop spent about 25% of a core on a host with ~5,500 processes.
_MAX_IDLE_CPU_FRACTION = 0.10


def _clud(clud_binary: Path, env: dict[str, str], cwd: Path, *argv: str) -> str:
    result = process.run(
        [str(clud_binary), *argv],
        capture_output=True,
        text=True,
        timeout=30,
        env=env,
        cwd=str(cwd),
    )
    return result.stdout


def _wait_for_presence(
    clud_binary: Path, env: dict[str, str], repo: Path, session: process.Popen
) -> None:
    deadline = scaled_deadline(30)
    while time.monotonic() < deadline:
        assert session.poll() is None, f"session exited early: {session.returncode}"
        if f"pid={session.pid} " in _clud(clud_binary, env, repo, "claim", "who"):
            return
        time.sleep(0.2)
    raise AssertionError("session never registered checkout presence")


@dataclass(frozen=True)
class _NewerDaemon:
    proc: process.Popen
    port: int
    count_file: Path


def _start_newer_daemon(tmp_path: Path) -> _NewerDaemon:
    """A listener that stands in for the upgraded daemon and counts probes."""
    port_file = tmp_path / "newer-daemon.port"
    count_file = tmp_path / "newer-daemon.probes"
    daemon = process.Popen(
        [
            sys.executable,
            "-c",
            "import socket,sys,pathlib\n"
            "listener=socket.socket()\n"
            "listener.bind(('127.0.0.1',0))\n"
            "listener.listen(64)\n"
            "count=pathlib.Path(sys.argv[2])\n"
            "def publish(path, value):\n"
            "    temporary=path.with_name(path.name+'.tmp')\n"
            "    temporary.write_text(str(value))\n"
            "    temporary.replace(path)\n"
            "publish(count, 0)\n"
            "publish(pathlib.Path(sys.argv[1]), listener.getsockname()[1])\n"
            "probes=0\n"
            "while True:\n"
            "    conn,_=listener.accept()\n"
            "    conn.close()\n"
            "    probes+=1\n"
            "    publish(count, probes)\n",
            str(port_file),
            str(count_file),
        ],
        stdout=process.DEVNULL,
        stderr=process.DEVNULL,
    )
    try:
        deadline = scaled_deadline(10)
        while not port_file.exists() and time.monotonic() < deadline:
            time.sleep(0.05)
        assert port_file.exists(), "stand-in daemon failed to start"
        return _NewerDaemon(proc=daemon, port=int(port_file.read_text()), count_file=count_file)
    except BaseException:
        if daemon.poll() is None:
            daemon.kill()
        daemon.wait(timeout=10)
        raise


def _probes(count_file: Path) -> int:
    return int(count_file.read_text() or "0")


def _drain_stderr(session: process.Popen, lines: list[str], seconds: float) -> None:
    deadline = scaled_deadline(seconds)
    while time.monotonic() < deadline:
        try:
            line = session.next_stderr(timeout=0.2)
        except TimeoutError:
            continue
        if not isinstance(line, str):
            return
        lines.append(line)


def _wait_until_dead(daemon: psutil.Process, timeout: float = 15.0) -> None:
    """Gone or a zombie. A detached daemon killed inside a container whose
    PID 1 does not reap stays a zombie, which a bare `kill(pid, 0)` still
    reports as alive."""
    deadline = scaled_deadline(timeout)
    while time.monotonic() < deadline:
        try:
            if not daemon.is_running() or daemon.status() == psutil.STATUS_ZOMBIE:
                return
        except psutil.NoSuchProcess:
            return
        time.sleep(0.1)
    raise AssertionError(f"daemon pid {daemon.pid} still running after kill")


def _wait_for_probes_to_stop(count_file: Path, session: process.Popen) -> int:
    """Wait until the session has probed the newer daemon and then stopped.

    The disabled notice is held until the session exits (#2163), so the
    probe count is the only live signal that presence gave up."""
    deadline = scaled_deadline(20)
    settle = scaled_float(_SETTLE_SECS)
    last, since = _probes(count_file), time.monotonic()
    while time.monotonic() < deadline:
        assert session.poll() is None, f"session exited early: {session.returncode}"
        time.sleep(0.1)
        now = _probes(count_file)
        if now != last:
            last, since = now, time.monotonic()
        elif last > 0 and time.monotonic() - since >= settle:
            return last
    raise AssertionError(f"presence never gave up on the newer daemon: {last} probes")


def _cpu_seconds(pid: int) -> float:
    times = psutil.Process(pid).cpu_times()
    return times.user + times.system


def test_old_session_disables_presence_when_a_newer_daemon_takes_over(
    clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
) -> None:
    repo = tmp_path / "repo"
    repo.mkdir()
    process.run(["git", "init", "-q", str(repo)], check=True, timeout=30)
    state_dir = tmp_path / "daemon-state"
    env = managed_env(mock_env, state_dir)

    session = process.Popen(
        [
            str(clud_binary),
            "--codex",
            "-p",
            "presence-upgrade",
            "--",
            "--mock-sleep-ms",
            "120000",
        ],
        cwd=str(repo),
        env=env,
        stdin=process.DEVNULL,
        stdout=process.DEVNULL,
        stderr=process.PIPE,
        text=True,
    )
    newer_daemon = None
    old_daemon = None
    stderr: list[str] = []
    try:
        _wait_for_presence(clud_binary, env, repo, session)
        info_path = state_dir / "daemon.json"
        old_daemon = psutil.Process(int(json.loads(info_path.read_text(encoding="utf-8"))["pid"]))

        # The upgrade. Publish the newer daemon first, then remove the old
        # one, so the session's reconnect sees the newer build rather than an
        # empty state dir it would fill with a fresh daemon of its own version.
        newer = _start_newer_daemon(tmp_path)
        newer_daemon, port, count_file = newer.proc, newer.port, newer.count_file
        assert newer_daemon.pid is not None
        info_path.write_text(
            json.dumps(
                {
                    "pid": newer_daemon.pid,
                    "pid_start": int(psutil.Process(newer_daemon.pid).create_time()),
                    "port": port,
                    "version": "999.0.0",
                }
            ),
            encoding="utf-8",
        )
        old_daemon.kill()
        _wait_until_dead(old_daemon)

        probes_at_quiet = _wait_for_probes_to_stop(count_file, session)
        assert session.pid is not None
        cpu_before = _cpu_seconds(session.pid)
        _drain_stderr(session, stderr, _QUIET_WINDOW_SECS)
        cpu_used = _cpu_seconds(session.pid) - cpu_before
        probes_after_quiet = _probes(count_file) - probes_at_quiet

        assert session.poll() is None, "the session must keep running without presence"
        assert probes_after_quiet == 0, (
            f"the session kept probing the newer daemon: {probes_after_quiet} probes "
            f"in {scaled_float(_QUIET_WINDOW_SECS)}s after presence went quiet"
        )
        assert cpu_used <= _MAX_IDLE_CPU_FRACTION * _QUIET_WINDOW_SECS, (
            f"session used {cpu_used:.2f}s of CPU in {_QUIET_WINDOW_SECS}s "
            "after presence went quiet"
        )
    finally:
        if session.poll() is None and session.pid is not None:
            process.terminate_process_tree(session.pid)
        if newer_daemon is not None and newer_daemon.poll() is None:
            newer_daemon.kill()
            newer_daemon.wait(timeout=10)
        if old_daemon is not None:
            with contextlib.suppress(psutil.NoSuchProcess):
                old_daemon.kill()


def test_busy_runner_must_settle_after_last_startup_probe(monkeypatch: pytest.MonkeyPatch) -> None:
    """Windows ARM can take more than two seconds between startup probes."""
    from unittest.mock import Mock

    monkeypatch.setenv("CLUD_TEST_TIMEOUT_SCALE", "3")
    clock = Mock()
    clock.monotonic.return_value = 0.0

    def advance(seconds: float) -> None:
        clock.monotonic.return_value += seconds

    clock.sleep.side_effect = advance
    module = sys.modules[__name__]
    monkeypatch.setattr(module, "time", clock)
    monkeypatch.setattr(module, "scaled_deadline", lambda seconds: 3 * seconds)
    monkeypatch.setattr(module, "_probes", lambda _: 1 if clock.monotonic() < 2.5 else 2)
    session = Mock()
    session.poll.return_value = None
    assert _wait_for_probes_to_stop(Path("unused"), session) == 2
    assert clock.monotonic() >= 2.5 + 3 * _SETTLE_SECS
