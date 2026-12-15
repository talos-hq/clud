//! Unix half of `crate::platform::sudo_broker`: not used. Unix elevates
//! through sudo and its ticket (`sudo_cache`), not a broker process; these
//! stubs keep the neutral API identical on both hosts.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const SUPPORTED: bool = false;

fn unsupported<T>() -> io::Result<T> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the elevation broker is Windows-only",
    ))
}

pub fn is_elevated() -> bool {
    false
}

pub fn elevates_as_other_account() -> bool {
    false
}

pub fn user_sid() -> io::Result<String> {
    unsupported()
}

#[derive(Debug, PartialEq, Eq)]
pub enum Elevation {
    Started,
    Declined,
    Refused(String),
}

pub fn start(_exe: &Path, _args: &[String], _elevate: bool) -> Elevation {
    Elevation::Refused("the elevation broker is Windows-only".into())
}

pub fn join_command_line(args: &[String]) -> String {
    args.join(" ")
}

pub struct Listener;

pub fn listen(_name: &str, _client_sid: &str) -> io::Result<Listener> {
    unsupported()
}

pub fn accept(_listener: &Listener, _timeout: Duration) -> io::Result<Option<File>> {
    unsupported()
}

pub fn connect(_name: &str) -> io::Result<File> {
    unsupported()
}

pub fn client_pid(_stream: &File) -> Option<u32> {
    None
}

pub fn server_pid(_stream: &File) -> Option<u32> {
    None
}

pub fn process_image(_pid: u32) -> Option<PathBuf> {
    None
}

pub fn is_descendant(_pid: u32, _ancestor: u32) -> bool {
    false
}

pub fn log_event(_message: &str) {}
