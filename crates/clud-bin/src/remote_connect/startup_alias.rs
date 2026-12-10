//! Immediate startup `clud` (`clud.exe`) aliasing for `clud-remote` launches.
//!
//! When a visitor downloads and opens `clud-remote.exe` (or `clud-remote`,
//! `clud-remote (1).exe`, `zach-help-me.exe`), `clud` is not installed on
//! `PATH` and `std::env::current_exe()` carries the download-alias filename.
//!
//! To ensure `clud` is found immediately on startup:
//! 1. Best-effort drop/hardlink `clud` (`clud.exe`) right beside
//!    `clud-remote(.exe)` via `[Hardlink, Copy]` so any shell or user working in
//!    that folder (e.g. `Downloads`) finds `clud` immediately.
//! 2. Stage a private session-owned bin directory (`clud-remote-bin-*`)
//!    containing `clud` (`clud.exe`) via `[Hardlink, Copy]` — **never** a
//!    symlink, because on Linux `/proc/self/exe` resolves symlinks back to
//!    `clud-remote`, which would break `CLUD_EXE`, MCP servers, and hooks with
//!    `clud-remote: unexpected argument`.
//! 3. Prepend the staged bin directory to `PATH` and set `CLUD_EXE` in the
//!    running process immediately on startup (before threads spawn) and in
//!    every remote shell environment.

use std::path::{Path, PathBuf};

use crate::alias_link::{self, Method};

/// Hardlink first (instant, zero disk cost on same volume), copy fallback.
/// Symlinks are deliberately excluded so `std::env::current_exe()` inside
/// spawned `clud` processes never resolves back to `clud-remote`.
const ALIAS_ORDER: [Method; 2] = [Method::Hardlink, Method::Copy];

/// Env var exported alongside `PATH` so hooks, MCP servers, and child shells
/// resolve the staged `clud` executable even if a subshell rewrites `PATH`.
pub(super) const CLUD_EXE_ENV: &str = "CLUD_EXE";

/// Session-scoped handle keeping the staged `clud` alias directory alive.
pub(super) struct StartupCludAlias {
    dir: PathBuf,
    /// RAII guard for a private temporary bin directory, cleaned up on exit.
    _temp_dir: Option<kernal_api::platform::fs::TemporaryDirectory>,
}

impl StartupCludAlias {
    /// Materialize a `clud` (`clud.exe`) alias for the running executable.
    pub(super) fn for_current_exe() -> Option<Self> {
        let exe = std::env::current_exe().ok()?;
        Self::materialize_for(&exe)
    }

    /// Materialize a `clud` (`clud.exe`) alias for `exe` using `[Hardlink, Copy]`.
    pub(super) fn materialize_for(exe: &Path) -> Option<Self> {
        let resolved = resolve_exe_path(exe);
        if is_clud_binary_name(&resolved) {
            return Some(Self {
                dir: resolved.parent()?.to_path_buf(),
                _temp_dir: None,
            });
        }

        let clud_name = crate::shim_registry::file_name("clud");
        // Drop `clud(.exe)` right beside `clud-remote(.exe)` (best-effort when
        // the download directory is writable) so local/sibling lookups find it
        // immediately.
        let sibling_dir = resolved.parent().and_then(|parent| {
            let target = parent.join(&clud_name);
            install_non_symlink_alias(&resolved, &target)
                .ok()
                .map(|_| parent.to_path_buf())
        });

        // Stage a private `clud`-only directory for `PATH` so arbitrary
        // executables in `Downloads` are never exposed on `PATH`.
        if let Some(temp_dir) = stage_private_dir(&resolved, &clud_name) {
            let dir = temp_dir.path().to_path_buf();
            return Some(Self {
                dir,
                _temp_dir: Some(temp_dir),
            });
        }

        // Fall back to the sibling directory only if `clud(.exe)` was actually
        // materialized there; never expose an un-aliased `Downloads` folder.
        sibling_dir.map(|dir| Self {
            dir,
            _temp_dir: None,
        })
    }

    /// Directory containing `clud` (`clud.exe`).
    pub(super) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Full path to the materialized `clud` (`clud.exe`) executable.
    pub(super) fn clud_exe(&self) -> PathBuf {
        self.dir.join(crate::shim_registry::file_name("clud"))
    }

    /// True when this alias owns a private temporary directory.
    #[cfg(test)]
    pub(super) fn uses_temp_dir(&self) -> bool {
        self._temp_dir.is_some()
    }

    /// Update the current process's `PATH` and `CLUD_EXE` immediately on
    /// startup, before background threads are spawned.
    pub(super) fn activate_in_current_process(&self) {
        let mut env: Vec<(String, String)> = std::env::vars().collect();
        apply_to_env(&mut env, &self.dir);
        let path_entry = env
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(crate::shim_session::PATH_ENV_VAR));
        let clud_exe = self.clud_exe();
        // Safety: invoked single-threaded at `clud-remote` startup before
        // `stdin_lines` / `SessionSize` / socket threads exist.
        unsafe {
            if let Some((key, value)) = path_entry {
                std::env::set_var(key, value);
            }
            std::env::set_var(CLUD_EXE_ENV, &clud_exe);
        }
    }
}

/// Apply `clud_dir` to an environment list: prepend `clud_dir` first on `PATH`
/// and set `CLUD_EXE` to `<clud_dir>/clud(.exe)`.
pub(super) fn apply_to_env(env: &mut Vec<(String, String)>, clud_dir: &Path) {
    crate::shim_session::prepend_to_path(env, clud_dir);
    let clud_exe = clud_dir.join(crate::shim_registry::file_name("clud"));
    crate::shim_session::set_env(env, CLUD_EXE_ENV, &clud_exe.to_string_lossy());
}

