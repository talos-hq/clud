//! Unix half of `crate::platform::console_echo`: hide typed input while a
//! line reader keeps working.
//!
//! The remote-assistance client reads the user's sudo password on its own
//! terminal. Echo is a property of the terminal, not of the thread reading
//! it, so the session loop clears `ECHO` on fd 0 while the background line
//! reader (`remote_connect::stdin_lines`) stays blocked in `read_line`.
//! `ICANON` and `ISIG` stay on, so line editing and Ctrl+C still work, and
//! `ECHONL` makes Enter still move to a new line, as `getpass` does. The
//! change uses `TCSANOW`, not `TCSAFLUSH`, so a line already typed is kept.

use std::io;
use std::os::fd::AsRawFd;

/// Restores the terminal's saved attributes on drop, including during a
/// panic unwind. An inert guard (stdin is not a terminal) restores nothing.
pub struct EchoGuard {
    fd: libc::c_int,
    original: Option<libc::termios>,
}

impl EchoGuard {
    fn restore_with(&mut self, background_ctty: impl FnOnce(libc::c_int) -> bool) {
        if let Some(original) = self.original.take() {
            if !background_ctty(self.fd) {
                // SAFETY: `fd` was a terminal when `original` was read from it by
                // a successful `tcgetattr`; restoring cannot fail in a way a retry
                // would fix.
                unsafe {
                    libc::tcsetattr(self.fd, libc::TCSANOW, &original);
                }
            }
        }
    }
}

impl Drop for EchoGuard {
    fn drop(&mut self) {
        self.restore_with(is_background_ctty);
    }
}

/// Stop echoing what is typed on stdin until the guard drops.
pub fn suppress_stdin_echo() -> io::Result<EchoGuard> {
    suppress_echo_on(io::stdin().as_raw_fd())
}

/// Discard unread input buffered by the local terminal before showing a
/// prompt (#3039). A no-op when stdin is not a terminal (e.g. a pipe in tests).
pub fn flush_stdin() {
    flush_input_on(io::stdin().as_raw_fd());
}

fn is_background_pgrp(fg: libc::pid_t, pgrp: libc::pid_t) -> bool {
    fg > 0 && fg != pgrp
}

/// Whether `fd` is our controlling terminal while we are in a background
/// process group. Calling `tcflush` or `tcsetattr` on it would stop the whole
/// process group with `SIGTTOU` (for instance when a test runner runs under a
/// PTY wrapper).
fn is_background_ctty(fd: libc::c_int) -> bool {
    // SAFETY: `tcgetpgrp` and `getpgrp` take plain integers and have no
    // preconditions; a non-controlling fd returns -1.
    unsafe { is_background_pgrp(libc::tcgetpgrp(fd), libc::getpgrp()) }
}

fn flush_input_on(fd: libc::c_int) {
    if is_background_ctty(fd) {
        return;
    }
    // SAFETY: `tcflush` discards unread terminal input on a valid descriptor
    // and returns ENOTTY without effect when `fd` is not a terminal.
    unsafe {
        libc::tcflush(fd, libc::TCIFLUSH);
    }
}

fn suppress_echo_on_with(
    fd: libc::c_int,
    background_ctty: impl FnOnce(libc::c_int) -> bool,
) -> io::Result<EchoGuard> {
    if background_ctty(fd) {
        return Err(io::Error::other(
            "cannot suppress terminal echo in a background process group",
        ));
    }
    // SAFETY: a zeroed `termios` is a valid buffer for `tcgetattr` to fill.
    let mut term: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `term` is a valid out-pointer.
    if unsafe { libc::tcgetattr(fd, &mut term) } != 0 {
        return Ok(EchoGuard { fd, original: None });
    }
    let original = term;
    term.c_lflag &= !libc::ECHO;
    term.c_lflag |= libc::ECHONL;
    // SAFETY: `term` holds attributes `tcgetattr` just returned for `fd`.
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &term) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(EchoGuard {
        fd,
        original: Some(original),
    })
}

