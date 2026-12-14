//! Verified distribution of the one credential prompt and catalog executable.
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use kernal_api::hash::Sha256Hasher as Sha256;

use crate::platform::{host, self_install as fs_host};

const BYTES: &[u8] = include_bytes!(env!("CLUD_BUNDLED_LOKR_PATH"));
const VERSION: &str = env!("CLUD_BUNDLED_LOKR_VERSION");
const SHA256: &str = env!("CLUD_BUNDLED_LOKR_SHA256");
const FALLBACK_BYTES: &[u8] = include_bytes!(env!("CLUD_BUNDLED_LOKR_FALLBACK_PATH"));
const FALLBACK_VERSION: &str = env!("CLUD_BUNDLED_LOKR_FALLBACK_VERSION");
const FALLBACK_SHA256: &str = env!("CLUD_BUNDLED_LOKR_FALLBACK_SHA256");
const URL: &str = env!("CLUD_BUNDLED_LOKR_URL");
const SIZE: &str = env!("CLUD_BUNDLED_LOKR_SIZE");
const FALLBACK_URL: &str = env!("CLUD_BUNDLED_LOKR_FALLBACK_URL");
const FALLBACK_SIZE: &str = env!("CLUD_BUNDLED_LOKR_FALLBACK_SIZE");
const RELEASE_MANIFEST_JSON: &str = include_str!("../assets/lokr-release.json");
const MAX_BYTES: usize = 256 * 1024 * 1024;

#[derive(serde::Deserialize)]
struct ReleaseManifest {
    version: String,
    artifacts: std::collections::BTreeMap<String, ReleaseArtifact>,
}

#[derive(serde::Deserialize)]
struct ReleaseArtifact {
    sha256: String,
    size_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CachedSpec {
    version: String,
    digest: String,
    size: usize,
}

#[derive(Clone, Copy)]
struct Remote<'a> {
    url: &'a str,
    size: usize,
}

#[derive(Clone, Copy)]
struct Bundle<'a> {
    version: &'a str,
    digest: &'a str,
    bytes: &'a [u8],
    remote: Option<Remote<'a>>,
}

fn bundled() -> Result<Bundle<'static>, String> {
    if VERSION.is_empty() {
        return Err("this development build has no pinned lokr; use a published clud installer or prepare the lokr distribution".into());
    }
    let (version, digest, bytes, url, size) =
        if !FALLBACK_VERSION.is_empty() && !fs_host::lokr_gnu_loader_available() {
            (
                FALLBACK_VERSION,
                FALLBACK_SHA256,
                FALLBACK_BYTES,
                FALLBACK_URL,
                FALLBACK_SIZE,
            )
        } else {
            (VERSION, SHA256, BYTES, URL, SIZE)
        };
    let remote = if bytes.is_empty() {
        let size = size
            .parse::<usize>()
            .map_err(|_| "invalid pinned lokr size")?;
        if size == 0 || size > MAX_BYTES {
            return Err("invalid pinned lokr size".into());
        }
        validate_location(url, version, true)?;
        Some(Remote { url, size })
    } else {
        None
    };
    Ok(Bundle {
        version,
        digest,
        bytes,
        remote,
    })
}

fn destination_for_identity(home: &Path, version: &str, digest: &str) -> Result<PathBuf, String> {
    if version.is_empty()
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
        || version.starts_with("0.0.")
        || digest.len() != 64
        || !digest.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("invalid functional lokr bundle identity".into());
    }
    Ok(home
        .join(".clud")
        .join("libexec")
        .join("lokr")
        .join(format!("{version}-{digest}"))
        .join(if host::WINDOWS { "lokr.exe" } else { "lokr" }))
}

fn destination(home: &Path, bundle: &Bundle<'_>) -> Result<PathBuf, String> {
    destination_for_identity(home, bundle.version, bundle.digest)
}

