//! Central typed environment-variable registry (#3552, GEN-035 / ENV-002).
//!
//! Every environment-variable key `clud` owns or reads is declared once in
//! `env_keys.rs` via [`env_keys!`], generating [`EnvKey`], [`EnvKey::ALL`],
//! typed accessors, typed child-environment builders ([`ChildEnv`],
//! [`CommandEnvExt`]), and the deterministic JSON schema exported by
//! `clud env list --schema` (committed as `docs/env.json`).
//!
//! This module and [`crate::env_flag`] are the reviewed Rust adapters permitted
//! to touch `std::env::var*` / `set_var` / `remove_var` by
//! `ci/env_access_ratchet.py` and `ci-lint` rule `GEN-035`.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use running_process::ProcessConfig;

use crate::env_flag::{
    flag, flag_value, foreign_flag, foreign_flag_value, is_disabled, is_off_value,
};
use crate::platform::host;

/// Who defines the variable's value space (mirrors `env_flag` and `GEN-035`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EnvOwner {
    /// Defined by `clud` (`CLUD_*`).
    Owned,
    /// Defined by an external tool, harness, CI host, or operating system.
    Foreign,
}

impl EnvOwner {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Owned => "owned",
            Self::Foreign => "foreign",
        }
    }
}

/// Whether the variable is part of `clud`'s documented user-facing surface or
/// internal plumbing / test-only wiring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EnvVisibility {
    Public,
    Internal,
}

impl EnvVisibility {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Internal => "internal",
        }
    }
}

/// Declared value type for schema export and live validation (`clud env list`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EnvValueKind {
    Bool,
    String,
    Path,
    Int,
    Float,
    DurationSecs,
    DurationMs,
    List,
    Enum,
}

impl EnvValueKind {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::String => "string",
            Self::Path => "path",
            Self::Int => "int",
            Self::Float => "float",
            Self::DurationSecs => "duration_secs",
            Self::DurationMs => "duration_ms",
            Self::List => "list",
            Self::Enum => "enum",
        }
    }
}

/// Child-environment propagation and scrubbing policy for an [`EnvKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EnvScrubClass {
    /// OS baseline / loader-owned variable preserved in minimal child environments.
    OsBaseline,
    /// `clud` session / runtime state scrubbed at isolation boundaries.
    CludSession,
    /// Credential, token, API key, or secret: always redacted in `clud env list`.
    Secret,
    /// Shell startup / hook injection (`BASH_ENV`, `ENV`, `ZDOTDIR`, `CLUD_RM_SHIM_DIR`).
    ShellStartup,
    /// Backend harness / provider routing config (`ANTHROPIC_*`, `CLAUDE_*`, `CODEX_*`, ...).
    HarnessConfig,
    /// Test harness knob (`CLUD_TEST_*`, `CLUD_INTEGRATION_TESTS`, `PYTEST_*`).
    TestHarness,
    /// Ordinary foreign / build / CI / tool variable.
    Standard,
}

impl EnvScrubClass {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::OsBaseline => "os_baseline",
            Self::CludSession => "clud_session",
            Self::Secret => "secret",
            Self::ShellStartup => "shell_startup",
            Self::HarnessConfig => "harness_config",
            Self::TestHarness => "test_harness",
            Self::Standard => "standard",
        }
    }
}

/// Typed error returned when constructing a required OS baseline child environment.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnvBaselineError {
    #[error("SystemRoot is not set")]
    MissingSystemRoot,
}

/// Static metadata for one declared [`EnvKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnvKeyMeta {
    pub name: &'static str,
    pub symbol: &'static str,
    pub kind: EnvValueKind,
    pub default: Option<&'static str>,
    pub owner: EnvOwner,
    pub visibility: EnvVisibility,
    pub scrub_class: EnvScrubClass,
    pub help: &'static str,
}

/// Typed parse failure returned by [`EnvKey::get`] and [`EnvKey::validate_raw`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid value for {name}={raw:?} (expected {expected})", name = self.key.name())]
pub struct EnvParseError {
    pub key: EnvKey,
    pub raw: String,
    pub expected: &'static str,
}

/// Parse an environment variable's raw string into a typed Rust value.
pub trait EnvValue: Sized {
    fn parse_env(key: EnvKey, raw: &str) -> Result<Self, EnvParseError>;
}

