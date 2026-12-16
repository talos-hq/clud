//! Protected desktop-service recognition is unavailable on this host.

#[derive(Debug, Clone, Default)]
pub struct ScanContext;

impl ScanContext {
    pub fn capture() -> Self {
        Self
    }

    pub fn ptrace_scope_restricted(&self) -> bool {
        false
    }

    pub fn is_own_ancestor(&self, _pid: u32) -> bool {
        false
    }

    pub fn is_foreign_namespace(&self, _pid: u32) -> bool {
        false
    }
}

pub fn verified_desktop_service(_pid: u32) -> bool {
    false
}

pub fn task_has_exited(_pid: u32) -> bool {
    false
}

/// Hard-link count of a regular file (#3200). std's `number_of_links` is
/// unstable, so ask `GetFileInformationByHandle` through a zero-access,
/// no-follow handle (the same open std uses for metadata). `None` when the
/// file cannot be opened; callers then keep its mtime.
pub fn hard_link_count(path: &std::path::Path, _meta: &std::fs::Metadata) -> Option<u64> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    // SAFETY: an all-zero BY_HANDLE_FILE_INFORMATION is a valid value of
    // plain integers and FILETIMEs.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is open for the duration of the call and `info` is a
    // valid, writable out-pointer.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
    (ok != 0).then_some(u64::from(info.nNumberOfLinks))
}
