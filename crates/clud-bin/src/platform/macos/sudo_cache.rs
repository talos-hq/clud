//! macOS half of the `clud sudo` session cache (#3108): peer credential
//! lookup via `getpeereid` and suspend-aware `CLOCK_MONOTONIC`.

use std::io;
use std::os::fd::AsRawFd;

pub use super::super::unix::sudo_cache::*;

pub(in crate::platform) const SUSPEND_AWARE_CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;

pub(in crate::platform) fn peer_uid(stream: &Stream) -> io::Result<libc::uid_t> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: uid and gid are valid out-pointers.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == 0 {
        Ok(uid)
    } else {
        Err(io::Error::last_os_error())
    }
}
