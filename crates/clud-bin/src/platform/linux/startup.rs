//! Linux half of `crate::startup`.

pub use super::super::unix::startup::*;

pub(in crate::platform) const SI_USER: libc::c_int = libc::SI_USER;
pub(in crate::platform) const SI_QUEUE: libc::c_int = libc::SI_QUEUE;
