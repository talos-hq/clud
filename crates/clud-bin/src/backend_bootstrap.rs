//! Backend executable resolution plus first-run bootstrap helpers.
//!
//! Keep installer prompting here rather than in the runner so every launch
//! path consumes the same resolved backend path before `LaunchPlan` is built.

use std::fmt;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::sync::{Deadline, Mutex};

use crate::backend::{self, Backend};
use crate::platform::host;
use crate::subprocess;
use crate::win_creation_flags::invisible_helper_creationflags;
use running_process::{
    CommandSpec, NativeProcess, ProcessConfig, ReadStatus, StderrMode, StdinMode,
};

const CLAUDE_POSIX_INSTALL_COMMAND: &str = "curl -fsSL https://claude.ai/install.sh | bash";
const CLAUDE_WINDOWS_POWERSHELL_INSTALL_COMMAND: &str = "irm https://claude.ai/install.ps1 | iex";
const CLAUDE_WINDOWS_CMD_INSTALL_COMMAND: &str =
    "curl -fsSL https://claude.ai/install.cmd -o install.cmd && install.cmd && del install.cmd";

const CODEX_POSIX_INSTALL_COMMAND: &str = "curl -fsSL https://chatgpt.com/codex/install.sh | sh";
const CODEX_LINUX_MANAGED_INSTALL_COMMAND: &str = "clud codex-update";
const CODEX_TRUSTED_INSTALLER_URL: &str = "https://releases.openai.com/codex/install.sh";
// Audited 2026-09-22. Update this only after reviewing the new installer.
const CODEX_TRUSTED_INSTALLER_SHA256: &str =
    "150e3cf675682efeaac115aa3747add3f27887896d04ce6d0b56478d8b428bf6";
const CODEX_WINDOWS_POWERSHELL_INSTALL_COMMAND: &str =
    "irm https://chatgpt.com/codex/install.ps1 | iex";
const DEEPSEEK_PROMPT: &str = "DeepSeek Harness is not installed.";
const ANTIGRAVITY_INSTALL_COMMAND: &str = "clud --antigravity install";

const MIN_UNIFIED_CLAUDE_CODE_VERSION: ClaudeCodeVersion = ClaudeCodeVersion {
    major: 2,
    minor: 1,
    patch: 223,
};

