use std::fs;
use std::io;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use running_process::{NativeProcess, ProcessConfig, ReadStatus, StderrMode, StdinMode};

use crate::foreground_runtime::ForegroundRuntime;
use crate::launch_log;
use crate::process_identity::{self, ProcessIdentity};
use crate::subprocess;
use crate::win_creation_flags::invisible_helper_creationflags;

use super::board_client::{
    apply_worker_board_env, resolve_worker_board_identity, WorkerBoardIdentity, WorkerBoardPresence,
};
use super::io_helpers::{child_env_from_login_base, read_json_file};
use super::paths::spec_path;
use super::process_utils::identity_is_alive;
use super::types::{
    SessionKind, SessionRuntime, SessionSnapshot, WorkerLaunchSpec, DEFAULT_BACKLOG_LIMIT_BYTES,
};

use super::worker_shared::{report_worker_state, WorkerShared};

mod lifecycle;
#[cfg(test)]
use lifecycle::{detached_query_replies, finish_pty_exit};
use lifecycle::{start_pty_session, start_subprocess_session};

mod tcp;
use tcp::handle_worker_client;

#[expect(
    clippy::too_many_lines,
    reason = "complexity ratchet baseline (zackees/ci.yml#229); split this function"
)]
pub(super) fn run_worker(
    state_dir: &Path,
    session_id: &str,
    daemon_pid: u32,
    spec_file: &Path,
) -> i32 {
    // Retag the crash reporter for the worker process so crashes here get
    // written under role="worker" instead of inheriting the foreground tag.
    // Native-crash handling is installed at the same time.
    crate::crash_report::install_native("worker");
    let spec = match read_json_file::<WorkerLaunchSpec>(spec_file) {
        Ok(spec) => spec,
        Err(err) => {
            eprintln!("[clud] failed to read worker spec: {}", err);
            return 1;
        }
    };
    if spec.repeat_run_command.is_some() {
        return run_repeat_worker(state_dir, session_id, daemon_pid, &spec);
    }
    let listener = match TcpListener::bind(("127.0.0.1", 0)) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("[clud] failed to bind worker listener: {}", err);
            return 1;
        }
    };
    if let Err(err) = listener.set_nonblocking(true) {
        eprintln!("[clud] failed to make worker listener nonblocking: {err}");
        return 1;
    }
    let worker_port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(err) => {
            eprintln!("[clud] failed to read worker listener addr: {}", err);
            return 1;
        }
    };

    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let snapshot = SessionSnapshot {
        id: session_id.to_string(),
        kind: spec.kind.clone(),
        backend: Some(spec.plan.backend.executable_name().to_string()),
        launch_mode: Some(spec.plan.launch_mode),
        repo_root: spec
            .plan
            .cwd
            .as_deref()
            .and_then(launch_log::repo_root_for_cwd),
        command: spec.plan.command.clone(),
        cwd: spec.plan.cwd.clone(),
        name: spec.name.clone(),
        created_at: Some(created_at),
        detachable: spec.detachable,
        background: spec.background_on_launch,
        attachable: spec.attachable,
        repeat_interval_secs: spec.repeat_interval_secs,
        repeat_next_run_at: None,
        repeat_running: spec.repeat_interval_secs.is_some(),
        daemon_pid,
        worker_pid: std::process::id(),
        worker_port,
        root_pid: None,
        // Issue #558: pin each PID to the process that holds it now, so a
        // later reader can tell this worker from whatever inherits its
        // number. The daemon is by construction alive at this point, so
        // reading its start time here is accurate.
        daemon_pid_start: process_identity::start_time_of(daemon_pid),
        worker_pid_start: process_identity::self_start_time(),
        root_pid_start: process_identity::UNKNOWN_START_TIME,
        exit_code: None,
        exited_at: None,
        ctrl_c: None,
    };
    let backlog_limit = spec.backlog_bytes.unwrap_or(DEFAULT_BACKLOG_LIMIT_BYTES);
    let daemon = snapshot.daemon_identity();
    let shared = Arc::new(WorkerShared::new_with_backlog(
        state_dir.to_path_buf(),
        session_id.to_string(),
        snapshot,
        backlog_limit,
    ));
    report_worker_state(shared.init_log_file());
    if let Some(path) = &spec.transcript_path {
        if let Err(err) = shared.init_transcript_file(path) {
            eprintln!(
                "[clud] failed to open transcript {}: {}",
                path.display(),
                err
            );
            return 1;
        }
    }

    // The worker, rather than the daemon client, owns the bridge, board lease,
    // and Antigravity overlay lifetimes. Keep all three values in the worker
    // scope until exit so resources clean up on every return path.
    let (board_presence, _launch_runtime, _antigravity_overlay, runtime) =
        match start_worker_session_with_board(state_dir, session_id, &spec, &shared) {
            Ok(started) => started,
            Err(message) => {
                eprintln!("{message}");
                return 1;
            }
        };
    let board_lease = board_presence.handle();

    report_worker_state(shared.set_root_pid(runtime.root_pid()));
    if let Err(err) = persist_snapshot(state_dir, session_id, &shared) {
        eprintln!("[clud] failed to write session metadata: {}", err);
        return 1;
    }

    // #1142: set when the daemon is observed gone, and read by the accept loop
    // below. `stop_accepting` cannot carry this: it also means "the child
    // exited, let the client finish reading", and that meaning waits on
    // `!has_client()`. See `should_stop_accepting`.
    let daemon_gone = Arc::new(AtomicBool::new(false));
    {
        let shared = Arc::clone(&shared);
        let runtime = runtime.clone();
        let state_dir = state_dir.to_path_buf();
        let session_id = session_id.to_string();
        let daemon_gone = Arc::clone(&daemon_gone);
        let board_lease = board_lease.clone();
        // Issue #558: watch the daemon *process*. Polling a bare PID would
        // keep this worker alive forever if an unrelated process inherited
        // the daemon's number after it died.
        thread::spawn(move || loop {
            if shared
                .snapshot()
                .is_ok_and(|snapshot| snapshot.exit_code.is_some())
            {
                break;
            }
            if !identity_is_alive(&daemon) {
                runtime.cleanup_tree();
                board_lease.release();
                report_worker_state(shared.broadcast_exit(137));
                let _ = persist_snapshot(&state_dir, &session_id, &shared);
                let _ = fs::remove_file(spec_path(&state_dir, &session_id));
                // Order matters: `broadcast_exit` above stops the eviction
                // thread, so this is what actually ends the accept loop.
                // Setting it last keeps the snapshot and spec-file cleanup
                // ahead of the exit, as they were.
                daemon_gone.store(true, Ordering::Release);
                break;
            }
            thread::sleep(Duration::from_millis(200));
        });
    }

    let attach_grace = first_attach_grace(spec.background_on_launch);

    // Heartbeat thread: periodically probe the attached client's TCP connection.
    // If the peer has disconnected (e.g. terminal crash, SSH drop), evict the
    // dead client so new attach attempts succeed immediately.
    {
        let shared = Arc::clone(&shared);
        let daemon_gone = Arc::clone(&daemon_gone);
        thread::spawn(move || loop {
            // #1142: the same predicate the accept loop uses, so this keeps
            // evicting for exactly as long as that loop can still be waiting
            // on `has_client()`.
            //
            // This used to break on `stop_accepting` alone, which is set by
            // `broadcast_exit` — so the moment the worker began shutting down,
            // the only thing that could clear a dead client stopped running.
            // A client whose socket had died but had not yet been evicted then
            // held `has_client()` true forever and the accept loop never
            // ended. That is reachable on an ordinary exit, with the daemon
            // still alive, so the `daemon_gone` flag alone does not cover it.
            if should_stop_accepting(
                daemon_gone.load(Ordering::Acquire),
                shared.stop_accepting.load(Ordering::Acquire),
                report_worker_state(shared.has_client()).unwrap_or(true),
                report_worker_state(shared.awaiting_first_client(attach_grace)).unwrap_or(true),
            ) {
                break;
            }
            report_worker_state(shared.evict_dead_client());
            thread::sleep(Duration::from_secs(2));
        });
    }

    loop {
        if should_stop_accepting(
            daemon_gone.load(Ordering::Acquire),
            shared.stop_accepting.load(Ordering::Acquire),
            report_worker_state(shared.has_client()).unwrap_or(true),
            report_worker_state(shared.awaiting_first_client(attach_grace)).unwrap_or(true),
        ) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let shared = Arc::clone(&shared);
                let runtime = runtime.clone();
                let graphics = spec.plan.graphics.clone();
                let kind = spec.kind.clone();
                let dims = (spec.rows, spec.cols);
                let board_lease = board_lease.clone();
                thread::spawn(move || {
                    let _ = handle_worker_client(
                        stream,
                        &shared,
                        &runtime,
                        &graphics,
                        kind,
                        dims,
                        Some(board_lease),
                    );
                });
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break,
        }
    }
    report_worker_state(shared.close_transcript());
    let _ = persist_snapshot(state_dir, session_id, &shared);
    let _ = fs::remove_file(spec_path(state_dir, session_id));
    0
}

