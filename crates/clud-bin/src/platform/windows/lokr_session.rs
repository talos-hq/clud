//! Windows half of the lokr session channel (#3121 section 5.3).
//!
//! running-process starts a Windows child with an explicit
//! `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` of the three standard handles only, so
//! no extra pipe handle can be inherited the way fd 3 is on Unix. lokr 0.1.4
//! therefore takes the channel on its own stdin and stdout
//! (`--fd stdio`): clud writes protocol frames into lokr's stdin and reads
//! lokr's stdout, which nothing else in session mode writes to. Framing and
//! policy live in `secret_prompt::session`; this file only names host APIs.
//!
//! Anonymous pipes have no read timeout, so one reader thread moves bytes
//! into a channel and `Read` waits on that with the configured bound.

use std::cell::Cell;
use std::io::{self, Read, Write};
use std::sync::mpsc;
use std::time::Duration;

/// Whether this host can run a session at all.
pub const SUPPORTED: bool = true;

/// Kept for signature parity with Unix; Windows passes `--fd stdio`.
pub const CHILD_FD: i32 = 3;

/// The extra `lokr request --session` arguments that select this channel.
const SESSION_ARGS: &[&str] = &["--fd", "stdio"];

/// clud's end of the channel: lokr's stdout to read, its stdin to write.
pub struct Channel {
    incoming: mpsc::Receiver<Vec<u8>>,
    pending: Vec<u8>,
    offset: usize,
    writer: Box<dyn Write + Send>,
    timeout: Cell<Option<Duration>>,
}

impl Channel {
    fn new(reader: impl Read + Send + 'static, writer: impl Write + Send + 'static) -> Self {
        let (tx, incoming) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = reader;
            let mut buffer = vec![0u8; 8192];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        if tx.send(buffer[..n].to_vec()).is_err() {
                            return;
                        }
                    }
                }
            }
        });
        Self {
            incoming,
            pending: Vec::new(),
            offset: 0,
            writer: Box::new(writer),
            timeout: Cell::new(None),
        }
    }
}

impl Read for Channel {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.offset >= self.pending.len() {
            let timeout = self.timeout.get().unwrap_or(Duration::from_secs(15));
            let deadline = crate::sync::Deadline::after(timeout);
            let next = match crate::sync::recv(&self.incoming, deadline) {
                Ok(chunk) => chunk,
                Err(mpsc::RecvTimeoutError::Timeout) => return Err(io::ErrorKind::TimedOut.into()),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(0),
            };
            self.pending = next;
            self.offset = 0;
        }
        let n = out.len().min(self.pending.len() - self.offset);
        out[..n].copy_from_slice(&self.pending[self.offset..self.offset + n]);
        self.offset += n;
        Ok(n)
    }
}

impl Write for Channel {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.writer.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

/// The running lokr. Dropping it shuts the process tree down.
pub type Child = running_process::SpawnedChild;

/// A connected pair; tests play lokr on the second end.
pub fn pair() -> io::Result<(Channel, Channel)> {
    let (a_read, b_write) = io::pipe()?;
    let (b_read, a_write) = io::pipe()?;
    Ok((Channel::new(a_read, a_write), Channel::new(b_read, b_write)))
}

/// Bound how long one read may block; `None` blocks.
pub fn set_read_timeout(channel: &Channel, timeout: Option<Duration>) -> io::Result<()> {
    channel.timeout.set(timeout);
    Ok(())
}

/// Start `argv` (lokr `request --session`) with the channel on its stdin and
/// stdout, and return clud's end. The window may take the foreground: lokr
/// is a child of the process the user is waiting on.
pub fn spawn(argv: &[String], env: Option<&[(String, String)]>) -> io::Result<(Child, Channel)> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| io::Error::other("empty lokr argv"))?;
    let mut command = super::subprocess::build_argv_command(program, args, SESSION_ARGS);
    // reason: lokr is a long-lived secret-prompt session over stdin/stdout pipes; suppressing stderr prevents secret-adjacent leakage and unread-pipe deadlocks
    #[cfg_attr(dylint_lib = "clud_dylints", allow(ban_swallowed_child_stdio))]
    let stdio = running_process::SpawnStdio {
        stdin: running_process::StdioSource::Pipe,
        stdout: running_process::StdioSource::Pipe,
        stderr: running_process::StdioSource::Null,
        drain_timeout: None,
        show_console: false,
    };
    let mut child = match env {
        Some(entries) => {
            let explicit: Vec<(std::ffi::OsString, std::ffi::OsString)> = entries
                .iter()
                .filter(|(k, v)| {
                    !k.is_empty() && !k.contains('=') && !k.contains('\0') && !v.contains('\0')
                })
                .map(|(k, v)| (std::ffi::OsString::from(k), std::ffi::OsString::from(v)))
                .collect();
            running_process::spawn_with_explicit_environment(&mut command, stdio, explicit, None)?
        }
        None => running_process::spawn(&mut command, stdio)?,
    };
    let writer = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("lokr stdin pipe missing"))?;
    let reader = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("lokr stdout pipe missing"))?;
    allow_foreground(child.id());
    Ok((child, Channel::new(reader, writer)))
}

/// Let the dialog take the foreground from this process (spec 5.2).
pub fn allow_foreground(pid: u32) {
    // SAFETY: AllowSetForegroundWindow takes a plain process id.
    let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(pid) };
}
