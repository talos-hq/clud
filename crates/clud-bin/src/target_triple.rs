//! Typed Rust target triple (`Arch`, `Os`, `Env`) modeled on
//! `soldr-core/src/core/target_triple.rs` (#3553).
//!
//! Parse once at the boundary via [`TargetTriple::parse`] or derive from
//! compile-time host facts via [`TargetTriple::host`] / [`TargetTriple::from_host`],
//! then branch on typed predicates instead of ad-hoc substring checks.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::platform::host::{host_arch, host_os, HostArch, HostOs};

/// Supported CPU architecture in a Rust target triple.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Arch {
    X86_64,
    Aarch64,
}

/// Supported operating system in a Rust target triple.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Os {
    Linux,
    MacOs,
    Windows,
}

/// Supported ABI / C-library environment in a Rust target triple.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Env {
    Gnu,
    Musl,
    Msvc,
    None,
}

/// Error returned when parsing or resolving an unsupported target triple.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetTripleError {
    UnsupportedArch(String),
    UnsupportedTriple(String),
}

impl fmt::Display for TargetTripleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedArch(arch) => write!(f, "unsupported architecture: {arch}"),
            Self::UnsupportedTriple(triple) => write!(f, "unsupported target triple: {triple}"),
        }
    }
}

impl std::error::Error for TargetTripleError {}

/// Canonical parsed Rust target triple.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TargetTriple {
    pub arch: Arch,
    pub os: Os,
    pub env: Env,
}

impl TargetTriple {
    pub const X86_64_PC_WINDOWS_MSVC: Self = Self {
        arch: Arch::X86_64,
        os: Os::Windows,
        env: Env::Msvc,
    };
    pub const X86_64_PC_WINDOWS_GNU: Self = Self {
        arch: Arch::X86_64,
        os: Os::Windows,
        env: Env::Gnu,
    };
    pub const AARCH64_PC_WINDOWS_MSVC: Self = Self {
        arch: Arch::Aarch64,
        os: Os::Windows,
        env: Env::Msvc,
    };
    pub const AARCH64_PC_WINDOWS_GNU: Self = Self {
        arch: Arch::Aarch64,
        os: Os::Windows,
        env: Env::Gnu,
    };
    pub const X86_64_APPLE_DARWIN: Self = Self {
        arch: Arch::X86_64,
        os: Os::MacOs,
        env: Env::None,
    };
    pub const AARCH64_APPLE_DARWIN: Self = Self {
        arch: Arch::Aarch64,
        os: Os::MacOs,
        env: Env::None,
    };
    pub const X86_64_UNKNOWN_LINUX_GNU: Self = Self {
        arch: Arch::X86_64,
        os: Os::Linux,
        env: Env::Gnu,
    };
    pub const AARCH64_UNKNOWN_LINUX_GNU: Self = Self {
        arch: Arch::Aarch64,
        os: Os::Linux,
        env: Env::Gnu,
    };
    pub const X86_64_UNKNOWN_LINUX_MUSL: Self = Self {
        arch: Arch::X86_64,
        os: Os::Linux,
        env: Env::Musl,
    };
    pub const AARCH64_UNKNOWN_LINUX_MUSL: Self = Self {
        arch: Arch::Aarch64,
        os: Os::Linux,
        env: Env::Musl,
    };

    /// Parse a Rust target triple strictly, rejecting ABI variants such as
    /// `-gnullvm` or `-gnux32` instead of collapsing them onto `-gnu`.
    pub fn parse(text: &str) -> Result<Self, TargetTripleError> {
        let triple = text.trim();
        let (arch, rest) = if let Some(rest) = triple.strip_prefix("x86_64-") {
            (Arch::X86_64, rest)
        } else if let Some(rest) = triple.strip_prefix("aarch64-") {
            (Arch::Aarch64, rest)
        } else {
            return Err(TargetTripleError::UnsupportedTriple(triple.to_owned()));
        };

        let (os, env) = match rest {
            "pc-windows-msvc" => (Os::Windows, Env::Msvc),
            "pc-windows-gnu" => (Os::Windows, Env::Gnu),
            "unknown-linux-gnu" => (Os::Linux, Env::Gnu),
            "unknown-linux-musl" => (Os::Linux, Env::Musl),
            "apple-darwin" => (Os::MacOs, Env::None),
            _ => return Err(TargetTripleError::UnsupportedTriple(triple.to_owned())),
        };

        Ok(Self { arch, os, env })
    }

