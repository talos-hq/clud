//! The `reaper` category's host boundary (#1953, #3422): the only place in
//! `tests/integration/reaper/` that selects a host. Host-only test modules
//! live in the concrete trees below.

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "windows")]
mod windows;
