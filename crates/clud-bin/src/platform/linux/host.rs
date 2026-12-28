//! Compile-time facts about the Linux host, as constants neutral code can branch on.

pub use super::super::unix::host::{host_arch, missing_x86_features, HostArch, HostOs};

pub const WINDOWS: bool = false;
pub const UNIX: bool = true;
pub const LINUX: bool = true;
pub const MACOS: bool = false;
pub const AARCH64: bool = cfg!(target_arch = "aarch64");

/// Compile-time host operating system.
#[must_use]
pub const fn host_os() -> HostOs {
    HostOs::Linux
}

/// Open file descriptors of this process (#3206).
pub fn open_fd_count() -> Option<usize> {
    std::fs::read_dir("/proc/self/fd").ok().map(Iterator::count)
}

/// Running macOS product version (always `None` on Linux; #3529).
pub fn macos_version() -> Option<(u32, u32, u32)> {
    None
}