fn host_manifest_targets(gnu_loader_available: bool) -> Vec<&'static str> {
    if host::LINUX {
        let (gnu, musl) = if host::AARCH64 {
            ("aarch64-unknown-linux-gnu", "aarch64-unknown-linux-musl")
        } else {
            ("x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl")
        };
        if gnu_loader_available {
            vec![gnu, musl]
        } else {
            vec![musl]
        }
    } else if host::MACOS {
        vec![if host::AARCH64 {
            "aarch64-apple-darwin"
        } else {
            "x86_64-apple-darwin"
        }]
    } else if host::WINDOWS {
        vec![if host::AARCH64 {
            "aarch64-pc-windows-msvc"
        } else {
            "x86_64-pc-windows-msvc"
        }]
    } else {
        Vec::new()
    }
}

fn pinned_release_specs(manifest_json: &str, gnu_loader_available: bool) -> Vec<CachedSpec> {
    let Ok(manifest) = serde_json::from_str::<ReleaseManifest>(manifest_json) else {
        return Vec::new();
    };
    host_manifest_targets(gnu_loader_available)
        .into_iter()
        .filter_map(|target| {
            let artifact = manifest.artifacts.get(target)?;
            if artifact.size_bytes == 0 || artifact.size_bytes > MAX_BYTES {
                return None;
            }
            Some(CachedSpec {
                version: manifest.version.clone(),
                digest: artifact.sha256.clone(),
                size: artifact.size_bytes,
            })
        })
        .collect()
}

fn verify_cached_spec(home: &Path, spec: &CachedSpec) -> Result<Option<PathBuf>, String> {
    let path = destination_for_identity(home, &spec.version, &spec.digest)?;
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    }
    crate::self_install::transaction::inspect_destination(&path, false)?;
    let file = std::fs::File::open(&path).map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    file.take(spec.size as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() != spec.size || format!("{:x}", Sha256::digest(&bytes)) != spec.digest {
        return Err("cached pinned lokr digest mismatch; refusing to execute it".into());
    }
    Ok(Some(path))
}

fn find_verified_cached_in(home: &Path, specs: &[CachedSpec]) -> Option<(String, PathBuf)> {
    for spec in specs {
        match verify_cached_spec(home, spec) {
            Ok(Some(path)) => return Some((spec.version.clone(), path)),
            Ok(None) => {}
            Err(_) => return None,
        }
    }
    None
}

/// Strictly offline check for a SHA-256-verified cached `lokr` matching
/// `assets/lokr-release.json` under `home`. Tampered entries fail closed.
pub(crate) fn find_verified_cached_at(home: &Path) -> Option<PathBuf> {
    let specs = pinned_release_specs(RELEASE_MANIFEST_JSON, fs_host::lokr_gnu_loader_available());
    find_verified_cached_in(home, &specs).map(|(_, path)| path)
}

/// Strictly offline check for a SHA-256-verified cached `lokr` under the user's
/// home directory. Never downloads from the network or alters `has_distribution`.
pub(crate) fn find_verified_cached() -> Option<PathBuf> {
    crate::home::user_home().and_then(|home| find_verified_cached_at(&home))
}

fn preview_with(home: Option<&Path>, specs: &[CachedSpec]) -> String {
    if let Ok(bundle) = bundled() {
        let location = home
            .and_then(|home| destination(home, &bundle).ok())
            .map_or_else(String::new, |path| format!(" at {}", path.display()));
        let kind = if bundle.remote.is_some() {
            "pinned"
        } else {
            "bundled"
        };
        format!("{kind} lokr {}{location}", bundle.version)
    } else if let Some((version, path)) = home.and_then(|h| find_verified_cached_in(h, specs)) {
        format!("cached pinned lokr {version} at {}", path.display())
    } else {
        "lokr (development PATH lookup)".into()
    }
}

/// Version of the lokr this build pins, if any.
pub(crate) fn pinned_version() -> Option<String> {
    bundled().ok().map(|bundle| bundle.version.to_string())
}

/// This metadata-only preview never extracts or executes the prompt.
pub(crate) fn preview() -> String {
    let home = crate::home::user_home();
    if bundled().is_ok() {
        return preview_with(home.as_deref(), &[]);
    }
    let specs = pinned_release_specs(RELEASE_MANIFEST_JSON, fs_host::lokr_gnu_loader_available());
    preview_with(home.as_deref(), &specs)
}

