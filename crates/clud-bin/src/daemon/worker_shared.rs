use std::fs;
use std::io::{self, Write};
use std::net::{Shutdown, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use base64::Engine;
use running_process::telemetry::{
    TeeBackpressure, TeeEvent, TeeHandle, TeeOptions, TeeRegistry, TeeStream,
};

use crate::capture::TerminalCapture;
use crate::process_identity;
use crate::sync::{self, Deadline, Mutex, MutexGuard};

use super::io_helpers::{read_json_file, write_json_file};
use super::paths::{session_log_path, session_snapshot_path};
#[cfg(test)]
use super::types::DEFAULT_BACKLOG_LIMIT_BYTES;
use super::types::{
    unix_millis_now, AttachClientResult, AttachedClient, BacklogState, CtrlCProfile, SessionKind,
    SessionSnapshot, WorkerServerMessage, LOG_ROTATE_BYTES,
};

use crate::platform::worker_shared::probe_socket_dead;

const STATE_LOCK_BUDGET: Duration = Duration::from_millis(250);
const STATE_HOLD_LIMIT: Duration = Duration::from_millis(500);
const REPLAY_LOCK_BUDGET: Duration = Duration::from_secs(2);
const LOG_LOCK_BUDGET: Duration = Duration::from_secs(1);
/// The refusal a second client gets. `daemon/attach.rs` retries on this exact
/// text, and workers of other clud versions send it too, so it never changes.
pub(super) const ALREADY_ATTACHED: &str = "session already has an attached client";
const TRANSCRIPT_DRAIN_BUDGET: Duration = Duration::from_secs(2);

#[track_caller]
fn lock_state<T>(mutex: &Mutex<T>, budget: Duration) -> io::Result<MutexGuard<'_, T>> {
    mutex
        .lock_for(Deadline::after(budget), STATE_HOLD_LIMIT)
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))
}

/// Background sinks and telemetry may fail independently of the session.
pub(super) fn report_worker_state<T>(result: io::Result<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            eprintln!("[clud] worker state: {error}");
            None
        }
    }
}

pub(super) struct WorkerShared {
    pub(super) state_dir: PathBuf,
    pub(super) session_id: String,
    snapshot: Mutex<SessionSnapshot>,
    snapshot_writer: Mutex<()>,
    backlog: Mutex<BacklogState>,
    backlog_limit_bytes: usize,
    /// Server-side terminal emulator for PTY sessions. `Some` when the session
    /// kind is `Pty` and issue #34 attach-replay is active. The parser tracks
    /// grid + cursor + alt-screen state so a mid-session attach can emit a
    /// synthesized repaint instead of a raw byte dump, which would leave a
    /// TUI-attached client staring at a garbled frame.
    capture: Mutex<Option<TerminalCapture>>,
    /// Append-only log file for this session. Every output chunk is written
    /// here in addition to the in-memory backlog, so `clud logs <id>` can
    /// pm2-style tail / follow output that has scrolled off the in-memory
    /// backlog or from sessions that have fully exited.
    log_file: Mutex<Option<fs::File>>,
    transcript_tees: TeeRegistry,
    transcript_stream: TeeStream,
    transcript_sink: Mutex<Option<TranscriptSink>>,
    client: Mutex<Option<AttachedClient>>,
    next_client_id: AtomicU64,
    pub(super) stop_accepting: AtomicBool,
    /// #1582: set once any client completes `attach_client`. Until then the
    /// launching client may still be on its way (it can spend seconds on
    /// pre-attach work such as Codex model discovery), so an exited worker
    /// must keep its port open for it; see `awaiting_first_client`.
    ever_attached: AtomicBool,
    /// #1582: when the child's exit was broadcast, bounding how long an
    /// exited worker waits for a first client that may never come
    /// (`--detach`).
    exit_broadcast_at: Mutex<Option<Instant>>,
}

struct TranscriptSink {
    handle: TeeHandle,
    worker: std::thread::JoinHandle<()>,
}

impl WorkerShared {
    #[cfg(test)]
    pub(super) fn new(state_dir: PathBuf, session_id: String, snapshot: SessionSnapshot) -> Self {
        Self::new_with_backlog(state_dir, session_id, snapshot, DEFAULT_BACKLOG_LIMIT_BYTES)
    }

