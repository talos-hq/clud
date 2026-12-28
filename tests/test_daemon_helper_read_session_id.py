"""Early-exit diagnostics must not wait for inherited pipe handles to close."""

from pathlib import Path

import pytest

from tests.integration._daemon_helpers import read_session_id


class _PipeKeptOpen:
    def readline(self) -> str:
        return ""

    def read(self) -> str:
        raise AssertionError("unbounded pipe read would hang behind a daemon")


class _ExitedLauncher:
    stdout = _PipeKeptOpen()
    stderr = _PipeKeptOpen()
    returncode = 23

    def poll(self) -> int:
        return self.returncode

    def next_stdout(self, timeout: float) -> str:
        assert 0 < timeout <= 1
        raise TimeoutError

    def next_stderr(self, timeout: float) -> str:
        assert 0 < timeout <= 1
        raise TimeoutError


def test_exited_launcher_diagnostic_never_waits_for_pipe_eof() -> None:
    with pytest.raises(AssertionError, match="exit=23") as failure:
        read_session_id(_ExitedLauncher())
    assert "next_stdout=<no line within 0.2s>" in str(failure.value)
    assert "next_stderr=<no line within 0.2s>" in str(failure.value)


class _QuietPipe:
    def __init__(self, lines: list[str]) -> None:
        self._lines = lines

    def readline(self) -> str:
        return self._lines.pop(0) if self._lines else ""


class _SilentLauncher:
    """A launcher that keeps running and never announces its session."""

    stdout = _QuietPipe([])
    returncode = None

    def __init__(self) -> None:
        self.stderr = _QuietPipe(["[clud] daemon: starting\n"])

    def poll(self) -> None:
        return None

    def next_stdout(self, timeout: float) -> str:
        assert 0 < timeout <= 1
        raise TimeoutError

    def next_stderr(self, timeout: float) -> str:
        assert 0 < timeout <= 1
        raise TimeoutError


def test_a_timeout_reports_what_the_launcher_printed_and_its_stages() -> None:
    # #2000: the timeout used to say only "timed out waiting for daemon
    # session id", with the launcher's output and stage trace thrown away.
    with pytest.raises(AssertionError) as failure:
        read_session_id(
            _SilentLauncher(),
            timeout=0.3,
            describe=lambda: "--- launch stages ---\nlaunch-stage begin daemon-create",
        )
    message = str(failure.value)
    assert "launcher still running" in message
    assert "[clud] daemon: starting" in message
    assert "launch-stage begin daemon-create" in message


class _EarlyExitAfterLines:
    """A launcher that prints diagnostic lines to stderr, then exits early."""

    stdout = _QuietPipe([])
    returncode = 1

    def __init__(self) -> None:
        self._lines = [
            "[clud] daemon: starting\n",
            "[clud] error: daemon hard max lifetime expired during bringup\n",
        ]
        self._done = False
        self.stderr = self

    def readline(self) -> str:
        if self._lines:
            return self._lines.pop(0)
        self._done = True
        return ""

    def poll(self) -> int | None:
        return self.returncode if self._done else None

    def next_stdout(self, timeout: float) -> str:
        assert 0 < timeout <= 1
        raise TimeoutError

    def next_stderr(self, timeout: float) -> str:
        assert 0 < timeout <= 1
        raise TimeoutError


def test_early_exit_reports_seen_stderr_lines_and_describe() -> None:
    # #3407: read_session_id used to drop collected `seen` lines on early exit,
    # leaving only `last_line=''` and hiding the actual failure reason.
    describe_text = '--- daemon-events.jsonl (tail) ---\n{"op":"daemon_test_max_lifetime_expired"}'
    with pytest.raises(AssertionError) as failure:
        read_session_id(
            _EarlyExitAfterLines(),
            timeout=2.0,
            describe=lambda: describe_text,
        )
    message = str(failure.value)
    assert "exit=1" in message
    assert "[clud] daemon: starting" in message
    assert "daemon hard max lifetime expired during bringup" in message
    assert "daemon_test_max_lifetime_expired" in message