/// The version floor for the `CwdChanged` hook event, which Claude Code
/// introduced in 2.1.83. Older clients never fire it, so the backstop line
/// would sit inert.
const MIN_CWD_CHANGED_CLAUDE_CODE_VERSION: ClaudeCodeVersion = ClaudeCodeVersion {
    major: 2,
    minor: 1,
    patch: 83,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ClaudeCodeVersion {
    major: u64,
    minor: u64,
    patch: u64,
}

impl fmt::Display for ClaudeCodeVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallPlatform {
    MacOs,
    Linux,
    Windows,
}

impl InstallPlatform {
    pub fn current() -> Self {
        if host::WINDOWS {
            Self::Windows
        } else if host::MACOS {
            Self::MacOs
        } else {
            Self::Linux
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallerPlan {
    TrustedCodex,
    PosixShell {
        command: &'static str,
    },
    WindowsPowerShell {
        command: &'static str,
        cmd_fallback: Option<&'static str>,
    },
    /// clud's private npm prefix for DeepSeek Harness (#1829).
    ManagedDsh,
    /// Google's pinned SHA-256 verified Antigravity CLI installer.
    TrustedAntigravity,
    /// Charm's pinned, digest-verified Crush archive, downloaded into clud's
    /// managed harness directory on the first launch that selects Crush.
    ManagedCrush,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallLocation {
    HomeLocalBin {
        executable: &'static str,
    },
    UserProfileLocalBin {
        executable: &'static str,
    },
    LocalAppDataCodexBin,
    LocalAppDataAgyBin,
    /// The versioned clud-managed dsh prefix (#1829).
    ManagedDsh {
        windows: bool,
    },
    /// The pinned, clud-managed Crush tree (`crush_harness::provision`).
    ManagedCrush {
        windows: bool,
    },
}

impl InstallLocation {
    pub fn resolve(&self, env: &InstallPathEnv) -> Option<PathBuf> {
        match self {
            Self::HomeLocalBin { executable } => env
                .home
                .as_ref()
                .map(|home| home.join(".local").join("bin").join(executable)),
            Self::UserProfileLocalBin { executable } => env
                .user_profile
                .as_ref()
                .map(|home| home.join(".local").join("bin").join(executable)),
            Self::LocalAppDataCodexBin => env.local_app_data.as_ref().map(|root| {
                root.join("Programs")
                    .join("OpenAI")
                    .join("Codex")
                    .join("bin")
                    .join("codex.exe")
            }),
            Self::LocalAppDataAgyBin => env
                .local_app_data
                .as_ref()
                .map(|root| root.join("agy").join("bin").join("agy.exe")),
            Self::ManagedDsh { windows } => crate::home::resolve(
                *windows,
                env.user_profile.clone().map(Into::into),
                env.home.clone().map(Into::into),
                || None,
            )
            .map(|home| crate::dsh_harness::managed_executable(&home, *windows)),
            Self::ManagedCrush { windows } => crate::home::resolve(
                *windows,
                env.user_profile.clone().map(Into::into),
                env.home.clone().map(Into::into),
                || None,
            )
            .and_then(|home| crate::crush_harness::provision::managed_executable(&home)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InstallPathEnv {
    pub home: Option<PathBuf>,
    pub user_profile: Option<PathBuf>,
    pub local_app_data: Option<PathBuf>,
}

impl InstallPathEnv {
    pub fn current() -> Self {
        Self {
            home: std::env::var_os("HOME").map(PathBuf::from),
            user_profile: std::env::var_os("USERPROFILE").map(PathBuf::from),
            local_app_data: std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
        }
    }
}

/// How a backend's executable is provisioned during interactive bootstrap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum InstallerKind {
    #[serde(rename = "native")]
    Native,
    #[serde(rename = "standalone")]
    Standalone,
    #[serde(rename = "clud-managed npm prefix")]
    CludManagedNpmPrefix,
    #[serde(rename = "npm")]
    Npm,
    #[serde(rename = "clud-managed archive")]
    CludManagedArchive,
}

impl InstallerKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Standalone => "standalone",
            Self::CludManagedNpmPrefix => "clud-managed npm prefix",
            Self::Npm => "npm",
            Self::CludManagedArchive => "clud-managed archive",
        }
    }
}

impl std::fmt::Display for InstallerKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendInstallSpec {
    pub backend: Backend,
    pub platform: InstallPlatform,
    pub product_name: &'static str,
    pub vendor_name: &'static str,
    pub installer_kind: InstallerKind,
    pub prompt_text: &'static str,
    pub manual_install_command: &'static str,
    pub installer: InstallerPlan,
    pub fallback_location: InstallLocation,
}

impl BackendInstallSpec {
    pub fn for_backend(backend: Backend, platform: InstallPlatform) -> Self {
        match (backend, platform) {
            (Backend::Claude, InstallPlatform::MacOs | InstallPlatform::Linux) => Self {
                backend,
                platform,
                product_name: "Claude Code",
                vendor_name: "Anthropic",
                installer_kind: InstallerKind::Native,
                prompt_text:
                    "Claude Code is not installed. Install Anthropic's native Claude Code binary now?",
                manual_install_command: CLAUDE_POSIX_INSTALL_COMMAND,
                installer: InstallerPlan::PosixShell {
                    command: CLAUDE_POSIX_INSTALL_COMMAND,
                },
                fallback_location: InstallLocation::HomeLocalBin {
                    executable: "claude",
                },
            },
            (Backend::Claude, InstallPlatform::Windows) => Self {
                backend,
                platform,
                product_name: "Claude Code",
                vendor_name: "Anthropic",
                installer_kind: InstallerKind::Native,
                prompt_text:
                    "Claude Code is not installed. Install Anthropic's native Claude Code binary now?",
                manual_install_command: CLAUDE_WINDOWS_POWERSHELL_INSTALL_COMMAND,
                installer: InstallerPlan::WindowsPowerShell {
                    command: CLAUDE_WINDOWS_POWERSHELL_INSTALL_COMMAND,
                    cmd_fallback: Some(CLAUDE_WINDOWS_CMD_INSTALL_COMMAND),
                },
                fallback_location: InstallLocation::UserProfileLocalBin {
                    executable: "claude.exe",
                },
            },
            (Backend::Codex, InstallPlatform::MacOs | InstallPlatform::Linux) => Self {
                backend,
                platform,
                product_name: "Codex CLI",
                vendor_name: "OpenAI",
                installer_kind: InstallerKind::Standalone,
                prompt_text:
                    "Codex CLI is not installed. Install OpenAI's standalone Codex CLI now?",
                manual_install_command: if platform == InstallPlatform::Linux {
                    CODEX_LINUX_MANAGED_INSTALL_COMMAND
                } else {
                    CODEX_POSIX_INSTALL_COMMAND
                },
                installer: if platform == InstallPlatform::Linux {
                    InstallerPlan::TrustedCodex
                } else {
                    InstallerPlan::PosixShell {
                        command: CODEX_POSIX_INSTALL_COMMAND,
                    }
                },
                fallback_location: InstallLocation::HomeLocalBin {
                    executable: "codex",
                },
            },
            (Backend::Codex, InstallPlatform::Windows) => Self {
                backend,
                platform,
                product_name: "Codex CLI",
                vendor_name: "OpenAI",
                installer_kind: InstallerKind::Standalone,
                prompt_text:
                    "Codex CLI is not installed. Install OpenAI's standalone Codex CLI now?",
                manual_install_command: CODEX_WINDOWS_POWERSHELL_INSTALL_COMMAND,
                installer: InstallerPlan::WindowsPowerShell {
                    command: CODEX_WINDOWS_POWERSHELL_INSTALL_COMMAND,
                    cmd_fallback: None,
                },
                fallback_location: InstallLocation::LocalAppDataCodexBin,
            },
            (Backend::OpenCode, platform) => Self::for_opencode(platform),
            (Backend::Antigravity, platform) => Self::for_antigravity(platform),
            (Backend::Crush, platform) => Self::for_crush(platform),
            (Backend::DeepSeek, platform) => Self {
                backend,
                platform,
                product_name: "DeepSeek Harness",
                vendor_name: "DeepSeek AI",
                installer_kind: InstallerKind::CludManagedNpmPrefix,
                prompt_text: DEEPSEEK_PROMPT,
                manual_install_command: crate::dsh_harness::UPDATE_COMMAND,
                installer: InstallerPlan::ManagedDsh,
                fallback_location: InstallLocation::ManagedDsh {
                    windows: platform == InstallPlatform::Windows,
                },
            },
        }
    }

    fn for_opencode(platform: InstallPlatform) -> Self {
        Self {
            backend: Backend::OpenCode,
            platform,
            product_name: "OpenCode",
            vendor_name: "OpenCode",
            installer_kind: InstallerKind::Npm,
            prompt_text: "OpenCode is not installed. Install opencode-ai@1.19.5 with npm now?",
            manual_install_command: "npm install -g opencode-ai@1.19.5",
            installer: if platform == InstallPlatform::Windows {
                InstallerPlan::WindowsPowerShell {
                    command: "npm install -g opencode-ai@1.19.5",
                    cmd_fallback: None,
                }
            } else {
                InstallerPlan::PosixShell {
                    command: "npm install -g opencode-ai@1.19.5",
                }
            },
            fallback_location: InstallLocation::HomeLocalBin {
                executable: "opencode",
            },
        }
    }

    fn for_antigravity(platform: InstallPlatform) -> Self {
        let fallback_location = if platform == InstallPlatform::Windows {
            InstallLocation::LocalAppDataAgyBin
        } else {
            InstallLocation::HomeLocalBin { executable: "agy" }
        };
        Self {
            backend: Backend::Antigravity,
            platform,
            product_name: "Antigravity CLI",
            vendor_name: "Google",
            installer_kind: InstallerKind::Native,
            prompt_text:
                "Antigravity CLI (agy) is not installed. Install Google's Antigravity CLI now?",
            manual_install_command: ANTIGRAVITY_INSTALL_COMMAND,
            installer: InstallerPlan::TrustedAntigravity,
            fallback_location,
        }
    }

    fn for_crush(platform: InstallPlatform) -> Self {
        Self {
            backend: Backend::Crush,
            platform,
            product_name: "Crush",
            vendor_name: "Charm",
            installer_kind: InstallerKind::CludManagedArchive,
            prompt_text: "Crush is not installed; clud downloads its pinned release on first use.",
            manual_install_command: "npm install -g @charmland/crush",
            installer: InstallerPlan::ManagedCrush,
            fallback_location: InstallLocation::ManagedCrush {
                windows: platform == InstallPlatform::Windows,
            },
        }
    }

    /// Whether a missing backend is provisioned without the interactive
    /// check or the y/N prompt. Only Crush: selecting it is the consent.
    pub fn installs_without_prompt(&self) -> bool {
        matches!(self.installer, InstallerPlan::ManagedCrush)
    }

    pub fn prompt(&self) -> String {
        let text = if self.backend == Backend::DeepSeek {
            format!(
                "{} Install DeepSeek AI's dsh {} into clud's private prefix now?",
                self.prompt_text,
                crate::dsh_harness::DSH_VERSION
            )
        } else {
            self.prompt_text.to_string()
        };
        crate::yes_no::question(&text, crate::yes_no::Default::No)
    }

    fn fallback_path(&self, env: &InstallPathEnv) -> Option<PathBuf> {
        self.fallback_location.resolve(env)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendBootstrapError {
    BackendMissing {
        backend: Backend,
    },
    BackendMissingNonInteractive {
        backend: Backend,
        product_name: &'static str,
        install_command: &'static str,
    },
    BackendInstallDeclined {
        product_name: &'static str,
        install_command: &'static str,
    },
    BackendInstallerFailed {
        product_name: &'static str,
        message: String,
        install_command: &'static str,
    },
    BackendVerificationFailed {
        backend: Backend,
        product_name: &'static str,
        message: String,
        install_command: &'static str,
    },
}

impl BackendBootstrapError {
    pub fn exit_code(&self) -> i32 {
        1
    }
}

impl fmt::Display for BackendBootstrapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BackendMissing { backend } => write!(
                f,
                "error: {} not found on PATH. Install it or use --dry-run.",
                backend.executable_name()
            ),
            Self::BackendMissingNonInteractive {
                backend,
                product_name,
                install_command,
            } => write!(
                f,
                "error: {} not found on PATH. Install {product_name} with: {install_command}",
                backend.executable_name()
            ),
            Self::BackendInstallDeclined {
                product_name,
                install_command,
            } => write!(
                f,
                "error: {product_name} install declined. Install manually with: {install_command}"
            ),
            Self::BackendInstallerFailed {
                product_name,
                message,
                install_command,
            } => write!(
                f,
                "error: {product_name} install failed: {message}. Install manually with: {install_command}"
            ),
            Self::BackendVerificationFailed {
                backend,
                product_name,
                message,
                install_command,
            } => write!(
                f,
                "error: {product_name} installer completed, but clud could not verify {}: {message}. Install manually with: {install_command}",
                backend.executable_name()
            ),
        }
    }
}

pub trait BackendBootstrapHost {
    fn platform(&self) -> InstallPlatform;
    fn find_backend(&mut self, backend: Backend) -> Option<PathBuf>;
    fn run_backend_installer(&mut self, spec: &BackendInstallSpec) -> Result<(), String>;
    fn native_backend_path(&self, spec: &BackendInstallSpec) -> Option<PathBuf>;
    fn verify_backend(&mut self, backend: Backend, path: &Path) -> Result<(), String>;
    /// A binary left by clud's temp-home install fallback, consulted only
    /// after `PATH` and the native location miss.
    fn temp_install_path(&self, spec: &BackendInstallSpec) -> Option<PathBuf> {
        let _ = spec;
        None
    }
    /// A found `claude` that is a Node.js script whose interpreter cannot run
    /// it (Node.js 25 removed `SlowBuffer`, #3306).
    fn claude_node_incompatible(&mut self, _path: &Path) -> bool {
        false
    }
    /// Running macOS product version `(major, minor, patch)`, or `None` off macOS (#3529).
    fn macos_version(&self) -> Option<crate::macho_compat::OsVersion> {
        None
    }
    /// Whether the operator explicitly forced the pure-JS Claude Code fallback
    /// (`CLUD_CLAUDE_JS_FALLBACK=1`; #3529).
    fn force_claude_js_fallback(&self) -> bool {
        false
    }
    /// Reason an already-installed `claude` binary cannot run on this host
    /// (Node 25 script incompatibility #3306, Mach-O `minos` > host macOS #3529,
    /// or explicit `CLUD_CLAUDE_JS_FALLBACK=1`).
    fn claude_incompatible_reason(&mut self, path: &Path) -> Option<String> {
        if self.claude_node_incompatible(path) {
            return Some(
                "Claude Code is a Node.js script whose Node.js runtime cannot run it \
                 (Node.js 25 removed SlowBuffer; #3306)"
                    .to_string(),
            );
        }
        if let Some(reason) = crate::claude_js_fallback::needs_macos_fallback(
            path,
            self.macos_version(),
            host::AARCH64,
        ) {
            return Some(reason);
        }
        if self.force_claude_js_fallback()
            && self.claude_js_fallback_path().as_deref() != Some(path)
        {
            return Some(format!(
                "{}=1 requested clud's pinned pure-JS Claude Code runtime",
                crate::claude_js_fallback::FORCE_ENV
            ));
        }
        None
    }
    /// An already-installed private Node.js + pure-JS Claude Code fallback.
    fn claude_js_fallback_path(&mut self) -> Option<PathBuf> {
        None
    }
    /// Install the private Node.js + pure-JS Claude Code fallback and return
    /// its executable path.
    fn install_claude_js_fallback(&mut self) -> Result<PathBuf, String> {
        Err("Node.js fallback is not available".to_string())
    }
    /// Install the private Node.js + pure-JS Claude Code fallback with a
    /// specific compatibility diagnostic (#3529).
    fn install_claude_js_fallback_with_reason(&mut self, _reason: &str) -> Result<PathBuf, String> {
        self.install_claude_js_fallback()
    }
}

pub struct ProductionBackendBootstrapHost;

impl BackendBootstrapHost for ProductionBackendBootstrapHost {
    fn platform(&self) -> InstallPlatform {
        InstallPlatform::current()
    }

    fn find_backend(&mut self, backend: Backend) -> Option<PathBuf> {
        backend::find_backend(backend)
    }

    fn run_backend_installer(&mut self, spec: &BackendInstallSpec) -> Result<(), String> {
        run_backend_installer(spec)
    }

    fn native_backend_path(&self, spec: &BackendInstallSpec) -> Option<PathBuf> {
        spec.fallback_path(&InstallPathEnv::current())
    }

    fn verify_backend(&mut self, backend: Backend, path: &Path) -> Result<(), String> {
        verify_backend(backend, path)
    }

    fn temp_install_path(&self, spec: &BackendInstallSpec) -> Option<PathBuf> {
        match spec.backend {
            Backend::Claude => crate::claude_temp_home_install::discover()
                .or_else(crate::claude_js_fallback::discover),
            Backend::OpenCode => crate::claude_js_fallback::discover_managed_opencode(),
            _ => None,
        }
    }

    fn claude_node_incompatible(&mut self, path: &Path) -> bool {
        crate::claude_js_fallback::needs_node_fallback(path)
    }

    fn macos_version(&self) -> Option<crate::macho_compat::OsVersion> {
        host::macos_version()
    }

    fn force_claude_js_fallback(&self) -> bool {
        crate::claude_js_fallback::force_requested()
    }

    fn claude_js_fallback_path(&mut self) -> Option<PathBuf> {
        crate::claude_js_fallback::discover()
    }

    fn install_claude_js_fallback(&mut self) -> Result<PathBuf, String> {
        install_claude_js_fallback_for_node()
    }

    fn install_claude_js_fallback_with_reason(&mut self, reason: &str) -> Result<PathBuf, String> {
        install_claude_js_fallback_with_diagnostic(reason)
    }
}

/// Locate an already-installed backend for callers outside the install
/// flow. Same PATH-then-native-location rule the bootstrap gate uses, so a
/// stale `PATH` doesn't make a present binary look missing (issue #934).
pub fn locate_installed_backend(backend: Backend) -> Option<PathBuf> {
    let mut host = ProductionBackendBootstrapHost;
    let spec = BackendInstallSpec::for_backend(backend, host.platform());
    locate_backend(&mut host, backend, &spec)
}

/// Locate an already-installed backend: `PATH` first, then the documented
/// native install location for this platform.
///
/// Issue #934: both the pre-prompt gate and the post-install verification
/// go through here, so "installed" means the same thing on both sides. When
/// they disagreed, a PATH-only miss escalated to a full reinstall of a
/// binary that was already on disk.
pub(crate) fn locate_backend<H>(
    host: &mut H,
    backend: Backend,
    spec: &BackendInstallSpec,
) -> Option<PathBuf>
where
    H: BackendBootstrapHost + ?Sized,
{
    if let Some(path) = host.find_backend(backend) {
        return Some(prefer_node_fallback(host, backend, path));
    }
    if let Some(path) = host.native_backend_path(spec).filter(|path| path.is_file()) {
        return Some(prefer_node_fallback(host, backend, path));
    }
    host.temp_install_path(spec)
        .map(|path| prefer_node_fallback(host, backend, path))
}

/// #3306 / #3529: an incompatible `claude` (Node 25 script, Mach-O `minos` >
/// host macOS, or explicit `CLUD_CLAUDE_JS_FALLBACK=1`) is replaced by the
/// private Node.js fallback once that fallback is installed.
fn prefer_node_fallback<H>(host: &mut H, backend: Backend, path: PathBuf) -> PathBuf
where
    H: BackendBootstrapHost + ?Sized,
{
    if backend == Backend::Claude && host.claude_incompatible_reason(&path).is_some() {
        if let Some(fallback) = host.claude_js_fallback_path() {
            return fallback;
        }
    }
    path
}

fn proactive_claude_js_reason(
    macos_version: Option<crate::macho_compat::OsVersion>,
    force_js: bool,
) -> Option<String> {
    if force_js {
        return Some(format!(
            "{}=1 requested clud's pinned pure-JS Claude Code runtime",
            crate::claude_js_fallback::FORCE_ENV
        ));
    }
    let ver = macos_version?;
    if ver < crate::macho_compat::MACOS_13_0 {
        return Some(format!(
            "macOS {} is below macOS 13.0 required by Anthropic's native Claude Code binary \
             (dyld _ubrk_clone in libicucore.A.dylib)",
            crate::macho_compat::format_os_version(ver),
        ));
    }
    None
}

fn check_opencode_macos_compat(
    backend: Backend,
    dry_run: bool,
    macos_version: Option<crate::macho_compat::OsVersion>,
    spec: &BackendInstallSpec,
) -> Result<(), BackendBootstrapError> {
    if !dry_run && backend == Backend::OpenCode {
        if let Some(message) =
            crate::claude_js_fallback::opencode_macos_incompatibility(macos_version)
        {
            return Err(BackendBootstrapError::BackendInstallerFailed {
                product_name: spec.product_name,
                message,
                install_command: spec.manual_install_command,
            });
        }
    }
    Ok(())
}

fn check_claude_macos_floor(
    backend: Backend,
    macos_version: Option<crate::macho_compat::OsVersion>,
    aarch64: bool,
    spec: &BackendInstallSpec,
) -> Result<(), BackendBootstrapError> {
    if backend == Backend::Claude {
        if let Some(ver) = macos_version {
            let floor = crate::macho_compat::min_macos_floor(aarch64);
            if ver < floor {
                return Err(BackendBootstrapError::BackendInstallerFailed {
                    product_name: spec.product_name,
                    message: format!(
                        "macOS {} is below the macOS {} minimum required by clud's Node.js \
                         compatibility fallback",
                        crate::macho_compat::format_os_version(ver),
                        crate::macho_compat::format_os_version(floor),
                    ),
                    install_command: spec.manual_install_command,
                });
            }
        }
    }
    Ok(())
}

fn install_js_fallback_for<H: BackendBootstrapHost>(
    host: &mut H,
    spec: &BackendInstallSpec,
    reason: &str,
) -> Result<String, BackendBootstrapError> {
    let fallback = host
        .install_claude_js_fallback_with_reason(reason)
        .map_err(|message| BackendBootstrapError::BackendInstallerFailed {
            product_name: spec.product_name,
            message,
            install_command: spec.manual_install_command,
        })?;
    Ok(fallback.to_string_lossy().to_string())
}

pub fn resolve_backend_path<R, W, H>(
    backend: Backend,
    dry_run: bool,
    interactive: bool,
    input: &mut R,
    err: &mut W,
    host: &mut H,
) -> Result<String, BackendBootstrapError>
where
    R: BufRead,
    W: Write,
    H: BackendBootstrapHost,
{
    let spec = BackendInstallSpec::for_backend(backend, host.platform());
    check_opencode_macos_compat(backend, dry_run, host.macos_version(), &spec)?;

    // Issue #934: PATH first, then the documented native install location.
    if let Some(path) = locate_backend(host, backend, &spec) {
        if backend == Backend::Claude && !dry_run {
            if let Some(reason) = host.claude_incompatible_reason(Path::new(&path)) {
                check_claude_macos_floor(backend, host.macos_version(), host::AARCH64, &spec)?;
                return install_js_fallback_for(host, &spec, &reason);
            }
        }
        return Ok(path.to_string_lossy().to_string());
    }

    if dry_run {
        return Ok(backend.executable_name().to_string());
    }

    check_claude_macos_floor(backend, host.macos_version(), host::AARCH64, &spec)?;

    if !spec.installs_without_prompt() {
        if !interactive {
            return Err(BackendBootstrapError::BackendMissingNonInteractive {
                backend,
                product_name: spec.product_name,
                install_command: spec.manual_install_command,
            });
        }

        // Issue #934: name what was actually checked, so a false "not installed"
        // is diagnosable from the transcript instead of being a mystery.
        match host.native_backend_path(&spec) {
            Some(fallback) => writeln!(
                err,
                "[clud] {} not found on PATH, and no binary at {}",
                backend.executable_name(),
                fallback.display()
            ),
            None => writeln!(
                err,
                "[clud] {} not found on PATH",
                backend.executable_name()
            ),
        }
        .ok();
        write!(err, "\n{}", spec.prompt()).ok();
        err.flush().ok();

        if !read_yes(input) {
            return Err(BackendBootstrapError::BackendInstallDeclined {
                product_name: spec.product_name,
                install_command: spec.manual_install_command,
            });
        }

        if backend == Backend::Claude {
            if let Some(reason) =
                proactive_claude_js_reason(host.macos_version(), host.force_claude_js_fallback())
            {
                return install_js_fallback_for(host, &spec, &reason);
            }
        }
    }

    host.run_backend_installer(&spec).map_err(|message| {
        BackendBootstrapError::BackendInstallerFailed {
            product_name: spec.product_name,
            message,
            install_command: spec.manual_install_command,
        }
    })?;

    let Some(path) = locate_backend(host, backend, &spec) else {
        return Err(BackendBootstrapError::BackendVerificationFailed {
            backend,
            product_name: spec.product_name,
            message: format!(
                "installed binary was not found on PATH or at the default {} install location",
                spec.product_name
            ),
            install_command: spec.manual_install_command,
        });
    };

    host.verify_backend(backend, &path).map_err(|message| {
        BackendBootstrapError::BackendVerificationFailed {
            backend,
            product_name: spec.product_name,
            message,
            install_command: spec.manual_install_command,
        }
    })?;
    Ok(path.to_string_lossy().to_string())
}

fn read_yes<R: BufRead>(input: &mut R) -> bool {
    let mut line = String::new();
    if input.read_line(&mut line).is_err() {
        return false;
    }
    crate::yes_no::answer(&line, crate::yes_no::Default::No)
}

pub fn official_install_command(backend: Backend, platform: InstallPlatform) -> &'static str {
    BackendInstallSpec::for_backend(backend, platform).manual_install_command
}

pub fn official_claude_install_command() -> &'static str {
    official_install_command(Backend::Claude, InstallPlatform::current())
}

/// Only this fixed, hash-checked installer is given a system-tool PATH. Session
/// shells retain the removal shim; neither shell text nor a script path is an
/// argument to this entry point.
pub fn run_trusted_codex_update() -> i32 {
    match trusted_codex_update() {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("Codex update refused: {error}");
            1
        }
    }
}

fn trusted_codex_update() -> Result<(), String> {
    if !host::LINUX {
        return Err("Codex standalone update is supported here only on Linux".into());
    }
    let home = std::env::var_os("HOME").ok_or("HOME is required")?;
    let home = std::fs::canonicalize(home).map_err(|e| format!("cannot resolve HOME: {e}"))?;
    // An install download: no total deadline, only a stall (DD-246).
    let response = crate::install_stall::agent(5)
        .get(CODEX_TRUSTED_INSTALLER_URL)
        .call()
        .map_err(|e| format!("cannot fetch Codex installer: {e}"))?;
    if response.get_url() != CODEX_TRUSTED_INSTALLER_URL {
        return Err("Codex installer redirected away from the audited origin".to_string());
    }
    let mut script = Vec::new();
    crate::install_stall::StallReader::new(response.into_reader(), CODEX_TRUSTED_INSTALLER_URL)
        .take(128 * 1024 + 1)
        .read_to_end(&mut script)
        .map_err(|e| format!("cannot read Codex installer: {e}"))?;
    if script.len() > 128 * 1024 {
        return Err("Codex installer exceeds the reviewed size limit".to_string());
    }
    run_verified_codex_installer(&script, CODEX_TRUSTED_INSTALLER_SHA256, &home)
}

pub(crate) fn trusted_codex_update_env(
    home: &Path,
    original_path: Option<&str>,
    shell: Option<&str>,
) -> Vec<(String, String)> {
    let system_path = if Path::new("/run/current-system/sw/bin/mkdir").is_file() {
        "/run/current-system/sw/bin:/usr/bin:/bin"
    } else {
        "/usr/bin:/bin"
    };
    let mut path = system_path.to_string();
    let visible_bin = home.join(".local/bin");
    let visible_bin = visible_bin.to_string_lossy();
    if !visible_bin.contains(':')
        && original_path
            .is_some_and(|value| value.split(':').any(|part| part == visible_bin.as_ref()))
    {
        path.push(':');
        path.push_str(&visible_bin);
    }
    let mut env = vec![
        ("HOME".into(), home.to_string_lossy().into_owned()),
        ("PATH".into(), path),
        ("CODEX_NON_INTERACTIVE".into(), "1".into()),
    ];
    if let Some(shell) = shell {
        env.push(("SHELL".into(), shell.into()));
    }
    env
}

pub(crate) fn run_verified_codex_installer(
    script: &[u8],
    expected_sha256: &str,
    home: &Path,
) -> Result<(), String> {
    let parent_env: Vec<_> = std::env::vars().collect();
    run_verified_codex_installer_with_parent_env(script, expected_sha256, home, &parent_env)
}

pub(crate) fn run_verified_codex_installer_with_parent_env(
    script: &[u8],
    expected_sha256: &str,
    home: &Path,
    parent_env: &[(String, String)],
) -> Result<(), String> {
    use kernal_api::hash::Sha256Hasher as Sha256;
    let actual = format!("{:x}", Sha256::digest(script));
    if actual != expected_sha256 {
        return Err(format!(
            "installer contents changed (sha256 {actual}); review the new script before updating the pin"
        ));
    }
    let temp = kernal_api::platform::fs::TemporaryDirectory::new()
        .map_err(|e| format!("cannot stage installer: {e}"))?;
    let path = temp.path().join("install.sh");
    std::fs::write(&path, script).map_err(|e| format!("cannot write installer: {e}"))?;
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(vec!["/bin/sh".into(), path.to_string_lossy().into_owned()]),
        cwd: Some(home.to_path_buf()),
        env: Some(trusted_codex_update_env(
            home,
            parent_env
                .iter()
                .find(|(key, _)| key == "PATH")
                .map(|(_, value)| value.as_str()),
            parent_env
                .iter()
                .find(|(key, _)| key == "SHELL")
                .map(|(_, value)| value.as_str()),
        )),
        capture: false,
        stderr_mode: StderrMode::Stdout,
        creationflags: None,
        create_process_group: false,
        stdin_mode: StdinMode::Inherit,
        nice: None,
        address_space_limit_bytes: None,
    });
    process
        .start()
        .map_err(|e| format!("cannot start installer: {e}"))?;
    let code = subprocess::wait_or_terminate(&process, INSTALL_BUDGET)
        .map_err(|e| format!("cannot wait for installer: {e}"))?;
    if code == 0 {
        Ok(())
    } else {
        Err(format!("installer exited with {code}"))
    }
}

