//! The host boundary of `tap` (#1953, #3422): the only place there that
//! selects a host. `linux/`, `macos/`, and `windows/` expose the same items
//! with the same signatures, so neutral code never names a host.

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