def test_daemon_runtime_profile_helpers_honor_timeout_scale(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    from tests._timeouts import SCALE_ENV
    from tests.integration import test_daemon_runtime_profile as profile

    monkeypatch.setenv(SCALE_ENV, "6")

    now = [100.0]

    def fake_monotonic() -> float:
        return now[0]

    def fake_sleep(dt: float) -> None:
        now[0] += max(dt, 1.0)

    monkeypatch.setattr(profile.time, "monotonic", fake_monotonic)
    monkeypatch.setattr(profile.time, "sleep", fake_sleep)
    monkeypatch.setattr(profile, "process_identity_is_alive", lambda _pid, _start: True)
    monkeypatch.setattr(profile, "session_metadata", lambda _dir, _sid: {})

    start = now[0]
    with pytest.raises(AssertionError):
        profile._wait_for_events(tmp_path, {"client_lease_acquired"}, timeout=8.0)
    assert now[0] - start >= 48.0, "expected _wait_for_events to scale 8s by 6x"

    start = now[0]
    with pytest.raises(AssertionError):
        profile._wait_for_identity_exit({"pid": 1, "pid_start": 1}, timeout=10.0)
    assert now[0] - start >= 60.0, "expected _wait_for_identity_exit to scale 10s by 6x"

    start = now[0]
    with pytest.raises(AssertionError):
        profile._wait_for_owned_identities(tmp_path, "sess-1", timeout=10.0)
    assert now[0] - start >= 60.0, "expected _wait_for_owned_identities to scale 10s by 6x"

    start = now[0]
    with pytest.raises(AssertionError):
        profile._wait_for_identities_exit([profile._ProcessIdentity(1, 1)], timeout=10.0)
    assert now[0] - start >= 60.0, "expected _wait_for_identities_exit to scale 10s by 6x"


def test_wait_for_events_fails_fast_when_client_exits(tmp_path: Path) -> None:
    from tests.integration import test_daemon_runtime_profile as profile

    class _DeadClient:
        returncode = 1

        def poll(self) -> int:
            return 1

        def next_stderr(self, timeout: float) -> str:
            raise TimeoutError

        def next_stdout(self, timeout: float) -> str:
            raise TimeoutError

    with pytest.raises(AssertionError) as failure:
        profile._wait_for_events(
            tmp_path,
            {"client_lease_acquired"},
            timeout=30.0,
            client=_DeadClient(),  # type: ignore[arg-type]
        )
    message = str(failure.value)
    assert "exited early" in message
    assert "state_dir:" in message


def test_exited_launcher_drains_buffered_stderr_lines_before_failing() -> None:
    """An already-exited launcher with queued stderr lines must still yield its session id."""

    class _AlreadyExitedWithBufferedLines:
        stdout = _QuietPipe([])
        stderr = _QuietPipe(
            [
                "[clud] daemon: starting\n",
                "[clud] session sess-buffered running in background\n",
            ]
        )
        returncode = 0

        def poll(self) -> int:
            return self.returncode

        def next_stdout(self, timeout: float) -> str:
            raise TimeoutError

        def next_stderr(self, timeout: float) -> str:
            raise TimeoutError

    assert read_session_id(_AlreadyExitedWithBufferedLines(), timeout=1.0) == "sess-buffered"  # type: ignore[arg-type]


def test_timeout_error_reports_scaled_budget(monkeypatch: pytest.MonkeyPatch) -> None:
    from tests._timeouts import SCALE_ENV

    monkeypatch.setenv(SCALE_ENV, "3")
    with pytest.raises(AssertionError) as failure:
        read_session_id(_SilentLauncher(), timeout=0.05)  # type: ignore[arg-type]
    assert "0.15s" in str(failure.value) or "scale=3" in str(failure.value)