impl EnvValue for bool {
    fn parse_env(key: EnvKey, raw: &str) -> Result<Self, EnvParseError> {
        match key.meta().owner {
            EnvOwner::Foreign => Ok(foreign_flag_value(raw)),
            EnvOwner::Owned => {
                if flag_value(raw) {
                    Ok(true)
                } else if is_off_value(raw) {
                    Ok(false)
                } else {
                    Err(EnvParseError {
                        key,
                        raw: raw.to_string(),
                        expected: "1/true/yes/on or 0/false/no/off",
                    })
                }
            }
        }
    }
}

impl EnvValue for String {
    fn parse_env(_key: EnvKey, raw: &str) -> Result<Self, EnvParseError> {
        Ok(raw.to_string())
    }
}

impl EnvValue for PathBuf {
    fn parse_env(key: EnvKey, raw: &str) -> Result<Self, EnvParseError> {
        if raw.trim().is_empty() {
            return Err(EnvParseError {
                key,
                raw: raw.to_string(),
                expected: "non-empty path",
            });
        }
        Ok(PathBuf::from(raw))
    }
}

macro_rules! impl_int_env_value {
    ($($ty:ty => $label:literal),* $(,)?) => {
        $(
            impl EnvValue for $ty {
                fn parse_env(key: EnvKey, raw: &str) -> Result<Self, EnvParseError> {
                    raw.trim().parse::<$ty>().map_err(|_| EnvParseError {
                        key,
                        raw: raw.to_string(),
                        expected: $label,
                    })
                }
            }
        )*
    };
}

impl_int_env_value!(
    u16 => "unsigned 16-bit integer",
    u32 => "unsigned 32-bit integer",
    u64 => "unsigned 64-bit integer",
    usize => "non-negative integer",
    i64 => "signed 64-bit integer",
);

impl EnvValue for f64 {
    fn parse_env(key: EnvKey, raw: &str) -> Result<Self, EnvParseError> {
        raw.trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .ok_or_else(|| EnvParseError {
                key,
                raw: raw.to_string(),
                expected: "finite floating-point number",
            })
    }
}

impl EnvValue for Duration {
    fn parse_env(key: EnvKey, raw: &str) -> Result<Self, EnvParseError> {
        let count = raw.trim().parse::<u64>().map_err(|_| EnvParseError {
            key,
            raw: raw.to_string(),
            expected: match key.meta().kind {
                EnvValueKind::DurationMs => "non-negative milliseconds",
                _ => "non-negative seconds",
            },
        })?;
        Ok(match key.meta().kind {
            EnvValueKind::DurationMs => Duration::from_millis(count),
            _ => Duration::from_secs(count),
        })
    }
}

impl EnvValue for Vec<String> {
    fn parse_env(_key: EnvKey, raw: &str) -> Result<Self, EnvParseError> {
        Ok(raw
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect())
    }
}

macro_rules! env_owner_tok {
    (owned) => {
        $crate::env::EnvOwner::Owned
    };
    (foreign) => {
        $crate::env::EnvOwner::Foreign
    };
}

macro_rules! env_vis_tok {
    (public) => {
        $crate::env::EnvVisibility::Public
    };
    (internal) => {
        $crate::env::EnvVisibility::Internal
    };
}

macro_rules! env_default_tok {
    () => {
        None
    };
    ($val:literal) => {
        Some($val)
    };
}

/// Declarative registry table generating [`EnvKey`], [`EnvKey::ALL`], and metadata.
macro_rules! env_keys {
    (
        $(
            $variant:ident = $name:literal : $kind:ident $(= $default:literal)? , $owner:ident , $vis:ident , $scrub:ident , $help:literal ;
        )*
    ) => {
        /// Every declared environment-variable key known to `clud` (#3552).
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum EnvKey {
            $( $variant, )*
        }

        impl EnvKey {
            /// Exhaustive list of every registered key in canonical sorted order.
            pub const ALL: &'static [EnvKey] = &[
                $( EnvKey::$variant, )*
            ];

            /// Exact environment-variable name (e.g. `"CLUD_NO_SOUL"`).
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $( Self::$variant => $name, )*
                }
            }

            /// Rust enum variant identifier (e.g. `"CludNoSoul"`).
            #[must_use]
            pub const fn symbol(self) -> &'static str {
                match self {
                    $( Self::$variant => stringify!($variant), )*
                }
            }

            /// Full static metadata for this key.
            #[must_use]
            pub const fn meta(self) -> EnvKeyMeta {
                match self {
                    $(
                        Self::$variant => EnvKeyMeta {
                            name: $name,
                            symbol: stringify!($variant),
                            kind: EnvValueKind::$kind,
                            default: env_default_tok!($($default)?),
                            owner: env_owner_tok!($owner),
                            visibility: env_vis_tok!($vis),
                            scrub_class: EnvScrubClass::$scrub,
                            help: $help,
                        },
                    )*
                }
            }

            /// Look up a registered key by its exact uppercase name.
            #[must_use]
            pub fn from_name(name: &str) -> Option<Self> {
                match name {
                    $( $name => Some(Self::$variant), )*
                    _ => None,
                }
            }
        }
    };
}

