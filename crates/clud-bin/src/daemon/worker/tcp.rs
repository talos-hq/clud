//! Deadline-bounded TCP transport for worker attach sessions.

use std::io::{self, BufRead, BufReader, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{mpsc::RecvTimeoutError, Arc};
use std::thread;
use std::time::Duration;

use base64::Engine;

use crate::graphics::GraphicsConfig;
use crate::sync::{self, Deadline, DeadlineTcpStream};

use super::super::board_client::WorkerBoardLeaseHandle;
use super::super::types::{
    CtrlCProfile, SessionKind, SessionRuntime, WorkerClientMessage, WorkerServerMessage,
};
use super::super::wire_prost::{
    decode_worker_client_line, encode_worker_server_line, DaemonWireFormat, WireError,
};
use super::super::worker_shared::{report_worker_state, WorkerShared};

const HANDSHAKE_BUDGET: Duration = Duration::from_secs(5);
const ATTACH_WRITE_BUDGET: Duration = Duration::from_secs(5);
const ATTACH_POLL_INTERVAL: Duration = Duration::from_millis(250);
const INPUT_LINE_BUDGET: Duration = Duration::from_secs(5);
const OUTPUT_WRITE_BUDGET: Duration = Duration::from_secs(5);

#[expect(
    clippy::too_many_lines,
    reason = "complexity ratchet baseline (zackees/ci.yml#229); split this function"
)]
pub(super) fn handle_worker_client(
    stream: TcpStream,
    shared: &Arc<WorkerShared>,
    runtime: &SessionRuntime,
    graphics: &GraphicsConfig,
    kind: SessionKind,
    (default_rows, default_cols): (u16, u16),
    board_lease: Option<WorkerBoardLeaseHandle>,
) -> io::Result<()> {
    // Accepted connections inherit nonblocking mode on some platforms.
    stream.set_nonblocking(false)?;
    let reader_stream = stream.try_clone()?;
    let deadline = Deadline::after(HANDSHAKE_BUDGET);
    let mut reader = BufReader::new(DeadlineTcpStream::from_stream(
        reader_stream,
        deadline,
        deadline,
    ));
    let mut writer = DeadlineTcpStream::from_stream(stream.try_clone()?, deadline, deadline);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    writer.set_write_deadline(Deadline::after(ATTACH_WRITE_BUDGET));
    let (message, format) = decode_worker_client_line(&line).map_err(worker_wire_error_to_io)?;
    let (terminal, attach_rows, attach_cols) = match message {
        WorkerClientMessage::Attach {
            terminal,
            rows,
            cols,
        } => (
            terminal,
            rows.unwrap_or(default_rows),
            cols.unwrap_or(default_cols),
        ),
        WorkerClientMessage::Input { .. }
        | WorkerClientMessage::Resize { .. }
        | WorkerClientMessage::Interrupt { .. } => {
            return write_worker_server_line(
                &mut writer,
                &WorkerServerMessage::Error {
                    message: "expected attach handshake".to_string(),
                },
                format,
            );
        }
    };
    let is_pty = matches!(kind, SessionKind::Pty);

    let shutdown_handle = stream.try_clone()?;
    let (client_id, rx, snapshot, backlog) = match shared.attach_client(shutdown_handle) {
        Ok(values) => values,
        Err(error) => {
            write_worker_server_line(
                &mut writer,
                &WorkerServerMessage::Error {
                    message: error.to_string(),
                },
                format,
            )?;
            if error.kind() == io::ErrorKind::AlreadyExists {
                return Ok(());
            }
            return Err(error);
        }
    };
    let attachment = ClientAttachment {
        shared,
        id: client_id,
    };
    write_worker_server_line(
        &mut writer,
        &WorkerServerMessage::Attached {
            session: Box::new(snapshot.clone()),
        },
        format,
    )?;
    let mut header_restore = None;
    if is_pty {
        let decision = crate::graphics::decide_sixel(graphics, terminal.as_ref());
        if decision.enabled {
            match crate::graphics::render_header(graphics, attach_rows, attach_cols) {
                Ok(Some(header)) => {
                    runtime.resize(header.text_rows, attach_cols);
                    shared.resize_capture(header.text_rows, attach_cols)?;
                    write_worker_server_line(
                        &mut writer,
                        &WorkerServerMessage::Output {
                            data_b64: base64::engine::general_purpose::STANDARD
                                .encode(&header.bytes),
                        },
                        format,
                    )?;
                    header_restore = Some(header.restore_bytes);
                }
                Ok(None) => {}
                Err(err) => {
                    eprintln!("[clud] warning: failed to render daemon graphics header: {err}");
                }
            }
        }
    }
    for chunk in backlog {
        write_worker_server_line(
            &mut writer,
            &WorkerServerMessage::Output {
                data_b64: base64::engine::general_purpose::STANDARD.encode(chunk),
            },
            format,
        )?;
    }
    if let Some(exit_code) = snapshot.exit_code {
        if let Some(bytes) = header_restore.as_deref() {
            write_worker_server_line(
                &mut writer,
                &WorkerServerMessage::Output {
                    data_b64: base64::engine::general_purpose::STANDARD.encode(bytes),
                },
                format,
            )?;
        }
        write_worker_server_line(
            &mut writer,
            &WorkerServerMessage::Exited { exit_code },
            format,
        )?;
        return Ok(());
    }

    let shared_for_writer = Arc::clone(shared);
    let writer_thread = thread::spawn(move || {
        let mut header_restore = header_restore;
        let result = loop {
            let message = match sync::recv(&rx, Deadline::after(ATTACH_POLL_INTERVAL)) {
                Ok(message) => message,
                Err(RecvTimeoutError::Timeout) => match shared_for_writer.owns_client(client_id) {
                    Ok(true) => continue,
                    Ok(false) => break Ok(()),
                    Err(error) => break Err(error),
                },
                Err(RecvTimeoutError::Disconnected) => break Ok(()),
            };
            writer.set_write_deadline(Deadline::after(OUTPUT_WRITE_BUDGET));
            if matches!(message, WorkerServerMessage::Exited { .. }) {
                if let Some(bytes) = header_restore.take() {
                    if let Err(error) = write_worker_server_line(
                        &mut writer,
                        &WorkerServerMessage::Output {
                            data_b64: base64::engine::general_purpose::STANDARD.encode(bytes),
                        },
                        format,
                    ) {
                        break Err(error);
                    }
                }
            }
            if let Err(error) = write_worker_server_line(&mut writer, &message, format) {
                break Err(error);
            }
        };
        // Wake the reader so it releases the registration after a failed write.
        let _ = writer.shutdown(Shutdown::Read);
        result
    });

    let read_result = loop {
        let mut line = Vec::new();
        match read_attached_line(&mut reader, &mut line, shared, client_id) {
            Ok(0) => break Ok(()),
            Err(error) => break Err(error),
            Ok(_) => {
                let Ok(line) = std::str::from_utf8(&line) else {
                    break Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "worker input is not UTF-8",
                    ));
                };
                let Ok((message, _message_format)) = decode_worker_client_line(line) else {
                    continue;
                };
                match message {
                    WorkerClientMessage::Attach { .. } => break Ok(()),
                    WorkerClientMessage::Input { data_b64, submit } => {
                        if let Ok(data) =
                            base64::engine::general_purpose::STANDARD.decode(data_b64.as_bytes())
                        {
                            runtime.write(&data, submit);
                        }
                    }
                    WorkerClientMessage::Resize { rows, cols } => {
                        let effective_rows = if is_pty
                            && crate::graphics::decide_sixel(graphics, terminal.as_ref()).enabled
                        {
                            match crate::graphics::render_header(graphics, rows, cols) {
                                Ok(Some(header)) => {
                                    report_worker_state(
                                        shared.send_to_client(WorkerServerMessage::Output {
                                            data_b64: base64::engine::general_purpose::STANDARD
                                                .encode(&header.bytes),
                                        }),
                                    );
                                    header.text_rows
                                }
                                Ok(None) => {
                                    report_worker_state(shared.send_to_client(
                                        WorkerServerMessage::Output {
                                            data_b64:
                                                base64::engine::general_purpose::STANDARD.encode(
                                                    crate::graphics::reset_layout_bytes(rows, true),
                                                ),
                                        },
                                    ));
                                    rows
                                }
                                Err(err) => {
                                    eprintln!(
                                        "[clud] warning: failed to redraw daemon graphics header: {err}"
                                    );
                                    report_worker_state(shared.send_to_client(
                                        WorkerServerMessage::Output {
                                            data_b64:
                                                base64::engine::general_purpose::STANDARD.encode(
                                                    crate::graphics::reset_layout_bytes(rows, true),
                                                ),
                                        },
                                    ));
                                    rows
                                }
                            }
                        } else {
                            rows
                        };
                        runtime.resize(effective_rows, cols);
                        report_worker_state(shared.resize_capture(effective_rows, cols));
                    }
                    WorkerClientMessage::Interrupt { profile } => {
                        start_interrupt_fast_path(shared, runtime, profile, board_lease.clone());
                        break Ok(());
                    }
                }
            }
        }
    };
    drop(attachment);
    let writer_result = match sync::join(writer_thread, Deadline::after(OUTPUT_WRITE_BUDGET)) {
        Ok(result) => result,
        Err(sync::JoinError::TimedOut(_)) => {
            let _ = stream.shutdown(Shutdown::Both);
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "worker writer did not exit",
            ))
        }
        Err(sync::JoinError::Panicked(_)) => Err(io::Error::other("worker writer panicked")),
    };
    read_result.and(writer_result)
}