    /// Resolve a default target triple from typed host OS/arch facts.
    pub fn from_host(os: HostOs, arch: HostArch) -> Result<Self, TargetTripleError> {
        let arch = match arch {
            HostArch::X86_64 => Arch::X86_64,
            HostArch::Aarch64 => Arch::Aarch64,
            HostArch::Other(other) => {
                return Err(TargetTripleError::UnsupportedArch(other.to_owned()))
            }
        };
        let (os, env) = match os {
            HostOs::Linux => (Os::Linux, Env::Gnu),
            HostOs::MacOs => (Os::MacOs, Env::None),
            HostOs::Windows => (Os::Windows, Env::Msvc),
        };
        Ok(Self { arch, os, env })
    }

    /// Resolve the default target triple for the running host.
    pub fn host() -> Result<Self, TargetTripleError> {
        Self::from_host(host_os(), host_arch())
    }

    /// Canonical static Rust target triple string, e.g. `"x86_64-pc-windows-msvc"`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match (self.arch, self.os, self.env) {
            (Arch::X86_64, Os::Windows, Env::Msvc) => "x86_64-pc-windows-msvc",
            (Arch::Aarch64, Os::Windows, Env::Msvc) => "aarch64-pc-windows-msvc",
            (Arch::X86_64, Os::Windows, Env::Gnu) => "x86_64-pc-windows-gnu",
            (Arch::Aarch64, Os::Windows, Env::Gnu) => "aarch64-pc-windows-gnu",
            (Arch::X86_64, Os::Linux, Env::Gnu) => "x86_64-unknown-linux-gnu",
            (Arch::Aarch64, Os::Linux, Env::Gnu) => "aarch64-unknown-linux-gnu",
            (Arch::X86_64, Os::Linux, Env::Musl) => "x86_64-unknown-linux-musl",
            (Arch::Aarch64, Os::Linux, Env::Musl) => "aarch64-unknown-linux-musl",
            (Arch::X86_64, Os::MacOs, _) => "x86_64-apple-darwin",
            (Arch::Aarch64, Os::MacOs, _) => "aarch64-apple-darwin",
            (Arch::X86_64, _, _) => "x86_64-unknown-unknown",
            (Arch::Aarch64, _, _) => "aarch64-unknown-unknown",
        }
    }

    #[must_use]
    pub const fn is_linux(self) -> bool {
        matches!(self.os, Os::Linux)
    }

    #[must_use]
    pub const fn is_linux_gnu(self) -> bool {
        matches!((self.os, self.env), (Os::Linux, Env::Gnu))
    }

    #[must_use]
    pub const fn is_linux_musl(self) -> bool {
        matches!((self.os, self.env), (Os::Linux, Env::Musl))
    }

    #[must_use]
    pub const fn is_windows(self) -> bool {
        matches!(self.os, Os::Windows)
    }

    #[must_use]
    pub const fn is_windows_msvc(self) -> bool {
        matches!((self.os, self.env), (Os::Windows, Env::Msvc))
    }

    #[must_use]
    pub const fn is_windows_gnu(self) -> bool {
        matches!((self.os, self.env), (Os::Windows, Env::Gnu))
    }

    #[must_use]
    pub const fn is_darwin(self) -> bool {
        matches!(self.os, Os::MacOs)
    }

    #[must_use]
    pub const fn is_x86_64(self) -> bool {
        matches!(self.arch, Arch::X86_64)
    }

    #[must_use]
    pub const fn is_aarch64(self) -> bool {
        matches!(self.arch, Arch::Aarch64)
    }

    #[must_use]
    pub const fn exe_suffix(self) -> &'static str {
        match self.os {
            Os::Windows => ".exe",
            Os::Linux | Os::MacOs => "",
        }
    }

    #[must_use]
    pub const fn archive_ext(self) -> ArchiveExt {
        match self.os {
            Os::Windows => ArchiveExt::Zip,
            Os::Linux | Os::MacOs => ArchiveExt::TarGz,
        }
    }
}

/// The archive format releases use on a target. `Display` is the file extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveExt {
    Zip,
    TarGz,
}

impl fmt::Display for ArchiveExt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Zip => "zip",
            Self::TarGz => "tar.gz",
        })
    }
}

