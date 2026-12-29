from __future__ import annotations

import time
from pathlib import Path

import pytest

from tests import process
from tests._timeouts import scaled_float

from ._daemon_helpers import (
    DETACH_EXIT_TIMEOUT,
    attach_for_report,
    daemon_env,
    kill_daemon_for_session,
    kill_process,
    launch_daemonized,
    launch_detached,
    managed_env,
    pid_is_alive,
    run_until,
    session_metadata,
    wait_for_exit,
    wait_for_pids_to_exit,
    wait_for_tree_pids,
)

pytestmark = pytest.mark.integration


class TestDaemonCentralizedCleanup:
    def test_subprocess_tree_dies_when_daemon_dies(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        state_dir = tmp_path / "daemon-state"
        tree_log = tmp_path / "subprocess-tree.jsonl"
        env = daemon_env(mock_env, state_dir)
        launched = launch_daemonized(
            clud_binary,
            env,
            "--codex",
            "-p",
            "tree",
            "--",
            "--mock-sleep-ms",
            "15000",
            "--mock-spawn-tree-log",
            str(tree_log),
        )
        proc, session_id = launched.proc, launched.session_id
        metadata = session_metadata(state_dir, session_id)
        proc.kill()
        proc.wait(timeout=10)

        pids = wait_for_tree_pids(tree_log, 3)

        kill_process(metadata["daemon_pid"])
        # #1142: the worker itself, not just the helper tree it spawned.
        #
        # This test is named for the tree dying with the daemon and asserted
        # only that, so a worker that reaped its children and then sat in its
        # accept loop forever passed it. Two such workers were found alive 8
        # and 15 hours after their daemons died, reparented to init and
        # ignoring SIGTERM — leaked by this very test, which had been green
        # every run.
        wait_for_pids_to_exit([*pids, metadata["worker_pid"]])

    def test_pty_tree_dies_when_daemon_dies(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        state_dir = tmp_path / "daemon-state"
        tree_log = tmp_path / "pty-tree.jsonl"
        env = daemon_env(mock_env, state_dir)
        launched = launch_daemonized(
            clud_binary,
            env,
            "--pty",
            "-p",
            "tree-pty",
            "--",
            "--mock-sleep-ms",
            "15000",
            "--mock-spawn-tree-log",
            str(tree_log),
        )
        proc, session_id = launched.proc, launched.session_id
        metadata = session_metadata(state_dir, session_id)
        proc.kill()
        proc.wait(timeout=10)

        pids = wait_for_tree_pids(tree_log, 3)

        kill_process(metadata["daemon_pid"])
        wait_for_pids_to_exit(pids)


class TestDaemonSessionHardening:
    def test_detach_prints_attach_hint(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        state_dir = tmp_path / "daemon-state"
        env = managed_env(mock_env, state_dir)
        launched = launch_detached(
            clud_binary,
            env,
            "--codex",
            "-p",
            "hint-test",
            "--",
            "--mock-sleep-ms",
            "3000",
        )
        proc, session_id = launched.proc, launched.session_id
        try:
            assert wait_for_exit(proc, timeout=DETACH_EXIT_TIMEOUT) == 0
            # `read_session_id` already consumed the "session ... running
            # in background" line. The "attach with: clud attach <id>" line
            # follows it, terminated by \n. Bounded `next_stderr` reads the
            # next line without waiting for EOF (the pipe's writer-end is still
            # held open by the detached daemon grandchild, #37) and survives
            # reader-thread scheduling jitter on loaded runners.
            from tests._timeouts import scaled

            hint_timeout = scaled(5.0)
            assert hint_timeout is not None
            hint_line = str(proc.next_stderr(timeout=hint_timeout))
            assert "attach with: clud attach" in hint_line, f"got: {hint_line!r}"
        finally:
            kill_daemon_for_session(state_dir, session_id)

    def test_attach_no_sessions_shows_helpful_message(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        state_dir = tmp_path / "daemon-state"
        env = managed_env(mock_env, state_dir)
        result = process.run(
            [str(clud_binary), "attach"],
            capture_output=True,
            text=True,
            timeout=10,
            env=env,
        )
        assert result.returncode == 0
        assert "No active sessions" in result.stdout

    def test_unsafe_attach_reports_that_a_fresh_launch_is_required(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        state_dir = tmp_path / "daemon-state"
        env = managed_env(mock_env, state_dir)
        launched = launch_detached(
            clud_binary,
            env,
            "--codex",
            "--safe",
            "-p",
            "safe-session",
            "--",
            "--mock-sleep-ms",
            "1000",
        )
        proc, session_id = launched.proc, launched.session_id
        try:
            assert wait_for_exit(proc, timeout=DETACH_EXIT_TIMEOUT) == 0
            result = process.run(
                [str(clud_binary), "--unsafe", "attach", session_id],
                capture_output=True,
                text=True,
                timeout=10,
                env=env,
            )
            assert "Start a fresh session with clud --unsafe" in result.stderr
            report = attach_for_report(clud_binary, env, state_dir, session_id, "safe-session")
            assert any(
                "developer_instructions=" in arg and "safe-rm" in arg for arg in report["args"]
            )
        finally:
            kill_daemon_for_session(state_dir, session_id)

    def test_attach_auto_attaches_single_session(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        state_dir = tmp_path / "daemon-state"
        env = managed_env(mock_env, state_dir)
        launched = launch_detached(
            clud_binary,
            env,
            "--codex",
            "-p",
            "auto-attach",
            "--",
            "--mock-sleep-ms",
            "1500",
        )
        proc, session_id = launched.proc, launched.session_id
        try:
            assert wait_for_exit(proc, timeout=DETACH_EXIT_TIMEOUT) == 0
            report = attach_for_report(
                clud_binary,
                env,
                state_dir,
                session_id,
                "auto-attach",
                attach_args=[],
            )
            assert "auto-attach" in report["args"]
        finally:
            kill_daemon_for_session(state_dir, session_id)

    def test_kill_session(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        state_dir = tmp_path / "daemon-state"
        env = managed_env(mock_env, state_dir)
        launched = launch_detached(
            clud_binary,
            env,
            "--codex",
            "-p",
            "kill-me",
            "--",
            "--mock-sleep-ms",
            "30000",
        )
        proc, session_id = launched.proc, launched.session_id
        try:
            assert wait_for_exit(proc, timeout=DETACH_EXIT_TIMEOUT) == 0
            # The detached foreground client can exit before the daemon writes
            # its session record, and removal from `list` is asynchronous (#759).
            result = run_until(
                [str(clud_binary), "kill", session_id],
                env,
                lambda r: r.returncode == 0 and "killed session" in r.stderr,
                what="session to become killable",
            )
            assert result.returncode == 0
            assert "killed session" in result.stderr

            listed = run_until(
                [str(clud_binary), "list"],
                env,
                lambda r: session_id not in r.stdout,
                what="killed session to leave the list",
            )
            assert session_id not in listed.stdout
        finally:
            kill_daemon_for_session(state_dir, session_id)

    def test_kill_all_sessions(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        state_dir = tmp_path / "daemon-state"
        env = managed_env(mock_env, state_dir)
        session_id_1 = launch_detached(
            clud_binary,
            env,
            "--codex",
            "-p",
            "kill-all-1",
            "--",
            "--mock-sleep-ms",
            "30000",
        ).session_id
        session_id_2 = launch_detached(
            clud_binary,
            env,
            "--codex",
            "-p",
            "kill-all-2",
            "--",
            "--mock-sleep-ms",
            "30000",
        ).session_id
        try:
            # Each detached launch returns before its daemon session may be
            # persisted, so `kill --all` must retry until they are visible (#759).
            result = run_until(
                [str(clud_binary), "kill", "--all"],
                env,
                lambda r: r.returncode == 0,
                what="sessions to become killable",
            )
            assert result.returncode == 0

            listed = run_until(
                [str(clud_binary), "list"],
                env,
                lambda r: session_id_1 not in r.stdout and session_id_2 not in r.stdout,
                what="killed sessions to leave the list",
            )
            assert session_id_1 not in listed.stdout
            assert session_id_2 not in listed.stdout
        finally:
            kill_daemon_for_session(state_dir, session_id_1)

    def test_named_session_attach_by_name(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        state_dir = tmp_path / "daemon-state"
        env = managed_env(mock_env, state_dir)
        launched = launch_detached(
            clud_binary,
            env,
            "--name",
            "my-refactor",
            "--codex",
            "-p",
            "named-test",
            "--",
            "--mock-sleep-ms",
            "1000",
        )
        proc, session_id = launched.proc, launched.session_id
        try:
            assert wait_for_exit(proc, timeout=DETACH_EXIT_TIMEOUT) == 0

            # Attach by name instead of ID
            report = attach_for_report(
                clud_binary,
                env,
                state_dir,
                session_id,
                "named-test",
                attach_args=["my-refactor"],
            )
            assert "named-test" in report["args"]
        finally:
            kill_daemon_for_session(state_dir, session_id)

    def test_named_session_shows_in_list(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        state_dir = tmp_path / "daemon-state"
        env = managed_env(mock_env, state_dir)
        launched = launch_detached(
            clud_binary,
            env,
            "--name",
            "my-task",
            "--codex",
            "-p",
            "list-name",
            "--",
            "--mock-sleep-ms",
            "10000",
        )
        proc, session_id = launched.proc, launched.session_id
        try:
            assert wait_for_exit(proc, timeout=DETACH_EXIT_TIMEOUT) == 0
            # `list` is a daemon-facing view: poll until this new record lands.
            listed = run_until(
                [str(clud_binary), "list"],
                env,
                lambda r: r.returncode == 0 and "my-task" in r.stdout and session_id in r.stdout,
                what="named session to appear in the list",
            )
            assert listed.returncode == 0
            assert "my-task" in listed.stdout
            assert session_id in listed.stdout
        finally:
            kill_daemon_for_session(state_dir, session_id)

    def test_prefix_matching_attach(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        state_dir = tmp_path / "daemon-state"
        env = managed_env(mock_env, state_dir)
        launched = launch_detached(
            clud_binary,
            env,
            "--codex",
            "-p",
            "prefix-test",
            "--",
            "--mock-sleep-ms",
            "1000",
        )
        proc, session_id = launched.proc, launched.session_id
        try:
            assert wait_for_exit(proc, timeout=DETACH_EXIT_TIMEOUT) == 0
            # Use first 10 chars of session_id as prefix
            prefix = session_id[:10]
            report = attach_for_report(
                clud_binary,
                env,
                state_dir,
                session_id,
                "prefix-test",
                attach_args=[prefix],
            )
            assert "prefix-test" in report["args"]
        finally:
            kill_daemon_for_session(state_dir, session_id)

    def test_kill_by_name(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        state_dir = tmp_path / "daemon-state"
        env = managed_env(mock_env, state_dir)
        launched = launch_detached(
            clud_binary,
            env,
            "--name",
            "kill-by-name",
            "--codex",
            "-p",
            "kill-name-test",
            "--",
            "--mock-sleep-ms",
            "30000",
        )
        proc, session_id = launched.proc, launched.session_id
        try:
            assert wait_for_exit(proc, timeout=DETACH_EXIT_TIMEOUT) == 0
            # Name resolution depends on the same asynchronously persisted record.
            result = run_until(
                [str(clud_binary), "kill", "kill-by-name"],
                env,
                lambda r: r.returncode == 0 and "killed session" in r.stderr,
                what="named session to become killable",
            )
            assert result.returncode == 0
            assert "killed session" in result.stderr
        finally:
            kill_daemon_for_session(state_dir, session_id)

    def test_attach_last(self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path) -> None:
        state_dir = tmp_path / "daemon-state"
        env = managed_env(mock_env, state_dir)
        # Create first session
        launched1 = launch_detached(
            clud_binary,
            env,
            "--codex",
            "-p",
            "first-session",
            "--",
            "--mock-sleep-ms",
            "2000",
        )
        proc1, session_id_1 = launched1.proc, launched1.session_id
        assert wait_for_exit(proc1, timeout=DETACH_EXIT_TIMEOUT) == 0
        time.sleep(0.2)
        # Create second session (most recent)
        launched2 = launch_detached(
            clud_binary,
            env,
            "--codex",
            "-p",
            "second-session",
            "--",
            "--mock-sleep-ms",
            "1000",
        )
        proc2, session_id_2 = launched2.proc, launched2.session_id
        assert wait_for_exit(proc2, timeout=DETACH_EXIT_TIMEOUT) == 0
        try:
            # attach --last should get the second session
            report = attach_for_report(
                clud_binary,
                env,
                state_dir,
                session_id_2,
                "second-session",
                attach_args=["--last"],
            )
            assert "second-session" in report["args"]
        finally:
            kill_daemon_for_session(state_dir, session_id_1)

    def test_worker_crash_on_startup_records_failure(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        # Issue #25: when the backend exits immediately with a non-zero code
        # (simulates a worker startup-time crash), the daemon must still
        # record the actual exit_code in the session snapshot, the worker
        # process must terminate cleanly, the daemon must survive, and the
        # session must NOT show up as "running" in `clud list`.
        state_dir = tmp_path / "daemon-state"
        env = managed_env(mock_env, state_dir)
        launched = launch_detached(
            clud_binary,
            env,
            "--codex",
            "-p",
            "crash-startup",
            "--",
            "--mock-exit-code",
            "17",
            "--mock-sleep-ms",
            "0",
        )
        proc, session_id = launched.proc, launched.session_id
        try:
            assert wait_for_exit(proc, timeout=10) == 0

            # Wait specifically until the worker has BOTH observed the
            # backend exit AND persisted the actual exit_code. We can't use
            # `_wait_for_session_exit` here because that helper returns
            # early when root_pid dies but exit_code hasn't been written
            # yet — and that's exactly the race we need to wait through.
            deadline = time.time() + scaled_float(15.0)
            metadata: dict | None = None
            while time.time() < deadline:
                metadata = session_metadata(state_dir, session_id)
                if metadata["exit_code"] is not None:
                    break
                time.sleep(0.1)
            assert metadata is not None
            assert metadata["exit_code"] == 17, (
                f"expected exit_code=17 from --mock-exit-code 17; got {metadata!r}"
            )

            # Worker should self-terminate after broadcast_exit (its main
            # accept-loop bails when stop_accepting && !has_client).
            worker_pid = metadata["worker_pid"]
            wait_for_pids_to_exit([worker_pid], timeout=10)

            # Daemon must survive — its stale-state cleanup may mark sessions
            # exited, but the daemon process itself must still be alive and
            # serving (otherwise we'd be looking at a much worse bug).
            daemon_pid = metadata["daemon_pid"]
            assert pid_is_alive(daemon_pid), f"daemon process {daemon_pid} died on backend crash"

            # `clud list` must not show this dead session as running.
            listed = run_until(
                [str(clud_binary), "list"],
                env,
                lambda r: r.returncode == 0 and session_id not in r.stdout,
                what="crashed session to leave the list",
            )
            assert listed.returncode == 0
            assert session_id not in listed.stdout, (
                f"crashed session still listed as running: {listed.stdout!r}"
            )
        finally:
            kill_daemon_for_session(state_dir, session_id)


def test_teardown_skips_zombie_sleep_when_scanner_absent_or_under_xdist(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    """#3569: per-test teardown skips the 0.2s sleep and host-wide zombie scan
    when scan_zombies is absent (all CI exec bundles) or under pytest-xdist."""
    from . import conftest as integration_conftest

    sleeps: list[float] = []
    scans: list[bool] = []
    monkeypatch.setattr(integration_conftest.time, "sleep", lambda s: sleeps.append(s))
    monkeypatch.setattr(
        integration_conftest,
        "_scan_for_clud_zombies",
        lambda: scans.append(True) or [],
    )
    monkeypatch.setattr(integration_conftest, "stop_daemons_below", lambda *_a, **_kw: None)

    # Absent scan_zombies binary -> no sleep, no scan.
    monkeypatch.delenv("PYTEST_XDIST_WORKER", raising=False)
    monkeypatch.setattr(integration_conftest, "_find_scan_zombies_binary", lambda: None)
    assert integration_conftest._run_post_test_cleanup(tmp_path, Path("clud")) == []
    assert sleeps == []
    assert scans == []

    # Present binary under pytest-xdist worker -> no sleep, no scan.
    monkeypatch.setenv("PYTEST_XDIST_WORKER", "gw0")
    monkeypatch.setattr(
        integration_conftest, "_find_scan_zombies_binary", lambda: tmp_path / "scan_zombies"
    )
    assert integration_conftest._run_post_test_cleanup(tmp_path, Path("clud")) == []
    assert sleeps == []
    assert scans == []

    # Present binary in non-xdist run -> sleeps 0.2s and scans.
    monkeypatch.delenv("PYTEST_XDIST_WORKER", raising=False)
    assert integration_conftest._run_post_test_cleanup(tmp_path, Path("clud")) == []
    assert sleeps == [0.2]
    assert scans == [True]