fn run_backend_installer(spec: &BackendInstallSpec) -> Result<(), String> {
    match spec.installer {
        InstallerPlan::TrustedCodex => trusted_codex_update(),
        InstallerPlan::PosixShell { command } => {
            if spec.backend == Backend::OpenCode {
                if let Some(err) =
                    crate::claude_js_fallback::opencode_macos_incompatibility(host::macos_version())
                {
                    return Err(err);
                }
            }
            let missing_cpu = host::missing_x86_features();
            match run_posix_installer(command, None) {
                Err(first)
                    if spec.backend == Backend::Claude
                        && is_native_binary_incompatibility(&first, &missing_cpu, host::MACOS) =>
                {
                    install_claude_js_fallback(&first, &missing_cpu)
                }
                Err(first)
                    if spec.backend == Backend::OpenCode
                        && installer_exit_code(&first) == Some(COMMAND_NOT_FOUND) =>
                {
                    let home = crate::home::user_home()
                        .ok_or("home directory unavailable for managed OpenCode install")?;
                    crate::claude_js_fallback::install_opencode_managed(&home).map(|_| ())
                }
                Err(first) if spec.backend == Backend::Claude && retries_in_temp_home(&first) => {
                    install_claude_in_temp_home(command).map_err(|second| {
                        format!(
                            "{first}; retrying with a temporary install home also failed: {second}"
                        )
                    })
                }
                other => other.map_err(|err| posix_installer_failure_with_cpu(err, &missing_cpu)),
            }
        }
        InstallerPlan::WindowsPowerShell {
            command,
            cmd_fallback,
        } => run_windows_powershell_installer(command, cmd_fallback, spec.backend),
        InstallerPlan::ManagedDsh => {
            let home = crate::dsh_harness::managed_home().ok_or("home directory unavailable")?;
            crate::dsh_harness::install(&home).map(|_| ())
        }
        InstallerPlan::TrustedAntigravity => crate::antigravity_cli::install_cli().map(|_| ()),
        InstallerPlan::ManagedCrush => {
            let home = crate::home::user_home()
                .ok_or("home directory unavailable for managed Crush install")?;
            crate::crush_harness::provision::install(&home)
                .map(|_| ())
                .map_err(|error| error.to_string())
        }
    }
}

fn run_posix_installer(
    command: &'static str,
    env: Option<Vec<(String, String)>>,
) -> Result<(), String> {
    run_interactive_command_with_env(CommandSpec::Argv(posix_installer_argv(command)), None, env)
}

/// Exit 127: the shell could not find a command (curl), not a full home.
const COMMAND_NOT_FOUND: i32 = 127;

/// Parse the numeric exit status from `run_interactive_command_with_env`'s error.
fn installer_exit_code(error: &str) -> Option<i32> {
    error
        .strip_prefix("command exited with ")
        .and_then(|code| code.parse::<i32>().ok())
}

/// Signal number when the installer died from a signal: shell-encoded
/// `128 + sig` (`129..=255`) or running-process's negative `-sig` (`< 0`).
fn installer_signal(code: i32) -> Option<i32> {
    if code < 0 {
        code.checked_neg()
    } else if (129..=255).contains(&code) {
        Some(code - 128)
    } else {
        None
    }
}

/// Whether a POSIX installer failure may be a small or unwritable home, the
/// only case the temp-home retry fixes. Missing curl (#2766), download/network
/// failures (#2768), signal deaths like SIGILL/SIGKILL/SIGINT (#3039), and
/// spawn errors are never fixed by moving `HOME` to `/tmp`.
fn retries_in_temp_home(error: &str) -> bool {
    let Some(code) = installer_exit_code(error) else {
        return false;
    };
    (1..=126).contains(&code) && !CURL_DOWNLOAD_FAILURES.contains(&code)
}

/// curl's network exit codes (resolve, connect, HTTP error, timeout, TLS,
/// receive). Under pipefail they surface as the installer's status (#2768).
const CURL_DOWNLOAD_FAILURES: [i32; 7] = [5, 6, 7, 22, 28, 35, 56];

/// Whether the installer failure indicates the native binary cannot execute on
/// this host: `SIGILL` (exit 132 / -4) anywhere, `SIGABRT` (exit 134 / -6) on
/// a host missing required x86_64 instruction set features (#3039), OR `SIGABRT`
/// on macOS (e.g. `dyld: Symbol not found: _ubrk_clone` on older macOS; #3529).
fn is_native_binary_incompatibility(error: &str, missing_cpu: &[&str], is_macos: bool) -> bool {
    match installer_exit_code(error).and_then(installer_signal) {
        Some(4) => true,
        Some(6) => !missing_cpu.is_empty() || is_macos,
        _ => false,
    }
}

#[cfg(test)]
fn is_cpu_incompatibility(error: &str, missing_cpu: &[&str]) -> bool {
    is_native_binary_incompatibility(error, missing_cpu, false)
}

