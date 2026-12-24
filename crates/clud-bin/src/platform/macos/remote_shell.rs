//! macOS half of `crate::platform::remote_shell`: hardened-runtime no-op for
//! `deny_inspection` and `LOCAL_PEERPID` peer PID verification.

use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

pub use super::super::unix::remote_shell::*;

/// On macOS the signed release binary's hardened runtime refuses debuggers.
pub(in crate::platform) fn deny_inspection() {}

pub(in crate::platform) fn peer_pid(stream: &UnixStream) -> io::Result<libc::pid_t> {
    let mut pid: libc::pid_t = 0;
    let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::pid_t>())
        .map_err(|_| io::Error::other("pid size"))?;
    // SAFETY: `pid` and `len` are valid out-pointers sized for LOCAL_PEERPID.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            std::ptr::addr_of_mut!(pid).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}
