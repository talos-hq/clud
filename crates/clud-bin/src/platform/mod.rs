//! The host-platform boundary (#1953, #3422).
//!
//! This file is the only place clud selects a host. `linux/`, `macos/`, and
//! `windows/` each implement the same per-area modules (`platform::subprocess`,
//! `platform::host`, ...) with identical public signatures, so code outside
//! this directory calls one neutral API and never names a host. Shared
//! OS-neutral POSIX helpers live under `unix/` (re-exported by `linux/` and
//! `macos/` with no inline `target_os` branching). Where a concept exists on
//! one host only, the other trees supply a stub: an uninhabited type, a no-op,
//! or an `Unsupported` error.
//!
//! The `enforce_platform_boundary` Dylint lint denies host `cfg` keys and
//! native API crates (`libc`, `windows_sys`, ...) everywhere else, with no
//! baseline and no allowlist. Because it runs before cfg expansion, the
//! Linux Dylint run checks the Windows and macOS code too.

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::*;