struct ClientAttachment<'a> {
    shared: &'a WorkerShared,
    id: u64,
}

impl Drop for ClientAttachment<'_> {
    fn drop(&mut self) {
        report_worker_state(self.shared.detach_client(self.id));
    }
}

fn write_worker_server_line(
    writer: &mut DeadlineTcpStream,
    message: &WorkerServerMessage,
    format: DaemonWireFormat,
) -> io::Result<()> {
    let bytes = encode_worker_server_line(message, format).map_err(worker_wire_error_to_io)?;
    writer.write_all(&bytes)?;
    writer.flush()
}

fn worker_wire_error_to_io(err: WireError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err)
}

fn start_interrupt_fast_path(
    shared: &Arc<WorkerShared>,
    runtime: &SessionRuntime,
    profile: Option<CtrlCProfile>,
    board_lease: Option<WorkerBoardLeaseHandle>,
) {
    report_worker_state(shared.record_ctrl_c_handoff(profile.unwrap_or_default()));
    let shared = Arc::clone(shared);
    let runtime = runtime.clone();
    thread::spawn(move || {
        let started_at_ms = report_worker_state(shared.record_ctrl_c_kill_started());
        runtime.cleanup_tree();
        if let Some(lease) = board_lease {
            lease.release();
        }
        if let Some(started_at_ms) = started_at_ms {
            report_worker_state(shared.record_ctrl_c_kill_finished(started_at_ms));
        }
        report_worker_state(shared.broadcast_exit(130));
    });
}

// A quiet attach can stay open for the life of the session. Once a line has
// started, preserve its bytes across polls and enforce a completion deadline.
fn read_attached_line(
    reader: &mut BufReader<DeadlineTcpStream>,
    line: &mut Vec<u8>,
    shared: &WorkerShared,
    client_id: u64,
) -> io::Result<usize> {
    let mut completion: Option<Deadline> = None;
    while shared.owns_client(client_id)? {
        let budget = completion.map_or(ATTACH_POLL_INTERVAL, |deadline| {
            deadline.remaining().min(ATTACH_POLL_INTERVAL)
        });
        reader.get_mut().set_read_deadline(Deadline::after(budget));
        match reader.read_until(b'\n', line) {
            Ok(_) => {
                return shared
                    .owns_client(client_id)
                    .map(|owns| if owns { line.len() } else { 0 })
            }
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                if !line.is_empty() {
                    let deadline =
                        completion.get_or_insert_with(|| Deadline::after(INPUT_LINE_BUDGET));
                    if deadline.remaining().is_zero() {
                        return Err(error);
                    }
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(0)
}
