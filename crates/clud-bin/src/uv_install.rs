//! Installs the pinned `uv` under `~/.clud/state/uv/<version>/` when the host
//! has none (#3701).
//!
//! A native `clud` runs its MCP bridge from a venv that `uv` builds (DD-250),
//! so a machine without `uv` had no `mcp__clud__*` tools until its user
//! installed `uv` by hand. The release archive is pinned by SHA-256, only its
//! `uv` executable is kept, and that executable must run here before it is
//! published where [`shim_uv::discover_uv`] looks.

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use kernal_api::hash::Sha256Hasher;

use crate::platform::host;
use crate::shim_uv::{self, PINNED_UV_VERSION};

/// Largest archive accepted; the pinned ones are far smaller.
const MAX_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;

/// How long a failed install is remembered, so a host that cannot reach
/// GitHub does not wait for the connect timeout on every launch.
const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);
const FAILED_MARKER: &str = ".install-failed";

/// Why the managed `uv` could not be installed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
enum UvInstallError {
    #[error("cannot download {url}: {reason}")]
    Download { url: String, reason: String },
    #[error("SHA-256 mismatch for {url}: expected {expected}, got {actual}")]
    Digest {
        url: String,
        expected: &'static str,
        actual: String,
    },
    #[error("unusable uv archive: {0}")]
    Archive(String),
    #[error("cannot {attempted_step}: {reason}")]
    File {
        attempted_step: String,
        reason: String,
    },
    #[error("the downloaded uv does not run on this host: {0}")]
    DoesNotRun(String),
}

/// A `map_err` for a failed file operation described by `attempted_step`.
fn file_error<E: std::fmt::Display>(attempted_step: String) -> impl FnOnce(E) -> UvInstallError {
    move |reason| UvInstallError::File {
        attempted_step,
        reason: reason.to_string(),
    }
}

