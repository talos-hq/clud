//! Strict `zackees/manifest.json` v1 Catalog resolver for Talos HQ Computer Use.
//!
//! Fetches the published catalog through [`crate::published_urls::COMPUTER_USE_CATALOG`]
//! (GitHub Pages first, then the latest GitHub Release fallback asset) and resolves
//! the verified archive for the running host.

use std::io::Read;
use std::time::Duration;

use serde_json::Value;

use super::pin::{self, ArchiveKind, Artifact};
use super::provision;
use crate::platform::host;

pub const ONLINE_URL: &str = "https://talos-hq.github.io/computer-use/install/manifest.json";
const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

/// One host target's resolved archive, from either the live manifest.json
/// Catalog or the compiled-in baseline pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedArtifact {
    pub version: String,
    pub target: String,
    pub asset: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub kind: ArchiveKind,
    pub binary: String,
}

impl From<&Artifact> for ResolvedArtifact {
    fn from(artifact: &Artifact) -> Self {
        Self {
            version: pin::VERSION.to_string(),
            target: artifact.target.to_string(),
            asset: artifact.asset.to_string(),
            url: artifact.url(),
            sha256: artifact.sha256.to_string(),
            size: artifact.size,
            kind: artifact.kind,
            binary: artifact.binary.to_string(),
        }
    }
}

/// Maps host OS/arch booleans to `(manifest os, manifest arch, clud target label)`.
pub fn host_tuple(
    windows: bool,
    macos: bool,
    linux: bool,
    aarch64: bool,
) -> Option<(&'static str, &'static str, &'static str)> {
    match (windows, macos, linux, aarch64) {
        (false, false, true, false) => Some(("linux", "x86_64", "linux-x64")),
        (false, false, true, true) => Some(("linux", "aarch64", "linux-arm64")),
        (false, true, false, false) => Some(("darwin", "x86_64", "darwin-x64")),
        (false, true, false, true) => Some(("darwin", "aarch64", "darwin-arm64")),
        (true, false, false, false) => Some(("windows", "x86_64", "win32-x64")),
        (true, false, false, true) => Some(("windows", "aarch64", "win32-arm64")),
        _ => None,
    }
}

pub fn current_host_tuple() -> Option<(&'static str, &'static str, &'static str)> {
    host_tuple(host::WINDOWS, host::MACOS, host::LINUX, host::AARCH64)
}

fn is_valid_stable_version(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|part| {
            !(part.is_empty() || part.len() > 1 && part.starts_with('0'))
                && part.bytes().all(|b| b.is_ascii_digit())
        })
}

fn is_valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn binary_for_os(os: host::HostOs) -> &'static str {
    match os {
        host::HostOs::MacOs => "ComputerUse.app/Contents/MacOS/cua-driver",
        host::HostOs::Windows => "cua-driver.exe",
        host::HostOs::Linux => "cua-driver",
    }
}

fn kind_for_media_type(media_type: &str) -> Result<ArchiveKind, String> {
    match media_type {
        "application/gzip" => Ok(ArchiveKind::TarGz),
        "application/zip" => Ok(ArchiveKind::Zip),
        other => Err(format!("unsupported computer-use media_type: {other}")),
    }
}

fn validate_catalog_header(doc: &Value) -> Result<String, String> {
    if doc.get("kind").and_then(Value::as_str) != Some("Catalog") {
        return Err("computer-use manifest is not a v1 Catalog".into());
    }
    if doc.get("schema_version").and_then(Value::as_u64) != Some(1) {
        return Err("computer-use manifest schema_version must be 1".into());
    }
    if doc.get("tool").and_then(Value::as_str) != Some("computer-use") {
        return Err("computer-use manifest tool mismatch".into());
    }
    if doc.get("online_url").and_then(Value::as_str) != Some(ONLINE_URL) {
        return Err("computer-use manifest online_url mismatch".into());
    }
    let version = doc
        .get("channels")
        .and_then(|c| c.get("latest-stable"))
        .and_then(Value::as_str)
        .ok_or("computer-use manifest missing channels.latest-stable")?;
    if !is_valid_stable_version(version) {
        return Err(format!(
            "computer-use manifest has invalid latest-stable version: {version}"
        ));
    }
    Ok(version.to_string())
}

fn find_platform_entry<'a>(
    platforms: &'a [Value],
    os: &str,
    host_os: host::HostOs,
    arch: &str,
) -> Option<&'a Value> {
    let matches = |entry: &&Value, wanted_arch: &str| {
        let platform = entry.get("platform");
        platform.and_then(|p| p.get("os")).and_then(Value::as_str) == Some(os)
            && platform.and_then(|p| p.get("arch")).and_then(Value::as_str) == Some(wanted_arch)
    };
    platforms
        .iter()
        .find(|entry| matches(entry, arch))
        .or_else(|| {
            (host_os == host::HostOs::MacOs)
                .then(|| platforms.iter().find(|entry| matches(entry, "universal")))
                .flatten()
        })
}

