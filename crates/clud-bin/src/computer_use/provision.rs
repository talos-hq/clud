//! Find or lazily install Talos HQ Computer Use (`cua-driver`).
//!
//! Resolution order, first match wins:
//!
//! 1. `CLUD_CUA_DRIVER` names an executable: used as-is, externally owned.
//! 2. clud's managed copy under `~/.clud/libexec/cua-driver/<version>-<sha>/`
//!    (recorded in `~/.clud/state/computer-use/active.json` or matching the
//!    compiled-in baseline pin), re-verified against the digest recorded when
//!    it was unpacked.
//!
//! Another product's copy (for example one Hermes installed) is never
//! reused: only setup and install may read Hermes' tree or environment
//! (`setup_command::hermes`, #2609), and this runs on the MCP serve path.
//!
//! Otherwise [`ensure`] resolves the host archive lazily from the published
//! `zackees/manifest.json` v1 Catalog (falling back to the compiled-in baseline
//! metadata if the catalog cannot be reached), downloads it, verifies its size
//! and SHA-256 before unpacking anything, and publishes the unpacked tree with
//! one rename so concurrent first uses converge.

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use kernal_api::hash::Sha256Hasher as Sha256;

use super::catalog::{self, ResolvedArtifact};
use super::pin::{self, ArchiveKind, Artifact};

/// Explicit driver override; an absolute path to an executable.
pub const OVERRIDE_ENV: &str = "CLUD_CUA_DRIVER";
/// Records the archive digest and the unpacked binary's digest.
const MARKER: &str = ".clud-pin";
/// The product name used in this module's error messages.
const PRODUCT: &str = "cua-driver";

/// Where a resolved driver came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Override,
    Managed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Driver {
    pub path: PathBuf,
    pub source: Source,
}

/// The provisioning decision, before any download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Ready(Driver),
    /// The override names no executable file; never silently replaced.
    BadOverride(PathBuf),
    Missing,
}

/// Persisted pointer to the latest verified managed driver installed via
/// `manifest.json` (shared between `clud computer-use` and the bundled `uv`
/// helper script `computer_use/ensure.py`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ActiveRecord {
    pub version: String,
    pub target: String,
    pub sha256: String,
    pub binary: String,
}

/// The inputs to a resolution, so tests can supply every one.
pub struct Inputs<'a> {
    pub home: &'a Path,
    pub override_path: Option<PathBuf>,
    pub artifact: &'a Artifact,
}

impl Inputs<'_> {
    pub fn managed_dir(&self) -> PathBuf {
        managed_dir(self.home, self.artifact)
    }
}

pub fn active_state_path(home: &Path) -> PathBuf {
    home.join(".clud")
        .join("state")
        .join("computer-use")
        .join("active.json")
}

pub fn managed_dir_for(home: &Path, version: &str, sha256: &str) -> PathBuf {
    let prefix: String = sha256.chars().take(16).collect();
    home.join(".clud")
        .join("libexec")
        .join("cua-driver")
        .join(format!("{version}-{prefix}"))
}

pub fn managed_dir(home: &Path, artifact: &Artifact) -> PathBuf {
    managed_dir_for(home, pin::VERSION, artifact.sha256)
}