include!("env_keys.rs");

impl EnvKey {
    /// True when `os` equals this key's exact name.
    #[must_use]
    pub fn matches(self, os: &OsStr) -> bool {
        os == OsStr::new(self.name())
    }

    /// Child-environment scrubbing / propagation class for this key.
    #[must_use]
    pub const fn scrub_class(self) -> EnvScrubClass {
        self.meta().scrub_class
    }

    /// True when this key may hold credentials, tokens, keys, or passwords and
    /// must be redacted in diagnostics and `clud env list`.
    #[must_use]
    pub fn is_secret(self) -> bool {
        if self.scrub_class() == EnvScrubClass::Secret {
            return true;
        }
        is_secret_name(self.name())
    }

    /// Read the raw OS value from the current process environment.
    #[must_use]
    pub fn get_os(self) -> Option<OsString> {
        std::env::var_os(self.name())
    }

    /// Read the raw value as UTF-8, matching `std::env::var`.
    pub fn var(self) -> Result<String, std::env::VarError> {
        std::env::var(self.name())
    }

    /// True when this variable is present in the current process environment.
    #[must_use]
    pub fn is_set(self) -> bool {
        self.get_os().is_some()
    }

    /// Set this key in the current process environment (`std::env::set_var`).
    pub fn set_var<V: AsRef<OsStr>>(self, value: V) {
        std::env::set_var(self.name(), value);
    }

    /// Remove this key from the current process environment (`std::env::remove_var`).
    pub fn remove_var(self) {
        std::env::remove_var(self.name());
    }

    /// Parse a caller-supplied raw string into `T` without touching process env.
    pub fn get_from<T: EnvValue>(self, raw: Option<&str>) -> Result<Option<T>, EnvParseError> {
        match raw {
            Some(value) => T::parse_env(self, value).map(Some),
            None => Ok(None),
        }
    }

    /// Read and parse this key from the process environment.
    pub fn get<T: EnvValue>(self) -> Result<Option<T>, EnvParseError> {
        match std::env::var(self.name()) {
            Ok(raw) => T::parse_env(self, &raw).map(Some),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(std::env::VarError::NotUnicode(os)) => Err(EnvParseError {
                key: self,
                raw: os.to_string_lossy().into_owned(),
                expected: "valid UTF-8",
            }),
        }
    }

    /// Read as a boolean flag using `env_flag` (`owned` -> `flag`,
    /// `foreign` -> `foreign_flag`).
    #[must_use]
    pub fn flag(self) -> bool {
        match self.meta().owner {
            EnvOwner::Owned => flag(self.name()),
            EnvOwner::Foreign => foreign_flag(self.name()),
        }
    }

    /// True when a default-on switch is explicitly disabled (`0`/`false`/`no`/`off`).
    #[must_use]
    pub fn is_disabled(self) -> bool {
        is_disabled(self.name())
    }

    /// Validate a raw string against this key's declared [`EnvValueKind`].
    pub fn validate_raw(self, raw: &str) -> Result<(), EnvParseError> {
        match self.meta().kind {
            EnvValueKind::Bool => <bool as EnvValue>::parse_env(self, raw).map(|_| ()),
            EnvValueKind::String | EnvValueKind::Enum => Ok(()),
            EnvValueKind::Path => <PathBuf as EnvValue>::parse_env(self, raw).map(|_| ()),
            EnvValueKind::Int => <i64 as EnvValue>::parse_env(self, raw).map(|_| ()),
            EnvValueKind::Float => <f64 as EnvValue>::parse_env(self, raw).map(|_| ()),
            EnvValueKind::DurationSecs | EnvValueKind::DurationMs => {
                <Duration as EnvValue>::parse_env(self, raw).map(|_| ())
            }
            EnvValueKind::List => <Vec<String> as EnvValue>::parse_env(self, raw).map(|_| ()),
        }
    }
}