fn signal_failure_message(sig: i32, code: i32, missing_cpu: &[&str]) -> String {
    match sig {
        2 => format!("installer was interrupted (SIGINT, exit {code})"),
        4 => {
            if missing_cpu.is_empty() {
                format!(
                    "the native binary crashed with SIGILL (Illegal instruction, exit {code}): \
                     this CPU or VM does not support the required instruction set \
                     (e.g. SSE4.2/AVX/AVX2 on x86_64); in a VM, enable host CPU passthrough"
                )
            } else {
                format!(
                    "the native binary crashed with SIGILL (Illegal instruction, exit {code}): \
                     this CPU is missing x86_64 instruction set features ({}) required by the \
                     native binary; in a VM, enable host CPU passthrough",
                    missing_cpu.join(", ")
                )
            }
        }
        6 if !missing_cpu.is_empty() => format!(
            "the native binary aborted with SIGABRT (exit {code}): this CPU is missing x86_64 \
             instruction set features ({}) required by the native binary; in a VM, enable host \
             CPU passthrough",
            missing_cpu.join(", ")
        ),
        9 => format!(
            "installer was killed with SIGKILL (exit {code}); \
             the system likely ran out of memory — free memory and rerun"
        ),
        11 => format!("installer crashed with SIGSEGV (segmentation fault, exit {code})"),
        15 => format!("installer was terminated (SIGTERM, exit {code})"),
        _ => format!("installer was killed by signal {sig} (exit {code})"),
    }
}

/// The installer failure as the user should read it: name a missing
/// downloader (#2766), a download error (#2768), or a fatal signal (#3039)
/// instead of a bare exit status.
#[cfg(test)]
fn posix_installer_failure(error: String) -> String {
    posix_installer_failure_with_cpu(error, &[])
}

fn posix_installer_failure_with_cpu(error: String, missing_cpu: &[&str]) -> String {
    let Some(code) = installer_exit_code(&error) else {
        return error;
    };
    if code == COMMAND_NOT_FOUND {
        "curl is not installed (the installer downloads with curl); install curl, then rerun"
            .to_string()
    } else if CURL_DOWNLOAD_FAILURES.contains(&code) {
        format!(
            "could not download the installer (curl exit {code}); check the network, then rerun"
        )
    } else if let Some(sig) = installer_signal(code) {
        signal_failure_message(sig, code, missing_cpu)
    } else {
        error
    }
}

/// Engage clud's private Node.js + pure-JS Claude Code fallback when the
/// installed `claude` is a Node.js script whose Node.js runtime cannot run it
/// (Node.js 25 removed `SlowBuffer`, crashing claude-code at startup; #3306).
fn install_claude_js_fallback_for_node() -> Result<PathBuf, String> {
    install_claude_js_fallback_with_diagnostic(
        "Claude Code is a Node.js script whose Node.js runtime cannot run it \
         (Node.js 25 removed SlowBuffer, crashing claude-code at startup; #3306)",
    )
}

fn install_claude_js_fallback_with_diagnostic(diag: &str) -> Result<PathBuf, String> {
    use crate::claude_js_fallback as js_fallback;
    let home = crate::home::user_home().ok_or_else(|| {
        "Node.js fallback for Claude Code: home directory unavailable".to_string()
    })?;
    let prefix = js_fallback::managed_prefix(&home);
    let selected_node = js_fallback::node_archive_for_macos(
        host::LINUX,
        host::MACOS,
        host::AARCH64,
        host::macos_version(),
    )
    .map_or(js_fallback::NODE_VERSION, |archive| archive.node_version);
    eprintln!(
        "{}",
        js_fallback::engaged_warning_for_node(diag, &prefix, selected_node)
    );
    match js_fallback::install(&home) {
        Ok(done) => {
            eprintln!("{}", js_fallback::installed_warning(&done));
            Ok(done.binary)
        }
        Err(err) => Err(format!(
            "{diag}; private Node.js fallback ({}@{}) also failed: {err}",
            js_fallback::CLAUDE_JS_PACKAGE,
            js_fallback::CLAUDE_JS_VERSION
        )),
    }
}

/// When the native Claude Code binary crashes with SIGILL (or SIGABRT on a CPU
/// missing required x86_64 instructions or on older macOS dyld), print the
/// diagnostic and fall back to clud's private Node.js + pure-JS Claude Code
/// install (#3039, #3529).
fn install_claude_js_fallback(first: &str, missing_cpu: &[&str]) -> Result<(), String> {
    let diag = if host::MACOS && missing_cpu.is_empty() {
        let os_note = host::macos_version()
            .map(|v| format!(" on macOS {}", crate::macho_compat::format_os_version(v)))
            .unwrap_or_default();
        format!(
            "the native Claude Code binary aborted{os_note} ({})",
            posix_installer_failure_with_cpu(first.to_string(), missing_cpu)
        )
    } else {
        posix_installer_failure_with_cpu(first.to_string(), missing_cpu)
    };
    install_claude_js_fallback_with_diagnostic(&diag).map(|_| ())
}

/// `curl … | bash` under pipefail, so a failed download (no curl, no
/// network) fails the installer instead of reporting bash's empty-input
/// success (#2762).
fn posix_installer_argv(command: &str) -> Vec<String> {
    vec![
        "bash".to_string(),
        "-c".to_string(),
        format!("set -o pipefail; {command}"),
    ]
}

/// The home volume of a live USB is too small for Claude Code; rerun the
/// installer with `HOME` in the (usually RAM-backed) temp dir and link the
/// binary back. See `claude_temp_home_install`.
fn install_claude_in_temp_home(command: &'static str) -> Result<(), String> {
    use crate::claude_temp_home_install as temp_install;
    let real_home = crate::home::user_home().ok_or("home directory unavailable")?;
    let temp_home = temp_install::create_temp_home()?;
    eprintln!("{}", temp_install::engaged_warning(&real_home, &temp_home));
    let parent: Vec<_> = std::env::vars().collect();
    let installed = run_posix_installer(
        command,
        Some(temp_install::installer_env(&parent, &temp_home)),
    )
    .and_then(|()| temp_install::finish(&temp_home, &real_home));
    match installed {
        Ok(done) => {
            eprintln!("{}", temp_install::installed_warning(&done));
            Ok(())
        }
        Err(err) => {
            let _ = std::fs::remove_dir_all(&temp_home);
            Err(err)
        }
    }
}

fn run_windows_powershell_installer(
    command: &'static str,
    cmd_fallback: Option<&'static str>,
    backend: Backend,
) -> Result<(), String> {
    let argv = vec![
        "powershell.exe".to_string(),
        "-NoProfile".to_string(),
        "-ExecutionPolicy".to_string(),
        "Bypass".to_string(),
        "-Command".to_string(),
        command.to_string(),
    ];

    match run_interactive_command(CommandSpec::Argv(argv), None) {
        Ok(()) => Ok(()),
        Err(first) => {
            let Some(fallback) = cmd_fallback else {
                return Err(first);
            };
            run_windows_cmd_installer(fallback, backend).map_err(|second| {
                format!("PowerShell installer failed ({first}); CMD fallback failed ({second})")
            })
        }
    }
}

fn run_windows_cmd_installer(command: &'static str, backend: Backend) -> Result<(), String> {
    if !host::WINDOWS {
        return Err("CMD fallback is only available on Windows".to_string());
    }
    let dir = std::env::temp_dir().join(format!(
        "clud-{}-install-{}",
        backend.executable_name(),
        std::process::id()
    ));
    std::fs::create_dir_all(&dir)
        .map_err(|err| format!("failed to create temp dir {}: {err}", dir.display()))?;
    let result = run_interactive_command(
        CommandSpec::Argv(vec![
            "cmd.exe".to_string(),
            "/D".to_string(),
            "/S".to_string(),
            "/C".to_string(),
            command.to_string(),
        ]),
        Some(dir.clone()),
    );
    let _ = std::fs::remove_dir_all(&dir);
    result
}

// Installers may download packages or wait for a user prompt, but must
// eventually release the launch that started them.
const INSTALL_BUDGET: Duration = Duration::from_secs(30 * 60);

fn run_interactive_command(command: CommandSpec, cwd: Option<PathBuf>) -> Result<(), String> {
    run_interactive_command_with_env(command, cwd, None)
}

fn run_interactive_command_with_env(
    command: CommandSpec,
    cwd: Option<PathBuf>,
    env: Option<Vec<(String, String)>>,
) -> Result<(), String> {
    let exit_code = inherited_command_status(command, cwd, env, Some(INSTALL_BUDGET))?;
    if exit_code == 0 {
        Ok(())
    } else {
        Err(format!("command exited with {exit_code}"))
    }
}

pub(crate) fn interactive_command_status(
    command: CommandSpec,
    cwd: Option<PathBuf>,
    env: Option<Vec<(String, String)>>,
) -> Result<i32, String> {
    inherited_command_status(command, cwd, env, None)
}

fn inherited_command_status(
    command: CommandSpec,
    cwd: Option<PathBuf>,
    env: Option<Vec<(String, String)>>,
    budget: Option<Duration>,
) -> Result<i32, String> {
    let process = NativeProcess::new(ProcessConfig {
        command,
        cwd,
        env,
        capture: false,
        stderr_mode: StderrMode::Stdout,
        creationflags: None,
        create_process_group: false,
        stdin_mode: StdinMode::Inherit,
        nice: None,
        address_space_limit_bytes: None,
    });
    process
        .start()
        .map_err(|err| format!("failed to start command: {err}"))?;
    match budget {
        Some(budget) => subprocess::wait_or_terminate(&process, budget),
        None => subprocess::wait_for_subprocess_exit(&process, Duration::from_secs(5)),
    }
    .map_err(|err| format!("failed to wait for command: {err}"))
}

fn verify_backend(backend: Backend, path: &Path) -> Result<(), String> {
    // A managed dsh runs on its private Node, which `--version` must see too.
    if backend == Backend::DeepSeek {
        if let Some(home) = crate::dsh_harness::managed_home() {
            if crate::dsh_harness::managed_bin_for(path, &home).is_some() {
                return crate::dsh_harness::verify(path);
            }
        }
    }
    let command = vec![path.to_string_lossy().to_string(), "--version".to_string()];
    let (exit_code, output) = run_captured_command(command)
        .map_err(|err| format!("failed to run {} --version: {err}", path.display()))?;
    if exit_code == 0 {
        Ok(())
    } else {
        Err(format!(
            "{} --version exited with {}; output: {}",
            path.display(),
            exit_code,
            output.trim()
        ))
    }
}

/// Unified model discovery accepts clud's synthetic IDs only in Claude Code
/// 2.1.223 and newer. Probe the executable selected by bootstrap so a stale
/// client fails before the launch-scoped gateway or any paid request starts.
pub fn require_unified_claude_version(path: &Path) -> Result<ClaudeCodeVersion, String> {
    require_claude_discovery_version(path, "unified routing")
}

/// The direct Codex-through-Claude route now uses the same synthetic model
/// discovery surface as unified routing, and therefore has the same client
/// floor.
pub fn require_codex_bridge_claude_version(path: &Path) -> Result<ClaudeCodeVersion, String> {
    require_claude_discovery_version(path, "Codex-through-Claude model discovery")
}

fn require_claude_discovery_version(
    path: &Path,
    feature: &str,
) -> Result<ClaudeCodeVersion, String> {
    let command = vec![path.to_string_lossy().to_string(), "--version".to_string()];
    let (exit_code, output) = run_captured_command(command).map_err(|error| {
        format!(
            "{feature} requires Claude Code >= {MIN_UNIFIED_CLAUDE_CODE_VERSION}, but the installed client version could not be checked: {error}"
        )
    })?;
    if exit_code != 0 {
        return Err(format!(
            "{feature} requires Claude Code >= {MIN_UNIFIED_CLAUDE_CODE_VERSION}, but the installed client's --version command exited with {exit_code}"
        ));
    }
    validate_claude_discovery_version_output(&output, feature)
}

#[cfg(test)]
fn validate_unified_claude_version_output(output: &str) -> Result<ClaudeCodeVersion, String> {
    validate_claude_discovery_version_output(output, "unified routing")
}

fn validate_claude_discovery_version_output(
    output: &str,
    feature: &str,
) -> Result<ClaudeCodeVersion, String> {
    let installed = parse_claude_code_version(output).ok_or_else(|| {
        format!(
            "{feature} requires Claude Code >= {MIN_UNIFIED_CLAUDE_CODE_VERSION}, but no installed version could be parsed from `claude --version`"
        )
    })?;
    if installed < MIN_UNIFIED_CLAUDE_CODE_VERSION {
        return Err(format!(
            "{feature} requires Claude Code >= {MIN_UNIFIED_CLAUDE_CODE_VERSION}; installed version is {installed}. Run `claude update` and retry"
        ));
    }
    Ok(installed)
}

fn parse_claude_code_version(output: &str) -> Option<ClaudeCodeVersion> {
    output
        .split(|character: char| !(character.is_ascii_digit() || character == '.'))
        .find_map(|candidate| {
            let mut parts = candidate.split('.');
            let major = parts.next()?.parse().ok()?;
            let minor = parts.next()?.parse().ok()?;
            let patch = parts.next()?.parse().ok()?;
            Some(ClaudeCodeVersion {
                major,
                minor,
                patch,
            })
        })
}

