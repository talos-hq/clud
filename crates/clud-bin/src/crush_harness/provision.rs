//! Find or lazily install Charm's Crush (`crush`).
//!
//! clud's managed copy lives under `<home>/.clud/harnesses/crush/<version>-<sha16>/`.
//! Locating it is one `is_file` check: the archive digest is verified once, at
//! install time, and the verified tree is published with a single rename, so a
//! launch never hashes the ~100 MB binary.
//!
//! Only the pinned release URL may start a download; redirects may stay on
//! GitHub's release asset CDN. Nothing here runs at test time over the network:
//! [`install_with_fetch`] takes the fetch as a parameter.

use std::io::Read;
use std::path::{Path, PathBuf};

use super::pin::{self, Artifact};
use crate::computer_use::provision::install_bytes;

/// The product name used in every error and the staging prefix.
const PRODUCT: &str = "crush";

/// Why the pinned Crush could not be installed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CrushInstallError {
    #[error(
        "Crush {} has no clud-managed build for this host; install it yourself with `npm install -g @charmland/crush` and put `crush` on PATH",
        pin::VERSION
    )]
    UnsupportedHost,
    #[error("invalid crush download URL")]
    InvalidUrl,
    #[error("unapproved crush download URL")]
    UnapprovedUrl,
    #[error("crush download failed: {0}")]
    Request(String),
    #[error("crush redirect has no Location")]
    RedirectWithoutLocation,
    #[error("too many crush release redirects")]
    TooManyRedirects,
    #[error("crush download returned HTTP {0}")]
    Status(u16),
    #[error("read crush download: {0}")]
    Read(String),
    /// The archive failed verification, unpacking or publication.
    #[error("{0}")]
    Archive(String),
}

/// The directory holding one pinned Crush tree.
pub fn install_dir(home: &Path, artifact: &Artifact) -> PathBuf {
    let prefix: String = artifact.sha256.chars().take(16).collect();
    home.join(".clud")
        .join("harnesses")
        .join(PRODUCT)
        .join(format!("{}-{prefix}", pin::VERSION))
}

/// The managed Crush executable for this host, when it is already installed.
/// `None` on an unsupported host or when the file is absent. Never hashes.
pub fn managed_executable(home: &Path) -> Option<PathBuf> {
    let artifact = pin::for_host()?;
    let path = install_dir(home, artifact).join(artifact.binary);
    path.is_file().then_some(path)
}

/// Ensure the pinned Crush is installed under `home` and return its path.
/// Downloads the archive only when it is absent; prints one line first.
pub fn install(home: &Path) -> Result<PathBuf, CrushInstallError> {
    let artifact = pin::for_host().ok_or(CrushInstallError::UnsupportedHost)?;
    if let Some(path) = managed_executable(home) {
        return Ok(path);
    }
    eprintln!(
        "[clud] Crush {} is not installed; downloading {} MB from github.com/charmbracelet/crush",
        pin::VERSION,
        artifact.size / 1_000_000
    );
    install_with_fetch(home, artifact, download)
}

/// Verify `fetch`'s bytes against `artifact` and publish them. Skips the fetch
/// when the managed copy is already in place.
pub fn install_with_fetch(
    home: &Path,
    artifact: &Artifact,
    fetch: impl FnOnce(&Artifact) -> Result<Vec<u8>, CrushInstallError>,
) -> Result<PathBuf, CrushInstallError> {
    let dir = install_dir(home, artifact);
    if let Some(path) = managed_executable_at(&dir, artifact) {
        return Ok(path);
    }
    let bytes = fetch(artifact)?;
    // A concurrent first launch may have published while this one downloaded.
    // Its tree is verified before the rename, so reuse it: `install_bytes`
    // would delete a directory another process may already be executing.
    if let Some(path) = managed_executable_at(&dir, artifact) {
        return Ok(path);
    }
    install_bytes(
        &dir,
        &bytes,
        artifact.size,
        artifact.sha256,
        artifact.kind,
        artifact.binary,
        PRODUCT,
    )
    .map_err(CrushInstallError::Archive)
}

fn managed_executable_at(dir: &Path, artifact: &Artifact) -> Option<PathBuf> {
    let path = dir.join(artifact.binary);
    path.is_file().then_some(path)
}

/// Only the pinned release URL may start a download; a redirect may go there
/// again or to GitHub's release asset CDN, over https, without credentials,
/// port or fragment.
pub fn validate_location(
    value: &str,
    artifact: &Artifact,
    initial: bool,
) -> Result<(), CrushInstallError> {
    let parsed = url::Url::parse(value).map_err(|_| CrushInstallError::InvalidUrl)?;
    let clean = parsed.scheme() == "https"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.port().is_none()
        && parsed.fragment().is_none();
    let pinned = value == artifact.url();
    let cdn = matches!(
        parsed.host_str(),
        Some("release-assets.githubusercontent.com" | "objects.githubusercontent.com")
    );
    let allowed = if initial { pinned } else { pinned || cdn };
    if clean && allowed {
        Ok(())
    } else {
        Err(CrushInstallError::UnapprovedUrl)
    }
}

fn download(artifact: &Artifact) -> Result<Vec<u8>, CrushInstallError> {
    // No total deadline: only a stall ends a slow download (DD-246).
    let agent = crate::install_stall::agent(0);
    let mut location = artifact.url();
    validate_location(&location, artifact, true)?;
    for _ in 0..5 {
        let response = match agent.get(&location).call() {
            Ok(value) | Err(crate::http_client::Error::Status(_, value)) => value,
            Err(error) => return Err(CrushInstallError::Request(error.to_string())),
        };
        if (300..400).contains(&response.status()) {
            let next = response
                .header("Location")
                .ok_or(CrushInstallError::RedirectWithoutLocation)?;
            validate_location(next, artifact, false)?;
            location = next.to_owned();
            continue;
        }
        if response.status() != 200 {
            return Err(CrushInstallError::Status(response.status()));
        }
        let mut bytes = Vec::new();
        crate::install_stall::StallReader::new(response.into_reader(), &location)
            .show_progress("crush download", Some(artifact.size))
            .take(artifact.size + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| CrushInstallError::Read(error.to_string()))?;
        return Ok(bytes);
    }
    Err(CrushInstallError::TooManyRedirects)
}
