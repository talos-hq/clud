//! macOS half of `crate::shim_telemetry`'s parent-process lookup.

/// Always `None` on macOS (no `/proc/<ppid>/comm`).
pub fn parent_name() -> Option<String> {
    None
}
