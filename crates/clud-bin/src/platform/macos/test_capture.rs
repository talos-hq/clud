//! macOS privacy checks and pipe handle conversion for test capture.

use std::fs::File;
use std::io;
use std::path::Path;

pub use super::super::unix::test_capture::{pipe_writer_file, read_pipe};

/// Refuse macOS roots until extended ACLs are verified.
pub fn verify_root(_root: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "macOS private artifact ACLs are unavailable",
    ))
}

/// Refuse macOS files until extended ACLs are verified.
pub fn verify_file(_file: &File) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "macOS private artifact ACLs are unavailable",
    ))
}

#[cfg(test)]
mod macos_tests {
    #[test]
    fn private_capture_fails_closed_before_spawn() {
        let root = kernal_api::platform::fs::TemporaryDirectory::new().expect("temporary root");
        let error = super::verify_root(root.path()).expect_err("ACL verification is unavailable");
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    }
}