/// Parses a `zackees/manifest.json` v1 Catalog and resolves the verified asset
/// for `(os, arch)` on `channels.latest-stable`.
pub fn parse_and_resolve(
    bytes: &[u8],
    os: &str,
    arch: &str,
    target: &str,
) -> Result<ResolvedArtifact, String> {
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err("computer-use manifest exceeds 2 MiB size bound".into());
    }
    let doc: Value =
        serde_json::from_slice(bytes).map_err(|e| format!("invalid computer-use manifest: {e}"))?;
    let version = validate_catalog_header(&doc)?;
    let releases = doc
        .get("releases")
        .and_then(Value::as_array)
        .ok_or("computer-use manifest missing releases array")?;
    let release = releases
        .iter()
        .find(|entry| entry.get("version").and_then(Value::as_str) == Some(version.as_str()))
        .ok_or_else(|| format!("computer-use release {version} missing from catalog"))?;
    let platforms = release
        .get("platforms")
        .and_then(Value::as_array)
        .ok_or("computer-use release missing platforms array")?;
    let host_os = host::HostOs::parse(os)
        .ok_or_else(|| format!("unsupported computer-use OS in catalog: {os}"))?;
    let entry = find_platform_entry(platforms, os, host_os, arch)
        .ok_or_else(|| format!("computer-use release {version} has no build for {os}/{arch}"))?;
    parse_asset(entry, &version, host_os, target)
}

fn parse_asset(
    entry: &Value,
    version: &str,
    host_os: host::HostOs,
    target: &str,
) -> Result<ResolvedArtifact, String> {
    let asset = entry
        .get("asset")
        .ok_or("computer-use platform entry missing asset")?;
    let filename = asset
        .get("filename")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && !value.contains('/') && !value.contains('\\'))
        .ok_or("computer-use asset missing valid filename")?;
    let sha256 = asset
        .get("sha256")
        .and_then(Value::as_str)
        .filter(|value| is_valid_sha256(value))
        .ok_or("computer-use asset missing valid sha256")?;
    let size = asset
        .get("size_bytes")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .ok_or("computer-use asset missing positive size_bytes")?;
    let media_type = asset
        .get("media_type")
        .and_then(Value::as_str)
        .ok_or("computer-use asset missing media_type")?;
    let kind = kind_for_media_type(media_type)?;
    let url = asset
        .get("urls")
        .and_then(Value::as_array)
        .and_then(|urls| urls.first())
        .and_then(Value::as_str)
        .ok_or("computer-use asset missing download URL")?;
    provision::validate_location_for_version(url, version, true)?;
    if !url.ends_with(&format!("/{filename}")) {
        return Err("computer-use asset URL does not match filename".into());
    }
    Ok(ResolvedArtifact {
        version: version.to_string(),
        target: target.to_string(),
        asset: filename.to_string(),
        url: url.to_string(),
        sha256: sha256.to_string(),
        size,
        kind,
        binary: binary_for_os(host_os).to_string(),
    })
}

fn validate_catalog_url(value: &str) -> Result<(), String> {
    let parsed = url::Url::parse(value).map_err(|_| "invalid computer-use catalog URL")?;
    let host_allowed = matches!(
        parsed.host_str(),
        Some(
            "talos-hq.github.io"
                | "github.com"
                | "release-assets.githubusercontent.com"
                | "objects.githubusercontent.com"
        )
    );
    let clean = parsed.scheme() == "https"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.port().is_none()
        && parsed.fragment().is_none();
    if clean && host_allowed {
        Ok(())
    } else {
        Err("unapproved computer-use catalog URL".into())
    }
}

fn fetch_url_bytes(url: &str) -> Result<Vec<u8>, String> {
    let agent = crate::http_client::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(20))
        .build();
    let mut location = url.to_string();
    for _ in 0..MAX_REDIRECTS {
        validate_catalog_url(&location)?;
        let response = match agent.get(&location).call() {
            Ok(value) | Err(crate::http_client::Error::Status(_, value)) => value,
            Err(error) => return Err(format!("catalog fetch failed ({location}): {error}")),
        };
        if (300..400).contains(&response.status()) {
            let next = response
                .header("Location")
                .ok_or("computer-use catalog redirect missing Location")?;
            location = next.to_owned();
            continue;
        }
        if response.status() != 200 {
            return Err(format!(
                "catalog fetch returned HTTP {} ({location})",
                response.status()
            ));
        }
        let mut bytes = Vec::new();
        response
            .into_reader()
            .take((MAX_CATALOG_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("read computer-use catalog: {e}"))?;
        if bytes.len() > MAX_CATALOG_BYTES {
            return Err("computer-use catalog exceeds 2 MiB size bound".into());
        }
        return Ok(bytes);
    }
    Err("too many computer-use catalog redirects".into())
}

/// Fetches and resolves the latest stable Computer Use artifact for the running
/// host from [`crate::published_urls::COMPUTER_USE_CATALOG`] (Pages first, then
/// GitHub Release fallback).
pub fn fetch_for_host() -> Result<ResolvedArtifact, String> {
    let (os, arch, target) =
        current_host_tuple().ok_or("computer-use publishes no build for this OS/architecture")?;
    let mut last_error = String::from("no computer-use catalog URLs configured");
    for url in crate::published_urls::COMPUTER_USE_CATALOG {
        match fetch_url_bytes(url).and_then(|bytes| parse_and_resolve(&bytes, os, arch, target)) {
            Ok(resolved) => return Ok(resolved),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}
