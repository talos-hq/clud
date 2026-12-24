//! Linux half of the `clud sudo` session cache (#3108): peer credential
//! lookup via `SO_PEERCRED` and suspend-aware `CLOCK_BOOTTIME`.

use std::io;
use std::os::fd::AsRawFd;

pub use super::super::unix::sudo_cache::*;

pub(in crate::platform) const SUSPEND_AWARE_CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;

pub(in crate::platform) fn peer_uid(stream: &Stream) -> io::Result<libc::uid_t> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::ucred>())
        .map_err(|_| io::Error::other("ucred size"))?;
    // SAFETY: cred and len are valid for writes of the sizes passed.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::addr_of_mut!(cred).cast(),
            &mut len,
        )
    };
    if rc == 0 {
        Ok(cred.uid)
    } else {
        Err(io::Error::last_os_error())
    }
}
