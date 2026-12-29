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

/// Compile-time host operating system, exported through `platform::host`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostOs {
    Linux,
    MacOs,
    Windows,
}

impl HostOs {
    /// Rust `std::env::consts::OS` spelling (`"linux"`, `"macos"`, `"windows"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::MacOs => "macos",
            Self::Windows => "windows",
        }
    }

    /// Parse a host OS string (`"linux"`, `"macos"` / `"darwin"`, `"windows"`).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "linux" => Some(Self::Linux),
            "macos" | "darwin" => Some(Self::MacOs),
            "windows" => Some(Self::Windows),
            _ => None,
        }
    }
}

impl std::fmt::Display for HostOs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Compile-time host CPU architecture, exported through `platform::host`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostArch {
    X86_64,
    Aarch64,
    Other(&'static str),
}

impl HostArch {
    /// Rust `std::env::consts::ARCH` spelling (`"x86_64"`, `"aarch64"`, etc.).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
            Self::Other(other) => other,
        }
    }
}

impl std::fmt::Display for HostArch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Compile-time host CPU architecture, centralized once at the platform root
/// and re-exported by `platform::unix::host` and `platform::windows::host`.
#[must_use]
pub const fn host_arch() -> HostArch {
    #[cfg(target_arch = "x86_64")]
    {
        HostArch::X86_64
    }
    #[cfg(target_arch = "aarch64")]
    {
        HostArch::Aarch64
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        HostArch::Other(std::env::consts::ARCH)
    }
}

/// Validated Windows named-pipe leaf name that assembles `\\.\pipe\<name>`
/// once, rejecting empty names, pre-prefixed `\\.\pipe\` paths, NUL bytes, and
/// path separators (`\` or `/`) (#3553).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsPipeName(String);

impl WindowsPipeName {
    /// Validate a bare Windows named-pipe leaf name.
    pub fn parse(raw: &str) -> std::io::Result<Self> {
        if raw.is_empty()
            || raw.starts_with(r"\\.\pipe\")
            || raw.contains('\\')
            || raw.contains('/')
            || raw.contains('\0')
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid Windows named pipe name: {raw:?}"),
            ));
        }
        Ok(Self(raw.to_owned()))
    }

    /// Canonical `\\.\pipe\<name>` device path.
    #[must_use]
    pub fn pipe_path(&self) -> String {
        format!(r"\\.\pipe\{}", self.0)
    }

    /// Validated leaf name without the `\\.\pipe\` prefix.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod host_and_pipe_tests {
    use super::*;

    #[test]
    fn windows_pipe_name_validates_and_formats_once() {
        let valid = WindowsPipeName::parse("clud-sudo-1234").expect("valid leaf name");
        assert_eq!(valid.as_str(), "clud-sudo-1234");
        assert_eq!(valid.pipe_path(), r"\\.\pipe\clud-sudo-1234");

        for bad in [
            "",
            r"\\.\pipe\clud-sudo-1234",
            r"sub\pipe",
            "sub/pipe",
            "nul\0byte",
        ] {
            assert!(
                WindowsPipeName::parse(bad).is_err(),
                "{bad:?} must be rejected"
            );
        }
    }
}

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
