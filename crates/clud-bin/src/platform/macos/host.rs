//! Compile-time facts about the macOS host, as constants neutral code can branch on.

pub use super::super::unix::host::{host_arch, missing_x86_features, HostArch, HostOs};

pub const WINDOWS: bool = false;
pub const UNIX: bool = true;
pub const LINUX: bool = false;
pub const MACOS: bool = true;
pub const AARCH64: bool = cfg!(target_arch = "aarch64");

/// Compile-time host operating system.
#[must_use]
pub const fn host_os() -> HostOs {
    HostOs::MacOs
}

/// Open file descriptors of this process (#3206), or `None` where there is no
/// cheap view of them (macOS).
pub fn open_fd_count() -> Option<usize> {
    None
}

/// Running macOS product version `(major, minor, patch)` read via
/// `sysctlbyname("kern.osproductversion")` (#3529), or `None` if unavailable.
pub fn macos_version() -> Option<(u32, u32, u32)> {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: `kern.osproductversion` is a NUL-terminated C string literal,
    // `buf` is writable for `len` bytes, and `newp` is null (read-only query).
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return None;
    }
    let slice = &buf[..len.min(buf.len())];
    let text = std::str::from_utf8(slice).ok()?;
    crate::macho_compat::parse_os_version(text)
}
