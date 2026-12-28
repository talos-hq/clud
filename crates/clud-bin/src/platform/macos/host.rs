//! Compile-time facts about the macOS host, as constants neutral code can branch on.

pub use super::super::unix::host::{missing_x86_features, stdin_tty_name};

pub const WINDOWS: bool = false;
pub const UNIX: bool = true;
pub const LINUX: bool = false;
pub const MACOS: bool = true;
pub const AARCH64: bool = cfg!(target_arch = "aarch64");

/// Open file descriptors of this process (#3206), or `None` where there is no
/// cheap view of them (macOS).
pub fn open_fd_count() -> Option<usize> {
    None
}