fn archive_error(reason: impl std::fmt::Display) -> UvInstallError {
    UvInstallError::Archive(reason.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UvArchive {
    target: &'static str,
    sha256: &'static str,
}

impl UvArchive {
    fn is_zip(self) -> bool {
        self.target.contains("windows")
    }

    fn url(self) -> String {
        let ext = if self.is_zip() { "zip" } else { "tar.gz" };
        format!(
            "https://github.com/astral-sh/uv/releases/download/{PINNED_UV_VERSION}/uv-{}.{ext}",
            self.target
        )
    }
}

/// The digests are those of the [`PINNED_UV_VERSION`] release. Linux uses the
/// static musl build, which runs whatever the host's glibc.
fn archive_for(os: host::HostOs, aarch64: bool) -> UvArchive {
    use host::HostOs::{Linux, MacOs, Windows};
    let (target, sha256) = match (os, aarch64) {
        (Linux, false) => (
            "x86_64-unknown-linux-musl",
            "faea6f7a44be208b108a0356a889cad02491e558920276c8622cf8c9d2caca08",
        ),
        (Linux, true) => (
            "aarch64-unknown-linux-musl",
            "b2e6fd5c9810c7a510850c23d53b673c46c38cbdf88c20c20a4e2f2fcc6c699c",
        ),
        (MacOs, false) => (
            "x86_64-apple-darwin",
            "07fdb9ee2c47f75a690aa112499a47795d16f4d4c6003e1fb039d129a7f75f45",
        ),
        (MacOs, true) => (
            "aarch64-apple-darwin",
            "9f29a3f22aff771cb5695eb5e3f77e359177e6d09ea0278b0aa3928ec6b63fb1",
        ),
        (Windows, false) => (
            "x86_64-pc-windows-msvc",
            "4599e5fcab7f4eb1c1524c2ead0a95f825971b5d32015cdc22477193b4b7e27f",
        ),
        (Windows, true) => (
            "aarch64-pc-windows-msvc",
            "8499027486706f43a068b484e8ff22cc2eafe84d9207da46de848832544ff404",
        ),
    };
    UvArchive { target, sha256 }
}

/// The managed `uv`, installed on first use. A failure is reported once and
/// remembered for the process and for [`RETRY_AFTER`]; the caller goes on
/// without `uv`.
pub(crate) fn ensure(state_root: &Path) -> Option<PathBuf> {
    // Unit tests must never download or run a real `uv`.
    if cfg!(test) {
        return None;
    }
    static RESULT: OnceLock<Option<PathBuf>> = OnceLock::new();
    RESULT
        .get_or_init(|| {
            let archive = archive_for(host::host_os(), host::AARCH64);
            match install(state_root, archive, download, runs) {
                Ok(uv) => uv,
                Err(error) => {
                    eprintln!("[clud] installing uv {PINNED_UV_VERSION} failed: {error}");
                    None
                }
            }
        })
        .clone()
}

/// `Ok(None)` means a recent failure is still being remembered.
fn install(
    state_root: &Path,
    archive: UvArchive,
    fetch: impl FnOnce(&str) -> Result<Vec<u8>, UvInstallError>,
    verify: impl FnOnce(&Path) -> Result<(), UvInstallError>,
) -> Result<Option<PathBuf>, UvInstallError> {
    let uv = shim_uv::managed_uv_path(state_root);
    let dir = uv.parent().unwrap_or(state_root);
    let _lock = shim_uv::acquire_install_lock(dir)
        .map_err(file_error(format!("lock {}", dir.display())))?;
    if uv.is_file() {
        return Ok(Some(uv)); // another launch installed it while we waited
    }
    let marker = dir.join(FAILED_MARKER);
    if failed_recently(&marker) {
        return Ok(None);
    }
    match fetch_and_publish(&uv, dir, archive, fetch, verify) {
        Ok(()) => {
            let _ = std::fs::remove_file(&marker);
            Ok(Some(uv))
        }
        Err(error) => {
            let _ = crate::fs_private::write_private_atomic(&marker, error.to_string().as_bytes());
            Err(error)
        }
    }
}

fn failed_recently(marker: &Path) -> bool {
    std::fs::metadata(marker)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.elapsed().ok())
        .is_some_and(|age| age < RETRY_AFTER)
}

fn fetch_and_publish(
    uv: &Path,
    dir: &Path,
    archive: UvArchive,
    fetch: impl FnOnce(&str) -> Result<Vec<u8>, UvInstallError>,
    verify: impl FnOnce(&Path) -> Result<(), UvInstallError>,
) -> Result<(), UvInstallError> {
    let url = archive.url();
    let bytes = fetch(&url)?;
    let mut hasher = Sha256Hasher::new();
    hasher.update(&bytes);
    let actual = format!("{:x}", hasher.finalize());
    if actual != archive.sha256 {
        return Err(UvInstallError::Digest {
            url,
            expected: archive.sha256,
            actual,
        });
    }
    let name = uv.file_name().unwrap_or_default();
    let binary = if archive.is_zip() {
        uv_from_zip(&bytes, name)?
    } else {
        uv_from_tar_gz(&bytes, name)?
    };
    // Staged beside the destination: `discover_uv` in another process only
    // ever sees a complete, executable file.
    let stage = kernal_api::platform::fs::TemporaryDirectory::in_directory(dir, ".uv-")
        .map_err(file_error("create a staging directory".into()))?;
    let staged = stage.path().join(name);
    std::fs::write(&staged, binary).map_err(file_error(format!("write {}", staged.display())))?;
    crate::platform::self_install::make_executable(&staged)
        .map_err(file_error("make uv executable".into()))?;
    verify(&staged)?;
    std::fs::rename(&staged, uv).map_err(file_error(format!("publish {}", uv.display())))
}

fn uv_from_tar_gz(bytes: &[u8], name: &std::ffi::OsStr) -> Result<Vec<u8>, UvInstallError> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
    let entries = archive.entries().map_err(archive_error)?;
    for entry in entries {
        let mut entry = entry.map_err(archive_error)?;
        let found = entry.header().entry_type().is_file()
            && entry
                .path()
                .is_ok_and(|path| path.file_name() == Some(name));
        if found {
            let mut out = Vec::new();
            entry.read_to_end(&mut out).map_err(archive_error)?;
            return Ok(out);
        }
    }
    Err(archive_error("no uv executable in it"))
}

fn uv_from_zip(bytes: &[u8], name: &std::ffi::OsStr) -> Result<Vec<u8>, UvInstallError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(archive_error)?;
    let name = name.to_string_lossy();
    let mut file = archive
        .by_name(&name)
        .map_err(|error| archive_error(format!("no {name} in it: {error}")))?;
    let mut out = Vec::new();
    file.read_to_end(&mut out).map_err(archive_error)?;
    Ok(out)
}

fn download(url: &str) -> Result<Vec<u8>, UvInstallError> {
    eprintln!("[clud] installing uv {PINNED_UV_VERSION} for the clud MCP bridge (one time)...");
    let failed = |reason: String| UvInstallError::Download {
        url: url.to_string(),
        reason,
    };
    let response = crate::install_stall::agent(5)
        .get(url)
        .call()
        .map_err(|error| failed(error.to_string()))?;
    let total = response
        .header("Content-Length")
        .and_then(|value| value.parse().ok());
    let mut bytes = Vec::new();
    crate::install_stall::StallReader::new(response.into_reader(), url)
        .show_progress("uv download", total)
        .take(MAX_ARCHIVE_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|error| failed(error.to_string()))?;
    Ok(bytes)
}

