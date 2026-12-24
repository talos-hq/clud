//! Linux half of `crate::rm_tool`: `/proc/self/mountinfo` rejection and
//! tmpfs/ramfs detection.

use std::path::Path;

pub use super::super::unix::rm_tool::*;

pub fn reject_mounts(target: &Path) -> Result<(), String> {
    let Ok(mounts) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return Ok(());
    };
    for line in mounts.lines() {
        let Some(field) = line.split_whitespace().nth(4) else {
            continue;
        };
        let mount = field
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\");
        if Path::new(&mount).starts_with(target) {
            return Err(format!("contains the mount point {mount}"));
        }
    }
    Ok(())
}

/// Whether `path` is on tmpfs or ramfs (#1659).
pub fn is_ram_backed(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    const TMPFS_MAGIC: i64 = 0x0102_1994;
    const RAMFS_MAGIC: i64 = 0x8584_58f6;
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: an all-zero statfs is a valid value for this plain C struct.
    let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is NUL-terminated and `buf` is a writable statfs that
    // outlives the call.
    if unsafe { libc::statfs(c.as_ptr(), &mut buf) } != 0 {
        return false;
    }
    #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
    let kind = buf.f_type as i64;
    kind == TMPFS_MAGIC || kind == RAMFS_MAGIC
}

#[cfg(test)]
mod tests {
    use super::is_ram_backed;
    use std::path::Path;

    #[test]
    fn ram_backing_is_detected_from_the_filesystem_type() {
        // /proc is procfs, never tmpfs; a missing path is not RAM-backed.
        assert!(!is_ram_backed(Path::new("/proc")));
        assert!(!is_ram_backed(Path::new("/definitely/not/here")));
    }
}