type StartedWorkerSession = (
    WorkerBoardPresence,
    ForegroundRuntime,
    Option<crate::antigravity_cli::mcp::AntigravityOverlay>,
    SessionRuntime,
);

fn start_worker_session_with_board(
    state_dir: &Path,
    session_id: &str,
    spec: &WorkerLaunchSpec,
    shared: &Arc<WorkerShared>,
) -> Result<StartedWorkerSession, String> {
    crate::launch_setup::prepare_worker_assets(spec.plan.backend);
    let board_identity = resolve_worker_board_identity(session_id, &spec.client_env);
    let board_presence = WorkerBoardPresence::start(
        state_dir,
        &board_identity,
        spec.plan.cwd.as_deref(),
        spec.plan.backend.executable_name(),
    );
    let board_lease = board_presence.handle();
    let launch_runtime = start_worker_runtime(
        &spec.plan,
        &spec.login_env,
        &spec.client_env,
        &board_identity,
    )
    .map_err(|err| format!("[clud] failed to start cross-route runtime: {err}"))?;
    let (antigravity_overlay, command) =
        if spec.plan.backend == crate::backend::Backend::Antigravity {
            crate::antigravity_cli::materialize_worker_overlay(&spec.plan)
                .map_err(|err| format!("[clud] failed to prepare Antigravity overlay: {err}"))?
        } else {
            let mut command = spec.plan.command.clone();
            launch_runtime.apply_command(&mut command);
            (None, command)
        };
    let runtime = match spec.kind {
        SessionKind::Subprocess => start_subprocess_session(
            spec,
            command,
            shared,
            launch_runtime.env().to_vec(),
            board_lease,
        )
        .map_err(|err| format!("[clud] failed to start subprocess session: {err}"))?,
        SessionKind::Pty => start_pty_session(
            spec,
            command,
            shared,
            launch_runtime.env().to_vec(),
            board_lease,
        )
        .map_err(|err| format!("[clud] failed to start PTY session: {err}"))?,
    };
    Ok((board_presence, launch_runtime, antigravity_overlay, runtime))
}

