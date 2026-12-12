//! Windows half of the lokr session channel: not wired yet. lokr accepts two
//! inherited pipe handles there (`--fd R,W`), but `clud sudo` is Unix-only
//! (#3121 section 6.2), so callers keep the earlier request path.

use std::io;
use std::time::Duration;

pub const SUPPORTED: bool = false;

pub const CHILD_FD: i32 = 3;

pub type Channel = std::fs::File;

pub type Child = running_process::SpawnedChild;

fn unsupported<T>() -> io::Result<T> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the lokr session channel is not wired on Windows yet",
    ))
}

pub fn pair() -> io::Result<(Channel, Channel)> {
    unsupported()
}

pub fn set_read_timeout(_channel: &Channel, _timeout: Option<Duration>) -> io::Result<()> {
    unsupported()
}

pub fn spawn(_argv: &[String]) -> io::Result<(Child, Channel)> {
    unsupported()
}
