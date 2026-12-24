//! The `pty` category's host boundary (#1953): the only place in
//! `tests/integration/pty/` that selects a host. Host-only test modules
//! live in the concrete trees below.

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;

#[cfg(target_os = "windows")]
mod windows;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) use unix::bash_executable;
#[cfg(target_os = "windows")]
pub(super) use windows::bash_executable;
