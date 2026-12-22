//! Worker subprocess and PTY supervision.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use running_process::pty::{NativePtyProcess, PtyError};
use running_process::{NativeProcess, ProcessConfig, ReadStatus, StderrMode, StdinMode};

use crate::subprocess::{self, wait_for_subprocess_exit};
use crate::sync::{self, Deadline};
use crate::terminal_queries::TerminalQueryScanner;
use crate::win_creation_flags::invisible_helper_creationflags;

use super::super::board_client::WorkerBoardLeaseHandle;
use super::super::types::{SessionRuntime, WorkerLaunchSpec};
use super::super::worker_shared::{report_worker_state, WorkerShared};

// A dedicated supervisor stays with the child for its lifetime. Each
// observation returns within this window while the child is still running.
const EXIT_OBSERVATION_INTERVAL: Duration = Duration::from_secs(5);
const SUBPROCESS_DRAIN_BUDGET: Duration = Duration::from_secs(2);
const PTY_DRAIN_BUDGET: Duration = Duration::from_secs(2);

pub(super) fn start_subprocess_session(
    spec: &WorkerLaunchSpec,
    command: Vec<String>,
    shared: &Arc<WorkerShared>,
    env: Vec<(String, String)>,
    board_lease: WorkerBoardLeaseHandle,
) -> io::Result<SessionRuntime> {
    let process = Arc::new(NativeProcess::new(ProcessConfig {
        command: subprocess::command_spec_for_subprocess(command),
        cwd: spec.plan.cwd.as_ref().map(PathBuf::from),
        env: Some(env),
        capture: true,
        stderr_mode: StderrMode::Stdout,
        // Issue #55: daemon-managed subprocess session — stdio is fully
        // piped and routed via TCP to attaching clients. The child's
        // console would never be the user's interaction surface, so
        // suppress the conhost window on Windows. No-op elsewhere.
        creationflags: invisible_helper_creationflags(),
        create_process_group: true,
        stdin_mode: StdinMode::Null,
        nice: None,
        address_space_limit_bytes: None,
    }));
    process
        .start()
        .map_err(|err| io::Error::other(err.to_string()))?;

    // Drain stdout in a dedicated thread. We must NOT broadcast the
    // backend's exit until this drain has fully completed, otherwise
    // a race lets the wait-thread enqueue `Exited` ahead of an
    // unflushed final `Output` chunk on the worker→client channel —
    // an attaching client then breaks on Exited and silently drops
    // the backend's last line of output. macOS-ARM hit this most
    // often in `test_attach_last` (PR #136); the equivalent flake on
    // other platforms is harder to trigger but the bug is pre-existing.
    let read_handle = {
        let process = Arc::clone(&process);
        let shared = Arc::clone(shared);
        let board_lease = board_lease.clone();
        thread::spawn(move || loop {
            match process.read_combined(Some(Duration::from_millis(100))) {
                ReadStatus::Line(event) => {
                    let mut chunk = event.line;
                    chunk.push(b'\n');
                    shared.push_output(chunk);
                    board_lease.touch_throttled();
                }
                ReadStatus::Timeout => {
                    if process.returncode().is_some() {
                        break;
                    }
                }
                ReadStatus::Eof => break,
            }
        })
    };

    {
        let process = Arc::clone(&process);
        let shared = Arc::clone(shared);
        thread::spawn(move || {
            let code = match wait_for_subprocess_exit(&process, EXIT_OBSERVATION_INTERVAL) {
                Ok(code) => code,
                Err(_) => {
                    board_lease.release();
                    return;
                }
            };
            // A normal drain completes before Exited so the last output
            // chunk reaches the client even when the child exits quickly.
            finish_output_reader(read_handle, SUBPROCESS_DRAIN_BUDGET, "subprocess");
            // The reader stops at exit, but lines can reach the queue after
            // the exit code; `wait` ran the bounded capture drain, so they
            // are all queued now (#2159).
            for event in process.drain_combined() {
                let mut chunk = event.line;
                chunk.push(b'\n');
                shared.push_output(chunk);
            }
            board_lease.release();
            report_worker_state(shared.broadcast_exit(code));
        });
    }

    Ok(SessionRuntime::Subprocess(process))
}

