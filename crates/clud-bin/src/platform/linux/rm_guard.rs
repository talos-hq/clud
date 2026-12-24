//! Linux half of `crate::rm_guard`: mount points are found from
//! `/proc/self/mountinfo` with device-number boundary fallback.

use std::path::{Path, PathBuf};

use super::super::unix::rm_guard::{device_boundary, device_boundary_within};

pub fn is_mount_point(path: &Path) -> bool {
    if std::fs::read_to_string("/proc/self/mountinfo")
        .is_ok_and(|contents| mountinfo_has_path(path, &contents))
    {
        return true;
    }
    device_boundary(path)
}

fn mountinfo_has_path(path: &Path, contents: &str) -> bool {
    contents
        .lines()
        .filter_map(mountinfo_path)
        .any(|mounted| mounted == path)
}

fn mountinfo_has_descendant(path: &Path, contents: &str) -> bool {
    contents
        .lines()
        .filter_map(mountinfo_path)
        .any(|mounted| mounted != path && mounted.starts_with(path))
}

fn mountinfo_path(line: &str) -> Option<PathBuf> {
    let encoded = line.split_whitespace().nth(4)?;
    let decoded = encoded
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\");
    Some(PathBuf::from(decoded))
}

pub fn contains_nested_mount(path: &Path) -> Result<bool, String> {
    match std::fs::read_to_string("/proc/self/mountinfo") {
        Ok(contents) => Ok(mountinfo_has_descendant(path, &contents)),
        Err(_) => device_boundary_within(path),
    }
}

#[cfg(test)]
mod tests {
    use super::{mountinfo_has_descendant, mountinfo_has_path};
    use std::path::Path;

    #[test]
    fn bind_mount_on_same_device_is_still_a_mount_point() {
        let mountinfo = "36 25 8:1 /source /tmp/fixture/inner rw - ext4 /dev/sda1 rw\n";
        assert!(mountinfo_has_path(
            Path::new("/tmp/fixture/inner"),
            mountinfo
        ));
        assert!(!mountinfo_has_path(Path::new("/tmp/fixture"), mountinfo));
    }

    #[test]
    fn a_recursive_parent_detects_same_device_nested_bind_mounts() {
        let mountinfo = "36 25 8:1 /source /tmp/fixture/inner rw - ext4 /dev/sda1 rw\n";
        assert!(mountinfo_has_descendant(
            Path::new("/tmp/fixture"),
            mountinfo
        ));
        assert!(!mountinfo_has_descendant(
            Path::new("/tmp/fixture/inner"),
            mountinfo
        ));
        assert!(!mountinfo_has_descendant(
            Path::new("/tmp/other"),
            mountinfo
        ));
    }
}