/// The executable starts on this host (e.g. the macOS release is new enough).
fn runs(uv: &Path) -> Result<(), UvInstallError> {
    let argv = vec![uv.to_string_lossy().into_owned(), "--version".into()];
    match crate::loop_spec::run_capture(argv, uv.parent()).map_err(UvInstallError::DoesNotRun)? {
        (0, _) => Ok(()),
        (code, output) => Err(UvInstallError::DoesNotRun(format!(
            "`uv --version` exited with {code}: {output}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;
    use std::io::Write;

    fn sha256(bytes: &[u8]) -> &'static str {
        let mut hasher = Sha256Hasher::new();
        hasher.update(bytes);
        Box::leak(format!("{:x}", hasher.finalize()).into_boxed_str())
    }

    fn uv_name() -> String {
        let uv = shim_uv::managed_uv_path(Path::new("/s"));
        uv.file_name().unwrap().to_string_lossy().into_owned()
    }

    fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for (path, body) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o755);
            tar.append_data(&mut header, path, *body).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    fn tar_fixture() -> (UvArchive, Vec<u8>) {
        let uv = format!("uv-test/{}", uv_name());
        let bytes = tar_gz(&[("uv-test/uvx", b"no"), (&uv, b"the uv binary")]);
        let archive = UvArchive {
            target: "test",
            sha256: sha256(&bytes),
        };
        (archive, bytes)
    }

    #[test]
    fn a_verified_archive_is_published_where_discovery_looks() {
        let state = TemporaryDirectory::new().unwrap();
        let (archive, bytes) = tar_fixture();
        assert_eq!(shim_uv::discover_uv("", state.path()), None);
        let uv = install(state.path(), archive, |_| Ok(bytes), |_| Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!(std::fs::read(&uv).unwrap(), b"the uv binary");
        assert_eq!(shim_uv::discover_uv("", state.path()), Some(uv.clone()));
        let again = install(
            state.path(),
            archive,
            |_| panic!("an installed uv is reused"),
            |_| Ok(()),
        );
        assert_eq!(again, Ok(Some(uv)));
    }

    #[test]
    fn a_digest_mismatch_installs_nothing() {
        let state = TemporaryDirectory::new().unwrap();
        let (archive, _) = tar_fixture();
        let error = install(
            state.path(),
            archive,
            |_| Ok(b"tampered".to_vec()),
            |_| panic!("an unverified binary must never run"),
        )
        .unwrap_err();
        assert!(matches!(error, UvInstallError::Digest { .. }), "{error}");
        assert_eq!(shim_uv::discover_uv("", state.path()), None);
    }

    #[test]
    fn a_uv_that_does_not_run_here_is_not_published() {
        let state = TemporaryDirectory::new().unwrap();
        let (archive, bytes) = tar_fixture();
        let broken = UvInstallError::DoesNotRun("too old".into());
        let result = install(
            state.path(),
            archive,
            |_| Ok(bytes),
            |_| Err(broken.clone()),
        );
        assert_eq!(result, Err(broken));
        assert_eq!(shim_uv::discover_uv("", state.path()), None);
    }

    #[test]
    fn a_recent_failure_is_not_retried() {
        let state = TemporaryDirectory::new().unwrap();
        let (archive, _) = tar_fixture();
        let offline = UvInstallError::Download {
            url: archive.url(),
            reason: "offline".into(),
        };
        let first = install(state.path(), archive, |_| Err(offline.clone()), |_| Ok(()));
        assert_eq!(first, Err(offline));
        let again = install(
            state.path(),
            archive,
            |_| panic!("retried too soon"),
            |_| Ok(()),
        );
        assert_eq!(again, Ok(None));
    }

    #[test]
    fn the_zip_layout_is_unpacked() {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        for (name, body) in [("uvx.exe", &b"no"[..]), ("uv.exe", b"the uv binary")] {
            zip.start_file(name, options).unwrap();
            zip.write_all(body).unwrap();
        }
        let bytes = zip.finish().unwrap().into_inner();
        let uv = uv_from_zip(&bytes, std::ffi::OsStr::new("uv.exe")).unwrap();
        assert_eq!(uv, b"the uv binary");
        assert!(uv_from_zip(&bytes, std::ffi::OsStr::new("other")).is_err());
    }

    #[test]
    fn every_host_has_its_own_pinned_archive() {
        use host::HostOs::{Linux, MacOs, Windows};
        let all: Vec<UvArchive> = [Linux, MacOs, Windows]
            .into_iter()
            .flat_map(|os| [archive_for(os, false), archive_for(os, true)])
            .collect();
        let digests: std::collections::HashSet<_> = all.iter().map(|a| a.sha256).collect();
        assert_eq!(digests.len(), all.len());
        assert!(all.iter().all(|a| a.sha256.len() == 64));
        assert!(archive_for(Windows, false).url().ends_with("msvc.zip"));
        assert!(archive_for(MacOs, true).url().ends_with("darwin.tar.gz"));
    }
}
