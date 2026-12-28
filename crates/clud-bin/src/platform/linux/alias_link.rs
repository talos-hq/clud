//! Linux half of `crate::alias_link`: POSIX symlinks, dev/inode identity, and
//! `FICLONE` CoW reflinks.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

pub use super::super::unix::alias_link::{same_file, symlink};

/// Linux `FICLONE` ioctl (`_IOW(0x94, 9, int)`): zero-copy CoW clone on
/// btrfs, XFS, and tmpfs/overlayfs filesystems that support reflinks.
const FICLONE: libc::Ioctl = 0x4004_9409;

/// Attempt a zero-copy CoW reflink from `source` to a new `staging` file.
/// Removes any partial staging file on error so the caller can fall back to
/// `std::fs::copy`.
pub fn try_reflink(source: &Path, staging: &Path) -> io::Result<()> {
    let src = File::open(source)?;
    let dst = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(staging)?;
    // SAFETY: `dst` and `src` are valid open file descriptors for the duration
    // of the ioctl, and `FICLONE` takes `src_fd` by value as `c_int`.
    let rc = unsafe { libc::ioctl(dst.as_raw_fd(), FICLONE, src.as_raw_fd()) };
    if rc == 0 {
        Ok(())
    } else {
        let error = io::Error::last_os_error();
        drop(dst);
        let _ = std::fs::remove_file(staging);
        Err(error)
    }
}