pub(super) fn start_pty_session(
    spec: &WorkerLaunchSpec,
    command: Vec<String>,
    shared: &Arc<WorkerShared>,
    env: Vec<(String, String)>,
    board_lease: WorkerBoardLeaseHandle,
) -> io::Result<SessionRuntime> {
    let command = crate::subprocess::prepare_pty_command(command);
    let process = Arc::new(
        NativePtyProcess::new(
            command,
            spec.plan.cwd.clone(),
            Some(env),
            spec.rows,
            spec.cols,
            None,
        )
        .map_err(|err| io::Error::other(err.to_string()))?,
    );
    process.set_echo(false);
    // Start the terminal emulator at the same dims as the PTY so early output
    // (launch banners, first frame of a TUI) lands in the grid from byte 0.
    // Without this, a client that attaches before any resize happens would
    // see a repaint of an empty 0x0 grid.
    shared.init_capture(spec.rows, spec.cols)?;
    process
        .start_impl()
        .map_err(|err| io::Error::other(err.to_string()))?;

    // Same Output-vs-Exited race fix as `start_subprocess_session`:
    // join the PTY-read thread before broadcasting exit so the
    // final chunk can never be enqueued after `Exited`.
    let read_handle = {
        let process = Arc::clone(&process);
        let shared = Arc::clone(shared);
        let board_lease = board_lease.clone();
        let mut queries = TerminalQueryScanner::default();
        thread::spawn(move || loop {
            match process.read_chunk_impl(Some(0.1)) {
                Ok(Some(chunk)) => {
                    // #1366 / #1702: ConPTY emits ESC[6n at startup and
                    // blocks until it gets a cursor report, and a child TUI
                    // may block on its own capability probes. A `--detach`
                    // session has no client to answer, so the worker answers
                    // while nobody is attached.
                    let replies = detached_query_replies(
                        &mut queries,
                        &chunk,
                        report_worker_state(shared.has_client()).unwrap_or(true),
                    );
                    shared.push_output(chunk);
                    board_lease.touch_throttled();
                    if !replies.is_empty() {
                        let _ = process.write_impl(&replies, false);
                    }
                }
                Ok(None) => {
                    if process.wait_impl(Some(0.0)).is_ok() {
                        break;
                    }
                }
                Err(_) => break,
            }
        })
    };

    {
        let process = Arc::clone(&process);
        let shared = Arc::clone(shared);
        thread::spawn(move || {
            let exit = loop {
                match process.wait_impl(Some(EXIT_OBSERVATION_INTERVAL.as_secs_f64())) {
                    Err(PtyError::Timeout) => continue,
                    result => break result,
                }
            };
            let code = match exit {
                Ok(code) => code,
                Err(_) => {
                    board_lease.release();
                    return;
                }
            };
            // #1354: release the ConPTY after the reader drains, or conhost leaks.
            let closer = Arc::clone(&process);
            finish_pty_exit(
                code,
                || finish_output_reader(read_handle, PTY_DRAIN_BUDGET, "PTY"),
                || {
                    let _ = closer.close_impl();
                },
                |code| {
                    board_lease.release();
                    report_worker_state(shared.broadcast_exit(code));
                },
            );
        });
    }

    Ok(SessionRuntime::Pty(process))
}

/// The stub replies a detached worker owes its child for `chunk` (#1366,
/// #1702). The scanner sees every chunk, so a query split across reads stays
/// tracked while a client is attached; only an unattended worker answers,
/// since an attached client's terminal (or its pump) owns the reply.
pub(super) fn detached_query_replies(
    scanner: &mut TerminalQueryScanner,
    chunk: &[u8],
    has_client: bool,
) -> Vec<u8> {
    let replies = scanner.replies(chunk);
    if has_client {
        Vec::new()
    } else {
        replies
    }
}

/// Post-exit sequence for a PTY session: drain the reader, release the
/// pseudo-console, then broadcast `Exited`. Wait for the reader before
/// closing so a normal exit preserves the final output chunk (#1354).
pub(super) fn finish_pty_exit<C>(
    code: C,
    join_reader: impl FnOnce(),
    close_pty: impl FnOnce(),
    broadcast: impl FnOnce(C),
) {
    join_reader();
    close_pty();
    broadcast(code);
}

fn finish_output_reader(handle: JoinHandle<()>, budget: Duration, stream: &str) {
    match sync::join(handle, Deadline::after(budget)) {
        Ok(()) => {}
        Err(sync::JoinError::TimedOut(_)) => {
            eprintln!("[clud] {stream} output drain exceeded its deadline");
        }
        Err(sync::JoinError::Panicked(_)) => {
            eprintln!("[clud] {stream} output reader panicked");
        }
    }
}