pub(crate) fn require_distribution() -> Result<(), String> {
    bundled().map(|_| ())
}

/// Native binaries extract offline; release wheels fetch pinned bytes once. Never opens UI.
pub(crate) fn ensure_installed() -> Result<PathBuf, String> {
    let home = crate::home::user_home().ok_or("home directory unavailable for lokr")?;
    install(&home, &bundled()?)
}

pub(crate) fn has_distribution() -> bool {
    !VERSION.is_empty()
}

/// The first lokr release that understands `request --elevation` and keeps
/// its window on top (#3106).
const ELEVATION_SINCE: (u64, u64, u64) = (0, 1, 1);

/// Whether `version` (`MAJOR.MINOR.PATCH`) accepts `--elevation`.
pub(crate) fn version_supports_elevation(version: &str) -> bool {
    let mut parts = version.split('.').map(|part| part.parse::<u64>().ok());
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Some(major)), Some(Some(minor)), Some(Some(patch))) => {
            (major, minor, patch) >= ELEVATION_SINCE
        }
        _ => false,
    }
}

/// Whether the pinned lokr this build installs accepts `--elevation`. A
/// development PATH lokr has no known version, so it is never sent the flag.
pub(crate) fn supports_elevation() -> bool {
    bundled().is_ok_and(|bundle| version_supports_elevation(bundle.version))
}

fn install(home: &Path, bundle: &Bundle<'_>) -> Result<PathBuf, String> {
    install_with_fetch(home, bundle, |remote| download(remote, bundle.version))
}

fn install_with_fetch<'a>(
    home: &Path,
    bundle: &Bundle<'a>,
    fetch: impl FnOnce(Remote<'a>) -> Result<Vec<u8>, String>,
) -> Result<PathBuf, String> {
    if let Some(remote) = bundle.remote {
        if remote.size == 0 || remote.size > MAX_BYTES {
            return Err("invalid pinned lokr size".into());
        }
        validate_location(remote.url, bundle.version, true)?;
        let path = destination(home, bundle)?;
        crate::self_install::transaction::inspect_destination(&path, false)?;
        if path.exists() {
            return verify_installed(path, bundle);
        }
        let bytes = fetch(remote)?;
        if bytes.len() != remote.size {
            return Err("downloaded lokr size mismatch".into());
        }
        let materialized = Bundle {
            bytes: &bytes,
            remote: None,
            ..*bundle
        };
        return install_embedded(home, &materialized);
    }
    install_embedded(home, bundle)
}

fn install_embedded(home: &Path, bundle: &Bundle<'_>) -> Result<PathBuf, String> {
    if format!("{:x}", Sha256::digest(bundle.bytes)) != bundle.digest {
        return Err("bundled lokr digest mismatch".into());
    }
    let path = destination(home, bundle)?;
    crate::self_install::transaction::inspect_destination(&path, false)?;
    let parent = path.parent().ok_or("missing lokr install parent")?;
    fs_host::create_install_dir(parent)?;
    crate::self_install::transaction::inspect_destination(&path, false)?;
    if path.exists() {
        return verify_installed(path, bundle);
    }
    let mut stage = kernal_api::platform::fs::TemporaryFile::in_directory(parent, ".lokr-")
        .map_err(|error| error.to_string())?;
    stage
        .write_all(bundle.bytes)
        .and_then(|()| stage.as_file().sync_all())
        .map_err(|error| error.to_string())?;
    crate::self_install::transaction::validate_host_executable(stage.as_file_mut())?;
    fs_host::make_executable(stage.path())?;
    match stage.persist_noclobber(&path).map_err(|error| error.error) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.to_string()),
    }
    // Concurrent first use can publish the same immutable bundle first. Reuse
    // it only after the same path-safety and digest checks as an existing copy.
    verify_installed(path, bundle)
}