fn start_worker_runtime(
    plan: &crate::command::LaunchPlan,
    login_env: &[(String, String)],
    client_env: &[(String, String)],
    board_identity: &WorkerBoardIdentity,
) -> io::Result<ForegroundRuntime> {
    let mut env = child_env_from_login_base(login_env.to_vec(), client_env, plan.unsafe_mode);
    apply_worker_board_env(&mut env, board_identity);
    if !plan.soul_env.is_empty() {
        env.retain(|(key, _)| !crate::soul::is_soul_strip_key(key));
        env.extend(plan.soul_env.iter().cloned());
    }
    crate::resurrect::apply_token_env(&mut env, plan.resurrect_token.as_deref());
    ForegroundRuntime::start(plan, env).map_err(|err| io::Error::other(err.to_string()))
}

fn run_repeat_worker(
    state_dir: &Path,
    session_id: &str,
    daemon_pid: u32,
    spec: &WorkerLaunchSpec,
) -> i32 {
    let repeat_interval_secs = spec.repeat_interval_secs.unwrap_or(0);
    let repeat_run_command = spec.repeat_run_command.clone().unwrap_or_default();
    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let snapshot = SessionSnapshot {
        id: session_id.to_string(),
        kind: SessionKind::Subprocess,
        backend: Some(spec.plan.backend.executable_name().to_string()),
        launch_mode: Some(spec.plan.launch_mode),
        repo_root: spec
            .plan
            .cwd
            .as_deref()
            .and_then(launch_log::repo_root_for_cwd),
        command: spec.plan.command.clone(),
        cwd: spec.plan.cwd.clone(),
        name: spec.name.clone(),
        created_at: Some(created_at),
        detachable: false,
        background: true,
        attachable: false,
        repeat_interval_secs: Some(repeat_interval_secs),
        repeat_next_run_at: None,
        repeat_running: true,
        daemon_pid,
        worker_pid: std::process::id(),
        worker_port: 0,
        root_pid: None,
        daemon_pid_start: process_identity::start_time_of(daemon_pid),
        worker_pid_start: process_identity::self_start_time(),
        root_pid_start: process_identity::UNKNOWN_START_TIME,
        exit_code: None,
        exited_at: None,
        ctrl_c: None,
    };
    let daemon = snapshot.daemon_identity();
    let shared = Arc::new(WorkerShared::new_with_backlog(
        state_dir.to_path_buf(),
        session_id.to_string(),
        snapshot,
        spec.backlog_bytes.unwrap_or(DEFAULT_BACKLOG_LIMIT_BYTES),
    ));
    report_worker_state(shared.init_log_file());
    if let Some(path) = &spec.transcript_path {
        if let Err(err) = shared.init_transcript_file(path) {
            eprintln!(
                "[clud] failed to open transcript {}: {}",
                path.display(),
                err
            );
            return 1;
        }
    }
    if let Err(err) = persist_snapshot(state_dir, session_id, &shared) {
        eprintln!("[clud] failed to write repeat session metadata: {}", err);
        return 1;
    }

    // Issue #558: watch the daemon *process*, not its PID. A worker that
    // outlives its daemon must exit; one that keeps running because an
    // unrelated process inherited the daemon's number is an orphan the
    // reapers then have to clean up.

    loop {
        if !identity_is_alive(&daemon) {
            report_worker_state(shared.set_exit_code(137));
            report_worker_state(shared.close_transcript());
            let _ = persist_snapshot(state_dir, session_id, &shared);
            let _ = fs::remove_file(spec_path(state_dir, session_id));
            return 0;
        }

        report_worker_state(shared.set_repeat_state(true, None));
        if !run_repeat_once(&repeat_run_command, spec, &daemon, &shared) {
            report_worker_state(shared.close_transcript());
            let _ = persist_snapshot(state_dir, session_id, &shared);
            let _ = fs::remove_file(spec_path(state_dir, session_id));
            return 0;
        }
        report_worker_state(shared.set_root_pid(None));

        let next_run_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
            + repeat_interval_secs.saturating_mul(1000);
        report_worker_state(shared.set_repeat_state(false, Some(next_run_at)));

        while (SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64)
            < next_run_at
        {
            if !identity_is_alive(&daemon) {
                report_worker_state(shared.set_exit_code(137));
                report_worker_state(shared.close_transcript());
                let _ = persist_snapshot(state_dir, session_id, &shared);
                let _ = fs::remove_file(spec_path(state_dir, session_id));
                return 0;
            }
            thread::sleep(Duration::from_millis(250));
        }
    }
}

