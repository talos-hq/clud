//! Linux half of `crate::platform::remote_shell`: non-dumpable process
//! hardening (`PR_SET_DUMPABLE`) and `SO_PEERCRED` peer PID verification.

use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

pub use super::super::unix::remote_shell::*;

/// The same-uid operator must not read the password out of this process:
/// non-dumpable blocks ptrace and `/proc/<pid>/{mem,environ}`.
pub(in crate::platform) fn deny_inspection() {
    // SAFETY: PR_SET_DUMPABLE takes plain integer arguments.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
}

pub(in crate::platform) fn peer_pid(stream: &UnixStream) -> io::Result<libc::pid_t> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::ucred>())
        .map_err(|_| io::Error::other("ucred size"))?;
    // SAFETY: `cred` and `len` are valid out-pointers sized for SO_PEERCRED.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::addr_of_mut!(cred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred.pid)
}

#[cfg(test)]
#[path = "remote_shell_tests.rs"]
mod tests;