fn verify_installed(path: PathBuf, bundle: &Bundle<'_>) -> Result<PathBuf, String> {
    crate::self_install::transaction::inspect_destination(&path, false)?;
    let file = std::fs::File::open(&path).map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    let size = bundle
        .remote
        .map_or(bundle.bytes.len(), |remote| remote.size);
    file.take(size as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if format!("{:x}", Sha256::digest(&bytes)) != bundle.digest {
        return Err("installed managed lokr digest mismatch; refusing to execute it".into());
    }
    fs_host::make_executable(&path)?;
    Ok(path)
}

fn validate_location(value: &str, version: &str, initial: bool) -> Result<(), String> {
    let parsed = url::Url::parse(value).map_err(|_| "invalid lokr download URL")?;
    let github = parsed.host_str() == Some("github.com")
        && parsed.path().starts_with(&format!(
            "/forge-ci/lokr/releases/download/v{version}/lokr-"
        ));
    let cdn = matches!(
        parsed.host_str(),
        Some("release-assets.githubusercontent.com" | "objects.githubusercontent.com")
    );
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
        || parsed.fragment().is_some()
        || (initial && parsed.query().is_some())
        || (!github && (initial || !cdn))
    {
        return Err("unapproved lokr download URL".into());
    }
    Ok(())
}

fn download(remote: Remote<'_>, version: &str) -> Result<Vec<u8>, String> {
    // No total deadline: only a stall ends a slow download (DD-246).
    let agent = crate::install_stall::agent(0);
    let mut location = remote.url.to_owned();
    for hop in 0..=4 {
        let response = match agent.get(&location).call() {
            Ok(value) | Err(crate::http_client::Error::Status(_, value)) => value,
            Err(_) => return Err("pinned lokr download failed".into()),
        };
        if (300..400).contains(&response.status()) {
            if hop == 4 {
                return Err("too many lokr release redirects".into());
            }
            let next = response
                .header("Location")
                .ok_or("lokr redirect has no Location")?;
            // The initial URL has already been checked against the exact pinned
            // version. Redirects can only stay on the release host or its CDN.
            validate_location(next, version, false)?;
            location = next.to_owned();
            continue;
        }
        if response.status() != 200 {
            return Err(format!("lokr download returned HTTP {}", response.status()));
        }
        let mut bytes = Vec::new();
        crate::install_stall::StallReader::new(response.into_reader(), &location)
            .show_progress("lokr download", Some(remote.size as u64))
            .take(remote.size as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("read pinned lokr download failed: {error}"))?;
        return Ok(bytes);
    }
    Err("too many lokr release redirects".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tampered_bundle_never_installs_or_executes() {
        let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let bundle = Bundle {
            version: "0.1.0",
            digest: &"0".repeat(64),
            bytes: b"fake",
            remote: None,
        };
        assert!(install(home.path(), &bundle)
            .unwrap_err()
            .contains("digest mismatch"));
        assert!(!home.path().join(".clud").exists());
    }

    #[test]
    fn placeholder_and_unsafe_versions_cannot_choose_an_install_path() {
        let digest = "0".repeat(64);
        for version in ["0.0.1", "../escape", ""] {
            let bundle = Bundle {
                version,
                digest: &digest,
                bytes: b"fake",
                remote: None,
            };
            assert!(destination(Path::new("home"), &bundle).is_err());
        }
    }

    fn fake_native() -> Vec<u8> {
        let mut bytes = vec![0; 512];
        if host::WINDOWS {
            bytes[..2].copy_from_slice(b"MZ");
            bytes[60..64].copy_from_slice(&128_u32.to_le_bytes());
            bytes[128..132].copy_from_slice(b"PE\0\0");
            let machine: u16 = if host::AARCH64 { 0xaa64 } else { 0x8664 };
            bytes[132..134].copy_from_slice(&machine.to_le_bytes());
        } else if host::MACOS {
            bytes[..4].copy_from_slice(b"\xcf\xfa\xed\xfe");
            let cpu: u32 = if host::AARCH64 {
                0x0100_000c
            } else {
                0x0100_0007
            };
            bytes[4..8].copy_from_slice(&cpu.to_le_bytes());
        } else {
            bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
            let machine: u16 = if host::AARCH64 { 183 } else { 62 };
            bytes[18..20].copy_from_slice(&machine.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn concurrent_first_use_reuses_the_verified_winner() {
        let temporary = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let home = temporary.path().canonicalize().unwrap();
        let bytes = fake_native();
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let bundle = Bundle {
            version: "0.1.0",
            digest: &digest,
            bytes: &bytes,
            remote: None,
        };
        let barrier = crate::sync::Rendezvous::new(8);
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier
                            .wait(crate::sync::Deadline::after(
                                std::time::Duration::from_secs(5),
                            ))
                            .expect("test participants reached the rendezvous");
                        install(&home, &bundle)
                    })
                })
                .collect();
            for worker in workers {
                let path = worker.join().unwrap().unwrap();
                assert_eq!(std::fs::read(path).unwrap(), bytes);
            }
        });
    }

    #[test]
    fn wheel_download_is_verified_once_and_reused_offline() {
        let temporary = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let home = temporary.path().canonicalize().unwrap();
        let bytes = fake_native();
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let bundle = Bundle {
            version: "0.1.0",
            digest: &digest,
            bytes: &[],
            remote: Some(Remote {
                url: "https://github.com/forge-ci/lokr/releases/download/v0.1.0/lokr-test",
                size: bytes.len(),
            }),
        };
        let path = install_with_fetch(&home, &bundle, |remote| {
            assert_eq!(remote.size, bytes.len());
            Ok(bytes.clone())
        })
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            install_with_fetch(&home, &bundle, |_| panic!(
                "cached helper must stay offline"
            ))
            .unwrap(),
            path
        );
        std::fs::write(&path, b"tampered").unwrap();
        assert!(
            install_with_fetch(&home, &bundle, |_| panic!("never replace a tampered cache"))
                .unwrap_err()
                .contains("digest mismatch")
        );
    }

    #[test]
    fn wheel_download_rejects_wrong_size_or_digest_before_publication() {
        let temporary = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let bytes = fake_native();
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let bundle = Bundle {
            version: "0.1.0",
            digest: &digest,
            bytes: &[],
            remote: Some(Remote {
                url: "https://github.com/forge-ci/lokr/releases/download/v0.1.0/lokr-test",
                size: bytes.len(),
            }),
        };
        let target = destination(temporary.path(), &bundle).unwrap();
        for payload in [vec![0; bytes.len() + 1], vec![0; bytes.len()]] {
            assert!(install_with_fetch(temporary.path(), &bundle, |_| Ok(payload)).is_err());
            assert!(!target.exists());
        }
    }

    #[test]
    fn wheel_download_locations_are_closed_to_other_origins() {
        for value in [
            "http://github.com/forge-ci/lokr/releases/download/v0.1.0/lokr-test",
            "https://github.com/another/repo/releases/download/v0.1.0/lokr-test",
            "https://example.invalid/lokr-test",
            "https://user@github.com/forge-ci/lokr/releases/download/v0.1.0/lokr-test",
        ] {
            assert!(validate_location(value, "0.1.0", true).is_err());
            assert!(validate_location(value, "0.1.0", false).is_err());
        }
        let cdn = "https://release-assets.githubusercontent.com/asset?signature=fixture";
        assert!(validate_location(cdn, "0.1.0", true).is_err());
        assert!(validate_location(cdn, "0.1.0", false).is_ok());
    }

    #[test]
    fn offline_install_is_verified_idempotent_and_detects_tampering() {
        let temporary = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let home = temporary.path().canonicalize().unwrap();
        let bytes = fake_native();
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let bundle = Bundle {
            version: "0.1.0",
            digest: &digest,
            bytes: &bytes,
            remote: None,
        };
        let path = install(&home, &bundle).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(install(&home, &bundle).unwrap(), path);
        std::fs::write(&path, b"tampered").unwrap();
        assert!(install(&home, &bundle)
            .unwrap_err()
            .contains("digest mismatch"));
    }

    #[test]
    fn embedded_release_manifest_resolves_pinned_specs_for_this_host() {
        let specs_with_gnu = pinned_release_specs(RELEASE_MANIFEST_JSON, true);
        assert!(!specs_with_gnu.is_empty());
        for spec in &specs_with_gnu {
            assert!(!spec.version.starts_with("0.0."));
            assert_eq!(spec.digest.len(), 64);
            assert!(spec.digest.bytes().all(|b| b.is_ascii_hexdigit()));
            assert!(spec.size > 0 && spec.size <= MAX_BYTES);
        }
        if host::LINUX {
            assert_eq!(specs_with_gnu.len(), 2, "Linux should list GNU then musl");
            let specs_musl_only = pinned_release_specs(RELEASE_MANIFEST_JSON, false);
            assert_eq!(specs_musl_only.len(), 1);
            assert_eq!(specs_musl_only[0], specs_with_gnu[1]);
        }
    }

    #[test]
    fn cached_pinned_lokr_verifies_offline_falls_back_to_second_target_and_fails_closed() {
        let temporary = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let home = temporary.path().canonicalize().unwrap();
        assert!(find_verified_cached_at(&home).is_none());
        // A build with a bundled lokr previews that first; the cache-lookup
        // assertions below still run, only the preview text is skipped.
        let bundled_build = bundled().is_ok();
        let assert_preview = |actual: String, expected: &str| {
            if !bundled_build {
                assert_eq!(actual, expected);
            }
        };

        let primary_bytes = fake_native();
        let mut fallback_bytes = fake_native();
        fallback_bytes.push(0x42);

        let primary = CachedSpec {
            version: "0.1.0".into(),
            digest: format!("{:x}", Sha256::digest(&primary_bytes)),
            size: primary_bytes.len(),
        };
        let fallback = CachedSpec {
            version: "0.1.0".into(),
            digest: format!("{:x}", Sha256::digest(&fallback_bytes)),
            size: fallback_bytes.len(),
        };
        let specs = [primary.clone(), fallback.clone()];

        // Empty home yields None and development PATH lookup preview.
        assert!(find_verified_cached_in(&home, &specs).is_none());
        assert_preview(
            preview_with(Some(&home), &specs),
            "lokr (development PATH lookup)",
        );

        // When primary is absent and fallback (e.g. Linux musl) is cached, fallback resolves.
        let fallback_path =
            destination_for_identity(&home, &fallback.version, &fallback.digest).unwrap();
        std::fs::create_dir_all(fallback_path.parent().unwrap()).unwrap();
        std::fs::write(&fallback_path, &fallback_bytes).unwrap();
        assert_eq!(
            find_verified_cached_in(&home, &specs),
            Some(("0.1.0".into(), fallback_path.clone()))
        );
        assert_preview(
            preview_with(Some(&home), &specs),
            &format!("cached pinned lokr 0.1.0 at {}", fallback_path.display()),
        );

        // When primary (e.g. Linux GNU) is also cached, primary takes precedence.
        let primary_path =
            destination_for_identity(&home, &primary.version, &primary.digest).unwrap();
        std::fs::create_dir_all(primary_path.parent().unwrap()).unwrap();
        std::fs::write(&primary_path, &primary_bytes).unwrap();
        assert_eq!(
            find_verified_cached_in(&home, &specs),
            Some(("0.1.0".into(), primary_path.clone()))
        );
        assert_preview(
            preview_with(Some(&home), &specs),
            &format!("cached pinned lokr 0.1.0 at {}", primary_path.display()),
        );

        // Tampering with the primary cached binary fails closed even though fallback is intact.
        std::fs::write(&primary_path, b"tampered").unwrap();
        assert!(find_verified_cached_in(&home, &specs).is_none());
        assert_preview(
            preview_with(Some(&home), &specs),
            "lokr (development PATH lookup)",
        );

        // Size mismatch (appended trailing byte) also fails closed.
        let mut oversized = primary_bytes.clone();
        oversized.push(0);
        std::fs::write(&primary_path, &oversized).unwrap();
        assert!(find_verified_cached_in(&home, &specs).is_none());
    }
}
