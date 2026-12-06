//! The one pinned cua-driver release clud provisions, per host target.
//!
//! The digests are the archives' SHA-256 values from the release's
//! `SHA256SUMS` (talos-hq/computer-use `computer-use-v<VERSION>`). Bump all rows
//! together.

use crate::platform::host;

/// The pinned cua-driver version.
pub const VERSION: &str = "0.57.3";

/// The release tag the archives are published under.
const TAG_PREFIX: &str =
    "https://github.com/talos-hq/computer-use/releases/download/computer-use-v";

/// How the archive is packed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    TarGz,
    Zip,
}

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
    /// The driver executable, relative to the unpacked root.
    pub binary: &'static str,
}

impl Artifact {
    pub fn url(&self) -> String {
        format!("{TAG_PREFIX}{VERSION}/{}", self.asset)
    }
}

/// macOS needs the directory archive: only it carries the signed
/// `ComputerUse.app`, whose identity (com.taloshq.computer-use) holds the TCC grants.
const DARWIN: (&str, &str, u64, &str) = (
    "computer-use-0.57.3-darwin-universal.tar.gz",
    "ccce29faf66b11117cbbd74683ad2d4cdfced479bb949bea7de1f0b4ab69fc15",
    24_863_643,
    "ComputerUse.app/Contents/MacOS/cua-driver",
);

pub const ARTIFACTS: &[Artifact] = &[
    Artifact {
        target: "linux-x64",
        asset: "computer-use-0.57.3-linux-x86_64.tar.gz",
        sha256: "b82a29bae827901262030e2e7ed8be18e293d6d9c7a6b4ae8fb95550a4a350bf",
        size: 16_553_767,
        kind: ArchiveKind::TarGz,
        binary: "cua-driver",
    },
    Artifact {
        target: "linux-arm64",
        asset: "computer-use-0.57.3-linux-aarch64.tar.gz",
        sha256: "41046a56f3353dfd3f7c6d1d8be05c226dea55c2cae355e33bed2d6bfc2c21f2",
        size: 15_599_681,
        kind: ArchiveKind::TarGz,
        binary: "cua-driver",
    },
    Artifact {
        target: "darwin-x64",
        asset: DARWIN.0,
        sha256: DARWIN.1,
        size: DARWIN.2,
        kind: ArchiveKind::TarGz,
        binary: DARWIN.3,
    },
    Artifact {
        target: "darwin-arm64",
        asset: DARWIN.0,
        sha256: DARWIN.1,
        size: DARWIN.2,
        kind: ArchiveKind::TarGz,
        binary: DARWIN.3,
    },
    Artifact {
        target: "win32-x64",
        asset: "computer-use-0.57.3-windows-x86_64.zip",
        sha256: "1f3080a2138a41201810e513d4cef7df9403dd6ae0c14774f1fa58b95299b73a",
        size: 26_365_870,
        kind: ArchiveKind::Zip,
        binary: "cua-driver.exe",
    },
    Artifact {
        target: "win32-arm64",
        asset: "computer-use-0.57.3-windows-aarch64.zip",
        sha256: "2a49b95f82f8d0b27f02e40495dfd01e9c7ae33935ecc5899f72e3ada4c3210e",
        size: 24_354_636,
        kind: ArchiveKind::Zip,
        binary: "cua-driver.exe",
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

/// The pinned artifact for the running host, or `None` where cua-driver
/// publishes no build (for example the BSDs).
pub fn for_host() -> Option<&'static Artifact> {
    let label = target_label(host::WINDOWS, host::MACOS, host::LINUX, host::AARCH64)?;
    ARTIFACTS.iter().find(|artifact| artifact.target == label)
}
