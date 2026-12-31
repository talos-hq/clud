//! Unix half of `crate::platform::terminal_probe`: ask the controlling
//! terminal questions and read its answers without echoing them.
//!
//! The answers travel as terminal input, so whatever has not arrived when
//! echo comes back is echoed as text (`^[[?1;2c`) and then read as keystrokes
//! by the next program. Over a relayed or slow SSH session a round trip can
//! take several hundred milliseconds (#3701).

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

/// A `VTIME` tick. A shorter empty read means the terminal has hung up.
const TICK_DECISECONDS: libc::cc_t = 1;
const HANGUP_READ: Duration = Duration::from_millis(20);

/// Write `queries` to the controlling terminal and return what it answers, up
/// to the point where `done` accepts the bytes so far or `timeout` passes.
/// `None` when there is no controlling terminal to ask.
pub fn ask(queries: &[u8], timeout: Duration, done: impl Fn(&[u8]) -> bool) -> Option<Vec<u8>> {
    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .ok()?;
    ask_on(tty, queries, timeout, done)
}

fn ask_on(
    mut tty: File,
    queries: &[u8],
    timeout: Duration,
    done: impl Fn(&[u8]) -> bool,
) -> Option<Vec<u8>> {
    let mut quiet = QuietTerminal::enter(&tty)?;
    tty.write_all(queries).and_then(|()| tty.flush()).ok()?;
    let deadline = Instant::now() + timeout;
    let mut answer = Vec::new();
    while Instant::now() < deadline {
        let mut chunk = [0_u8; 512];
        let started = Instant::now();
        match tty.read(&mut chunk) {
            Ok(0) if started.elapsed() < HANGUP_READ => break,
            Ok(0) => {}
            Ok(count) => {
                answer.extend_from_slice(&chunk[..count]);
                if done(&answer) {
                    quiet.answered = true;
                    break;
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    Some(answer)
}

/// No echo and no line buffering until dropped. `ISIG` stays on, so Ctrl+C
/// still interrupts a wait.
struct QuietTerminal {
    fd: libc::c_int,
    original: libc::termios,
    /// Everything asked for was read, so anything unread was typed by the
    /// user and must be kept.
    answered: bool,
}

impl QuietTerminal {
    fn enter(tty: &File) -> Option<Self> {
        let fd = tty.as_raw_fd();
        // SAFETY: a zeroed `termios` is a valid buffer for `tcgetattr` to fill.
        let mut original: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `original` is a valid out-pointer and `fd` is open.
        if unsafe { libc::tcgetattr(fd, &mut original) } != 0 {
            return None;
        }
        let mut quiet = original;
        quiet.c_lflag &= !(libc::ICANON | libc::ECHO);
        quiet.c_cc[libc::VMIN] = 0;
        quiet.c_cc[libc::VTIME] = TICK_DECISECONDS;
        // SAFETY: `quiet` holds attributes `tcgetattr` just returned for `fd`.
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &quiet) } != 0 {
            return None;
        }
        Some(Self {
            fd,
            original,
            answered: false,
        })
    }
}

impl Drop for QuietTerminal {
    fn drop(&mut self) {
        // Not `TCSAFLUSH`: it first waits for our output to be read, which on
        // macOS never ends when the far end of the terminal has stalled.
        // SAFETY: `ask_on` keeps the terminal open for longer than this guard,
        // and `original` came from a successful `tcgetattr` on it.
        unsafe {
            if !self.answered {
                libc::tcflush(self.fd, libc::TCIFLUSH);
            }
            libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::FromRawFd;

    /// The master and slave ends of a new pseudo-terminal.
    fn open_pty() -> (File, File) {
        let (mut master, mut slave) = (0, 0);
        // SAFETY: valid out-pointers; null name, termios and winsize are allowed.
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, 0, "openpty: {}", std::io::Error::last_os_error());
        // SAFETY: both descriptors are fresh and owned by these `File`s alone.
        unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) }
    }

    fn echoes(tty: &File) -> bool {
        // SAFETY: as in `QuietTerminal::enter`.
        let mut term: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(tty.as_raw_fd(), &mut term) }, 0);
        term.c_lflag & libc::ECHO != 0
    }

    /// #3701: a reply slower than the old fixed 150 ms window is consumed, and
    /// the terminal shows the query and nothing else.
    #[test]
    fn a_slow_reply_is_read_and_never_echoed() {
        let (mut master, slave) = open_pty();
        let mut far_end = master.try_clone().unwrap();
        let terminal = std::thread::spawn(move || {
            let mut query = [0_u8; 3];
            far_end.read_exact(&mut query).unwrap();
            std::thread::sleep(Duration::from_millis(400));
            far_end.write_all(b"\x1b[?1;2c").unwrap();
            query
        });
        let tty = slave.try_clone().unwrap();
        let answer = ask_on(tty, b"\x1b[c", Duration::from_secs(20), |bytes| {
            bytes.ends_with(b"c")
        });
        assert_eq!(answer.as_deref(), Some(&b"\x1b[?1;2c"[..]));
        assert_eq!(&terminal.join().unwrap(), b"\x1b[c");
        assert!(echoes(&slave), "the original mode is restored");
        (&slave).write_all(b"next").unwrap();
        let mut shown = [0_u8; 4];
        master.read_exact(&mut shown).unwrap();
        assert_eq!(&shown, b"next", "the reply was echoed");
    }

    /// The far end reads nothing until the probe is over, so this hangs on
    /// macOS if restoring the mode waits for the query to be read.
    #[test]
    fn a_silent_terminal_is_given_up_on_and_restored() {
        let (mut master, slave) = open_pty();
        let tty = slave.try_clone().unwrap();
        let answer = ask_on(tty, b"\x1b[c", Duration::from_millis(50), |_| true);
        assert_eq!(answer.as_deref(), Some(&b""[..]));
        assert!(echoes(&slave));
        // Closing a terminal with unread output can wait too.
        let mut query = [0_u8; 3];
        master.read_exact(&mut query).unwrap();
        assert_eq!(&query, b"\x1b[c");
    }

    #[test]
    fn a_non_terminal_is_not_asked() {
        let file = kernal_api::platform::fs::temporary_file().unwrap();
        assert_eq!(
            ask_on(file, b"\x1b[c", Duration::from_secs(1), |_| true),
            None
        );
    }
}
