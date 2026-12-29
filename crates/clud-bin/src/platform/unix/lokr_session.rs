//! Unix half of the lokr session channel (#3121 section 5.3): a private
//! `socketpair(AF_UNIX, SOCK_STREAM)` whose child end lokr inherits as fd 3.
//! Framing and policy live in `secret_prompt::session`; this file only names
//! host APIs.

use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::Command; // running-process: command-builder
use std::time::Duration;

/// Whether this host can run a session at all.
pub const SUPPORTED: bool = true;

/// The descriptor lokr reads and writes (`--fd 3` is its default).
pub const CHILD_FD: i32 = 3;

/// clud's end of the channel.
pub type Channel = UnixStream;

/// The running lokr. Dropping it shuts the process group down.
pub type Child = running_process::SpawnedChild;

/// A connected pair; tests play lokr on the second end.
pub fn pair() -> io::Result<(Channel, Channel)> {
    UnixStream::pair()
}

/// Bound how long one read may block; `None` blocks.
pub fn set_read_timeout(channel: &Channel, timeout: Option<Duration>) -> io::Result<()> {
    channel.set_read_timeout(timeout)
}

/// Let the dialog take the foreground from this process (no-op on Unix).
pub fn allow_foreground(_pid: u32) {}

/// Start `argv` (lokr `request --session`) with the child end of a fresh
/// socketpair as its fd 3, and return clud's end.
///
/// running-process marks every descriptor above 2 close-on-exec in the child
/// after any caller hook runs, so fd 3 cannot be installed directly. The
/// child end goes in as stdin instead, and `/bin/sh` moves it to fd 3 and
/// points stdin at the null device before it execs lokr: nothing of the
/// protocol travels on stdio.
pub fn spawn(argv: &[String], env: Option<&[(String, String)]>) -> io::Result<(Child, Channel)> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| io::Error::other("empty lokr argv"))?;
    let (ours, theirs) = UnixStream::pair()?;
    let theirs = std::fs::File::from(OwnedFd::from(theirs));
    let mut command = Command::new("/bin/sh"); // running-process: command-builder
    command
        .arg("-c")
        .arg(format!("exec \"$0\" \"$@\" {CHILD_FD}<&0 0</dev/null"))
        .arg(program)
        .args(args);
    // reason: lokr is a long-lived secret-prompt session communicating exclusively over fd 3; suppressing stdout/stderr prevents leaking secret-adjacent diagnostics and avoids unread-pipe deadlocks
    #[cfg_attr(dylint_lib = "clud_dylints", allow(ban_swallowed_child_stdio))]
    let stdio = running_process::SpawnStdio {
        stdin: running_process::StdioSource::File(&theirs),
        stdout: running_process::StdioSource::Null,
        stderr: running_process::StdioSource::Null,
        drain_timeout: None,
        show_console: false,
    };
    let child = match env {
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
    // The child holds its own copy now; ours would keep EOF from arriving.
    drop(theirs);
    Ok((child, ours))
}