impl AsRef<str> for TargetTriple {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for TargetTriple {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TargetTriple {
    type Err = TargetTripleError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for TargetTriple {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for TargetTriple {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_round_trips_all_supported_triples() {
        for triple in [
            TargetTriple::X86_64_PC_WINDOWS_MSVC,
            TargetTriple::AARCH64_PC_WINDOWS_MSVC,
            TargetTriple::X86_64_PC_WINDOWS_GNU,
            TargetTriple::AARCH64_PC_WINDOWS_GNU,
            TargetTriple::X86_64_APPLE_DARWIN,
            TargetTriple::AARCH64_APPLE_DARWIN,
            TargetTriple::X86_64_UNKNOWN_LINUX_GNU,
            TargetTriple::AARCH64_UNKNOWN_LINUX_GNU,
            TargetTriple::X86_64_UNKNOWN_LINUX_MUSL,
            TargetTriple::AARCH64_UNKNOWN_LINUX_MUSL,
        ] {
            let parsed = TargetTriple::parse(triple.as_str()).unwrap();
            assert_eq!(parsed, triple);
            assert_eq!(parsed.to_string(), triple.as_str());
        }
    }

    #[test]
    fn parse_rejects_abi_variants() {
        for bad in [
            "x86_64-pc-windows-gnullvm",
            "x86_64-unknown-linux-gnux32",
            "x86_64-unknown-linux-gnueabihf",
            "riscv64-unknown-linux-gnu",
            "x86_64-apple-darwin-extra",
        ] {
            assert!(TargetTriple::parse(bad).is_err(), "{bad} must be rejected");
        }
    }

    #[test]
    fn predicates_and_serde_round_trip() {
        let win = TargetTriple::X86_64_PC_WINDOWS_MSVC;
        assert!(win.is_windows() && win.is_windows_msvc() && !win.is_linux() && !win.is_darwin());
        assert_eq!(win.exe_suffix(), ".exe");
        assert_eq!(win.archive_ext().to_string(), "zip");

        let linux = TargetTriple::AARCH64_UNKNOWN_LINUX_MUSL;
        assert!(linux.is_linux() && linux.is_linux_musl() && linux.is_aarch64());
        assert_eq!(linux.exe_suffix(), "");
        assert_eq!(linux.archive_ext().to_string(), "tar.gz");

        let json = serde_json::to_string(&linux).unwrap();
        assert_eq!(json, "\"aarch64-unknown-linux-musl\"");
        let back: TargetTriple = serde_json::from_str(&json).unwrap();
        assert_eq!(back, linux);
    }

    #[test]
    fn from_host_maps_supported_hosts_and_rejects_unknown_arch() {
        assert_eq!(
            TargetTriple::from_host(HostOs::Linux, HostArch::X86_64),
            Ok(TargetTriple::X86_64_UNKNOWN_LINUX_GNU)
        );
        assert_eq!(
            TargetTriple::from_host(HostOs::MacOs, HostArch::Aarch64),
            Ok(TargetTriple::AARCH64_APPLE_DARWIN)
        );
        assert_eq!(
            TargetTriple::from_host(HostOs::Windows, HostArch::X86_64),
            Ok(TargetTriple::X86_64_PC_WINDOWS_MSVC)
        );
        assert!(TargetTriple::from_host(HostOs::Linux, HostArch::Other("s390x")).is_err());
    }

    /// Byte-for-byte wire compatibility for launch, API, and service enums (#3553).
    #[test]
    fn closed_set_launch_and_api_enums_preserve_wire_strings() {
        use crate::args::DaemonMode;
        use crate::backend::{LaunchMode, ModelProvider, RoutingMode};
        use crate::backend_bootstrap::InstallerKind;
        use crate::codex_translate::ServiceTier;
        use crate::daemon::api_sessions::ResolvedApiSessionSettings;

        assert_eq!(serde_json::to_string(&DaemonMode::Gc).unwrap(), "\"gc\"");
        assert_eq!(
            serde_json::to_string(&DaemonMode::Session).unwrap(),
            "\"session\""
        );
        assert_eq!(
            serde_json::from_str::<DaemonMode>("\"gc\"").unwrap(),
            DaemonMode::Gc
        );
        assert_eq!(
            serde_json::from_str::<DaemonMode>("\"custom\"").unwrap(),
            DaemonMode::Other("custom".into())
        );

        for (variant, wire) in [
            (InstallerKind::Native, "\"native\""),
            (InstallerKind::Standalone, "\"standalone\""),
            (
                InstallerKind::CludManagedNpmPrefix,
                "\"clud-managed npm prefix\"",
            ),
            (InstallerKind::Npm, "\"npm\""),
        ] {
            assert_eq!(serde_json::to_string(&variant).unwrap(), wire);
            assert_eq!(
                serde_json::from_str::<InstallerKind>(wire).unwrap(),
                variant
            );
        }

        for (variant, wire) in [
            (ServiceTier::Auto, "\"auto\""),
            (ServiceTier::Default, "\"default\""),
            (ServiceTier::Flex, "\"flex\""),
            (ServiceTier::Priority, "\"priority\""),
            (ServiceTier::Scale, "\"scale\""),
        ] {
            assert_eq!(serde_json::to_string(&variant).unwrap(), wire);
            assert_eq!(serde_json::from_str::<ServiceTier>(wire).unwrap(), variant);
        }

        for (variant, wire) in [
            (LaunchMode::Subprocess, "\"subprocess\""),
            (LaunchMode::Pty, "\"pty\""),
        ] {
            assert_eq!(serde_json::to_string(&variant).unwrap(), wire);
            assert_eq!(serde_json::from_str::<LaunchMode>(wire).unwrap(), variant);
        }

        let settings = ResolvedApiSessionSettings {
            model: Some("test".into()),
            safe: false,
            model_provider: Some(ModelProvider::DeepSeek),
            harness: Some("claude".into()),
            routing_mode: Some(RoutingMode::Unified),
        };
        let encoded = serde_json::to_value(&settings).unwrap();
        assert_eq!(encoded["model_provider"], "deepseek");
        assert_eq!(encoded["routing_mode"], "unified");
        let decoded: ResolvedApiSessionSettings = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, settings);
    }

    /// Byte-for-byte wire compatibility for GC sweep, config, capture, and
    /// metered policy enums (#3553).
    #[test]
    fn closed_set_policy_and_sweep_enums_preserve_wire_strings() {
        use crate::backend::ModelProvider;
        use crate::gc::session_tmp::SweepPhase;
        use crate::install::configure::ApiMode;
        use crate::metered_policy::{MeteredProvider, SubscriptionProvider};
        use crate::test_runtime::capture::EvidenceState;

        for (variant, wire) in [
            (SweepPhase::Explore, "\"explore\""),
            (SweepPhase::Probe, "\"probe\""),
            (SweepPhase::Scan, "\"scan\""),
            (SweepPhase::Recheck, "\"recheck\""),
            (SweepPhase::FileDelete, "\"file-delete\""),
            (SweepPhase::DirDelete, "\"dir-delete\""),
        ] {
            assert_eq!(serde_json::to_string(&variant).unwrap(), wire);
            assert_eq!(serde_json::from_str::<SweepPhase>(wire).unwrap(), variant);
        }

        for (variant, wire) in [
            (ApiMode::ChatCompletions, "\"chat_completions\""),
            (ApiMode::AnthropicMessages, "\"anthropic_messages\""),
        ] {
            assert_eq!(serde_json::to_string(&variant).unwrap(), wire);
            assert_eq!(serde_json::from_str::<ApiMode>(wire).unwrap(), variant);
        }

        for (variant, wire) in [
            (EvidenceState::OutputLimit, "\"output_limit\""),
            (EvidenceState::WriteError, "\"write_error\""),
        ] {
            assert_eq!(serde_json::to_string(&variant).unwrap(), wire);
            assert_eq!(
                serde_json::from_str::<EvidenceState>(wire).unwrap(),
                variant
            );
        }

        assert_eq!(
            serde_json::to_string(&SubscriptionProvider::Native).unwrap(),
            "\"native\""
        );
        assert_eq!(
            serde_json::from_str::<SubscriptionProvider>("\"codex\"").unwrap(),
            SubscriptionProvider::Known(ModelProvider::Codex)
        );
        assert_eq!(
            serde_json::to_string(&MeteredProvider::List(vec![
                ModelProvider::DeepSeek,
                ModelProvider::OpenRouter
            ]))
            .unwrap(),
            "\"deepseek,openrouter\""
        );
        assert_eq!(
            serde_json::from_str::<MeteredProvider>("\"deepseek,openrouter\"").unwrap(),
            MeteredProvider::List(vec![ModelProvider::DeepSeek, ModelProvider::OpenRouter])
        );
    }
}