    pub(super) fn new_with_backlog(
        state_dir: PathBuf,
        session_id: String,
        snapshot: SessionSnapshot,
        backlog_limit_bytes: usize,
    ) -> Self {
        let transcript_stream = match &snapshot.kind {
            SessionKind::Pty => TeeStream::PtyOutput,
            SessionKind::Subprocess => TeeStream::Stdout,
        };
        Self {
            state_dir,
            session_id,
            snapshot: Mutex::new(snapshot),
            snapshot_writer: Mutex::new(()),
            backlog: Mutex::new(BacklogState::default()),
            backlog_limit_bytes: backlog_limit_bytes.max(1),
            capture: Mutex::new(None),
            log_file: Mutex::new(None),
            transcript_tees: TeeRegistry::new(),
            transcript_stream,
            transcript_sink: Mutex::new(None),
            client: Mutex::new(None),
            next_client_id: AtomicU64::new(1),
            stop_accepting: AtomicBool::new(false),
            ever_attached: AtomicBool::new(false),
            exit_broadcast_at: Mutex::new(None),
        }
    }

    /// Open the session's log file for append. Called once during worker
    /// startup. A failure here is non-fatal: we log a warning and continue
    /// without a log file rather than killing the session.
    pub(super) fn init_log_file(&self) -> io::Result<()> {
        let path = session_log_path(&self.state_dir, &self.session_id);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        *lock_state(&self.log_file, LOG_LOCK_BUDGET)? = Some(file);
        Ok(())
    }

    /// Append `chunk` to the session log, rotating at the soft size cap.
    fn append_log(&self, chunk: &[u8]) -> io::Result<()> {
        let mut guard = lock_state(&self.log_file, LOG_LOCK_BUDGET)?;
        let Some(file) = guard.as_mut() else {
            return Ok(());
        };
        file.write_all(chunk)?;
        file.flush()?;
        if file
            .metadata()
            .is_ok_and(|meta| meta.len() >= LOG_ROTATE_BYTES)
        {
            // Close the handle before rename on Windows, holding the lock
            // until reopen so concurrent output cannot observe an empty sink.
            *guard = None;
            let primary = session_log_path(&self.state_dir, &self.session_id);
            let backup = primary.with_extension("log.1");
            let _ = fs::remove_file(&backup);
            let _ = fs::rename(&primary, &backup);
            *guard = Some(
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(primary)?,
            );
        }
        Ok(())
    }

    pub(super) fn init_transcript_file(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        let mut sink = lock_state(&self.transcript_sink, STATE_LOCK_BUDGET)?;
        let (handle, receiver) = self.transcript_tees.add_channel_with_options(
            self.transcript_stream,
            1024,
            TeeOptions {
                backpressure: TeeBackpressure::DropOldest,
            },
        );
        let worker = match std::thread::Builder::new()
            .name("clud-transcript-tee".into())
            .spawn(move || transcript_file_worker(&mut file, receiver))
        {
            Ok(worker) => worker,
            Err(error) => {
                let _ = self.transcript_tees.remove(handle);
                return Err(error);
            }
        };
        let previous = sink.replace(TranscriptSink { handle, worker });
        drop(sink);
        if let Some(previous) = previous {
            report_worker_state(self.finish_transcript(previous));
        }
        Ok(())
    }

    pub(super) fn close_transcript(&self) -> io::Result<()> {
        let sink = lock_state(&self.transcript_sink, STATE_LOCK_BUDGET)?.take();
        if let Some(sink) = sink {
            self.finish_transcript(sink)?;
        }
        Ok(())
    }

