//! Gaps on top of `kernal_api::platform::fs::TemporaryFile`: publishing
//! without overwriting, and names that need a fixed extension.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use kernal_api::platform::fs::TemporaryFile;

/// Publish `file` at `dest` only if nothing is there yet, failing with
/// `AlreadyExists` otherwise. A single no-replace rename, so readers see the
/// complete file or nothing and the published file never has a second link.
pub(crate) fn persist_noclobber(file: TemporaryFile, dest: &Path) -> io::Result<()> {
    // `keep` closes the handle (Windows cannot rename it otherwise) and
    // clears the temporary attribute; cleanup on failure is ours from here.
    let path = file.keep()?;
    crate::platform::fs_private::rename_noclobber(&path, dest).inspect_err(|_| {
        let _ = std::fs::remove_file(&path);
    })
}

/// Create `<dir>/<prefix><random><suffix>` exclusively and keep it: the
/// caller owns the returned path and its removal. The random stem is reserved
/// by a live [`TemporaryFile`] while the suffixed name is created new, so it
/// never overwrites an existing file.
pub(crate) fn create_kept_with_suffix(
    dir: &Path,
    prefix: &str,
    suffix: &str,
) -> io::Result<(File, PathBuf)> {
    let reserved = TemporaryFile::in_directory(dir, prefix)?;
    let mut name = reserved.path().as_os_str().to_owned();
    name.push(suffix);
    let path = PathBuf::from(name);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    // 0600 on Unix, like tempfile; Windows has no creation mode bits.
    crate::platform::fs_private::owner_only_mode(&mut options);
    let file = options.open(&path)?;
    let _ = reserved.close();
    Ok((file, path))
}

/// A [`create_kept_with_suffix`] file that is removed on drop.
#[derive(Debug)]
pub(crate) struct SuffixedTemporaryFile {
    file: File,
    path: TemporaryPath,
}

impl SuffixedTemporaryFile {
    pub(crate) fn in_directory(dir: &Path, prefix: &str, suffix: &str) -> io::Result<Self> {
        let (file, path) = create_kept_with_suffix(dir, prefix, suffix)?;
        Ok(Self {
            file,
            path: TemporaryPath(path),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn as_file(&self) -> &File {
        &self.file
    }

    pub(crate) fn as_file_mut(&mut self) -> &mut File {
        &mut self.file
    }

    /// Close the handle (so the file can be executed or renamed on Windows)
    /// while keeping removal-on-drop for the path.
    pub(crate) fn into_temp_path(self) -> TemporaryPath {
        self.path
    }
}

/// A path removed on drop, best-effort; renaming it away first is fine.
#[derive(Debug)]
pub(crate) struct TemporaryPath(PathBuf);

impl std::ops::Deref for TemporaryPath {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TemporaryPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl io::Write for SuffixedTemporaryFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn suffixed_file_is_removed_on_drop_and_noclobber_refuses_existing() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let mut file = SuffixedTemporaryFile::in_directory(dir.path(), "t-", ".json").unwrap();
        file.write_all(b"{}").unwrap();
        let path = file.path().to_path_buf();
        assert!(path.to_string_lossy().ends_with(".json"));
        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
        drop(file);
        assert!(!path.exists());

        let dest = dir.path().join("dest");
        let mut first = TemporaryFile::in_directory(dir.path(), "a-").unwrap();
        first.write_all(b"one").unwrap();
        persist_noclobber(first, &dest).unwrap();
        let second = TemporaryFile::in_directory(dir.path(), "b-").unwrap();
        let error = persist_noclobber(second, &dest).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&dest).unwrap(), b"one");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