fn suppress_echo_on(fd: libc::c_int) -> io::Result<EchoGuard> {
    suppress_echo_on_with(fd, is_background_ctty)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Pty {
        master: libc::c_int,
        slave: libc::c_int,
    }

    impl Drop for Pty {
        fn drop(&mut self) {
            // SAFETY: both descriptors came from `openpty` and are closed once.
            unsafe {
                libc::close(self.slave);
                libc::close(self.master);
            }
        }
    }

    fn open_pty() -> Pty {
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
        assert_eq!(rc, 0, "openpty: {}", io::Error::last_os_error());
        Pty { master, slave }
    }

    fn local_flags(fd: libc::c_int) -> libc::tcflag_t {
        // SAFETY: as in `suppress_echo_on`.
        let mut term: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(fd, &mut term) }, 0);
        term.c_lflag
    }

    #[test]
    fn echo_is_off_while_held_and_restored_on_drop() {
        let pty = open_pty();
        let before = local_flags(pty.slave);
        assert_ne!(before & libc::ECHO, 0, "a new pty echoes");
        let guard = suppress_echo_on(pty.slave).unwrap();
        let held = local_flags(pty.slave);
        assert_eq!(held & libc::ECHO, 0);
        assert_ne!(held & libc::ECHONL, 0);
        assert_ne!(held & libc::ICANON, 0, "line editing stays on");
        assert_ne!(held & libc::ISIG, 0, "Ctrl+C stays a signal");
        drop(guard);
        assert_eq!(local_flags(pty.slave), before);
    }

    #[test]
    fn echo_is_restored_when_a_panic_unwinds_past_the_guard() {
        let pty = open_pty();
        let before = local_flags(pty.slave);
        let slave = pty.slave;
        let unwound = std::panic::catch_unwind(move || {
            let _guard = suppress_echo_on(slave).unwrap();
            panic!("password prompt interrupted");
        });
        assert!(unwound.is_err());
        assert_eq!(local_flags(pty.slave), before);
    }

    #[test]
    fn a_non_terminal_gets_an_inert_guard() {
        let file = kernal_api::platform::fs::temporary_file().unwrap();
        let guard = suppress_echo_on(file.as_raw_fd()).unwrap();
        assert!(guard.original.is_none());
        flush_input_on(file.as_raw_fd());
    }

    #[test]
    fn background_pgrp_detection_matches_posix_rules() {
        assert!(!is_background_pgrp(-1, 42));
        assert!(!is_background_pgrp(0, 42));
        assert!(!is_background_pgrp(42, 42));
        assert!(is_background_pgrp(99, 42));
    }

    #[test]
    fn background_ctty_refuses_suppress_echo_without_modifying_pty() {
        let pty = open_pty();
        let before = local_flags(pty.slave);
        let err = suppress_echo_on_with(pty.slave, |_| true)
            .err()
            .expect("background process group must refuse echo suppression");
        assert!(
            err.to_string().contains("background process group"),
            "{err}"
        );
        assert_eq!(local_flags(pty.slave), before);
    }

    #[test]
    fn background_ctty_skips_restore_on_drop() {
        let pty = open_pty();
        let mut guard = suppress_echo_on(pty.slave).unwrap();
        assert_eq!(local_flags(pty.slave) & libc::ECHO, 0);
        guard.restore_with(|_| true);
        assert_eq!(
            local_flags(pty.slave) & libc::ECHO,
            0,
            "background restore must skip tcsetattr to avoid SIGTTOU"
        );
        assert!(guard.original.is_none());
    }

    /// #3039: uncommitted bytes typed into a watch-only terminal before a
    /// prompt (e.g. `sudo` without Enter) must not prepend to `y\r` and turn
    /// it into `"sudoy\n"`.
    #[test]
    fn flush_input_discards_uncommitted_bytes_before_a_prompt() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::fd::FromRawFd;

        let pty = open_pty();
        // SAFETY: `dup` yields an owned fd closed by `File` on drop.
        let reader_fd = unsafe { libc::dup(pty.slave) };
        assert!(reader_fd >= 0);
        // SAFETY: `reader_fd` is a fresh owned fd from `dup`.
        let reader_file = unsafe { std::fs::File::from_raw_fd(reader_fd) };
        let reader = std::thread::spawn(move || {
            let mut line = String::new();
            BufReader::new(reader_file).read_line(&mut line).unwrap();
            line
        });

        // SAFETY: `dup` yields an owned fd closed by `File` on drop.
        let writer_fd = unsafe { libc::dup(pty.master) };
        assert!(writer_fd >= 0);
        // SAFETY: `writer_fd` is a fresh owned fd from `dup`.
        let mut master = unsafe { std::fs::File::from_raw_fd(writer_fd) };

        std::thread::sleep(std::time::Duration::from_millis(30));
        master.write_all(b"sudo").unwrap();
        master.flush().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));

        flush_input_on(pty.slave);
        std::thread::sleep(std::time::Duration::from_millis(20));

        master.write_all(b"y\r").unwrap();
        master.flush().unwrap();

        let line = reader.join().unwrap();
        assert_eq!(line, "y\n");
    }
}