/// Should the worker's accept loop stop?
///
/// Two different reasons, and they must not share a rule (#1142).
///
/// `stop_accepting` alone is a *graceful* end: the child exited and the
/// attached client still has final output to read, so the loop stays up until
/// that client goes away. That drain is deliberate and is why the condition
/// waits on `!has_client()`.
///
/// A dead daemon is not that. It is the end of the only route a client has to
/// this worker, so there is nothing left to drain to and nobody left to drain
/// for -- and waiting for `!has_client()` there is a deadlock rather than a
/// courtesy:
///
/// 1. the daemon watchdog calls `broadcast_exit`, which sets `stop_accepting`;
/// 2. the client-eviction thread's first act is to `break` on `stop_accepting`,
///    so it stops evicting at exactly the moment eviction is needed;
/// 3. a client registered at that instant is therefore never evicted,
///    `has_client()` stays true, and this loop runs forever.
///
/// Observed on a developer machine: two `__worker` processes alive 8 and 15
/// hours after their daemons died, reparented to init, ignoring SIGTERM and
/// needing SIGKILL. The watchdog had run -- the tree was reaped and the exit
/// broadcast -- but the process itself never left this loop.
/// #1582: how long an exited worker keeps its port open for a client that
/// has not attached yet. The launching client learns the port from the
/// daemon and then does pre-attach work before connecting; a child that
/// exits inside that gap must still hand its exit code to that client.
pub(super) const FIRST_ATTACH_GRACE: Duration = Duration::from_secs(30);

/// #1628: the first-attach grace only exists for a launcher that is on its
/// way to attach. A `--detach` (or repeat) launch returns without attaching,
/// so no client is coming: holding the exited worker 30 s there kept it (and
/// its reaping) alive well past the session's end.
fn first_attach_grace(background_on_launch: bool) -> Duration {
    if background_on_launch {
        Duration::ZERO
    } else {
        FIRST_ATTACH_GRACE
    }
}

fn should_stop_accepting(
    daemon_gone: bool,
    stop_accepting: bool,
    has_client: bool,
    awaiting_first_client: bool,
) -> bool {
    daemon_gone || (stop_accepting && !has_client && !awaiting_first_client)
}

