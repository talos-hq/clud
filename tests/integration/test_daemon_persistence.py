from __future__ import annotations

import json
import os
from pathlib import Path

import pytest

from tests import process
from tests._timeouts import poll_until

from ._daemon_helpers import (
    daemon_env,
    kill_daemon_for_session,
    kill_process_only,
    launch_daemonized,
    launch_detached,
    managed_env,
    run_until,
    session_metadata,
    stop_daemon,
    strip_ansi,
    wait_for_exit,
    wait_for_pids_to_exit,
)

pytestmark = pytest.mark.integration


class TestDaemonCentralizedPersistence:
    def test_daemon_crash_recovery_kills_worker_and_backend(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        state_dir = tmp_path / "daemon-state"
        env = managed_env(mock_env, state_dir)
        launched = launch_detached(
            clud_binary,
            env,
            "--codex",
            "-p",
            "daemon-crash-recovery",
            "--",
            "--mock-sleep-ms",
            "30000",
        )
        proc, session_id = launched.proc, launched.session_id

        wait_for_exit(proc, timeout=10)
        metadata = session_metadata(state_dir, session_id)
        daemon_pid = metadata["daemon_pid"]
        worker_pid = metadata["worker_pid"]
        root_pid = metadata["root_pid"]
        assert root_pid is not None

        kill_process_only(daemon_pid)
        wait_for_pids_to_exit([worker_pid, root_pid], timeout=15)

    def test_subprocess_session_persists_and_reattaches(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        state_dir = tmp_path / "daemon-state"
        env = daemon_env(mock_env, state_dir)
        launched = launch_daemonized(
            clud_binary,
            env,
            "--codex",
            "-p",
            "hello",
            "--",
            "--mock-sleep-ms",
            "1500",
        )
        proc, session_id = launched.proc, launched.session_id
        try:
            proc.kill()
            proc.wait(timeout=10)

            result = process.run(
                [str(clud_binary), "attach", session_id],
                capture_output=True,
                text=True,
                timeout=15,
                env=env,
            )
            assert result.returncode == 0
            report = json.loads(result.stdout)
            assert "hello" in report["args"]
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=10)
            stop_daemon(clud_binary, state_dir, env)

    def test_pty_session_persists_and_reattaches(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        state_dir = tmp_path / "daemon-state"
        env = daemon_env(mock_env, state_dir)
        launched = launch_daemonized(
            clud_binary,
            env,
            "--pty",
            "-p",
            "hello-pty",
            "--",
            "--mock-sleep-ms",
            "1500",
        )
        proc, session_id = launched.proc, launched.session_id
        try:
            proc.kill()
            proc.wait(timeout=10)

            result = process.run(
                [str(clud_binary), "attach", session_id],
                stdin=process.DEVNULL,
                capture_output=True,
                text=True,
                timeout=15,
                env=env,
            )
            assert result.returncode == 0
            cleaned = strip_ansi(result.stdout).strip()
            report = json.loads(cleaned.splitlines()[-1])
            assert "hello-pty" in report["args"]
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=10)
            stop_daemon(clud_binary, state_dir, env)

    def test_pty_attach_replay_paints_current_frame(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        # Issue #34: mid-session attach on a PTY session must replay the
        # current frame, not a raw byte dump. Paint a known TUI frame via
        # mock-agent's --mock-ansi-script, detach, reattach, assert both
        # markers are in the attach's output (they are absolute-positioned,
        # so a working replay places them at the right cells).
        paint_path = tmp_path / "paint.ansi"
        paint_path.write_bytes(b"\x1b[2J\x1b[1;1H__HEADER__\x1b[5;1H__FOOTER__")
        state_dir = tmp_path / "daemon-state"
        env = daemon_env(mock_env, state_dir)
        launched = launch_daemonized(
            clud_binary,
            env,
            "--pty",
            "-p",
            "paint-test",
            "--",
            "--mock-ansi-script",
            str(paint_path),
            "--mock-sleep-ms",
            "1500",
        )
        proc, session_id = launched.proc, launched.session_id
        try:
            # Wait until the PTY worker has ingested the paint markers into its
            # TerminalCapture and flushed `<state_dir>/logs/<session_id>.log`.
            log_path = state_dir / "logs" / f"{session_id}.log"

            def _paint_recorded() -> bool:
                if not log_path.is_file():
                    return False
                try:
                    return b"__FOOTER__" in log_path.read_bytes()
                except OSError:
                    return False

            assert poll_until(_paint_recorded, timeout=5.0), (
                "PTY worker never wrote paint bytes before disconnect"
            )
            proc.kill()
            proc.wait(timeout=10)

            result = process.run(
                [str(clud_binary), "attach", session_id],
                stdin=process.DEVNULL,
                capture_output=True,
                text=True,
                timeout=15,
                env=env,
            )
            assert result.returncode == 0
            cleaned = strip_ansi(result.stdout)
            assert "__HEADER__" in cleaned, f"HEADER missing from attach replay: {cleaned!r}"
            assert "__FOOTER__" in cleaned, f"FOOTER missing from attach replay: {cleaned!r}"
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=10)
            stop_daemon(clud_binary, state_dir, env)

    def test_clud_logs_dumps_session_log(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        # pm2-style: after a session runs, `clud logs <id>` should print the
        # captured output from the persistent log file, independent of
        # whether any client is still attached.
        state_dir = tmp_path / "daemon-state"
        env = managed_env(mock_env, state_dir)
        launched = launch_detached(
            clud_binary,
            env,
            "--codex",
            "-p",
            "logme-tag",
            "--",
            "--mock-sleep-ms",
            "500",
        )
        proc, session_id = launched.proc, launched.session_id
        try:
            assert wait_for_exit(proc, timeout=5) == 0

            # The precondition here is the log *body*, not the exit status:
            # `clud logs <id>` succeeds as soon as the session record exists,
            # which can be before the worker has finished appending. The mock
            # agent writes a JSON report to stdout with the args it received,
            # so our prompt-tag appearing is what says the append landed.
            result = run_until(
                [str(clud_binary), "logs", session_id],
                env,
                lambda r: r.returncode == 0 and "logme-tag" in r.stdout,
                what="the worker's log append to become visible",
            )
            assert result.returncode == 0, result.stderr
            assert "logme-tag" in result.stdout, (
                f"prompt tag missing from logs output: {result.stdout!r}"
            )
        finally:
            kill_daemon_for_session(state_dir, session_id)

    def test_clud_logs_last_and_follow(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        # Issue #25: `clud logs --last` must resolve to the most recent
        # session (including exited ones) and `-f` must tail without
        # crashing, then exit cleanly once the session is dead.
        state_dir = tmp_path / "daemon-state"
        env = managed_env(mock_env, state_dir)
        launched = launch_detached(
            clud_binary,
            env,
            "--codex",
            "-p",
            "tail-me-tag",
            "--",
            "--mock-sleep-ms",
            "400",
        )
        proc, session_id = launched.proc, launched.session_id
        try:
            assert wait_for_exit(proc, timeout=5) == 0

            # `--last` should pick the session we just ran (the only one).
            #
            # #718: this is the assertion that flaked on a loaded macOS
            # runner. `--last` fails with "[clud] no sessions found" until the
            # daemon has persisted the just-exited session, and a fixed 0.6s
            # sleep was a guess at how long that takes.
            # The predicate must cover every property asserted below, not just
            # the first one. Waiting only for the log *content* leaves a
            # residual race: the backlog is readable as soon as the worker
            # writes it, but the exit-status line below needs the daemon to
            # have persisted `exit_code`, which lands later. Polling on the
            # weaker condition moved #718's flake one assertion down rather
            # than removing it — observed on a loaded macOS runner as a
            # resolved-session hint with no status line.
            last_result = run_until(
                [str(clud_binary), "logs", "--last"],
                env,
                lambda r: (
                    r.returncode == 0
                    and "tail-me-tag" in r.stdout
                    and "exited with status" in r.stderr
                ),
                what=(
                    "the daemon to persist the exited session (backlog + exit "
                    "status) for `logs --last`"
                ),
            )
            assert last_result.returncode == 0, last_result.stderr
            assert "tail-me-tag" in last_result.stdout, (
                f"prompt tag missing from --last output: {last_result.stdout!r}"
            )
            assert session_id in last_result.stderr, (
                f"--last hint should mention resolved session id: {last_result.stderr!r}"
            )
            # Since the session is already dead, the status line should fire.
            assert "exited with status" in last_result.stderr, (
                f"expected exit-status line on dead session: {last_result.stderr!r}"
            )

            # Follow mode on a dead session: prints backlog, drains, then
            # exits 0 once it spots the recorded exit_code in the snapshot.
            follow_result = process.run(
                [str(clud_binary), "logs", "-f", session_id],
                capture_output=True,
                text=True,
                timeout=15,
                env=env,
            )
            assert follow_result.returncode == 0, follow_result.stderr
            assert "tail-me-tag" in follow_result.stdout, (
                f"prompt tag missing from -f output: {follow_result.stdout!r}"
            )
            assert "exited with status" in follow_result.stderr, (
                f"follow mode must announce exit: {follow_result.stderr!r}"
            )
        finally:
            kill_daemon_for_session(state_dir, session_id)

    def test_clud_logs_with_no_id_lists_sessions(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        state_dir = tmp_path / "daemon-state"
        env = managed_env(mock_env, state_dir)
        launched = launch_detached(
            clud_binary,
            env,
            "--codex",
            "-p",
            "list-me",
            "--",
            "--mock-sleep-ms",
            "400",
        )
        proc, session_id = launched.proc, launched.session_id
        try:
            assert wait_for_exit(proc, timeout=5) == 0

            # Same race as `--last` above: the summary lists nothing until the
            # daemon has persisted the exited session (#718).
            result = run_until(
                [str(clud_binary), "logs"],
                env,
                lambda r: r.returncode == 0 and session_id in r.stdout,
                what="the exited session to appear in the `logs` summary",
            )
            assert result.returncode == 0, result.stderr
            assert session_id in result.stdout, (
                f"session id missing from summary: {result.stdout!r}"
            )
        finally:
            kill_daemon_for_session(state_dir, session_id)

    def test_daemon_reboot_purges_orphaned_session_state(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        # Issue #25: when both the daemon and worker die uncleanly (e.g. host
        # reboot, OOM kill), the on-disk session snapshot is left with
        # `exit_code = None`, which would make `clud list` report a phantom
        # "running" session. The next daemon boot's `cleanup_stale_state()`
        # must mark such sessions exited so the world is consistent again.
        state_dir = tmp_path / "daemon-state"
        env = managed_env(mock_env, state_dir)

        # If the pytest process dies during this deliberately destructive test,
        # its captured output and junit report are lost. Persist the last stage
        # in the CI failure artifact so the next abrupt exit has a location.
        # Scope per xdist worker so parallel workers do not interleave lines (#3569).
        worker = os.environ.get("PYTEST_XDIST_WORKER")
        trace_name = f"reboot-purge-{worker}.log" if worker else "reboot-purge.log"
        trace_path = Path(__file__).resolve().parents[2] / "logs" / trace_name
        trace_path.parent.mkdir(parents=True, exist_ok=True)

        def trace(stage: str) -> None:
            with trace_path.open("a", encoding="utf-8") as stream:
                stream.write(f"pytest_pid={os.getpid()} stage={stage}\n")
                stream.flush()
                os.fsync(stream.fileno())

        trace("launch initial session")
        launched = launch_detached(
            clud_binary,
            env,
            "--codex",
            "-p",
            "orphan-test",
            "--",
            "--mock-sleep-ms",
            "30000",
        )
        proc, session_id = launched.proc, launched.session_id
        wait_for_exit(proc, timeout=10)

        # Snapshot is populated; capture all relevant pids while they're alive.
        metadata = session_metadata(state_dir, session_id)
        daemon_pid = metadata["daemon_pid"]
        worker_pid = metadata["worker_pid"]
        root_pid = metadata["root_pid"]
        assert metadata["exit_code"] is None
        trace(f"session={session_id} daemon={daemon_pid} worker={worker_pid} root={root_pid}")

        # Sanity: orphan session shows up as "running" in `clud list` before reboot.
        listed_before = process.run(
            [str(clud_binary), "list"],
            capture_output=True,
            text=True,
            timeout=10,
            env=env,
        )
        assert listed_before.returncode == 0
        assert session_id in listed_before.stdout

        # Kill daemon FIRST, so we shrink the window in which its
        # liveness-monitor would self-clean the worker. We then race to kill
        # the worker before its 200ms-tick monitor notices.
        trace("kill daemon")
        kill_process_only(daemon_pid)
        trace("kill worker")
        kill_process_only(worker_pid)
        if root_pid is not None:
            trace("kill root")
            kill_process_only(root_pid)
        trace("wait for worker and root exit")
        wait_for_pids_to_exit([worker_pid] + ([root_pid] if root_pid else []))

        # Snapshot file should still exist on disk (nothing removed it; we
        # killed the worker before its `fs::remove_file(spec_path)` line).
        snapshot_path = state_dir / "sessions" / f"{session_id}.json"
        assert snapshot_path.is_file(), "snapshot must persist across reboot"

        # Now boot a fresh daemon by spawning a brand-new session. The new
        # parent process calls `ensure_daemon()` -> `cleanup_stale_state()`
        # before the new daemon child starts.
        trace("launch replacement session")
        launched2 = launch_detached(
            clud_binary,
            env,
            "--codex",
            "-p",
            "post-reboot",
            "--",
            "--mock-sleep-ms",
            "1000",
        )
        proc2, session_id_2 = launched2.proc, launched2.session_id
        try:
            wait_for_exit(proc2, timeout=10)

            # The orphan's snapshot must now have an exit_code recorded
            # (cleanup_stale_state sets 137 for sessions with dead workers).
            orphan_meta = json.loads(snapshot_path.read_text(encoding="utf-8"))
            assert orphan_meta["exit_code"] is not None, (
                f"orphan still has exit_code=None after daemon reboot: {orphan_meta}"
            )

            # And `clud list` must no longer show the orphan as running.
            listed_after = process.run(
                [str(clud_binary), "list"],
                capture_output=True,
                text=True,
                timeout=10,
                env=env,
            )
            assert listed_after.returncode == 0
            assert session_id not in listed_after.stdout, (
                f"orphan session still listed after reboot: {listed_after.stdout!r}"
            )
        finally:
            kill_daemon_for_session(state_dir, session_id_2)

    def test_stale_attached_client_evicted_by_heartbeat(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        # Issue #25: a half-closed TCP attach client (terminal crash, SSH
        # drop, kill -9) used to permanently block reattach with "session
        # already has an attached client". The daemon's 2s heartbeat thread
        # now probes the attach socket and evicts dead peers. A fresh
        # attach must succeed within ~heartbeat-interval seconds.
        state_dir = tmp_path / "daemon-state"
        env = managed_env(mock_env, state_dir)
        # Use a backend that lives long enough to outlive the eviction
        # heartbeat (2s) plus our buffer — but short enough that the
        # second attach can wait it out and exit cleanly within timeout.
        launched = launch_detached(
            clud_binary,
            env,
            "--codex",
            "-p",
            "stale-attach",
            "--",
            "--mock-sleep-ms",
            "8000",
        )
        proc, session_id = launched.proc, launched.session_id
        first_attach: process.Popen | None = None
        try:
            wait_for_exit(proc, timeout=10)

            first_attach = process.Popen(
                [str(clud_binary), "attach", session_id],
                stdout=process.PIPE,
                stderr=process.PIPE,
                text=True,
                env=env,
            )

            # Wait until `first_attach` has completed its attach handshake with
            # the worker (`attach_client` flips `snapshot.background` to False
            # and persists `sessions/<id>.json`). Avoid spawning a competing
            # `clud attach` probe, which could win the slot before `first_attach`.
            def _attach_registered() -> bool:
                if first_attach is None or first_attach.poll() is not None:
                    return True
                try:
                    return session_metadata(state_dir, session_id).get("background") is False
                except (AssertionError, FileNotFoundError, json.JSONDecodeError, OSError):
                    return False

            assert poll_until(_attach_registered, timeout=5.0, interval=0.05)
            assert first_attach.poll() is None, (
                f"attach client died before we could kill it: "
                f"stderr={first_attach.stderr.read() if first_attach.stderr else ''!r}"
            )

            # Force-kill (no graceful shutdown) — leaves a half-closed TCP
            # socket on the daemon's side until the heartbeat or next attach
            # evicts the dead peer.
            assert first_attach.pid is not None
            kill_process_only(first_attach.pid)
            first_attach.wait(timeout=5)

            # Poll until the dead peer is evicted and a second attach succeeds.
            second_attach: process.CompletedProcess[str] | None = None

            def _evicted_and_reattached() -> bool:
                nonlocal second_attach
                second_attach = process.run(
                    [str(clud_binary), "attach", session_id],
                    capture_output=True,
                    text=True,
                    timeout=20,
                    env=env,
                )
                return "session already has an attached client" not in second_attach.stderr

            assert poll_until(_evicted_and_reattached, timeout=10.0, interval=0.2)
            assert second_attach is not None
            assert "session already has an attached client" not in second_attach.stderr, (
                f"stale client was not evicted; stderr={second_attach.stderr!r}"
            )
            assert second_attach.returncode == 0, (
                f"reattach failed: rc={second_attach.returncode} "
                f"stdout={second_attach.stdout!r} stderr={second_attach.stderr!r}"
            )
        finally:
            if first_attach is not None and first_attach.poll() is None:
                first_attach.kill()
                first_attach.wait(timeout=5)
            kill_daemon_for_session(state_dir, session_id)