/// Whether the installed Claude Code can fire the `CwdChanged` hook event
/// (zackees/clud#967 Phase 5).
///
/// The backstop is hygiene, never correctness (DD-064), so the probe is
/// deliberately conservative: any failure — the binary missing or hanging,
/// output that will not parse, an older version — answers `false`, and the
/// launch simply registers no `CwdChanged` line.
#[must_use]
pub fn probe_claude_cwd_changed_support(claude_path: &Path) -> bool {
    probe_claude_code_version(claude_path)
        .is_some_and(|version| version >= MIN_CWD_CHANGED_CLAUDE_CODE_VERSION)
}

/// The version floor for the `WorktreeCreate` / `WorktreeRemove` hook events
/// (#1962, #1971), which Claude Code introduced in 2.1.50. Before 2.1.101 an
/// unrecognized hook event made Claude Code ignore a whole settings
/// document, so the lines must never reach an older client.
const MIN_WORKTREE_HOOKS_CLAUDE_CODE_VERSION: ClaudeCodeVersion = ClaudeCodeVersion {
    major: 2,
    minor: 1,
    patch: 50,
};

/// Whether `version` knows the `WorktreeCreate` / `WorktreeRemove` events.
#[must_use]
pub fn supports_worktree_hooks(version: ClaudeCodeVersion) -> bool {
    version >= MIN_WORKTREE_HOOKS_CLAUDE_CODE_VERSION
}

/// Whether the installed Claude Code can take clud's worktree hooks; any
/// probe failure answers `false`, which keeps Claude Code's own placement.
#[must_use]
pub fn probe_claude_worktree_hooks_support(claude_path: &Path) -> bool {
    probe_claude_code_version(claude_path).is_some_and(supports_worktree_hooks)
}

/// `claude --version`, parsed, once per binary per process: a launch asks
/// several questions of the same client. `None` on any failure. The probe
/// gives up after a few seconds rather than stall a launch.
#[must_use]
pub fn probe_claude_code_version(claude_path: &Path) -> Option<ClaudeCodeVersion> {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Option<ClaudeCodeVersion>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    const CACHE_ACQUIRE: Duration = Duration::from_millis(25);
    const CACHE_HOLD: Duration = Duration::from_millis(100);
    if let Some(found) = cache
        .lock_for(Deadline::after(CACHE_ACQUIRE), CACHE_HOLD)
        .ok()
        .and_then(|cache| cache.get(claude_path).copied())
    {
        return found;
    }
    let version = run_version_probe(claude_path);
    if let Ok(mut cache) = cache.lock_for(Deadline::after(CACHE_ACQUIRE), CACHE_HOLD) {
        cache.insert(claude_path.to_path_buf(), version);
    }
    version
}

fn run_version_probe(claude_path: &Path) -> Option<ClaudeCodeVersion> {
    const PROBE_BUDGET: Duration = Duration::from_secs(5);

    let process = subprocess::ManagedSubprocess::start_inheriting_env(
        vec![
            claude_path.to_string_lossy().into_owned(),
            "--version".to_string(),
        ],
        None,
        true,
        invisible_helper_creationflags(),
    )
    .ok()?;

    let deadline = std::time::Instant::now() + PROBE_BUDGET;
    let mut buf = Vec::<u8>::new();
    loop {
        if std::time::Instant::now() >= deadline {
            let _ = process.kill();
            return None;
        }
        match process.read_stdout(Some(Duration::from_millis(100))) {
            ReadStatus::Line(line) => buf.extend_from_slice(&line),
            ReadStatus::Timeout => {
                // Polling observes direct-root exit and closes its Job, while
                // reader threads may still be draining buffered final bytes —
                // same pattern as `run_captured_command`; the deadline above
                // is what bounds this loop.
                let _ = process.poll();
            }
            ReadStatus::Eof => break,
        }
    }

    let exit_code = process
        .wait(Some(Duration::from_secs(2)))
        .map_err(|_| ())
        .ok();
    if exit_code != Some(0) {
        return None;
    }
    parse_claude_code_version(&String::from_utf8_lossy(&buf))
}

pub(crate) fn run_captured_command(command: Vec<String>) -> Result<(i32, String), String> {
    let process = subprocess::ManagedSubprocess::start_inheriting_env(
        command,
        None,
        true,
        invisible_helper_creationflags(),
    )
    .map_err(|err| format!("failed to start command: {err}"))?;

    let mut buf = Vec::<u8>::new();
    loop {
        match process.read_stdout(Some(Duration::from_millis(100))) {
            ReadStatus::Line(line) => {
                buf.extend_from_slice(&line);
            }
            ReadStatus::Timeout => {
                // Polling observes direct-root exit and closes its Job, but
                // reader threads can still be draining buffered final bytes.
                // Continue until EOF synchronizes with both readers.
                let _ = process.poll();
            }
            ReadStatus::Eof => break,
        }
    }

    let exit_code = process
        .wait(Some(Duration::from_secs(30)))
        .map_err(|err| format!("failed to wait for command: {err}"))?;
    Ok((exit_code, String::from_utf8_lossy(&buf).into_owned()))
}

/// Like [`run_captured_command`] but bounded: a child still producing no EOF
/// after `limit` is killed and reported as an error (#2302 review: a stalled
/// `soldr` must not block the GC thread forever).
pub(crate) fn run_captured_command_with_deadline(
    command: Vec<String>,
    limit: Duration,
) -> Result<(i32, String), String> {
    let process = subprocess::ManagedSubprocess::start_inheriting_env(
        command,
        None,
        true,
        invisible_helper_creationflags(),
    )
    .map_err(|err| format!("failed to start command: {err}"))?;
    let drained = drain_until(
        std::time::Instant::now() + limit,
        || process.read_stdout(Some(Duration::from_millis(100))),
        || {
            let _ = process.poll();
        },
    );
    let Some(buf) = drained else {
        let _ = process.kill();
        return Err(format!("timed out after {}s", limit.as_secs()));
    };
    let exit_code = process
        .wait(Some(Duration::from_secs(30)))
        .map_err(|err| format!("failed to wait for command: {err}"))?;
    Ok((exit_code, String::from_utf8_lossy(&buf).into_owned()))
}

