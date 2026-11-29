//! Windows half of `crate::fs_private`: owner-only files get the protected
//! DACL that `codex_auth` uses for credentials.

use std::fs::OpenOptions;
use std::io;
use std::path::Path;

/// Windows has no creation mode bits; the DACL is applied after opening.
pub fn owner_only_mode(_options: &mut OpenOptions) {}

/// Give `path` the owner-only protected DACL.
pub fn protect_owner_only(path: &Path) -> io::Result<()> {
    crate::codex_auth::protect_windows_credential_file(path).map_err(io::Error::other)
}

/// Rename `from` to `to`, failing with `AlreadyExists` instead of replacing:
/// `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING`, as tempfile's
/// `persist_noclobber` did.
pub fn rename_noclobber(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    };
    let (from, to) = (wide(from), wide(to));
    // SAFETY: both arguments are valid NUL-terminated UTF-16 paths.
    if unsafe { winapi::um::winbase::MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