/// Reads the process environment for the override.
pub fn host_inputs<'a>(home: &'a Path, artifact: &'a Artifact) -> Inputs<'a> {
    let override_path = std::env::var_os(OVERRIDE_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    Inputs {
        home,
        override_path,
        artifact,
    }
}

pub fn read_active_record(home: &Path) -> Option<ActiveRecord> {
    let text = std::fs::read_to_string(active_state_path(home)).ok()?;
    let record: ActiveRecord = serde_json::from_str(&text).ok()?;
    let valid_sha = record.sha256.len() == 64
        && record
            .sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let safe_version = !record.version.is_empty()
        && !record.version.contains('/')
        && !record.version.contains('\\')
        && !record.version.contains("..");
    let safe_binary = !record.binary.is_empty() && !record.binary.contains("..");
    (valid_sha && safe_version && safe_binary).then_some(record)
}

fn write_active_record(home: &Path, artifact: &ResolvedArtifact) -> Result<(), String> {
    let path = active_state_path(home);
    if let Some(parent) = path.parent() {
        crate::platform::self_install::create_install_dir(parent)?;
    }
    let record = ActiveRecord {
        version: artifact.version.clone(),
        target: artifact.target.clone(),
        sha256: artifact.sha256.clone(),
        binary: artifact.binary.clone(),
    };
    let payload = serde_json::to_string_pretty(&record)
        .map_err(|error| format!("serialize computer-use active state: {error}"))?;
    std::fs::write(&path, format!("{payload}\n"))
        .map_err(|error| format!("write {}: {error}", path.display()))
}

pub fn resolve(inputs: &Inputs<'_>) -> Resolution {
    if let Some(path) = &inputs.override_path {
        return if path.is_file() {
            Resolution::Ready(Driver {
                path: path.clone(),
                source: Source::Override,
            })
        } else {
            Resolution::BadOverride(path.clone())
        };
    }
    if let Some(record) = read_active_record(inputs.home) {
        if record.target == inputs.artifact.target {
            let dir = managed_dir_for(inputs.home, &record.version, &record.sha256);
            if let Some(path) = verified_managed_spec(&dir, &record.sha256, &record.binary) {
                return Resolution::Ready(Driver {
                    path,
                    source: Source::Managed,
                });
            }
        }
    }
    if let Some(path) = verified_managed(&inputs.managed_dir(), inputs.artifact) {
        return Resolution::Ready(Driver {
            path,
            source: Source::Managed,
        });
    }
    Resolution::Missing
}

/// Resolves the driver, lazily installing from the published `manifest.json`
/// catalog (or the baseline pin if offline) when missing.
pub fn ensure(inputs: &Inputs<'_>) -> Result<Driver, String> {
    ensure_reporting(inputs, None)
}

/// [`ensure`], also handing each download progress line to `report` (the
/// lazy MCP front turns them into MCP progress notifications).
pub fn ensure_reporting(
    inputs: &Inputs<'_>,
    report: Option<crate::install_stall::Sink>,
) -> Result<Driver, String> {
    match resolve(inputs) {
        Resolution::Ready(driver) => Ok(driver),
        Resolution::BadOverride(path) => Err(format!(
            "{OVERRIDE_ENV}={} is not an executable file; fix or unset it",
            path.display()
        )),
        Resolution::Missing => {
            let resolved = resolve_catalog_or_baseline(inputs.artifact);
            let path = install_resolved(inputs.home, &resolved, |artifact| {
                download_reporting(artifact, report)
            })?;
            Ok(Driver {
                path,
                source: Source::Managed,
            })
        }
    }
}

/// Provisions the latest stable driver advertised by `manifest.json` (falling
/// back to the compiled-in baseline if the catalog cannot be fetched).
pub fn install_latest(inputs: &Inputs<'_>) -> Result<(Driver, String), String> {
    if let Some(path) = &inputs.override_path {
        return if path.is_file() {
            Ok((
                Driver {
                    path: path.clone(),
                    source: Source::Override,
                },
                pin::VERSION.to_string(),
            ))
        } else {
            Err(format!(
                "{OVERRIDE_ENV}={} is not an executable file; fix or unset it",
                path.display()
            ))
        };
    }
    let resolved = resolve_catalog_or_baseline(inputs.artifact);
    let path = install_resolved(inputs.home, &resolved, download_resolved)?;
    Ok((
        Driver {
            path,
            source: Source::Managed,
        },
        resolved.version,
    ))
}

fn resolve_catalog_or_baseline(baseline: &Artifact) -> ResolvedArtifact {
    match catalog::fetch_for_host() {
        Ok(resolved) => resolved,
        Err(error) => {
            eprintln!(
                "[clud] computer use: manifest.json lookup failed ({error}); \
                 falling back to baseline {}",
                pin::VERSION
            );
            ResolvedArtifact::from(baseline)
        }
    }
}

pub fn ensure_with_fetch(
    inputs: &Inputs<'_>,
    fetch: impl FnOnce(&Artifact) -> Result<Vec<u8>, String>,
) -> Result<Driver, String> {
    match resolve(inputs) {
        Resolution::Ready(driver) => Ok(driver),
        Resolution::BadOverride(path) => Err(format!(
            "{OVERRIDE_ENV}={} is not an executable file; fix or unset it",
            path.display()
        )),
        Resolution::Missing => {
            let path = install(&inputs.managed_dir(), inputs.artifact, fetch)?;
            Ok(Driver {
                path,
                source: Source::Managed,
            })
        }
    }
}

fn file_sha256(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let digest = kernal_api::hash::sha256_reader(&mut file, u64::MAX).ok()?;
    Some(format!("{digest:x}"))
}

fn verified_managed_spec(dir: &Path, archive_sha256: &str, binary_rel: &str) -> Option<PathBuf> {
    let marker = std::fs::read_to_string(dir.join(MARKER)).ok()?;
    let mut lines = marker.lines();
    if lines.next()? != archive_sha256 {
        return None;
    }
    let binary_digest = lines.next()?;
    let binary = dir.join(binary_rel);
    (file_sha256(&binary)?.as_str() == binary_digest).then_some(binary)
}

/// The managed binary, when its marker names this pin and the binary still
/// hashes to the digest recorded at unpack time.
fn verified_managed(dir: &Path, artifact: &Artifact) -> Option<PathBuf> {
    verified_managed_spec(dir, artifact.sha256, artifact.binary)
}

/// Verifies `fetch`'s bytes against `artifact`, unpacks them into `dir`, and
/// publishes `active.json` atomically.
pub fn install_resolved(
    home: &Path,
    artifact: &ResolvedArtifact,
    fetch: impl FnOnce(&ResolvedArtifact) -> Result<Vec<u8>, String>,
) -> Result<PathBuf, String> {
    let dir = managed_dir_for(home, &artifact.version, &artifact.sha256);
    if let Some(path) = verified_managed_spec(&dir, &artifact.sha256, &artifact.binary) {
        let _ = write_active_record(home, artifact);
        return Ok(path);
    }
    let bytes = fetch(artifact)?;
    let path = install_bytes(
        &dir,
        &bytes,
        artifact.size,
        &artifact.sha256,
        artifact.kind,
        &artifact.binary,
        PRODUCT,
    )?;
    write_active_record(home, artifact)?;
    Ok(path)
}

/// Verifies `fetch`'s bytes against the pin, unpacks them and publishes the
/// tree at `dir`. A concurrent winner is accepted after the same verification.
pub fn install(
    dir: &Path,
    artifact: &Artifact,
    fetch: impl FnOnce(&Artifact) -> Result<Vec<u8>, String>,
) -> Result<PathBuf, String> {
    if let Some(path) = verified_managed(dir, artifact) {
        return Ok(path);
    }
    let bytes = fetch(artifact)?;
    install_bytes(
        dir,
        &bytes,
        artifact.size,
        artifact.sha256,
        artifact.kind,
        artifact.binary,
        PRODUCT,
    )
}

/// Unpacks and publishes a verified archive at `dir`. `product` names the
/// tool in every error and in the staging prefix (`.<product>-`), so the
/// helper serves any pinned archive; cua-driver passes `"cua-driver"`.
pub(crate) fn install_bytes(
    dir: &Path,
    bytes: &[u8],
    expected_size: u64,
    expected_sha256: &str,
    kind: ArchiveKind,
    binary_rel: &str,
    product: &str,
) -> Result<PathBuf, String> {
    if bytes.len() as u64 != expected_size {
        return Err(format!(
            "{product} archive is {} bytes, expected size is {}",
            bytes.len(),
            expected_size
        ));
    }
    if format!("{:x}", Sha256::digest(bytes)) != expected_sha256 {
        return Err(format!(
            "{product} archive digest mismatch; refusing to unpack it"
        ));
    }
    let parent = dir
        .parent()
        .ok_or(format!("{product} install dir has no parent"))?;
    crate::platform::self_install::create_install_dir(parent)?;
    if dir.exists() {
        std::fs::remove_dir_all(dir)
            .map_err(|error| format!("remove unverified {}: {error}", dir.display()))?;
    }
    let staging_prefix = format!(".{product}-");
    let stage = kernal_api::platform::fs::TemporaryDirectory::in_directory(parent, &staging_prefix)
        .map_err(|error| format!("create staging dir: {error}"))?;
    unpack(bytes, kind, stage.path(), product)?;
    let root = unpacked_root(stage.path(), binary_rel, product)?;
    let binary = root.join(binary_rel);
    crate::platform::self_install::make_executable(&binary)?;
    let digest = file_sha256(&binary).ok_or(format!("hash the unpacked {product}"))?;
    std::fs::write(root.join(MARKER), format!("{expected_sha256}\n{digest}\n"))
        .map_err(|error| format!("write {product} marker: {error}"))?;
    if let Err(error) = std::fs::rename(&root, dir) {
        return verified_managed_spec(dir, expected_sha256, binary_rel)
            .ok_or_else(|| format!("publish {product} at {}: {error}", dir.display()));
    }
    verified_managed_spec(dir, expected_sha256, binary_rel)
        .ok_or_else(|| format!("installed {product} failed verification"))
}

fn unpack(bytes: &[u8], kind: ArchiveKind, into: &Path, product: &str) -> Result<(), String> {
    match kind {
        ArchiveKind::TarGz => {
            let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
            archive.set_preserve_permissions(true);
            archive
                .unpack(into)
                .map_err(|error| format!("unpack {product} archive: {error}"))
        }
        ArchiveKind::Zip => zip::ZipArchive::new(Cursor::new(bytes))
            .and_then(|mut archive| archive.extract(into))
            .map_err(|error| format!("unpack {product} archive: {error}")),
    }
}

/// The directory holding the binary: the staging dir itself, or the single
/// top-level directory some archives wrap their contents in.
fn unpacked_root(stage: &Path, binary_rel: &str, product: &str) -> Result<PathBuf, String> {
    if stage.join(binary_rel).is_file() {
        return Ok(stage.to_path_buf());
    }
    let entries: Vec<PathBuf> = std::fs::read_dir(stage)
        .map_err(|error| error.to_string())?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    match entries.as_slice() {
        [only] if only.is_dir() && only.join(binary_rel).is_file() => Ok(only.clone()),
        _ => Err(format!("{product} archive has no {binary_rel} executable")),
    }
}

/// Only a release URL under `talos-hq/computer-use` for `version` may start a
/// download; redirects may stay on GitHub's release asset CDN.
pub fn validate_location_for_version(
    value: &str,
    version: &str,
    initial: bool,
) -> Result<(), String> {
    let parsed = url::Url::parse(value).map_err(|_| "invalid cua-driver download URL")?;
    let release = parsed.host_str() == Some("github.com")
        && parsed.path().starts_with(&format!(
            "/talos-hq/computer-use/releases/download/computer-use-v{version}/"
        ));
    let cdn = matches!(
        parsed.host_str(),
        Some("release-assets.githubusercontent.com" | "objects.githubusercontent.com")
    );
    let clean = parsed.scheme() == "https"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.port().is_none()
        && parsed.fragment().is_none();
    let allowed = if initial {
        release && parsed.query().is_none()
    } else {
        release || cdn
    };
    if clean && allowed {
        Ok(())
    } else {
        Err("unapproved cua-driver download URL".into())
    }
}

pub fn validate_location(value: &str, initial: bool) -> Result<(), String> {
    validate_location_for_version(value, pin::VERSION, initial)
}

fn download_resolved(artifact: &ResolvedArtifact) -> Result<Vec<u8>, String> {
    download_reporting(artifact, None)
}

fn download_reporting(
    artifact: &ResolvedArtifact,
    mut report: Option<crate::install_stall::Sink>,
) -> Result<Vec<u8>, String> {
    // No total deadline: only a stall ends a slow download (DD-246).
    let agent = crate::install_stall::agent(0);
    let mut location = artifact.url.clone();
    validate_location_for_version(&location, &artifact.version, true)?;
    for _ in 0..5 {
        let response = match agent.get(&location).call() {
            Ok(value) | Err(crate::http_client::Error::Status(_, value)) => value,
            Err(error) => return Err(format!("cua-driver download failed: {error}")),
        };
        if (300..400).contains(&response.status()) {
            let next = response
                .header("Location")
                .ok_or("cua-driver redirect has no Location")?;
            validate_location_for_version(next, &artifact.version, false)?;
            location = next.to_owned();
            continue;
        }
        if response.status() != 200 {
            return Err(format!(
                "cua-driver download returned HTTP {}",
                response.status()
            ));
        }
        let mut bytes = Vec::new();
        let label = "computer use: cua-driver download";
        let reader = crate::install_stall::StallReader::new(response.into_reader(), &location);
        let reader = match report.take() {
            Some(mut sink) => reader.report_to(
                label,
                Some(artifact.size),
                Box::new(move |line| {
                    eprintln!("[clud] {line}");
                    sink(line);
                }),
            ),
            None => reader.show_progress(label, Some(artifact.size)),
        };
        reader
            .take(artifact.size + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("read cua-driver download: {error}"))?;
        return Ok(bytes);
    }
    Err("too many cua-driver release redirects".into())
}