/// Read until EOF; `None` once `deadline` passes first.
fn drain_until(
    deadline: std::time::Instant,
    mut read: impl FnMut() -> ReadStatus<Vec<u8>>,
    mut on_timeout: impl FnMut(),
) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    loop {
        if std::time::Instant::now() >= deadline {
            return None;
        }
        match read() {
            ReadStatus::Line(line) => buf.extend_from_slice(&line),
            ReadStatus::Timeout => on_timeout(),
            ReadStatus::Eof => return Some(buf),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// #3039: signal deaths (SIGILL on non-AVX2 CPUs/VMs, SIGKILL on OOM,
    /// SIGINT on Ctrl+C, etc.) and spawn errors are never a full home; they
    /// skip the temp-home retry and explain the signal instead of raw codes.
    #[test]
    fn a_signal_killed_installer_never_retries_in_a_temp_home() {
        for code in [128, 130, 132, 134, 137, 139, 143, -2, -4, -9, -11, -15] {
            let error = format!("command exited with {code}");
            assert!(!retries_in_temp_home(&error), "{code}");
        }
        for code in [132, -4] {
            let msg = posix_installer_failure(format!("command exited with {code}"));
            assert!(msg.contains("SIGILL"), "{code}: {msg}");
            assert!(msg.contains("Illegal instruction"), "{code}: {msg}");
            assert!(msg.contains("AVX2"), "{code}: {msg}");
            assert!(msg.contains("CPU"), "{code}: {msg}");
        }
        for code in [137, -9] {
            let msg = posix_installer_failure(format!("command exited with {code}"));
            assert!(msg.contains("SIGKILL"), "{code}: {msg}");
            assert!(msg.contains("memory"), "{code}: {msg}");
        }
        for code in [130, -2] {
            let msg = posix_installer_failure(format!("command exited with {code}"));
            assert!(msg.contains("SIGINT"), "{code}: {msg}");
            assert!(msg.contains("interrupted"), "{code}: {msg}");
        }
        assert!(posix_installer_failure("command exited with 139".into()).contains("SIGSEGV"));
        assert!(posix_installer_failure("command exited with 143".into()).contains("SIGTERM"));
        let abrt = posix_installer_failure("command exited with 134".into());
        assert!(abrt.contains("signal 6") && abrt.contains("134"), "{abrt}");

        // With missing CPU features detected (e.g. qemu64 or non-AVX/SSE4.2 CPU),
        // both SIGILL (132) and Bun's SIGABRT (134) name the exact missing flags
        // and trigger the pure-JS fallback classifier.
        let missing = ["sse4.2", "popcnt", "avx", "avx2"];
        assert!(is_cpu_incompatibility("command exited with 132", &[]));
        assert!(is_cpu_incompatibility("command exited with -4", &[]));
        assert!(is_cpu_incompatibility("command exited with 134", &missing));
        assert!(!is_cpu_incompatibility("command exited with 134", &[]));
        assert!(!is_cpu_incompatibility("command exited with 137", &missing));
        let sigill = posix_installer_failure_with_cpu("command exited with 132".into(), &missing);
        assert!(sigill.contains("sse4.2, popcnt, avx, avx2"), "{sigill}");
        assert!(sigill.contains("SIGILL"), "{sigill}");
        let sigabrt = posix_installer_failure_with_cpu("command exited with 134".into(), &missing);
        assert!(
            sigabrt.contains("SIGABRT") && sigabrt.contains("avx2"),
            "{sigabrt}"
        );
    }

    /// #3039: a spawn/wait failure cannot be fixed by moving HOME, while
    /// write/permission/noexec exits (1, 23, 126) still retry in a temp home.
    #[test]
    fn spawn_errors_never_retry_in_temp_home_while_space_exits_do() {
        assert!(!retries_in_temp_home(
            "failed to start command: No such file or directory"
        ));
        assert!(!retries_in_temp_home("failed to wait for command: ECHILD"));
        for code in [1, 23, 126] {
            assert!(
                retries_in_temp_home(&format!("command exited with {code}")),
                "{code}"
            );
        }
    }

    /// #2768: a failed download is not a full home either.
    #[test]
    fn a_failed_download_never_retries_in_a_temp_home() {
        for code in [5, 6, 7, 22, 28, 35, 56] {
            let error = format!("command exited with {code}");
            assert!(!retries_in_temp_home(&error), "{code}");
            assert!(
                posix_installer_failure(error).contains("could not download"),
                "{code}"
            );
        }
    }

    /// #2766: a missing downloader is not a full home; it never retries in a
    /// temp home and names what is missing.
    #[test]
    fn a_missing_downloader_never_retries_in_a_temp_home() {
        let missing = "command exited with 127".to_string();
        assert!(!retries_in_temp_home(&missing));
        assert!(retries_in_temp_home("command exited with 1"));
        assert!(posix_installer_failure(missing).contains("curl is not installed"));
        assert_eq!(
            posix_installer_failure("command exited with 1".to_string()),
            "command exited with 1"
        );
    }

    /// #2762: the pipeline status must be curl's when curl fails.
    #[test]
    fn posix_installer_runs_under_pipefail() {
        let argv = posix_installer_argv(CLAUDE_POSIX_INSTALL_COMMAND);
        assert_eq!(argv[0], "bash");
        assert_eq!(argv[1], "-c");
        assert!(argv[2].starts_with("set -o pipefail; "), "{argv:?}");
        assert!(argv[2].ends_with(CLAUDE_POSIX_INSTALL_COMMAND));
    }
    use std::io;

    #[test]
    fn drain_until_gives_up_on_a_reader_that_never_finishes() {
        let started = std::time::Instant::now();
        let got = drain_until(
            started + Duration::from_millis(150),
            || ReadStatus::Timeout,
            || {},
        );
        assert!(got.is_none());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    /// #1962/#1971: `WorktreeCreate` exists from Claude Code 2.1.50.
    #[test]
    fn worktree_hooks_need_claude_code_2_1_50() {
        let version = |patch| ClaudeCodeVersion {
            major: 2,
            minor: 1,
            patch,
        };
        assert!(supports_worktree_hooks(version(50)));
        assert!(supports_worktree_hooks(version(300)));
        assert!(!supports_worktree_hooks(version(49)));
        assert_eq!(
            parse_claude_code_version("2.1.301 (Claude Code)").map(supports_worktree_hooks),
            Some(true)
        );
    }

    #[test]
    fn unified_claude_version_parser_accepts_supported_output_shapes() {
        assert_eq!(
            parse_claude_code_version("2.1.223 (Claude Code)"),
            Some(MIN_UNIFIED_CLAUDE_CODE_VERSION)
        );
        assert_eq!(
            parse_claude_code_version("Claude Code v2.2.0\n"),
            Some(ClaudeCodeVersion {
                major: 2,
                minor: 2,
                patch: 0,
            })
        );
        assert_eq!(parse_claude_code_version("Claude Code unknown"), None);
    }

    #[test]
    fn cwd_changed_probe_floor_is_the_event_introduction_version() {
        // 2.1.83 is the first Claude Code that fires `CwdChanged`; anything
        // older must not get the backstop line, and the probe must accept
        // exactly the floor and above.
        let floor = MIN_CWD_CHANGED_CLAUDE_CODE_VERSION;
        assert_eq!(
            floor,
            ClaudeCodeVersion {
                major: 2,
                minor: 1,
                patch: 83
            }
        );
        assert!(parse_claude_code_version("2.1.82").is_none_or(|v| v < floor));
        assert!(parse_claude_code_version("2.1.83").is_some_and(|v| v >= floor));
        assert!(parse_claude_code_version("2.2.0").is_some_and(|v| v >= floor));
        assert!(parse_claude_code_version("1.9.99").is_none_or(|v| v < floor));
        assert!(parse_claude_code_version("3.0.0").is_some_and(|v| v >= floor));
    }

    #[test]
    fn unified_claude_version_floor_rejects_every_older_discovery_build() {
        let error = validate_unified_claude_version_output("2.1.222").unwrap_err();
        assert!(error.contains("installed version is 2.1.222"), "{error}");
        assert!(error.contains("claude update"), "{error}");
        assert_eq!(
            validate_unified_claude_version_output("2.1.223").unwrap(),
            MIN_UNIFIED_CLAUDE_CODE_VERSION
        );
    }

    /// Issue #921's exact repro shape: a 2.1.212 client with the
    /// `(Claude Code)` suffix must be refused naming its version, the floor,
    /// and the remedy — and missing/unparseable output must refuse too, never
    /// a silent picker without connector rows.
    #[test]
    fn unified_claude_version_floor_rejects_the_212_repro_and_unparseable_output() {
        let error = validate_unified_claude_version_output("2.1.212 (Claude Code)").unwrap_err();
        assert!(error.contains("installed version is 2.1.212"), "{error}");
        assert!(error.contains("2.1.223"), "{error}");
        assert!(error.contains("claude update"), "{error}");
        for output in ["", "no version here"] {
            let error = validate_unified_claude_version_output(output).unwrap_err();
            assert!(
                error.contains("no installed version could be parsed"),
                "{error}"
            );
            assert!(error.contains("2.1.223"), "{error}");
        }
    }

    struct MockHost {
        platform: InstallPlatform,
        find_results: VecDeque<Option<PathBuf>>,
        find_calls: Vec<Backend>,
        installer_runs: Vec<Backend>,
        installer_result: Result<(), String>,
        native_path: Option<PathBuf>,
        /// Path the installer materializes when it runs. Models the real
        /// world, where the fallback location is empty *before* the install
        /// and populated after — the distinction the pre-prompt gate turns on.
        installer_creates: Option<PathBuf>,
        verified: Vec<(Backend, PathBuf)>,
        verify_result: Result<(), String>,
        temp_install: Option<PathBuf>,
        incompatible_claude: Option<PathBuf>,
        js_fallback: Option<PathBuf>,
        js_fallback_install: Option<PathBuf>,
        js_fallback_installs: usize,
        macos_version: Option<crate::macho_compat::OsVersion>,
        force_js_fallback: bool,
        last_fallback_reason: Option<String>,
    }

    impl Default for MockHost {
        fn default() -> Self {
            Self {
                platform: InstallPlatform::Linux,
                find_results: VecDeque::new(),
                find_calls: Vec::new(),
                installer_runs: Vec::new(),
                installer_result: Ok(()),
                native_path: None,
                installer_creates: None,
                verified: Vec::new(),
                verify_result: Ok(()),
                temp_install: None,
                incompatible_claude: None,
                js_fallback: None,
                js_fallback_install: None,
                js_fallback_installs: 0,
                macos_version: None,
                force_js_fallback: false,
                last_fallback_reason: None,
            }
        }
    }

    impl BackendBootstrapHost for MockHost {
        fn platform(&self) -> InstallPlatform {
            self.platform
        }

        fn find_backend(&mut self, backend: Backend) -> Option<PathBuf> {
            self.find_calls.push(backend);
            self.find_results.pop_front().unwrap_or(None)
        }

        fn run_backend_installer(&mut self, spec: &BackendInstallSpec) -> Result<(), String> {
            self.installer_runs.push(spec.backend);
            if self.installer_result.is_ok() {
                if let Some(path) = &self.installer_creates {
                    std::fs::write(path, b"mock").expect("installer writes binary");
                }
            }
            self.installer_result.clone()
        }

        fn native_backend_path(&self, spec: &BackendInstallSpec) -> Option<PathBuf> {
            let _ = spec;
            self.native_path.clone()
        }

        fn verify_backend(&mut self, backend: Backend, path: &Path) -> Result<(), String> {
            self.verified.push((backend, path.to_path_buf()));
            self.verify_result.clone()
        }

        fn temp_install_path(&self, _spec: &BackendInstallSpec) -> Option<PathBuf> {
            self.temp_install.clone()
        }

        fn claude_node_incompatible(&mut self, path: &Path) -> bool {
            self.incompatible_claude.as_deref() == Some(path)
        }

        fn macos_version(&self) -> Option<crate::macho_compat::OsVersion> {
            self.macos_version
        }

        fn force_claude_js_fallback(&self) -> bool {
            self.force_js_fallback
        }

        fn claude_js_fallback_path(&mut self) -> Option<PathBuf> {
            self.js_fallback.clone()
        }

        fn install_claude_js_fallback(&mut self) -> Result<PathBuf, String> {
            self.js_fallback_installs += 1;
            self.js_fallback_install
                .clone()
                .ok_or_else(|| "fallback install failed".to_string())
        }

        fn install_claude_js_fallback_with_reason(
            &mut self,
            reason: &str,
        ) -> Result<PathBuf, String> {
            self.last_fallback_reason = Some(reason.to_string());
            self.install_claude_js_fallback()
        }
    }

    /// #3306: a `claude` node script whose Node.js is too new (v25 removed
    /// `SlowBuffer`) is replaced by the ready private Node.js fallback.
    #[test]
    fn incompatible_node_claude_prefers_an_installed_private_node_fallback() {
        let broken = PathBuf::from("/opt/homebrew/bin/claude");
        let fallback = PathBuf::from("/home/u/.clud/harnesses/claude-js/2.1.112/bin/claude");
        let mut host = MockHost {
            find_results: VecDeque::from([Some(broken.clone())]),
            incompatible_claude: Some(broken),
            js_fallback: Some(fallback.clone()),
            ..Default::default()
        };
        let (path, err) = resolve_with(Backend::Claude, false, false, "", &mut host).expect("path");
        assert_eq!(path, fallback.to_string_lossy());
        assert!(err.is_empty(), "no prompt or warning: {err}");
        assert!(host.installer_runs.is_empty());
        assert_eq!(host.js_fallback_installs, 0);
    }

    /// #3306: when the private Node.js fallback is not installed yet, the
    /// broken Node.js `claude` triggers its install instead of launching a
    /// process that crashes before showing the TUI.
    #[test]
    fn incompatible_node_claude_installs_the_private_node_fallback() {
        let broken = PathBuf::from("/opt/homebrew/bin/claude");
        let fallback = PathBuf::from("/home/u/.clud/harnesses/claude-js/2.1.112/bin/claude");
        let mut host = MockHost {
            find_results: VecDeque::from([Some(broken.clone())]),
            incompatible_claude: Some(broken),
            js_fallback_install: Some(fallback.clone()),
            ..Default::default()
        };
        let (path, _err) =
            resolve_with(Backend::Claude, false, false, "", &mut host).expect("path");
        assert_eq!(path, fallback.to_string_lossy());
        assert_eq!(host.js_fallback_installs, 1);
        assert!(host.installer_runs.is_empty(), "no system installer rerun");
    }

    /// A compatible Node.js `claude` is launched as installed.
    #[test]
    fn compatible_claude_is_not_redirected_to_the_private_node_fallback() {
        let claude = PathBuf::from("/usr/local/bin/claude");
        let mut host = MockHost {
            find_results: VecDeque::from([Some(claude.clone())]),
            js_fallback: Some(PathBuf::from("/fallback/claude")),
            ..Default::default()
        };
        let (path, _err) =
            resolve_with(Backend::Claude, false, false, "", &mut host).expect("path");
        assert_eq!(path, claude.to_string_lossy());
        assert_eq!(host.js_fallback_installs, 0);
    }

    /// The temp-home fallback's binary is used, without a prompt, when
    /// `PATH` and `~/.local/bin/claude` both miss.
    #[test]
    fn temp_install_is_used_when_path_and_native_location_miss() {
        let temp = PathBuf::from("/tmp/clud-claude-home-x/.local/bin/claude");
        let mut host = MockHost {
            native_path: Some(PathBuf::from("/nonexistent/.local/bin/claude")),
            temp_install: Some(temp.clone()),
            ..Default::default()
        };
        let (path, err) = resolve_with(Backend::Claude, false, false, "", &mut host).expect("path");
        assert_eq!(path, temp.to_string_lossy());
        assert!(err.is_empty(), "no prompt: {err}");
        assert!(host.installer_runs.is_empty());
    }

    /// After a reboot wipes tmpfs, the link dangles and no temp home is
    /// left, so clud asks to install again.
    #[test]
    fn reboot_wiped_temp_install_prompts_to_install_again() {
        let home = kernal_api::platform::fs::TemporaryDirectory::new().expect("tempdir");
        let link = home.path().join("claude");
        if !crate::platform::host::WINDOWS {
            crate::platform::alias_link::symlink(Path::new("/nonexistent/claude"), &link)
                .expect("dangling link");
        }
        let mut host = MockHost {
            native_path: Some(link),
            installer_result: Err("declined in test".to_string()),
            ..Default::default()
        };
        let err = resolve_with(Backend::Claude, false, true, "n\n", &mut host).unwrap_err();
        assert!(matches!(
            err,
            BackendBootstrapError::BackendInstallDeclined { .. }
        ));
    }

    fn resolve_with(
        backend: Backend,
        dry_run: bool,
        interactive: bool,
        input: &str,
        host: &mut MockHost,
    ) -> Result<(String, String), BackendBootstrapError> {
        let mut input = io::Cursor::new(input.as_bytes().to_vec());
        let mut err = Vec::<u8>::new();
        let path = resolve_backend_path(backend, dry_run, interactive, &mut input, &mut err, host)?;
        Ok((path, String::from_utf8(err).expect("utf8")))
    }

    fn path_env() -> InstallPathEnv {
        InstallPathEnv {
            home: Some(PathBuf::from("/home/me")),
            user_profile: Some(PathBuf::from("C:/Users/me")),
            local_app_data: Some(PathBuf::from("C:/Users/me/AppData/Local")),
        }
    }

    #[test]
    fn claude_macos_install_spec_uses_posix_command_and_home_local_bin() {
        let spec = BackendInstallSpec::for_backend(Backend::Claude, InstallPlatform::MacOs);
        assert_eq!(spec.manual_install_command, CLAUDE_POSIX_INSTALL_COMMAND);
        assert_eq!(
            spec.prompt(),
            "Claude Code is not installed. Install Anthropic's native Claude Code binary now? [y/N]: "
        );
        assert_eq!(
            spec.installer,
            InstallerPlan::PosixShell {
                command: CLAUDE_POSIX_INSTALL_COMMAND
            }
        );
        assert_eq!(
            spec.fallback_path(&path_env()).unwrap(),
            PathBuf::from("/home/me/.local/bin/claude")
        );
    }

    #[test]
    fn claude_linux_install_spec_uses_posix_command_and_home_local_bin() {
        let spec = BackendInstallSpec::for_backend(Backend::Claude, InstallPlatform::Linux);
        assert_eq!(spec.manual_install_command, CLAUDE_POSIX_INSTALL_COMMAND);
        assert_eq!(
            spec.installer,
            InstallerPlan::PosixShell {
                command: CLAUDE_POSIX_INSTALL_COMMAND
            }
        );
        assert_eq!(
            spec.fallback_path(&path_env()).unwrap(),
            PathBuf::from("/home/me/.local/bin/claude")
        );
    }

    #[test]
    fn claude_windows_install_spec_uses_powershell_cmd_fallback_and_user_profile_path() {
        let spec = BackendInstallSpec::for_backend(Backend::Claude, InstallPlatform::Windows);
        assert_eq!(
            spec.manual_install_command,
            CLAUDE_WINDOWS_POWERSHELL_INSTALL_COMMAND
        );
        assert_eq!(
            spec.installer,
            InstallerPlan::WindowsPowerShell {
                command: CLAUDE_WINDOWS_POWERSHELL_INSTALL_COMMAND,
                cmd_fallback: Some(CLAUDE_WINDOWS_CMD_INSTALL_COMMAND)
            }
        );
        assert_eq!(
            spec.fallback_path(&path_env()).unwrap(),
            PathBuf::from("C:/Users/me")
                .join(".local")
                .join("bin")
                .join("claude.exe")
        );
    }

    #[test]
    fn codex_macos_install_spec_uses_standalone_command_and_home_local_bin() {
        let spec = BackendInstallSpec::for_backend(Backend::Codex, InstallPlatform::MacOs);
        assert_eq!(spec.manual_install_command, CODEX_POSIX_INSTALL_COMMAND);
        assert_eq!(
            spec.prompt(),
            "Codex CLI is not installed. Install OpenAI's standalone Codex CLI now? [y/N]: "
        );
        assert_eq!(
            spec.installer,
            InstallerPlan::PosixShell {
                command: CODEX_POSIX_INSTALL_COMMAND
            }
        );
        assert_eq!(
            spec.fallback_path(&path_env()).unwrap(),
            PathBuf::from("/home/me/.local/bin/codex")
        );
    }

    #[test]
    fn deepseek_install_spec_is_a_managed_prefix_with_clud_update_guidance() {
        for platform in [
            InstallPlatform::MacOs,
            InstallPlatform::Linux,
            InstallPlatform::Windows,
        ] {
            let spec = BackendInstallSpec::for_backend(Backend::DeepSeek, platform);
            let windows = platform == InstallPlatform::Windows;
            assert_eq!(spec.product_name, "DeepSeek Harness");
            assert_eq!(spec.manual_install_command, "clud dsh-update");
            assert_eq!(spec.installer, InstallerPlan::ManagedDsh);
            assert_eq!(
                spec.fallback_location,
                InstallLocation::ManagedDsh { windows }
            );
            assert_eq!(
                spec.fallback_path(&path_env()).unwrap(),
                // Windows resolves USERPROFILE first, like every clud path.
                crate::dsh_harness::managed_executable(
                    Path::new(if windows { "C:/Users/me" } else { "/home/me" }),
                    windows
                )
            );
            assert!(spec.prompt().contains(crate::dsh_harness::DSH_VERSION));
            assert!(spec.prompt().ends_with("[y/N]: "));
        }
    }

    #[test]
    fn codex_linux_install_spec_uses_standalone_command_and_home_local_bin() {
        let spec = BackendInstallSpec::for_backend(Backend::Codex, InstallPlatform::Linux);
        assert_eq!(
            spec.manual_install_command,
            CODEX_LINUX_MANAGED_INSTALL_COMMAND
        );
        assert_eq!(spec.installer, InstallerPlan::TrustedCodex);
        assert_eq!(
            spec.fallback_path(&path_env()).unwrap(),
            PathBuf::from("/home/me/.local/bin/codex")
        );
    }

    #[test]
    fn codex_windows_install_spec_uses_powershell_without_cmd_fallback_and_local_app_data_path() {
        let spec = BackendInstallSpec::for_backend(Backend::Codex, InstallPlatform::Windows);
        assert_eq!(
            spec.manual_install_command,
            CODEX_WINDOWS_POWERSHELL_INSTALL_COMMAND
        );
        assert_eq!(
            spec.installer,
            InstallerPlan::WindowsPowerShell {
                command: CODEX_WINDOWS_POWERSHELL_INSTALL_COMMAND,
                cmd_fallback: None
            }
        );
        assert_eq!(
            spec.fallback_path(&path_env()).unwrap(),
            PathBuf::from("C:/Users/me/AppData/Local")
                .join("Programs")
                .join("OpenAI")
                .join("Codex")
                .join("bin")
                .join("codex.exe")
        );
    }

    #[test]
    fn existing_backend_path_wins() {
        let mut host = MockHost {
            find_results: VecDeque::from([Some(PathBuf::from("/bin/claude"))]),
            ..Default::default()
        };
        let (path, prompt) =
            resolve_with(Backend::Claude, false, true, "", &mut host).expect("path");
        assert_eq!(path, "/bin/claude");
        assert!(prompt.is_empty());
        assert!(host.installer_runs.is_empty());
        assert!(host.verified.is_empty());
    }

    #[test]
    fn dry_run_uses_placeholder_without_installing() {
        for backend in Backend::ALL {
            let mut host = MockHost::default();
            let (path, prompt) = resolve_with(backend, true, true, "y\n", &mut host).expect("path");
            assert_eq!(path, backend.executable_name());
            assert!(prompt.is_empty());
            assert!(host.installer_runs.is_empty());
            assert!(host.verified.is_empty());
        }
    }

    #[test]
    fn claude_missing_noninteractive_prints_install_command() {
        let mut host = MockHost::default();
        let err = resolve_with(Backend::Claude, false, false, "", &mut host).unwrap_err();
        assert_eq!(
            err,
            BackendBootstrapError::BackendMissingNonInteractive {
                backend: Backend::Claude,
                product_name: "Claude Code",
                install_command: CLAUDE_POSIX_INSTALL_COMMAND
            }
        );
        assert!(err.to_string().contains("claude.ai/install"));
        assert!(host.installer_runs.is_empty());
    }

    #[test]
    fn codex_missing_noninteractive_prints_install_command() {
        let mut host = MockHost::default();
        let err = resolve_with(Backend::Codex, false, false, "", &mut host).unwrap_err();
        assert_eq!(
            err,
            BackendBootstrapError::BackendMissingNonInteractive {
                backend: Backend::Codex,
                product_name: "Codex CLI",
                install_command: CODEX_LINUX_MANAGED_INSTALL_COMMAND
            }
        );
        assert!(err.to_string().contains("clud codex-update"));
        assert!(host.installer_runs.is_empty());
    }

    #[test]
    fn deepseek_missing_interactively_prompts_and_installs_on_yes() {
        let mut host = MockHost::default();
        let _ = resolve_with(Backend::DeepSeek, false, true, "y\n", &mut host);
        assert_eq!(host.installer_runs, vec![Backend::DeepSeek]);
    }

    #[test]
    fn deepseek_missing_interactively_declined_installs_nothing() {
        for answer in ["n\n", "\n"] {
            let mut host = MockHost::default();
            let err = resolve_with(Backend::DeepSeek, false, true, answer, &mut host).unwrap_err();
            assert!(matches!(
                err,
                BackendBootstrapError::BackendInstallDeclined { .. }
            ));
            assert!(err.to_string().contains("clud dsh-update"));
            assert!(host.installer_runs.is_empty());
        }
    }

    #[test]
    fn deepseek_missing_noninteractively_names_the_managed_install() {
        let mut host = MockHost::default();
        let err = resolve_with(Backend::DeepSeek, false, false, "y\n", &mut host).unwrap_err();
        assert!(err.to_string().contains("clud dsh-update"));
        assert!(host.installer_runs.is_empty());
    }

    #[test]
    fn deepseek_dry_run_neither_prompts_nor_installs() {
        let mut host = MockHost::default();
        let (path, _) = resolve_with(Backend::DeepSeek, true, true, "y\n", &mut host).unwrap();
        assert_eq!(path, "dsh");
        assert!(host.installer_runs.is_empty());
    }

    #[test]
    fn deepseek_in_the_managed_prefix_only_is_used_without_a_prompt() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let managed = dir.path().join("dsh");
        std::fs::write(&managed, b"managed").unwrap();
        let mut host = MockHost {
            native_path: Some(managed.clone()),
            ..MockHost::default()
        };
        let (path, transcript) =
            resolve_with(Backend::DeepSeek, false, true, "", &mut host).unwrap();
        assert_eq!(PathBuf::from(path), managed);
        assert!(transcript.is_empty());
        assert!(host.installer_runs.is_empty());
    }

    #[test]
    fn deepseek_on_path_wins_over_the_managed_prefix() {
        let mut host = MockHost {
            find_results: VecDeque::from([Some(PathBuf::from("/usr/local/bin/dsh"))]),
            native_path: Some(PathBuf::from("/never/used")),
            ..MockHost::default()
        };
        let (path, _) = resolve_with(Backend::DeepSeek, false, true, "", &mut host).unwrap();
        assert_eq!(path, "/usr/local/bin/dsh");
    }

    #[test]
    fn interactive_decline_does_not_install() {
        for backend in [Backend::Claude, Backend::Codex] {
            let mut host = MockHost::default();
            let err = resolve_with(backend, false, true, "n\n", &mut host).unwrap_err();
            assert!(matches!(
                err,
                BackendBootstrapError::BackendInstallDeclined { .. }
            ));
            assert!(host.installer_runs.is_empty());
            assert!(host.verified.is_empty());
        }
    }

    #[test]
    fn interactive_accept_installs_verifies_and_returns_path_from_path() {
        for backend in [Backend::Claude, Backend::Codex] {
            let installed =
                PathBuf::from(format!("/home/me/.local/bin/{}", backend.executable_name()));
            let mut host = MockHost {
                find_results: VecDeque::from([None, Some(installed.clone())]),
                installer_result: Ok(()),
                verify_result: Ok(()),
                ..Default::default()
            };
            let (path, prompt) =
                resolve_with(backend, false, true, "yes\n", &mut host).expect("path");
            assert_eq!(path, installed.to_string_lossy());
            // #2002: one empty line separates diagnostics from the question.
            // The answer is typed on the question's own line.
            let expected_prompt = format!(
                "\n\n{}",
                BackendInstallSpec::for_backend(backend, InstallPlatform::Linux).prompt()
            );
            assert!(
                prompt.ends_with(&expected_prompt),
                "prompt must be the last thing written, got: {prompt:?}"
            );
            assert!(
                !prompt.contains("\n\n\n"),
                "prompt must have exactly one separating blank line, got: {prompt:?}"
            );
            assert!(
                prompt.contains("not found on PATH"),
                "diagnostic must precede the prompt, got: {prompt:?}"
            );
            assert_eq!(host.installer_runs, vec![backend]);
            assert_eq!(host.verified, vec![(backend, installed)]);
        }
    }

    #[test]
    fn selected_backend_isolation_installs_only_the_selected_backend() {
        let codex_path = PathBuf::from("/home/me/.local/bin/codex");
        let mut host = MockHost {
            find_results: VecDeque::from([None, Some(codex_path.clone())]),
            installer_result: Ok(()),
            verify_result: Ok(()),
            ..Default::default()
        };
        let (path, _) = resolve_with(Backend::Codex, false, true, "y\n", &mut host).expect("path");
        assert_eq!(path, codex_path.to_string_lossy());
        assert_eq!(host.find_calls, vec![Backend::Codex, Backend::Codex]);
        assert_eq!(host.installer_runs, vec![Backend::Codex]);
        assert_eq!(host.verified, vec![(Backend::Codex, codex_path)]);
    }

    #[test]
    fn installer_failure_reports_manual_command() {
        let mut host = MockHost {
            installer_result: Err("network down".to_string()),
            ..Default::default()
        };
        let err = resolve_with(Backend::Codex, false, true, "y\n", &mut host).unwrap_err();
        assert!(matches!(
            err,
            BackendBootstrapError::BackendInstallerFailed { .. }
        ));
        assert!(err.to_string().contains("network down"));
        assert!(err.to_string().contains("clud codex-update"));
    }

    #[test]
    fn verification_failure_rejects_install() {
        let installed = PathBuf::from("/home/me/.local/bin/claude");
        let mut host = MockHost {
            find_results: VecDeque::from([None, Some(installed.clone())]),
            installer_result: Ok(()),
            verify_result: Err("bad version".to_string()),
            ..Default::default()
        };
        let err = resolve_with(Backend::Claude, false, true, "y\n", &mut host).unwrap_err();
        assert!(matches!(
            err,
            BackendBootstrapError::BackendVerificationFailed { .. }
        ));
        assert!(err.to_string().contains("bad version"));
        assert_eq!(host.verified, vec![(Backend::Claude, installed)]);
    }

    #[test]
    fn path_fallback_uses_documented_native_install_location() {
        for backend in [Backend::Claude, Backend::Codex] {
            let temp = kernal_api::platform::fs::TemporaryDirectory::new().expect("tempdir");
            let native = temp.path().join(if crate::platform::host::WINDOWS {
                format!("{}.exe", backend.executable_name())
            } else {
                backend.executable_name().to_string()
            });
            // The binary does NOT exist yet — the installer materializes it.
            // (Pre-writing it here would now short-circuit at the pre-prompt
            // gate and never exercise the post-install fallback.)
            let mut host = MockHost {
                find_results: VecDeque::from([None, None]),
                installer_result: Ok(()),
                native_path: Some(native.clone()),
                installer_creates: Some(native.clone()),
                verify_result: Ok(()),
                ..Default::default()
            };
            let (path, _) = resolve_with(backend, false, true, "Y\n", &mut host).expect("path");
            assert_eq!(path, native.to_string_lossy());
            assert_eq!(host.verified, vec![(backend, native)]);
            assert_eq!(host.installer_runs, vec![backend]);
        }
    }

    /// Issue #934: the binary is already at the documented native install
    /// location but missing from `PATH` (stale shell env, an updater
    /// mid-swap). clud must use it as-is — no prompt, no reinstall.
    #[test]
    fn existing_native_install_is_used_when_path_lookup_misses() {
        for backend in [Backend::Claude, Backend::Codex] {
            let temp = kernal_api::platform::fs::TemporaryDirectory::new().expect("tempdir");
            let native = temp.path().join(if crate::platform::host::WINDOWS {
                format!("{}.exe", backend.executable_name())
            } else {
                backend.executable_name().to_string()
            });
            std::fs::write(&native, b"mock").expect("write native path");
            let mut host = MockHost {
                find_results: VecDeque::from([None]),
                native_path: Some(native.clone()),
                ..Default::default()
            };

            // Empty stdin: if this prompted, `read_yes` would see EOF and the
            // call would fail as declined rather than resolving.
            let (path, err) = resolve_with(backend, false, true, "", &mut host).expect("path");

            assert_eq!(path, native.to_string_lossy());
            assert!(
                host.installer_runs.is_empty(),
                "must not reinstall a backend that is already on disk"
            );
            assert!(
                !err.contains("is not installed"),
                "must not claim the backend is missing, got: {err:?}"
            );
        }
    }

    /// The diagnostic names the fallback location it checked, so a false
    /// "not installed" is debuggable from the transcript alone.
    #[test]
    fn missing_backend_prompt_reports_the_locations_checked() {
        let temp = kernal_api::platform::fs::TemporaryDirectory::new().expect("tempdir");
        let absent = temp.path().join("claude-not-here");
        let mut host = MockHost {
            find_results: VecDeque::from([None]),
            native_path: Some(absent.clone()),
            ..Default::default()
        };

        let mut input = io::Cursor::new(b"n\n".to_vec());
        let mut buf = Vec::<u8>::new();
        let _ = resolve_backend_path(
            Backend::Claude,
            false,
            true,
            &mut input,
            &mut buf,
            &mut host,
        );

        let text = String::from_utf8(buf).expect("utf8");
        assert!(text.contains("not found on PATH"), "got: {text:?}");
        assert!(
            text.contains(&absent.display().to_string()),
            "diagnostic must name the fallback path checked, got: {text:?}"
        );
    }

    #[test]
    fn antigravity_install_spec_resolves_native_locations_and_discovers_binary() {
        let unix = BackendInstallSpec::for_backend(Backend::Antigravity, InstallPlatform::Linux);
        assert_eq!(unix.product_name, "Antigravity CLI");
        assert_eq!(unix.installer, InstallerPlan::TrustedAntigravity);
        assert_eq!(
            unix.fallback_location.resolve(&InstallPathEnv {
                home: Some(PathBuf::from("/home/tester")),
                ..Default::default()
            }),
            Some(PathBuf::from("/home/tester/.local/bin/agy"))
        );

        let win = BackendInstallSpec::for_backend(Backend::Antigravity, InstallPlatform::Windows);
        assert_eq!(win.installer, InstallerPlan::TrustedAntigravity);
        assert_eq!(
            win.fallback_location.resolve(&InstallPathEnv {
                local_app_data: Some(PathBuf::from("C:/Users/tester/AppData/Local")),
                ..Default::default()
            }),
            Some(PathBuf::from(
                "C:/Users/tester/AppData/Local/agy/bin/agy.exe"
            ))
        );

        let temp = kernal_api::platform::fs::TemporaryDirectory::new().expect("tempdir");
        let native = temp.path().join("agy");
        std::fs::write(&native, b"mock agy").expect("write mock agy");
        let mut host = MockHost {
            find_results: VecDeque::from([None]),
            native_path: Some(native.clone()),
            ..Default::default()
        };
        let (path, _) = resolve_with(Backend::Antigravity, false, true, "", &mut host).unwrap();
        assert_eq!(path, native.to_string_lossy());
        assert!(host.installer_runs.is_empty());

        let mut install_host = MockHost {
            find_results: VecDeque::from([None, Some(PathBuf::from("/usr/local/bin/agy"))]),
            ..Default::default()
        };
        let (installed, _) =
            resolve_with(Backend::Antigravity, false, true, "y\n", &mut install_host).unwrap();
        assert_eq!(installed, "/usr/local/bin/agy");
        assert_eq!(install_host.installer_runs, vec![Backend::Antigravity]);
    }

    fn synthetic_macos_13_macho() -> Vec<u8> {
        let mut out = Vec::with_capacity(56);
        out.extend_from_slice(&0xFEED_FACFu32.to_le_bytes()); // MH_MAGIC_64
        out.extend_from_slice(&0x0100_000Cu32.to_le_bytes()); // CPU_TYPE_ARM64
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
        out.extend_from_slice(&1u32.to_le_bytes()); // ncmds = 1
        out.extend_from_slice(&24u32.to_le_bytes()); // sizeofcmds
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        // LC_BUILD_VERSION: minos 13.0.0, sdk 15.0.0
        out.extend_from_slice(&0x32u32.to_le_bytes());
        out.extend_from_slice(&24u32.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&(13u32 << 16).to_le_bytes());
        out.extend_from_slice(&(15u32 << 16).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out
    }

    #[test]
    fn issue_3529_macos_sigabrt_triggers_claude_js_fallback_without_missing_cpu() {
        assert!(is_native_binary_incompatibility(
            "command exited with 134",
            &[],
            true
        ));
        assert!(is_native_binary_incompatibility(
            "command exited with -6",
            &[],
            true
        ));
        assert!(!is_native_binary_incompatibility(
            "command exited with 134",
            &[],
            false
        ));
    }

    #[test]
    fn issue_3529_existing_native_claude_with_minos_13_is_bypassed_on_macos_12() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let native = dir.path().join("claude");
        std::fs::write(&native, synthetic_macos_13_macho()).unwrap();
        let fallback = PathBuf::from("/Users/rmdg/.clud/harnesses/claude-js/2.1.112/bin/claude");

        let mut host = MockHost {
            platform: InstallPlatform::MacOs,
            find_results: VecDeque::from([Some(native)]),
            macos_version: Some((12, 7, 6)),
            js_fallback_install: Some(fallback.clone()),
            ..Default::default()
        };
        let (resolved, _) = resolve_with(Backend::Claude, false, true, "", &mut host).unwrap();
        assert_eq!(resolved, fallback.to_string_lossy());
        assert_eq!(host.js_fallback_installs, 1);
        assert!(host.installer_runs.is_empty());
        assert!(
            host.last_fallback_reason
                .as_deref()
                .is_some_and(|r| r.contains("13.0.0") && r.contains("12.7.6")),
            "{:?}",
            host.last_fallback_reason
        );
    }

    #[test]
    fn issue_3529_proactive_macos_12_skips_native_installer_and_uses_js_fallback() {
        let fallback = PathBuf::from("/Users/rmdg/.clud/harnesses/claude-js/2.1.112/bin/claude");
        let mut host = MockHost {
            platform: InstallPlatform::MacOs,
            find_results: VecDeque::from([None]),
            macos_version: Some((12, 7, 6)),
            js_fallback_install: Some(fallback.clone()),
            ..Default::default()
        };
        let (resolved, _) = resolve_with(Backend::Claude, false, true, "y\n", &mut host).unwrap();
        assert_eq!(resolved, fallback.to_string_lossy());
        assert_eq!(host.js_fallback_installs, 1);
        assert!(
            host.installer_runs.is_empty(),
            "must skip doomed native installer on macOS < 13.0"
        );
    }

    #[test]
    fn issue_3529_macos_under_floor_fails_fast_before_download() {
        let spec = BackendInstallSpec::for_backend(Backend::Claude, InstallPlatform::MacOs);
        // Intel 2017 Mac on 10.15 Catalina is supported; 10.14 Mojave fails fast.
        assert!(check_claude_macos_floor(Backend::Claude, Some((10, 15, 7)), false, &spec).is_ok());
        let intel_err =
            check_claude_macos_floor(Backend::Claude, Some((10, 14, 6)), false, &spec).unwrap_err();
        assert!(
            intel_err.to_string().contains("10.14.6") && intel_err.to_string().contains("10.15.0"),
            "{intel_err}"
        );
        // Apple Silicon floor is 11.0.0.
        let arm_err =
            check_claude_macos_floor(Backend::Claude, Some((10, 15, 7)), true, &spec).unwrap_err();
        assert!(
            arm_err.to_string().contains("10.15.7") && arm_err.to_string().contains("11.0.0"),
            "{arm_err}"
        );

        let mut host = MockHost {
            platform: InstallPlatform::MacOs,
            find_results: VecDeque::from([None]),
            macos_version: Some((10, 14, 6)),
            ..Default::default()
        };
        let err = resolve_with(Backend::Claude, false, true, "y\n", &mut host).unwrap_err();
        assert!(err.to_string().contains("10.14.6"), "{err}");
        assert!(host.installer_runs.is_empty());
        assert_eq!(host.js_fallback_installs, 0);
    }

    #[test]
    fn issue_3529_force_claude_js_fallback_overrides_existing_claude() {
        let fallback = PathBuf::from("/home/u/.clud/harnesses/claude-js/2.1.112/bin/claude");
        let mut host = MockHost {
            platform: InstallPlatform::Linux,
            find_results: VecDeque::from([Some(PathBuf::from("/usr/local/bin/claude"))]),
            force_js_fallback: true,
            js_fallback_install: Some(fallback.clone()),
            ..Default::default()
        };
        let (resolved, _) = resolve_with(Backend::Claude, false, true, "", &mut host).unwrap();
        assert_eq!(resolved, fallback.to_string_lossy());
        assert_eq!(host.js_fallback_installs, 1);
    }

    #[test]
    fn issue_3529_opencode_fails_fast_on_macos_under_13_with_guidance() {
        let mut host = MockHost {
            platform: InstallPlatform::MacOs,
            macos_version: Some((12, 7, 6)),
            ..Default::default()
        };
        let err = resolve_with(Backend::OpenCode, false, true, "y\n", &mut host).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("13.0"), "{text}");
        assert!(text.contains("_ubrk_clone"), "{text}");
        assert!(
            text.contains(crate::claude_js_fallback::FORCE_ENV),
            "{text}"
        );
    }

    /// Selecting Crush is the consent: a missing Crush installs without
    /// reading input, interactive or not, and without the prompt text.
    #[test]
    fn missing_crush_installs_without_reading_input_interactive_or_not() {
        for interactive in [true, false] {
            let temp = kernal_api::platform::fs::TemporaryDirectory::new().expect("tempdir");
            let binary = temp.path().join("crush");
            let mut host = MockHost {
                find_results: VecDeque::from([None, Some(binary.clone())]),
                installer_creates: Some(binary.clone()),
                ..Default::default()
            };
            let (path, err) =
                resolve_with(Backend::Crush, false, interactive, "", &mut host).expect("installs");
            assert_eq!(path, binary.to_string_lossy());
            assert_eq!(
                host.installer_runs,
                vec![Backend::Crush],
                "interactive={interactive}"
            );
            assert!(!err.contains("Crush is not installed"), "{err}");
        }
    }

    #[test]
    fn crush_dry_run_names_the_bare_executable_and_never_installs() {
        let mut host = MockHost {
            find_results: VecDeque::from([None]),
            ..Default::default()
        };
        let (path, _) = resolve_with(Backend::Crush, true, true, "", &mut host).expect("dry run");
        assert_eq!(path, "crush");
        assert!(host.installer_runs.is_empty());
    }

    #[test]
    fn opencode_still_asks_before_installing() {
        let mut host = MockHost {
            find_results: VecDeque::from([None]),
            ..Default::default()
        };
        let error =
            resolve_with(Backend::OpenCode, false, true, "n\n", &mut host).expect_err("declined");
        assert!(
            matches!(error, BackendBootstrapError::BackendInstallDeclined { .. }),
            "{error:?}"
        );
        assert!(host.installer_runs.is_empty());
    }

    #[test]
    fn crush_spec_skips_the_prompt_only_for_the_managed_archive() {
        let platform = InstallPlatform::Linux;
        assert!(BackendInstallSpec::for_backend(Backend::Crush, platform).installs_without_prompt());
        for backend in [
            Backend::Claude,
            Backend::OpenCode,
            Backend::Antigravity,
            Backend::DeepSeek,
        ] {
            assert!(
                !BackendInstallSpec::for_backend(backend, platform).installs_without_prompt(),
                "{backend:?} keeps its prompt"
            );
        }
    }
}
