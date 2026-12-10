//! Windows half of `crate::platform::sudo_cache`: not supported, because
//! `clud sudo` itself is Unix-only (Windows elevates through UAC, #2823).

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const SUPPORTED: bool = false;

pub type Stream = std::fs::File;
pub type Listener = ();
pub type StdioFds = ();

fn unsupported<T>() -> io::Result<T> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the sudo session cache is Unix-only",
    ))
}

pub fn spawn_leader(_argv: &[String]) -> io::Result<()> {
    unsupported()
}

pub fn socket_dir() -> io::Result<PathBuf> {
    unsupported()
}

pub fn bind(_path: &Path) -> io::Result<Listener> {
    unsupported()
}

pub fn connect(_path: &Path) -> io::Result<Stream> {
    unsupported()
}

pub fn accept(_listener: &Listener, _timeout: Duration) -> io::Result<Option<Stream>> {
    unsupported()
}

pub fn same_user(_stream: &Stream) -> bool {
    false
}

pub fn send_stdio(_stream: &Stream) -> io::Result<()> {
    unsupported()
}

pub fn recv_stdio(_stream: &Stream) -> io::Result<StdioFds> {
    unsupported()
}

pub struct Redirected;

/// Mirrors the Unix guard, which restores stdio on drop.
impl Drop for Redirected {
    fn drop(&mut self) {}
}

pub fn redirect_stdio(_fds: &StdioFds) -> io::Result<Redirected> {
    unsupported()
}

/// No grants on Windows yet (#3121 section 6.2); a process-local clock.
pub fn suspend_aware_now() -> Duration {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed()
}

/// The Windows policy file is not read yet.
pub fn root_owned(_path: &Path) -> bool {
    false
}

pub fn local_clock(_time: std::time::SystemTime) -> Option<(i64, u8, u8)> {
    None
}

pub fn write_private(_path: &Path, _bytes: &[u8]) -> io::Result<()> {
    unsupported()
}
