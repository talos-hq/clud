//! macOS half of `crate::rm_guard`: mount points are detected from
//! device-number boundaries.

use std::path::Path;

use super::super::unix::rm_guard::{device_boundary, device_boundary_within};

pub fn is_mount_point(path: &Path) -> bool {
    device_boundary(path)
}

pub fn contains_nested_mount(path: &Path) -> Result<bool, String> {
    device_boundary_within(path)
}