/// True when an environment-variable name carries credential/token semantics.
#[must_use]
pub fn is_secret_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.ends_with("_TOKEN")
        || upper.ends_with("_KEY")
        || upper.ends_with("_SECRET")
        || upper.ends_with("_PASSWORD")
        || matches!(
            &*upper,
            "ALL_PROXY"
                | "HTTP_PROXY"
                | "HTTPS_PROXY"
                | "ANTHROPIC_CUSTOM_HEADERS"
                | "CLAUDE_CODE_CUSTOM_HEADERS"
                | "CODEX_AUTH_JSON"
        )
}

/// Whole-environment OS snapshot (ENV-002 single-pass access).
#[must_use]
pub fn snapshot_vars_os() -> std::env::VarsOs {
    std::env::vars_os()
}

/// Whole-environment UTF-8 snapshot (ENV-002 single-pass access).
#[must_use]
pub fn snapshot_vars() -> std::env::Vars {
    std::env::vars()
}

/// Case-appropriate environment key comparison (case-insensitive on Windows).
#[must_use]
pub fn env_key_eq(left: &str, right: &str) -> bool {
    if host::WINDOWS {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

/// Canonical Windows baseline environment variables required by native installers,
/// PowerShell scripts, and `cmd.exe` children (#3460, #3552).
pub const WINDOWS_BASELINE_OPTIONAL_NAMES: &[&str] = &[
    "SystemDrive",
    "PROCESSOR_ARCHITECTURE",
    "PATHEXT",
    "ComSpec",
    "LOCALAPPDATA",
    "APPDATA",
    "TEMP",
    "TMP",
];

/// Canonical Windows loader-owned variables present in normal processes even
/// when absent from persisted Machine/User registry hives (#3460, #3552).
pub const WINDOWS_LOADER_BASELINE_NAMES: &[&str] = &[
    "SystemRoot",
    "SystemDrive",
    "PROCESSOR_ARCHITECTURE",
    "PATHEXT",
    "ComSpec",
    "USERPROFILE",
];

/// Look up a variable by canonical Windows name, falling back to its uppercase
/// spelling on case-sensitive Unix hosts (useful in cross-platform unit tests).
#[must_use]
pub fn lookup_process_var_case_tolerant(canonical: &str) -> Option<String> {
    std::env::var(canonical)
        .ok()
        .or_else(|| std::env::var(canonical.to_ascii_uppercase()).ok())
}

/// Seed Windows loader-owned baseline variables into `entries` without
/// duplicating existing keys, using a caller-provided lookup (pure/testable).
pub fn seed_windows_loader_baseline_from(
    entries: &mut Vec<(String, String)>,
    lookup: &dyn Fn(&str) -> Option<String>,
) {
    for &name in WINDOWS_LOADER_BASELINE_NAMES {
        if let Some(value) = lookup(name) {
            upsert_pair(entries, name.to_string(), value);
        }
    }
}

/// Seed Windows loader-owned baseline variables from the current process env.
pub fn seed_windows_loader_baseline(entries: &mut Vec<(String, String)>) {
    seed_windows_loader_baseline_from(entries, &lookup_process_var_case_tolerant);
}

fn upsert_pair(entries: &mut Vec<(String, String)>, key: String, value: String) {
    if let Some((_, existing)) = entries
        .iter_mut()
        .find(|(existing, _)| env_key_eq(existing, &key))
    {
        *existing = value;
    } else {
        entries.push((key, value));
    }
}

/// Typed child-process environment builder producing `Vec<(String, String)>`
/// for `running_process::ProcessConfig` and [`crate::subprocess::ManagedSubprocess`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChildEnv {
    pairs: Vec<(String, String)>,
}

impl ChildEnv {
    /// Start with an empty environment.
    #[must_use]
    pub fn empty() -> Self {
        Self { pairs: Vec::new() }
    }

    /// Start from a UTF-8 snapshot of the current process environment.
    #[must_use]
    pub fn inherited() -> Self {
        let pairs = snapshot_vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        Self { pairs }
    }

    /// Wrap an existing `(key, value)` pair list.
    #[must_use]
    pub fn from_pairs(pairs: Vec<(String, String)>) -> Self {
        Self { pairs }
    }

    /// Build a minimal, complete Windows baseline child environment (#3460, #3552)
    /// from an injected variable lookup (pure and testable on any host).
    ///
    /// Always includes `SystemRoot`, `USERPROFILE`, `PATH`, and forwards every
    /// present variable from [`WINDOWS_BASELINE_OPTIONAL_NAMES`]
    /// (`SystemDrive`, `PROCESSOR_ARCHITECTURE`, `PATHEXT`, `ComSpec`,
    /// `LOCALAPPDATA`, `APPDATA`, `TEMP`, `TMP`).
    pub fn windows_baseline_from(
        home: &Path,
        path: impl Into<String>,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, EnvBaselineError> {
        let root = lookup("SystemRoot").ok_or(EnvBaselineError::MissingSystemRoot)?;
        let mut builder = Self::empty();
        builder.set_raw("SystemRoot", root);
        builder.set_raw("USERPROFILE", home.to_string_lossy().into_owned());
        builder.set_raw("PATH", path);
        for &name in WINDOWS_BASELINE_OPTIONAL_NAMES {
            if let Some(value) = lookup(name) {
                builder.set_raw(name, value);
            }
        }
        Ok(builder)
    }

    /// Build a minimal, complete Windows baseline child environment from the
    /// current process environment (#3460, #3552).
    pub fn windows_baseline(
        home: &Path,
        path: impl Into<String>,
    ) -> Result<Self, EnvBaselineError> {
        Self::windows_baseline_from(home, path, &lookup_process_var_case_tolerant)
    }

    /// Set a registered [`EnvKey`].
    pub fn set(&mut self, key: EnvKey, value: impl Into<String>) -> &mut Self {
        self.set_raw(key.name(), value)
    }

    /// Set a variable by name (preserving exact Windows baseline casing when needed).
    pub fn set_raw(&mut self, key: impl Into<String>, value: impl Into<String>) -> &mut Self {
        upsert_pair(&mut self.pairs, key.into(), value.into());
        self
    }

    /// Remove a registered [`EnvKey`].
    pub fn remove(&mut self, key: EnvKey) -> &mut Self {
        self.pairs.retain(|(k, _)| !env_key_eq(k, key.name()));
        self
    }

    /// Remove every `CLUD_*` variable from this child environment.
    pub fn scrub_clud_vars(&mut self) -> &mut Self {
        self.scrub_clud_vars_keeping(&[])
    }

    /// Remove every `CLUD_*` variable except those listed in `keep`.
    pub fn scrub_clud_vars_keeping(&mut self, keep: &[EnvKey]) -> &mut Self {
        self.pairs.retain(|(k, _)| {
            let upper = k.to_ascii_uppercase();
            if !upper.starts_with("CLUD_") {
                return true;
            }
            keep.iter().any(|allowed| upper == allowed.name())
        });
        self
    }

    /// Remove shell-startup / hook-injection variables (`BASH_ENV`, `ENV`,
    /// `ZDOTDIR`, `CLUD_PREV_BASH_ENV`, `CLUD_RM_SHIM_DIR`, `CLUD_NOUNSET_ARMED`).
    pub fn scrub_shell_startup(&mut self) -> &mut Self {
        self.pairs.retain(|(k, _)| !is_shell_startup_key(k));
        self
    }

    /// Scrub all ambient `CLUD_*`, harness-provider, shell-startup, and `TERM`
    /// variables before launching an isolated remote-proxy child (#3552).
    pub fn scrub_remote_proxy_ambient(&mut self) -> &mut Self {
        self.pairs.retain(|(k, _)| !is_remote_proxy_scrubbed_key(k));
        self
    }

    /// Borrow the built `(key, value)` pairs.
    #[must_use]
    pub fn as_pairs(&self) -> &[(String, String)] {
        &self.pairs
    }

    /// Consume the builder into `Vec<(String, String)>`.
    #[must_use]
    pub fn into_pairs(self) -> Vec<(String, String)> {
        self.pairs
    }
}

/// True for shell-startup / hook-injection variables scrubbed when probing
/// fresh login shells (#3192, #3552).
#[must_use]
pub fn is_shell_startup_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    if let Some(registered) = EnvKey::from_name(&upper) {
        if registered.scrub_class() == EnvScrubClass::ShellStartup {
            return true;
        }
    }
    matches!(
        &*upper,
        "BASH_ENV"
            | "ENV"
            | "ZDOTDIR"
            | "CLUD_PREV_BASH_ENV"
            | "CLUD_RM_SHIM_DIR"
            | "CLUD_NOUNSET_ARMED"
    )
}

/// True for any ambient variable that must be scrubbed when launching an
/// isolated remote-proxy session (#3552): all `CLUD_*` keys, all registered
/// `HarnessConfig` and `ShellStartup` keys, all `ANTHROPIC_*` / `OPENAI_*` /
/// `OPENROUTER_*` / `DEEPSEEK_*` / `KIMI_*` / `XAI_*` / `CLAUDE_*` / `CODEX_*`
/// provider/harness vars, and `TERM`.
#[must_use]
pub fn is_remote_proxy_scrubbed_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    // DD-078 / DD-126: explicit ambient max-context override is preserved.
    if upper == "CLAUDE_CODE_MAX_CONTEXT_TOKENS" {
        return false;
    }
    if upper.starts_with("CLUD_") || is_shell_startup_key(&upper) || upper == "TERM" {
        return true;
    }
    if upper.starts_with("ANTHROPIC_")
        || upper.starts_with("OPENAI_")
        || upper.starts_with("OPENROUTER_")
        || upper.starts_with("OPENCODE_")
        || upper.starts_with("DEEPSEEK_")
        || upper.starts_with("KIMI_")
        || upper.starts_with("XAI_")
        || upper.starts_with("CRUSH_")
    {
        return true;
    }
    if let Some(registered) = EnvKey::from_name(&upper) {
        if matches!(
            registered.scrub_class(),
            EnvScrubClass::HarnessConfig | EnvScrubClass::ShellStartup | EnvScrubClass::CludSession
        ) {
            return true;
        }
    }
    matches!(
        &*upper,
        "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE"
            | "CLAUDE_CODE_API_KEY_HELPER"
            | "CLAUDE_CODE_AUTO_COMPACT_WINDOW"
            | "CLAUDE_CODE_CUSTOM_HEADERS"
            | "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"
            | "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY"
            | "CLAUDE_CODE_EXTRA_BODY"
            | "CLAUDE_CODE_MODEL_CAPABILITIES"
            | "CLAUDE_CODE_SUBAGENT_MODEL"
            | "CLAUDE_CODE_USE_BEDROCK"
            | "CLAUDE_CODE_USE_VERTEX"
            | "CLAUDE_CODE_USE_FOUNDRY"
            | "CLAUDE_CONFIG_DIR"
            | "CODEX_HOME"
            | "CODEX_AUTH_JSON"
            | "XDG_CONFIG_HOME"
            | "XDG_DATA_HOME"
            | "XDG_STATE_HOME"
            | "XDG_CACHE_HOME"
    )
}