    fn finish_transcript(&self, sink: TranscriptSink) -> io::Result<()> {
        let _ = self.transcript_tees.remove(sink.handle);
        match sync::join(sink.worker, Deadline::after(TRANSCRIPT_DRAIN_BUDGET)) {
            Ok(()) => Ok(()),
            Err(sync::JoinError::TimedOut(_)) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "transcript drain timed out",
            )),
            Err(sync::JoinError::Panicked(_)) => {
                Err(io::Error::other("transcript writer panicked"))
            }
        }
    }

    /// Activate terminal capture for a PTY session. No-op for subprocess
    /// sessions, whose output is line-oriented and doesn't benefit from grid
    /// replay (and would pay parser cost for nothing).
    pub(super) fn init_capture(&self, rows: u16, cols: u16) -> io::Result<()> {
        *lock_state(&self.capture, REPLAY_LOCK_BUDGET)? = Some(TerminalCapture::new(rows, cols));
        Ok(())
    }

    pub(super) fn resize_capture(&self, rows: u16, cols: u16) -> io::Result<()> {
        if let Some(capture) = lock_state(&self.capture, REPLAY_LOCK_BUDGET)?.as_mut() {
            capture.resize(rows, cols);
        }
        Ok(())
    }

    pub(super) fn snapshot(&self) -> io::Result<SessionSnapshot> {
        Ok(lock_state(&self.snapshot, STATE_LOCK_BUDGET)?.clone())
    }

    pub(super) fn set_root_pid(&self, root_pid: Option<u32>) -> io::Result<()> {
        // Issue #558: capture the start time in the same breath as the PID,
        // and outside the lock -- the process-table walk is the expensive
        // part, and only this method writes `root_pid`.
        let root_pid_start = match root_pid {
            Some(pid) => process_identity::start_time_of(pid),
            None => process_identity::UNKNOWN_START_TIME,
        };
        {
            let mut guard = lock_state(&self.snapshot, STATE_LOCK_BUDGET)?;
            guard.root_pid = root_pid;
            guard.root_pid_start = root_pid_start;
        }
        self.persist_current_snapshot()
    }

    pub(super) fn set_exit_code(&self, exit_code: i32) -> io::Result<i32> {
        let exit_code = {
            let mut guard = lock_state(&self.snapshot, STATE_LOCK_BUDGET)?;
            if guard.exit_code.is_none() {
                guard.exit_code = Some(exit_code);
                guard.exited_at = Some(unix_millis_now());
            }
            guard.exit_code.unwrap_or(exit_code)
        };
        report_worker_state(self.persist_current_snapshot());
        Ok(exit_code)
    }

    pub(super) fn set_repeat_state(
        &self,
        running: bool,
        next_run_at: Option<u64>,
    ) -> io::Result<()> {
        {
            let mut guard = lock_state(&self.snapshot, STATE_LOCK_BUDGET)?;
            guard.repeat_running = running;
            guard.repeat_next_run_at = next_run_at;
        }
        self.persist_current_snapshot()
    }

    pub(super) fn record_ctrl_c_handoff(&self, mut profile: CtrlCProfile) -> io::Result<()> {
        profile.fast_path = true;
        {
            let mut guard = lock_state(&self.snapshot, STATE_LOCK_BUDGET)?;
            let current = guard.ctrl_c.get_or_insert_with(CtrlCProfile::default);
            merge_ctrl_c_profile(current, profile);
            if current.daemon_received_at_ms.is_none() {
                current.daemon_received_at_ms = Some(unix_millis_now());
            }
            current.fast_path = true;
        }
        self.persist_current_snapshot()
    }

    pub(super) fn record_ctrl_c_kill_started(&self) -> io::Result<u64> {
        let now = unix_millis_now();
        {
            let mut guard = lock_state(&self.snapshot, STATE_LOCK_BUDGET)?;
            let current = guard.ctrl_c.get_or_insert_with(CtrlCProfile::default);
            if current.daemon_received_at_ms.is_none() {
                current.daemon_received_at_ms = Some(now);
            }
            if current.daemon_kill_started_at_ms.is_none() {
                current.daemon_kill_started_at_ms = Some(now);
            }
            current.fast_path = true;
        }
        report_worker_state(self.persist_current_snapshot());
        Ok(now)
    }

    pub(super) fn record_ctrl_c_kill_finished(&self, started_at_ms: u64) -> io::Result<()> {
        let now = unix_millis_now();
        {
            let mut guard = lock_state(&self.snapshot, STATE_LOCK_BUDGET)?;
            let current = guard.ctrl_c.get_or_insert_with(CtrlCProfile::default);
            if current.daemon_kill_started_at_ms.is_none() {
                current.daemon_kill_started_at_ms = Some(started_at_ms);
            }
            current.daemon_kill_finished_at_ms = Some(now);
            current.daemon_kill_ms = Some(now.saturating_sub(started_at_ms));
            current.fast_path = true;
        }
        self.persist_current_snapshot()
    }

    pub(super) fn attach_client(&self, shutdown: TcpStream) -> io::Result<AttachClientResult> {
        self.evict_dead_client()?;
        let mut client = lock_state(&self.client, STATE_LOCK_BUDGET)?;
        if client.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                ALREADY_ATTACHED,
            ));
        }
        // Finish preparing replay before registering the connection. A timeout
        // here leaves the slot available for a retry.
        let replay = self.attach_replay()?;
        let snapshot = {
            let mut snapshot = lock_state(&self.snapshot, STATE_LOCK_BUDGET)?;
            snapshot.background = false;
            snapshot.clone()
        };
        let (tx, rx) = mpsc::channel();
        let client_id = self.next_client_id.fetch_add(1, Ordering::AcqRel);
        *client = Some(AttachedClient {
            id: client_id,
            sender: tx,
            shutdown,
            attached_at: Instant::now(),
        });
        self.ever_attached.store(true, Ordering::Release);
        drop(client);
        report_worker_state(self.persist_current_snapshot());
        Ok((client_id, rx, snapshot, replay))
    }

    fn attach_replay(&self) -> io::Result<Vec<Vec<u8>>> {
        // PTYs replay a synthesized screen, while subprocesses replay lines.
        if let Some(capture) = lock_state(&self.capture, REPLAY_LOCK_BUDGET)?.as_ref() {
            return Ok(vec![capture.snapshot_bytes()]);
        }
        Ok(lock_state(&self.backlog, REPLAY_LOCK_BUDGET)?
            .chunks
            .iter()
            .cloned()
            .collect())
    }

    pub(super) fn detach_client(&self, client_id: u64) -> io::Result<()> {
        self.remove_client_if(false, |client| client.id == client_id)
    }

    pub(super) fn owns_client(&self, client_id: u64) -> io::Result<bool> {
        Ok(lock_state(&self.client, STATE_LOCK_BUDGET)?
            .as_ref()
            .is_some_and(|client| client.id == client_id))
    }

    pub(super) fn has_client(&self) -> io::Result<bool> {
        Ok(lock_state(&self.client, STATE_LOCK_BUDGET)?.is_some())
    }

    /// Evict only the peer that was observed to have disconnected.
    pub(super) fn evict_dead_client(&self) -> io::Result<()> {
        self.remove_client_if(true, |client| {
            probe_socket_dead(&client.shutdown, client.attached_at)
        })
    }

    fn remove_client_if(
        &self,
        shutdown: bool,
        predicate: impl FnOnce(&AttachedClient) -> bool,
    ) -> io::Result<()> {
        let mut client = lock_state(&self.client, STATE_LOCK_BUDGET)?;
        if !client.as_ref().is_some_and(predicate) {
            return Ok(());
        }
        let removed = client.take();
        let changed = lock_state(&self.snapshot, STATE_LOCK_BUDGET).map(|mut snapshot| {
            if snapshot.exit_code.is_none() && !snapshot.background {
                snapshot.background = true;
                return true;
            }
            false
        });
        drop(client);
        if let Some(removed) = removed {
            if shutdown {
                let _ = removed.shutdown.shutdown(Shutdown::Both);
            }
        }
        if changed? {
            self.persist_current_snapshot()?;
        }
        Ok(())
    }

    pub(super) fn push_output(&self, chunk: Vec<u8>) {
        self.push_output_with_sink(chunk, |bytes| {
            report_worker_state(self.append_log(bytes));
            self.transcript_tees.write(self.transcript_stream, bytes);
        });
    }

    fn push_output_with_sink(&self, chunk: Vec<u8>, persist: impl FnOnce(&[u8])) {
        // Match attach_client's lock order. Choose the live recipient and
        // update both replay sources atomically with respect to attachment.
        let client = report_worker_state(lock_state(&self.client, REPLAY_LOCK_BUDGET));
        if let Some(mut backlog) =
            report_worker_state(lock_state(&self.backlog, REPLAY_LOCK_BUDGET))
        {
            backlog.total_bytes += chunk.len();
            backlog.chunks.push_back(chunk.clone());
            while backlog.total_bytes > self.backlog_limit_bytes {
                if let Some(front) = backlog.chunks.pop_front() {
                    backlog.total_bytes = backlog.total_bytes.saturating_sub(front.len());
                } else {
                    break;
                }
            }
        }
        // Feed the server-side terminal emulator so the grid stays in sync
        // with what the backend is rendering. Cheap enough to do on the hot
        // path (vt100 is a streaming VTE-based parser); the expensive part,
        // snapshot synthesis, only runs on attach.
        if let Some(mut capture) =
            report_worker_state(lock_state(&self.capture, REPLAY_LOCK_BUDGET))
        {
            if let Some(capture) = capture.as_mut() {
                capture.feed(&chunk);
            }
        }
        let sender = client
            .as_deref()
            .and_then(Option::as_ref)
            .map(|c| c.sender.clone());
        // Keep disk and transcript I/O outside the attachment lock. The
        // persistent log includes bytes that scroll off the replay buffer.
        drop(client);
        persist(&chunk);
        if let Some(sender) = sender {
            let _ = sender.send(WorkerServerMessage::Output {
                data_b64: base64::engine::general_purpose::STANDARD.encode(chunk),
            });
        }
    }

    pub(super) fn broadcast_exit(&self, exit_code: i32) -> io::Result<()> {
        let persisted = self.set_exit_code(exit_code);
        let exit_code = persisted.as_ref().copied().unwrap_or(exit_code);
        lock_state(&self.exit_broadcast_at, STATE_LOCK_BUDGET)?.get_or_insert_with(Instant::now);
        self.stop_accepting.store(true, Ordering::Release);
        let sent = self.send_to_client(WorkerServerMessage::Exited { exit_code });
        persisted.and(sent)
    }

    /// #1582: true while no client has ever attached and the child exited
    /// less than `grace` ago. The exit code and backlog live in this process,
    /// so a worker that quit here would turn a successful short session into
    /// a client-side "worker has died" failure for the client still
    /// connecting to it.
    pub(super) fn awaiting_first_client(&self, grace: Duration) -> io::Result<bool> {
        if self.ever_attached.load(Ordering::Acquire) {
            return Ok(false);
        }
        Ok(lock_state(&self.exit_broadcast_at, STATE_LOCK_BUDGET)?
            .is_none_or(|at| at.elapsed() < grace))
    }

    pub(super) fn send_to_client(&self, message: WorkerServerMessage) -> io::Result<()> {
        let sender = lock_state(&self.client, STATE_LOCK_BUDGET)?
            .as_ref()
            .map(|client| client.sender.clone());
        if let Some(sender) = sender {
            let _ = sender.send(message);
        }
        Ok(())
    }

    pub(super) fn persist_current_snapshot(&self) -> io::Result<()> {
        // Read the latest state after acquiring the writer lock. A delayed
        // detach must not write an older snapshot over a replacement attach.
        let _writer = lock_state(&self.snapshot_writer, LOG_LOCK_BUDGET)?;
        let mut snapshot = self.snapshot()?;
        let path = session_snapshot_path(&self.state_dir, &self.session_id);
        if let Ok(current) = read_json_file::<SessionSnapshot>(&path) {
            if let Some(profile) = current.ctrl_c {
                let target = snapshot.ctrl_c.get_or_insert_with(CtrlCProfile::default);
                let fast_path = profile.fast_path;
                merge_ctrl_c_profile(target, profile);
                if fast_path && current.exit_code.is_some() {
                    snapshot.exit_code = current.exit_code;
                    snapshot.background = current.background;
                }
            }
        }
        write_json_file(&path, &snapshot)
    }
}

