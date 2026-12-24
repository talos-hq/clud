//! macOS half of `crate::startup`.

pub use super::super::unix::startup::*;

// `libc` defines these for Linux but not for Apple targets (`<sys/signal.h>`).
pub(in crate::platform) const SI_USER: libc::c_int = 0x10001;
pub(in crate::platform) const SI_QUEUE: libc::c_int = 0x10002;