/// Typed child-environment mutation trait for `clud`'s process configs and pair lists.
pub trait CommandEnvExt {
    fn env_key(&mut self, key: EnvKey, value: impl Into<String>) -> &mut Self;
    fn env_remove_key(&mut self, key: EnvKey) -> &mut Self;
}

impl CommandEnvExt for ChildEnv {
    fn env_key(&mut self, key: EnvKey, value: impl Into<String>) -> &mut Self {
        self.set(key, value)
    }

    fn env_remove_key(&mut self, key: EnvKey) -> &mut Self {
        self.remove(key)
    }
}

impl CommandEnvExt for Vec<(String, String)> {
    fn env_key(&mut self, key: EnvKey, value: impl Into<String>) -> &mut Self {
        upsert_pair(self, key.name().to_string(), value.into());
        self
    }

    fn env_remove_key(&mut self, key: EnvKey) -> &mut Self {
        self.retain(|(k, _)| !env_key_eq(k, key.name()));
        self
    }
}

impl CommandEnvExt for ProcessConfig {
    fn env_key(&mut self, key: EnvKey, value: impl Into<String>) -> &mut Self {
        let pairs = self
            .env
            .get_or_insert_with(|| ChildEnv::inherited().into_pairs());
        pairs.env_key(key, value);
        self
    }

