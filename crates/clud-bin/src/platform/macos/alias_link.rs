//! macOS half of `crate::alias_link`: POSIX symlinks, dev/inode identity, and
//! APFS `clonefile` CoW reflinks.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub use super::super::unix::alias_link::{same_file, symlink};

extern "C" {
    fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32) -> libc::c_int;
}

/// Attempt an APFS CoW `clonefile` from `source` to `staging`.
pub fn try_reflink(source: &Path, staging: &Path) -> io::Result<()> {
    let src = CString::new(source.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL in source path"))?;
    let dst = CString::new(staging.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL in staging path"))?;
    // SAFETY: `src` and `dst` are valid NUL-terminated C strings.
    let rc = unsafe { clonefile(src.as_ptr(), dst.as_ptr(), 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