fn run_repeat_once(
    command: &[String],
    spec: &WorkerLaunchSpec,
    daemon: &ProcessIdentity,
    shared: &Arc<WorkerShared>,
) -> bool {
    let process = Arc::new(NativeProcess::new(ProcessConfig {
        command: subprocess::command_spec_for_subprocess(command.to_vec()),
        cwd: spec.plan.cwd.as_ref().map(PathBuf::from),
        env: Some(child_env_from_login_base(
            spec.login_env.clone(),
            &spec.client_env,
            spec.plan.unsafe_mode,
        )),
        capture: true,
        stderr_mode: StderrMode::Stdout,
        // Issue #55: repeat-job runs are invisible by design — stdio is
        // captured into a TCP-broadcast log, the user never sees the
        // child's console directly. Suppress the conhost window on
        // Windows so each scheduled run doesn't pop a flash. No-op
        // elsewhere.
        creationflags: invisible_helper_creationflags(),
        create_process_group: true,
        stdin_mode: StdinMode::Null,
        nice: None,
        address_space_limit_bytes: None,
    }));
    if let Err(err) = process.start() {
        shared
            .push_output(format!("[clud repeat] failed to start child run: {err}\n").into_bytes());
        return true;
    }
    report_worker_state(shared.set_root_pid(process.pid()));

    loop {
        if !identity_is_alive(daemon) {
            let _ = process.kill();
            crate::subprocess::reap_after_kill(
                &process,
                Duration::from_secs(2),
                "daemon worker orphan kill",
            );
            report_worker_state(shared.set_exit_code(137));
            return false;
        }
        match process.read_combined(Some(Duration::from_millis(100))) {
            ReadStatus::Line(event) => {
                let mut chunk = event.line;
                chunk.push(b'\n');
                shared.push_output(chunk);
            }
            ReadStatus::Timeout => {
                if process.returncode().is_some() {
                    break;
                }
            }
            ReadStatus::Eof => {
                if process.returncode().is_some() {
                    break;
                }
            }
        }
    }
    // Exit is not end of output: the last lines can reach the capture queue
    // after the exit code on a loaded machine. `wait` runs running-process's
    // bounded capture drain, so the queue is complete once it returns (#2159).
    crate::subprocess::wait_for_capture_drain(&process, Duration::from_secs(2), "daemon worker");
    for event in process.drain_combined() {
        let mut chunk = event.line;
        chunk.push(b'\n');
        shared.push_output(chunk);
    }
    true
}

fn persist_snapshot(
    _state_dir: &Path,
    _session_id: &str,
    shared: &Arc<WorkerShared>,
) -> io::Result<()> {
    shared.persist_current_snapshot()
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;

#[cfg(test)]
mod query_reply_tests {
    use super::detached_query_replies;
    use crate::terminal_queries::TerminalQueryScanner;

    /// #1702: an unattended worker answers the same probes the local pump
    /// does, not only `ESC[6n`, even when a query is split across reads.
    #[test]
    fn a_detached_worker_answers_da1_and_cursor_queries_split_across_reads() {
        let mut scanner = TerminalQueryScanner::default();
        assert!(detached_query_replies(&mut scanner, b"boot\x1b[", false).is_empty());
        assert_eq!(
            detached_query_replies(&mut scanner, b"c\x1b[6n\x1b[6n", false),
            b"\x1b[?1;2c\x1b[1;1R\x1b[1;1R"
        );
    }

    #[test]
    fn an_attached_client_owns_the_reply_but_the_split_stays_tracked() {
        let mut scanner = TerminalQueryScanner::default();
        assert!(detached_query_replies(&mut scanner, b"\x1b[", true).is_empty());
        assert!(detached_query_replies(&mut scanner, b"c", true).is_empty());
        // Already answered by the client: no late reply once it detaches.
        assert!(detached_query_replies(&mut scanner, b"x", false).is_empty());
    }
}

#[cfg(test)]
mod pty_exit_tests {
    use super::finish_pty_exit;
    use std::cell::RefCell;

    #[test]
    fn pty_exit_closes_pseudo_console_after_reader_join_before_broadcast() {
        let order: RefCell<Vec<&str>> = RefCell::new(Vec::new());
        let seen_code = RefCell::new(None);
        finish_pty_exit(
            7,
            || order.borrow_mut().push("join"),
            || order.borrow_mut().push("close"),
            |code| {
                order.borrow_mut().push("broadcast");
                *seen_code.borrow_mut() = Some(code);
            },
        );
        assert_eq!(*order.borrow(), vec!["join", "close", "broadcast"]);
        assert_eq!(*seen_code.borrow(), Some(7));
    }
}