    fn env_remove_key(&mut self, key: EnvKey) -> &mut Self {
        let pairs = self
            .env
            .get_or_insert_with(|| ChildEnv::inherited().into_pairs());
        pairs.env_remove_key(key);
        self
    }
}

/// Deterministic JSON schema matching `docs/env.json` and `ci-lint` GEN-035.
#[must_use]
pub fn render_registry_schema_json() -> String {
    let entries: Vec<serde_json::Value> = EnvKey::ALL
        .iter()
        .map(|key| {
            let meta = key.meta();
            serde_json::json!({
                "name": meta.name,
                "symbol": meta.symbol,
                "type": meta.kind.label(),
                "kind": meta.kind.label(),
                "default": meta.default,
                "owner": meta.owner.label(),
                "visibility": meta.visibility.label(),
                "scrub_class": meta.scrub_class.label(),
                "help": meta.help,
            })
        })
        .collect();
    let doc = serde_json::json!({
        "schema_version": 1,
        "keys": entries,
    });
    let mut rendered =
        serde_json::to_string_pretty(&doc).expect("serializing static env registry never fails");
    rendered.push('\n');
    rendered
}

/// Subcommands under `clud env` (#3552).
#[derive(clap::Subcommand, Debug, Clone)]
pub enum EnvSubcommand {
    /// List registered environment variables, metadata, and current values.
    List {
        /// Include internal plumbing and test-only variables.
        #[arg(long)]
        all: bool,
        /// Emit machine-readable JSON (compatible with ci-lint GEN-035).
        #[arg(long)]
        json: bool,
        /// Emit deterministic metadata-only schema JSON (omits live env values;
        /// used to generate `docs/env.json`). Implies `--all` and `--json`.
        #[arg(long)]
        schema: bool,
    },
}