/// Resolve the `clud` executable for spawning a child `clud` process (such as
/// `clud connect`'s proxy agent), preferring a valid `CLUD_EXE` alias over a
/// download-alias `current_exe()`.
pub(super) fn resolve_clud_executable() -> Result<PathBuf, String> {
    if let Some(candidate) = std::env::var_os(CLUD_EXE_ENV)
        .map(PathBuf::from)
        .filter(|path| path.is_file() && is_clud_binary_name(path))
    {
        return Ok(candidate);
    }
    let exe = std::env::current_exe().map_err(|_| "cannot locate clud".to_string())?;
    if is_clud_binary_name(&exe) {
        return Ok(exe);
    }
    if let Some(sibling) = exe
        .parent()
        .map(|parent| parent.join(crate::shim_registry::file_name("clud")))
        .filter(|path| path.is_file())
    {
        return Ok(sibling);
    }
    Ok(exe)
}

/// True when `exe`'s file name is already `clud` (`clud.exe` on Windows).
pub(super) fn is_clud_binary_name(exe: &Path) -> bool {
    let expected = crate::shim_registry::file_name("clud");
    let Some(name) = exe.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if crate::platform::host::WINDOWS {
        name.eq_ignore_ascii_case(&expected)
    } else {
        name == expected
    }
}

fn resolve_exe_path(exe: &Path) -> PathBuf {
    if crate::platform::host::WINDOWS {
        exe.to_path_buf()
    } else {
        crate::path_norm::canonicalize_plain(exe).unwrap_or_else(|_| exe.to_path_buf())
    }
}

fn install_non_symlink_alias(source: &Path, target: &Path) -> std::io::Result<alias_link::Placed> {
    if std::fs::symlink_metadata(target)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
    {
        let _ = std::fs::remove_file(target);
    }
    alias_link::install_alias_with(source, target, &ALIAS_ORDER)
}

fn stage_private_dir(
    source: &Path,
    clud_name: &str,
) -> Option<kernal_api::platform::fs::TemporaryDirectory> {
    let mut parents = vec![std::env::temp_dir()];
    if let Some(home) = crate::home::user_home() {
        let fallback = home.join(".clud").join("tmp");
        if std::fs::create_dir_all(&fallback).is_ok() {
            parents.push(fallback);
        }
    }
    for base in parents {
        let Ok(dir) =
            kernal_api::platform::fs::TemporaryDirectory::in_directory(&base, "clud-remote-bin-")
        else {
            continue;
        };
        let target = dir.path().join(clud_name);
        if install_non_symlink_alias(source, &target).is_ok() {
            return Some(dir);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_alias_drops_sibling_and_stages_non_symlink_private_dir() {
        let downloads = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let suffix = std::env::consts::EXE_SUFFIX;
        let clud_name = crate::shim_registry::file_name("clud");

        for name in ["clud-remote", "clud-remote (1)", "zach-help-me"] {
            let folder = downloads.path().join(name);
            std::fs::create_dir_all(&folder).unwrap();
            let alias_bin = folder.join(format!("{name}{suffix}"));
            std::fs::write(&alias_bin, b"fake clud binary").unwrap();

            let staged = StartupCludAlias::materialize_for(&alias_bin).unwrap();
            assert_ne!(
                staged.dir(),
                folder.as_path(),
                "{name}: PATH dir must stay private instead of exposing Downloads"
            );

            // Private staged clud must exist and never be a symlink.
            let private_clud = staged.clud_exe();
            assert!(private_clud.is_file(), "{}", private_clud.display());
            assert!(
                !std::fs::symlink_metadata(&private_clud)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "private clud alias must not be a symlink"
            );
            assert_eq!(std::fs::read(&private_clud).unwrap(), b"fake clud binary");

            // Sibling clud(.exe) must also be dropped right next to clud-remote(.exe).
            let sibling_clud = folder.join(&clud_name);
            assert!(
                sibling_clud.is_file(),
                "{name}: missing sibling clud at {}",
                sibling_clud.display()
            );
            assert!(
                !std::fs::symlink_metadata(&sibling_clud)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "sibling clud alias must not be a symlink"
            );
            assert_eq!(std::fs::read(&sibling_clud).unwrap(), b"fake clud binary");
        }
    }

    #[test]
    fn normal_clud_binary_uses_its_own_directory_without_temp_dir() {
        let bin_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let clud = bin_dir.path().join(crate::shim_registry::file_name("clud"));
        std::fs::write(&clud, b"normal clud").unwrap();

        let staged = StartupCludAlias::materialize_for(&clud).unwrap();
        assert!(staged._temp_dir.is_none());
        assert_eq!(
            crate::path_norm::canonicalize_plain(staged.dir())
                .unwrap_or_else(|_| staged.dir().to_path_buf()),
            crate::path_norm::canonicalize_plain(bin_dir.path())
                .unwrap_or_else(|_| bin_dir.path().to_path_buf())
        );
    }

    #[test]
    fn apply_to_env_prepends_path_and_sets_clud_exe() {
        let dir = Path::new("/tmp/clud-remote-bin-test");
        let mut env = vec![("PATH".into(), "/usr/bin".into())];
        apply_to_env(&mut env, dir);
        let path = env
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert!(path.starts_with("/tmp/clud-remote-bin-test"), "{path}");
        let clud_exe = env
            .iter()
            .find(|(k, _)| k == CLUD_EXE_ENV)
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert_eq!(
            PathBuf::from(clud_exe),
            dir.join(crate::shim_registry::file_name("clud"))
        );
    }
}
