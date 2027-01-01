//! The one pinned Charm Crush release clud provisions, per host target.
//!
//! The digests are the archives' SHA-256 values from the release's checksum
//! file (charmbracelet/crush `v<VERSION>`). Bump all rows together.

use crate::computer_use::pin::ArchiveKind;
use crate::platform::host;

/// The pinned Crush version.
pub const VERSION: &str = "1.2.1";

/// The release download prefix; the tag is `v<VERSION>`.
const RELEASE_PREFIX: &str = "https://github.com/charmbracelet/crush/releases/download/v";

/// One host target's pinned archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Artifact {
    /// Target label (`<os>-<arch>`).
    pub target: &'static str,
    /// Archive file name under the release tag.
    pub asset: &'static str,
    /// SHA-256 of the archive, lowercase hex.
    pub sha256: &'static str,
    /// Exact archive size in bytes; the download is cut off past it.
    pub size: u64,
    pub kind: ArchiveKind,
    /// The Crush executable, relative to the archive's single top-level directory.
    pub binary: &'static str,
}

impl Artifact {
    /// The pinned download URL for this archive.
    pub fn url(&self) -> String {
        format!("{RELEASE_PREFIX}{VERSION}/{}", self.asset)
    }
}

pub const ARTIFACTS: &[Artifact] = &[
    Artifact {
        target: "linux-x64",
        asset: "crush_1.2.1_Linux_x86_64.tar.gz",
        sha256: "08ce8cb885c354d0a6585b48e6cfc188229b192efe31547581cd55a3827908f3",
        size: 33_335_010,
        kind: ArchiveKind::TarGz,
        binary: "crush",
    },
    Artifact {
        target: "linux-arm64",
        asset: "crush_1.2.1_Linux_arm64.tar.gz",
        sha256: "988af6b6c4919405dd599a90b8c7abe51bfc1466cb4cc2fa5589dc43d1055207",
        size: 30_723_445,
        kind: ArchiveKind::TarGz,
        binary: "crush",
    },
    Artifact {
        target: "darwin-x64",
        asset: "crush_1.2.1_Darwin_x86_64.tar.gz",
        sha256: "771f34c627f2503de2243a542e342e4a777073a1da9129543027b5bc138d2023",
        size: 34_935_637,
        kind: ArchiveKind::TarGz,
        binary: "crush",
    },
    Artifact {
        target: "darwin-arm64",
        asset: "crush_1.2.1_Darwin_arm64.tar.gz",
        sha256: "c2f516079e1086c529208ae54922ac4b67f4d67264a110a11ff721045c08e6cb",
        size: 32_312_209,
        kind: ArchiveKind::TarGz,
        binary: "crush",
    },
    Artifact {
        target: "win32-x64",
        asset: "crush_1.2.1_Windows_x86_64.zip",
        sha256: "9df6cf3880bb82dc3bdb63588090217e77c6780a4b49882436b42a9fbc1b2ae3",
        size: 33_934_948,
        kind: ArchiveKind::Zip,
        binary: "crush.exe",
    },
    Artifact {
        target: "win32-arm64",
        asset: "crush_1.2.1_Windows_arm64.zip",
        sha256: "acdddac37e4cc3a4d98ed398e246751c8261d6fda3c6ca1dc669d16bb471f1a7",
        size: 30_752_740,
        kind: ArchiveKind::Zip,
        binary: "crush.exe",
    },
];

/// The target label for a host described by its OS and architecture.
pub fn target_label(
    windows: bool,
    macos: bool,
    linux: bool,
    aarch64: bool,
) -> Option<&'static str> {
    let arch = if aarch64 { "arm64" } else { "x64" };
    let os = if windows {
        "win32"
    } else if macos {
        "darwin"
    } else if linux {
        "linux"
    } else {
        return None;
    };
    ARTIFACTS
        .iter()
        .map(|artifact| artifact.target)
        .find(|target| *target == format!("{os}-{arch}"))
}

/// The pinned artifact for the running host, or `None` where Charm publishes
/// no Crush build (for example the BSDs).
pub fn for_host() -> Option<&'static Artifact> {
    let label = target_label(host::WINDOWS, host::MACOS, host::LINUX, host::AARCH64)?;
    ARTIFACTS.iter().find(|artifact| artifact.target == label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn pins_cover_six_unique_targets_with_well_formed_digests() {
        assert_eq!(ARTIFACTS.len(), 6);
        let targets: HashSet<_> = ARTIFACTS.iter().map(|a| a.target).collect();
        assert_eq!(targets.len(), 6, "targets must be unique");
        for artifact in ARTIFACTS {
            assert_eq!(artifact.sha256.len(), 64, "{}", artifact.target);
            assert!(
                artifact
                    .sha256
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                "digest must be lowercase hex for {}",
                artifact.target
            );
            assert!(
                artifact.asset.contains(VERSION),
                "asset {} must name version {VERSION}",
                artifact.asset
            );
            assert!(artifact.size > 0, "{}", artifact.target);
        }
    }

    #[test]
    fn target_labels_map_host_os_and_arch() {
        assert_eq!(target_label(false, false, true, false), Some("linux-x64"));
        assert_eq!(target_label(false, false, true, true), Some("linux-arm64"));
        assert_eq!(target_label(false, true, false, true), Some("darwin-arm64"));
        assert_eq!(target_label(true, false, false, false), Some("win32-x64"));
        assert_eq!(target_label(false, false, false, false), None);
    }

    #[test]
    fn pinned_url_names_the_release_tag_and_asset() {
        let artifact = &ARTIFACTS[0];
        assert_eq!(
            artifact.url(),
            "https://github.com/charmbracelet/crush/releases/download/v1.2.1/crush_1.2.1_Linux_x86_64.tar.gz"
        );
    }
}