/// Dispatch `clud env <subcommand>`.
pub fn run_env_command(subcommand: &EnvSubcommand) -> i32 {
    match subcommand {
        EnvSubcommand::List { all, json, schema } => run_env_list(*all, *json, *schema),
    }
}

fn listed_value(key: EnvKey) -> Result<String, std::env::VarError> {
    if key.is_secret() {
        key.var().map(|_| "[redacted]".to_owned())
    } else {
        key.var()
    }
}

/// Render `clud env list [--all] [--json | --schema]` (#3552).
pub fn run_env_list(all: bool, json: bool, schema: bool) -> i32 {
    if schema {
        print!("{}", render_registry_schema_json());
        return 0;
    }

    let keys: Vec<EnvKey> = EnvKey::ALL
        .iter()
        .copied()
        .filter(|key| all || key.meta().visibility == EnvVisibility::Public)
        .collect();

    if json {
        let entries: Vec<serde_json::Value> = keys.iter().map(|&key| list_json_row(key)).collect();
        let payload = serde_json::json!({
            "schema_version": 1,
            "keys": entries,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        );
        return 0;
    }

    for key in keys {
        print_list_text_row(key);
    }
    0
}

fn list_json_row(key: EnvKey) -> serde_json::Value {
    let meta = key.meta();
    let raw = listed_value(key).ok();
    let (valid, error) = match raw.as_deref() {
        Some(_) if key.is_secret() => (true, None),
        Some(val) => match key.validate_raw(val) {
            Ok(()) => (true, None),
            Err(err) => (false, Some(err.to_string())),
        },
        None => (true, None),
    };
    serde_json::json!({
        "name": meta.name,
        "symbol": meta.symbol,
        "type": meta.kind.label(),
        "kind": meta.kind.label(),
        "default": meta.default,
        "owner": meta.owner.label(),
        "visibility": meta.visibility.label(),
        "scrub_class": meta.scrub_class.label(),
        "help": meta.help,
        "set": raw.is_some(),
        "value": raw,
        "valid": valid,
        "error": error,
    })
}

fn print_list_text_row(key: EnvKey) {
    let meta = key.meta();
    let default = meta.default.unwrap_or("-");
    let status = match listed_value(key) {
        Ok(val) if key.is_secret() => format!("set={val:?} (ok)"),
        Ok(val) => match key.validate_raw(&val) {
            Ok(()) => format!("set={val:?} (ok)"),
            Err(err) => format!("set={val:?} (INVALID: {err})"),
        },
        Err(std::env::VarError::NotPresent) => "(unset)".to_string(),
        Err(std::env::VarError::NotUnicode(_)) => "(INVALID: non-UTF-8)".to_string(),
    };
    println!(
        "{}  [type={} owner={} vis={} default={}]  {}  -- {}",
        meta.name,
        meta.kind.label(),
        meta.owner.label(),
        meta.visibility.label(),
        default,
        status,
        meta.help
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn registry_names_are_unique_sorted_and_round_trip() {
        let mut seen = BTreeSet::new();
        let mut prev: Option<&str> = None;
        for &key in EnvKey::ALL {
            let name = key.name();
            assert!(seen.insert(name), "duplicate env key: {name}");
            if let Some(prev_name) = prev {
                assert!(
                    prev_name < name,
                    "EnvKey::ALL must stay sorted: {prev_name} came before {name}"
                );
            }
            prev = Some(name);
            assert_eq!(EnvKey::from_name(name), Some(key));
            assert!(key.matches(OsStr::new(name)));
        }
    }

    #[test]
    fn typed_reads_enforce_owned_vs_foreign_bool_rules() {
        assert_eq!(
            EnvKey::CludNoSoul.get_from::<bool>(Some("on")).unwrap(),
            Some(true)
        );
        assert_eq!(
            EnvKey::CludNoSoul.get_from::<bool>(Some("off")).unwrap(),
            Some(false)
        );
        assert!(EnvKey::CludNoSoul.get_from::<bool>(Some("maybe")).is_err());
        assert_eq!(
            EnvKey::GithubActions
                .get_from::<bool>(Some("custom"))
                .unwrap(),
            Some(true)
        );
        assert_eq!(
            EnvKey::GithubActions.get_from::<bool>(Some("0")).unwrap(),
            Some(false)
        );
    }

    #[test]
    fn windows_baseline_preserves_all_required_loader_vars() {
        let lookup = |name: &str| -> Option<String> {
            match name {
                "SystemRoot" => Some(r"C:\Windows".into()),
                "SystemDrive" => Some("C:".into()),
                "PROCESSOR_ARCHITECTURE" => Some("AMD64".into()),
                "PATHEXT" => Some(".COM;.EXE;.BAT;.CMD".into()),
                "ComSpec" => Some(r"C:\Windows\System32\cmd.exe".into()),
                "LOCALAPPDATA" => Some(r"C:\Users\alice\AppData\Local".into()),
                "APPDATA" => Some(r"C:\Users\alice\AppData\Roaming".into()),
                "TEMP" => Some(r"C:\Temp".into()),
                "TMP" => Some(r"C:\Temp".into()),
                _ => None,
            }
        };
        let env = ChildEnv::windows_baseline_from(
            Path::new(r"C:\Users\alice"),
            r"C:\Windows\System32",
            &lookup,
        )
        .expect("baseline builds");
        let keys: BTreeSet<&str> = env.as_pairs().iter().map(|(k, _)| k.as_str()).collect();
        for required in [
            "SystemRoot",
            "SystemDrive",
            "PROCESSOR_ARCHITECTURE",
            "PATHEXT",
            "ComSpec",
            "USERPROFILE",
            "LOCALAPPDATA",
            "APPDATA",
            "TEMP",
            "TMP",
            "PATH",
        ] {
            assert!(keys.contains(required), "missing baseline var {required}");
        }
    }

    #[test]
    fn remote_proxy_scrubber_strips_all_clud_and_shell_startup_vars() {
        let mut child = ChildEnv::from_pairs(vec![
            ("PATH".into(), "/usr/bin".into()),
            ("CLUD_SESSION_ID".into(), "abc".into()),
            ("CLUD_RM_SHIM_DIR".into(), "/tmp/rm".into()),
            ("CLUD_CUSTOM_FUTURE_FLAG".into(), "1".into()),
            ("BASH_ENV".into(), "/tmp/nounset.sh".into()),
            ("ZDOTDIR".into(), "/tmp/zdot".into()),
            ("CLAUDE_CONFIG_DIR".into(), "/tmp/claude".into()),
            ("ANTHROPIC_API_KEY".into(), "sk-ant-123".into()),
            ("TERM".into(), "xterm-256color".into()),
        ]);
        child.scrub_remote_proxy_ambient();
        assert_eq!(child.into_pairs(), vec![("PATH".into(), "/usr/bin".into())]);
    }

    #[test]
    fn secret_keys_are_classified_for_redaction() {
        for key in [
            EnvKey::CludDaemonHttpToken,
            EnvKey::CludRemoteProxyToken,
            EnvKey::CludAzureSigningToken,
            EnvKey::GithubToken,
            EnvKey::GhToken,
            EnvKey::AnthropicApiKey,
        ] {
            assert!(key.is_secret(), "{} must be secret", key.name());
        }
        assert!(!EnvKey::CludNoSoul.is_secret());
    }
}
