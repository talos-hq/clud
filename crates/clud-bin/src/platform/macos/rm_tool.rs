//! macOS half of `crate::rm_tool`.

use std::path::Path;

pub use super::super::unix::rm_tool::*;

pub fn reject_mounts(_: &Path) -> Result<(), String> {
    Ok(())
}

/// Whether `path` is on tmpfs or ramfs (#1659); false on macOS.
pub fn is_ram_backed(_: &Path) -> bool {
    false
}