fn merge_ctrl_c_profile(current: &mut CtrlCProfile, update: CtrlCProfile) {
    if update.cli_pid.is_some() {
        current.cli_pid = update.cli_pid;
    }
    if update.cli_observed_at_ms.is_some() {
        current.cli_observed_at_ms = update.cli_observed_at_ms;
    }
    if update.cli_handoff_at_ms.is_some() {
        current.cli_handoff_at_ms = update.cli_handoff_at_ms;
    }
    if update.cli_return_ready_at_ms.is_some() {
        current.cli_return_ready_at_ms = update.cli_return_ready_at_ms;
    }
    if update.cli_handoff_ms.is_some() {
        current.cli_handoff_ms = update.cli_handoff_ms;
    }
    if update.daemon_received_at_ms.is_some() {
        current.daemon_received_at_ms = update.daemon_received_at_ms;
    }
    if update.daemon_kill_started_at_ms.is_some() {
        current.daemon_kill_started_at_ms = update.daemon_kill_started_at_ms;
    }
    if update.daemon_kill_finished_at_ms.is_some() {
        current.daemon_kill_finished_at_ms = update.daemon_kill_finished_at_ms;
    }
    if update.daemon_kill_ms.is_some() {
        current.daemon_kill_ms = update.daemon_kill_ms;
    }
    current.fast_path |= update.fast_path;
}

