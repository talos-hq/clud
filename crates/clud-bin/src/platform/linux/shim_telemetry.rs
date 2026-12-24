//! Linux half of `crate::shim_telemetry`'s parent-process lookup.

/// The parent's process name from Linux `/proc/<ppid>/comm`.
pub fn parent_name() -> Option<String> {
    let ppid = std::os::unix::process::parent_id();
    std::fs::read_to_string(format!("/proc/{ppid}/comm"))
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
}
