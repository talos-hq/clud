//! The host boundary of `mock-agent`'s integration tests (#1953): the only place there that selects a
//! host. `unix/` and `windows/` expose the same items with the same
//! signatures, so neutral code never names a host.

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use unix::*;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::*;