impl Drop for WorkerShared {
    fn drop(&mut self) {
        report_worker_state(self.close_transcript());
    }
}

fn transcript_file_worker(file: &mut fs::File, receiver: mpsc::Receiver<TeeEvent>) {
    loop {
        let event = match sync::recv(&receiver, Deadline::after(Duration::from_secs(1))) {
            Ok(event) => event,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let result = match event {
            TeeEvent::Bytes(bytes) => file.write_all(&bytes),
            TeeEvent::MissedBytes(n) => file.write_all(&transcript_missed_marker(n)),
        };
        if result.is_err() || file.flush().is_err() {
            break;
        }
    }
    let _ = file.flush();
}

fn transcript_missed_marker(n: u64) -> Vec<u8> {
    format!("\n[running-process tee missed {n} bytes]\n").into_bytes()
}

#[cfg(test)]
mod tests {
    //! Tests that the terminal-capture layer is wired correctly through
    //! `WorkerShared`. Complements the pure-unit tests in `capture.rs`: those
    //! prove the parser can round-trip any given byte stream; these prove the
    //! daemon calls `init_capture`, `feed`, `resize`, and `snapshot_bytes` at
    //! the right points so an attach actually delivers the current screen.
    use super::*;
    use crate::daemon::types::SessionKind;
    use kernal_api::platform::fs::TemporaryDirectory;
    use std::net::TcpListener;
    use std::path::Path;
    use std::sync::Arc;
    use std::thread;

    fn loopback_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local_addr").port();
        let client = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        (client, server)
    }

    fn test_shared(state_dir: &Path, kind: SessionKind) -> Arc<WorkerShared> {
        let snap = SessionSnapshot {
            id: "test-session".into(),
            kind,
            backend: None,
            launch_mode: None,
            repo_root: None,
            command: Vec::new(),
            cwd: None,
            name: None,
            created_at: Some(0),
            detachable: true,
            background: false,
            attachable: true,
            repeat_interval_secs: None,
            repeat_next_run_at: None,
            repeat_running: false,
            daemon_pid: 0,
            worker_pid: 0,
            worker_port: 0,
            root_pid: None,
            daemon_pid_start: 0,
            worker_pid_start: 0,
            root_pid_start: 0,
            exit_code: None,
            exited_at: None,
            ctrl_c: None,
        };
        Arc::new(WorkerShared::new(
            state_dir.to_path_buf(),
            "test-session".into(),
            snap,
        ))
    }

    fn shared_with_log(tmp: &TemporaryDirectory, id: &str) -> Arc<WorkerShared> {
        let snap = SessionSnapshot {
            id: id.into(),
            kind: SessionKind::Subprocess,
            backend: None,
            launch_mode: None,
            repo_root: None,
            command: Vec::new(),
            cwd: None,
            name: None,
            created_at: Some(0),
            detachable: true,
            background: false,
            attachable: true,
            repeat_interval_secs: None,
            repeat_next_run_at: None,
            repeat_running: false,
            daemon_pid: 0,
            worker_pid: 0,
            worker_port: 0,
            root_pid: None,
            daemon_pid_start: 0,
            worker_pid_start: 0,
            root_pid_start: 0,
            exit_code: None,
            exited_at: None,
            ctrl_c: None,
        };
        let shared = Arc::new(WorkerShared::new(tmp.path().to_path_buf(), id.into(), snap));
        shared.init_log_file().unwrap();
        shared
    }

    #[test]
    fn pty_attach_returns_single_synthesized_snapshot() {
        let tmp = TemporaryDirectory::new().expect("tempdir");
        let shared = test_shared(tmp.path(), SessionKind::Pty);
        shared.init_capture(24, 80).unwrap();
        shared.push_output(b"\x1b[1;1HHEADER\x1b[5;1HFOOTER".to_vec());

        let (_client, server) = loopback_pair();
        let (_id, _rx, _snap, replay) = shared.attach_client(server).expect("attach");

        assert_eq!(
            replay.len(),
            1,
            "PTY attach must deliver exactly one synthesized snapshot chunk"
        );
        let mut p = vt100::Parser::new(24, 80, 0);
        p.process(&replay[0]);
        let contents = p.screen().contents();
        assert!(contents.contains("HEADER"), "HEADER missing from replay");
        assert!(contents.contains("FOOTER"), "FOOTER missing from replay");
    }

    #[test]
    fn subprocess_attach_returns_raw_backlog_unchanged() {
        // Back-compat guarantee: subprocess sessions are line-oriented, users
        // attaching mid-run want history, not a repaint. `init_capture` is
        // never called in that code path, so `attach_client` must fall back
        // to the raw-chunk replay that pre-dated issue #34.
        let tmp = TemporaryDirectory::new().expect("tempdir");
        let shared = test_shared(tmp.path(), SessionKind::Subprocess);
        shared.push_output(b"line1\n".to_vec());
        shared.push_output(b"line2\n".to_vec());

        let (_client, server) = loopback_pair();
        let (_id, _rx, _snap, replay) = shared.attach_client(server).expect("attach");
        assert_eq!(replay, vec![b"line1\n".to_vec(), b"line2\n".to_vec()]);
    }

    #[test]
    fn reattach_after_detach_delivers_current_frame() {
        // Output arriving *between* detach and reattach must still make it
        // into the second snapshot — the capture keeps feeding even with no
        // client connected.
        let tmp = TemporaryDirectory::new().expect("tempdir");
        let shared = test_shared(tmp.path(), SessionKind::Pty);
        shared.init_capture(24, 80).unwrap();
        shared.push_output(b"\x1b[1;1HBEFORE".to_vec());

        let (_c1, s1) = loopback_pair();
        let (cid1, _, _, _) = shared.attach_client(s1).expect("first attach");
        shared.detach_client(cid1).unwrap();

        shared.push_output(b"\x1b[2;1HAFTER".to_vec());

        let (_c2, s2) = loopback_pair();
        let (_, _, _, replay) = shared.attach_client(s2).expect("second attach");
        let mut p = vt100::Parser::new(24, 80, 0);
        p.process(&replay[0]);
        let c = p.screen().contents();
        assert!(c.contains("BEFORE"), "pre-detach content missing: {:?}", c);
        assert!(c.contains("AFTER"), "post-detach content missing: {:?}", c);
    }

    #[test]
    fn snapshot_contention_does_not_reserve_attach_slot() {
        let tmp = TemporaryDirectory::new().unwrap();
        let shared = test_shared(tmp.path(), SessionKind::Subprocess);
        let (_client, server) = loopback_pair();
        let snapshot = lock_state(&shared.snapshot, STATE_LOCK_BUDGET).unwrap();

        let error = shared.attach_client(server).expect_err("snapshot is held");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        drop(snapshot);

        let (_client, server) = loopback_pair();
        assert!(shared.attach_client(server).is_ok());
    }

    #[test]
    fn stale_detach_does_not_background_replacement_client() {
        let tmp = TemporaryDirectory::new().unwrap();
        let shared = test_shared(tmp.path(), SessionKind::Subprocess);
        let (_client, server) = loopback_pair();
        let (first, _, _, _) = shared.attach_client(server).unwrap();
        shared.detach_client(first).unwrap();
        let (_client, server) = loopback_pair();
        let (second, _, _, _) = shared.attach_client(server).unwrap();
        shared.detach_client(first).unwrap();

        assert!(shared.owns_client(second).unwrap());
        assert!(!shared.snapshot().unwrap().background);
    }

    #[test]
    fn live_attached_client_blocks_second_attach() {
        let tmp = TemporaryDirectory::new().expect("tempdir");
        let shared = test_shared(tmp.path(), SessionKind::Subprocess);

        let (_client1, server1) = loopback_pair();
        let (_cid1, _, _, _) = shared.attach_client(server1).expect("first attach");
        thread::sleep(Duration::from_millis(1050));

        let (_client2, server2) = loopback_pair();
        let err = shared.attach_client(server2).expect_err("second attach");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn dead_attached_client_is_evicted_on_next_attach() {
        let tmp = TemporaryDirectory::new().expect("tempdir");
        let shared = test_shared(tmp.path(), SessionKind::Subprocess);

        let (client1, server1) = loopback_pair();
        let (_cid1, _, _, _) = shared.attach_client(server1).expect("first attach");
        drop(client1);
        thread::sleep(Duration::from_millis(50));

        let (_client2, server2) = loopback_pair();
        shared.attach_client(server2).expect("reattach");
    }

    #[test]
    fn resize_capture_takes_effect_for_subsequent_paint() {
        // Pre-resize the parser grid isn't wide enough to hold col 100.
        // After resize, a paint at col 100 lands correctly and the attach
        // replay reflects it.
        let tmp = TemporaryDirectory::new().expect("tempdir");
        let shared = test_shared(tmp.path(), SessionKind::Pty);
        shared.init_capture(24, 80).unwrap();
        shared.resize_capture(40, 120).unwrap();
        shared.push_output(b"\x1b[1;100HEDGE".to_vec());

        let (_c, s) = loopback_pair();
        let (_, _, _, replay) = shared.attach_client(s).expect("attach");

        let mut p = vt100::Parser::new(40, 120, 0);
        p.process(&replay[0]);
        let cell = p.screen().cell(0, 99).expect("cell 0,99 in 120-col grid");
        assert_eq!(
            cell.contents(),
            "E",
            "'E' of EDGE should land at col 99 after resize"
        );
    }

    #[test]
    fn attach_during_log_write_receives_each_chunk_once() {
        let tmp = TemporaryDirectory::new().expect("tempdir");
        let shared = test_shared(tmp.path(), SessionKind::Subprocess);
        let (_client, server) = loopback_pair();
        let mut attached = None;
        // Force the Windows ARM interleaving without relying on disk latency.
        shared.push_output_with_sink(b"first".to_vec(), |_| {
            attached = Some(
                shared
                    .attach_client(server)
                    .expect("attach during persistence"),
            );
        });
        let (_, rx, _, replay) = attached.expect("sink ran");
        assert_eq!(replay, vec![b"first".to_vec()]);
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        shared.push_output(b"next".to_vec());
        let WorkerServerMessage::Output { data_b64 } = rx.try_recv().expect("live output") else {
            panic!("expected output");
        };
        assert_eq!(
            data_b64,
            base64::engine::general_purpose::STANDARD.encode(b"next")
        );
    }

    #[test]
    fn push_output_appends_to_log_file() {
        let tmp = TemporaryDirectory::new().unwrap();
        let shared = shared_with_log(&tmp, "s1");
        shared.push_output(b"line one\n".to_vec());
        shared.push_output(b"line two\n".to_vec());
        // Drop so the file flushes / releases on Windows.
        drop(shared);

        let path = session_log_path(tmp.path(), "s1");
        let contents = fs::read(&path).expect("read log");
        assert_eq!(contents, b"line one\nline two\n");
    }

    #[test]
    fn ctrl_c_profile_records_handoff_and_daemon_kill_timings() {
        let tmp = TemporaryDirectory::new().unwrap();
        let shared = test_shared(tmp.path(), SessionKind::Subprocess);
        shared
            .record_ctrl_c_handoff(CtrlCProfile {
                cli_pid: Some(123),
                cli_observed_at_ms: Some(1000),
                cli_handoff_at_ms: Some(1015),
                cli_return_ready_at_ms: Some(1015),
                cli_handoff_ms: Some(15),
                fast_path: true,
                ..CtrlCProfile::default()
            })
            .unwrap();
        let started_at_ms = shared.record_ctrl_c_kill_started().unwrap();
        shared.record_ctrl_c_kill_finished(started_at_ms).unwrap();

        let profile = shared.snapshot().unwrap().ctrl_c.expect("ctrl-c profile");
        assert_eq!(profile.cli_pid, Some(123));
        assert_eq!(profile.cli_handoff_ms, Some(15));
        assert!(profile.daemon_received_at_ms.is_some());
        assert!(profile.daemon_kill_started_at_ms.is_some());
        assert!(profile.daemon_kill_finished_at_ms.is_some());
        assert!(profile.daemon_kill_ms.is_some());
        assert!(profile.fast_path);
    }

    #[test]
    fn worker_exit_preserves_daemon_written_ctrl_c_snapshot() {
        let tmp = TemporaryDirectory::new().unwrap();
        let shared = test_shared(tmp.path(), SessionKind::Subprocess);
        shared.persist_current_snapshot().unwrap();

        let path = session_snapshot_path(tmp.path(), "test-session");
        let mut daemon_snapshot = shared.snapshot().unwrap();
        daemon_snapshot.exit_code = Some(130);
        daemon_snapshot.background = false;
        daemon_snapshot.ctrl_c = Some(CtrlCProfile {
            cli_pid: Some(321),
            cli_handoff_ms: Some(12),
            daemon_received_at_ms: Some(100),
            fast_path: true,
            ..CtrlCProfile::default()
        });
        write_json_file(&path, &daemon_snapshot).unwrap();

        shared.set_exit_code(1).unwrap();

        let persisted: SessionSnapshot = read_json_file(&path).unwrap();
        assert_eq!(persisted.exit_code, Some(130));
        assert!(!persisted.background);
        let profile = persisted.ctrl_c.expect("ctrl-c profile should survive");
        assert_eq!(profile.cli_pid, Some(321));
        assert_eq!(profile.cli_handoff_ms, Some(12));
        assert!(profile.fast_path);
    }

    #[test]
    fn transcript_file_receives_output_through_running_process_tee() {
        let tmp = TemporaryDirectory::new().unwrap();
        let shared = test_shared(tmp.path(), SessionKind::Pty);
        let transcript = tmp.path().join("session.transcript");
        shared.init_transcript_file(&transcript).unwrap();
        shared.push_output(b"hello transcript\n".to_vec());
        shared.close_transcript().unwrap();

        let contents = fs::read(&transcript).expect("read transcript");
        assert_eq!(contents, b"hello transcript\n");
    }

    #[test]
    fn rotation_moves_oversize_log_to_backup() {
        let tmp = TemporaryDirectory::new().unwrap();
        let shared = shared_with_log(&tmp, "s2");
        let chunk = vec![b'x'; (LOG_ROTATE_BYTES / 4) as usize];
        // Push enough chunks to exceed the rotate threshold.
        for _ in 0..6 {
            shared.push_output(chunk.clone());
        }
        drop(shared);

        let primary = session_log_path(tmp.path(), "s2");
        let backup = primary.with_extension("log.1");
        assert!(
            backup.exists(),
            "rotation should have produced a .log.1 backup"
        );
        // Primary may exist (post-rotation reopened) but be smaller than the cap.
        if primary.exists() {
            let len = fs::metadata(&primary).unwrap().len();
            assert!(len < LOG_ROTATE_BYTES, "primary grew past the rotation cap");
        }
    }

    #[test]
    fn worker_shared_honors_backlog_override() {
        // With a 10-byte cap, pushing three 5-byte chunks should evict the
        // oldest so only the most-recent chunks remain resident.
        let tmp = TemporaryDirectory::new().unwrap();
        let snap = SessionSnapshot {
            id: "s".into(),
            kind: SessionKind::Subprocess,
            backend: None,
            launch_mode: None,
            repo_root: None,
            command: Vec::new(),
            cwd: None,
            name: None,
            created_at: Some(0),
            detachable: false,
            background: false,
            attachable: true,
            repeat_interval_secs: None,
            repeat_next_run_at: None,
            repeat_running: false,
            daemon_pid: 0,
            worker_pid: 0,
            worker_port: 0,
            root_pid: None,
            daemon_pid_start: 0,
            worker_pid_start: 0,
            root_pid_start: 0,
            exit_code: None,
            exited_at: None,
            ctrl_c: None,
        };
        let shared = Arc::new(WorkerShared::new_with_backlog(
            tmp.path().to_path_buf(),
            "s".into(),
            snap,
            10,
        ));
        shared.push_output(b"AAAAA".to_vec());
        shared.push_output(b"BBBBB".to_vec());
        shared.push_output(b"CCCCC".to_vec());
        let backlog = lock_state(&shared.backlog, REPLAY_LOCK_BUDGET).unwrap();
        assert!(
            backlog.total_bytes <= 10,
            "backlog exceeded cap: {} > 10",
            backlog.total_bytes
        );
    }
}
