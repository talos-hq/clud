//! Persistent soul bindings under `~/.clud/souls.json` and source validation.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::remote_org::validate_org_slug;

pub const SOULS_CONFIG_VERSION: u32 = 1;
const SOULS_CONFIG_FILE: &str = "souls.json";
/// Environment override for GitHub org `.github` auto-discovery (`0`/`false`/`off`/`no` disables).
pub const AUTO_ORG_ENV: &str = "CLUD_SOUL_AUTO_ORG";
/// Test/mirror base URL for fast raw GitHub `SOUL.md` probes.
pub const GITHUB_RAW_BASE_ENV: &str = "CLUD_SOUL_GITHUB_RAW_BASE";
/// Optional test/mirror base URL for GitHub `.github` git clones.
pub const GITHUB_GIT_BASE_ENV: &str = "CLUD_SOUL_GITHUB_GIT_BASE";
const DEFAULT_GITHUB_RAW_BASE: &str = "https://raw.githubusercontent.com";

/// How a configured soul source is fetched or read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoulKind {
    Git,
    HttpFile,
    LocalDir,
    LocalFile,
}

/// One persisted soul binding (default or org-specific).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoulBinding {
    /// Canonicalized user source string (git URL, HTTP(S) URL, or absolute local path).
    pub source: String,
    /// Resolved transport kind.
    pub kind: SoulKind,
    /// Optional git ref (branch/tag/SHA) when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    /// Unix timestamp (seconds) when this binding was updated.
    pub updated_at: u64,
}

/// On-disk registry stored at `~/.clud/souls.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoulsConfig {
    #[serde(default = "default_version")]
    pub version: u32,
    /// Zero-config discovery of `https://github.com/<org>/.github`
    /// when working inside a GitHub org repo with no explicit `--org` binding.
    /// Enabled by default; disable with `clud set-soul --auto-org false` or
    /// `CLUD_SOUL_AUTO_ORG=0`.
    #[serde(default = "default_auto_discover")]
    pub auto_discover_github_org: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<SoulBinding>,
    /// Lowercased org/owner slug -> soul binding.
    #[serde(default)]
    pub orgs: BTreeMap<String, SoulBinding>,
}

fn default_version() -> u32 {
    SOULS_CONFIG_VERSION
}

fn default_auto_discover() -> bool {
    true
}

impl Default for SoulsConfig {
    fn default() -> Self {
        Self {
            version: SOULS_CONFIG_VERSION,
            auto_discover_github_org: true,
            default: None,
            orgs: BTreeMap::new(),
        }
    }
}

/// Path to `~/.clud/souls.json`.
#[must_use]
pub fn config_path(home: &Path) -> PathBuf {
    home.join(".clud").join(SOULS_CONFIG_FILE)
}

/// Load `~/.clud/souls.json`; returns default empty config when absent.
pub fn load_config(home: &Path) -> io::Result<SoulsConfig> {
    let path = config_path(home);
    match fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid {}: {err}", path.display()),
            )
        }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(SoulsConfig::default()),
        Err(err) => Err(err),
    }
}

/// Atomically persist `~/.clud/souls.json`.
pub fn save_config(home: &Path, config: &SoulsConfig) -> io::Result<()> {
    let path = config_path(home);
    let mut bytes = serde_json::to_vec_pretty(config)
        .map_err(|err| io::Error::other(format!("serialize souls config: {err}")))?;
    bytes.push(b'\n');
    crate::fs_private::write_private_atomic(&path, &bytes)
}

/// Stable 32-hex-char cache key for a source string (matches `^[0-9a-f]{16,64}$`).
#[must_use]
pub fn source_key(source: &str) -> String {
    let digest = Sha256::digest(source.as_bytes());
    let mut out = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// True when `key` is a valid hex cache key safe for path joins.
#[must_use]
pub fn is_valid_cache_key(key: &str) -> bool {
    (16..=64).contains(&key.len()) && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Standard GitHub org-level special repo URL (`https://github.com/<org>/.github`).
pub fn github_org_default_source(org: &str) -> Result<String, String> {
    let slug = validate_org_slug(org)?;
    Ok(format!("https://github.com/{slug}/.github"))
}

/// Effective GitHub org auto-discovery setting after applying `CLUD_SOUL_AUTO_ORG`.
#[must_use]
pub fn auto_org_effective(cfg: &SoulsConfig) -> bool {
    let env_val = std::env::var(AUTO_ORG_ENV).ok();
    auto_org_effective_with_env(cfg, env_val.as_deref())
}

#[must_use]
pub fn auto_org_effective_with_env(cfg: &SoulsConfig, env_val: Option<&str>) -> bool {
    match env_val.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("0" | "false" | "off" | "no") => false,
        Some("1" | "true" | "on" | "yes") => true,
        _ => cfg.auto_discover_github_org,
    }
}

/// Raw HTTP URL for probing `<org>/.github/HEAD/SOUL.md`, respecting `CLUD_SOUL_GITHUB_RAW_BASE`.
pub fn github_raw_soul_url(org: &str) -> Result<String, String> {
    let slug = validate_org_slug(org)?;
    let base = std::env::var(GITHUB_RAW_BASE_ENV)
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_GITHUB_RAW_BASE.to_string());
    Ok(format!("{base}/{slug}/.github/HEAD/SOUL.md"))
}

/// Git clone URL to upgrade a raw auto-org hit with `soul.json` + `skills/`.
/// Returns `Ok(None)` when `CLUD_SOUL_GITHUB_RAW_BASE` is overridden for tests
/// without an explicit `CLUD_SOUL_GITHUB_GIT_BASE`, keeping loopback tests offline.
pub fn github_git_fetch_source(org: &str) -> Result<Option<String>, String> {
    let slug = validate_org_slug(org)?;
    if let Ok(git_base) = std::env::var(GITHUB_GIT_BASE_ENV) {
        let trimmed = git_base.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return Ok(Some(format!("{trimmed}/{slug}/.github")));
        }
    }
    let raw_overridden = std::env::var(GITHUB_RAW_BASE_ENV)
        .ok()
        .is_some_and(|v| !v.trim().is_empty());
    if raw_overridden {
        return Ok(None);
    }
    Ok(Some(github_org_default_source(&slug)?))
}

/// Validate a raw user-supplied soul source string and classify its transport.
/// Rejects unsafe schemes (`ext::`, `fd::`, `file://`, remote-helper `::`),
/// leading `-` flags, and control characters. Remote URLs forbid whitespace;
/// local filesystem paths may contain spaces and are canonicalized against `cwd`.
pub fn validate_and_classify_source(raw: &str, cwd: &Path) -> Result<(String, SoulKind), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("soul source cannot be empty".to_string());
    }
    if trimmed.starts_with('-') {
        return Err(format!(
            "invalid soul source `{trimmed}`: must not start with `-`"
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(format!(
            "invalid soul source `{trimmed}`: must not contain control characters"
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("ext::") || lower.starts_with("fd::") || lower.starts_with("file://") {
        return Err(format!(
            "unsupported soul source scheme `{trimmed}`: use https://, ssh://, git@host:path, or a local filesystem path"
        ));
    }

    let looks_remote = lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("ssh://")
        || looks_like_scp_or_remote_helper(trimmed);
    if looks_remote {
        if trimmed.chars().any(char::is_whitespace) {
            return Err(format!(
                "invalid remote soul URL `{trimmed}`: must not contain whitespace"
            ));
        }
        if trimmed.contains("::") {
            return Err(format!(
                "unsupported git remote-helper syntax `{trimmed}`: use https://, ssh://, or git@host:path"
            ));
        }
        if lower.starts_with("ssh://") {
            validate_parsed_url(trimmed, &["ssh"])?;
            return Ok((trimmed.to_string(), SoulKind::Git));
        }
        if lower.starts_with("https://") || lower.starts_with("http://") {
            validate_parsed_url(trimmed, &["http", "https"])?;
            let kind = classify_http_url(trimmed)?;
            return Ok((trimmed.to_string(), kind));
        }
        if is_valid_scp_git_url(trimmed) {
            return Ok((trimmed.to_string(), SoulKind::Git));
        }
        return Err(format!(
            "invalid remote soul source `{trimmed}`: use https://, ssh://, git@host:path, or a local filesystem path"
        ));
    }

    // Local filesystem path (supports `~/` expansion via crate::home::user_home
    // and spaces inside directory/file names).
    let expanded = expand_tilde(trimmed)?;
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    let canonical = crate::path_norm::canonicalize_lenient(&abs);
    if canonical.is_dir() {
        Ok((
            crate::path_norm::strip_verbatim(&canonical)
                .to_string_lossy()
                .into_owned(),
            SoulKind::LocalDir,
        ))
    } else if canonical.is_file() {
        Ok((
            crate::path_norm::strip_verbatim(&canonical)
                .to_string_lossy()
                .into_owned(),
            SoulKind::LocalFile,
        ))
    } else {
        Err(format!(
            "local soul path `{}` does not exist",
            canonical.display()
        ))
    }
}

fn looks_like_scp_or_remote_helper(s: &str) -> bool {
    let Some((left, _)) = s.split_once(':') else {
        return false;
    };
    // Exclude Windows drive letters (`C:\...` or `C:/...`).
    if left.len() <= 1 || left.contains('/') || left.contains('\\') {
        return false;
    }
    left.contains('@') || s.contains("::")
}

fn validate_parsed_url(raw: &str, allowed_schemes: &[&str]) -> Result<(), String> {
    let parsed = url::Url::parse(raw).map_err(|err| format!("invalid soul URL `{raw}`: {err}"))?;
    if !allowed_schemes.contains(&parsed.scheme()) {
        return Err(format!("unsupported URL scheme `{}`", parsed.scheme()));
    }
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| format!("invalid soul URL `{raw}`: missing host"))?;
    if host.starts_with('-') {
        return Err(format!(
            "invalid soul URL `{raw}`: host must not start with `-`"
        ));
    }
    if parsed.username().starts_with('-') {
        return Err(format!(
            "invalid soul URL `{raw}`: username must not start with `-`"
        ));
    }
    Ok(())
}

fn is_valid_scp_git_url(s: &str) -> bool {
    let Some((left, right)) = s.split_once(':') else {
        return false;
    };
    if right.is_empty() || right.starts_with(':') || right.starts_with('-') {
        return false;
    }
    let Some((user, host)) = left.split_once('@') else {
        return false;
    };
    is_safe_scp_token(user) && is_safe_scp_token(host)
}

fn is_safe_scp_token(token: &str) -> bool {
    !token.is_empty()
        && !token.starts_with('-')
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn classify_http_url(url: &str) -> Result<SoulKind, String> {
    let lower = url.to_ascii_lowercase();
    let without_query = lower.split(['?', '#']).next().unwrap_or(&lower);
    if without_query.contains("github.com/") && without_query.contains("/blob/") {
        return Err(format!(
            "`{url}` is a GitHub HTML blob page; pass the repository URL (e.g. `https://github.com/<org>/<repo>`) or the raw file URL (`https://raw.githubusercontent.com/...`)"
        ));
    }
    if without_query.ends_with(".git") {
        return Ok(SoulKind::Git);
    }
    if without_query.ends_with(".md")
        || without_query.ends_with(".markdown")
        || without_query.ends_with(".txt")
    {
        return Ok(SoulKind::HttpFile);
    }
    // Default bare HTTPS repo URL (e.g. `https://github.com/org/soul`) to Git.
    Ok(SoulKind::Git)
}

fn expand_tilde(raw: &str) -> Result<PathBuf, String> {
    if raw == "~" {
        return crate::home::user_home()
            .ok_or_else(|| "could not resolve home directory for `~`".to_string());
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix(r"~\")) {
        let home = crate::home::user_home()
            .ok_or_else(|| "could not resolve home directory for `~/`".to_string())?;
        return Ok(home.join(rest));
    }
    Ok(PathBuf::from(raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;

    #[test]
    fn classifies_git_http_and_local_sources_and_rejects_unsafe_schemes() {
        let tmp = TemporaryDirectory::new().unwrap();
        let file = tmp.path().join("SOUL.md");
        fs::write(&file, "# Soul\n").unwrap();

        assert_eq!(
            validate_and_classify_source("https://github.com/talos-hq/soul", tmp.path())
                .unwrap()
                .1,
            SoulKind::Git
        );
        assert_eq!(
            validate_and_classify_source("git@github.com:talos-hq/soul.git", tmp.path())
                .unwrap()
                .1,
            SoulKind::Git
        );
        assert_eq!(
            validate_and_classify_source(
                "https://raw.githubusercontent.com/talos-hq/soul/main/SOUL.md",
                tmp.path()
            )
            .unwrap()
            .1,
            SoulKind::HttpFile
        );
        assert_eq!(
            validate_and_classify_source(tmp.path().to_str().unwrap(), tmp.path())
                .unwrap()
                .1,
            SoulKind::LocalDir
        );
        assert_eq!(
            validate_and_classify_source(file.to_str().unwrap(), tmp.path())
                .unwrap()
                .1,
            SoulKind::LocalFile
        );

        assert!(validate_and_classify_source("ext::sh -c evil", tmp.path()).is_err());
        assert!(validate_and_classify_source("a@ext::sh", tmp.path()).is_err());
        assert!(validate_and_classify_source("git@github.com::evil", tmp.path()).is_err());
        assert!(
            validate_and_classify_source("ssh://-oProxyCommand=evil@host/repo", tmp.path())
                .is_err()
        );
        assert!(validate_and_classify_source("ssh://-host/repo", tmp.path()).is_err());
        assert!(validate_and_classify_source("fd::3", tmp.path()).is_err());
        assert!(validate_and_classify_source("file:///etc/passwd", tmp.path()).is_err());
        assert!(validate_and_classify_source("--upload-pack=evil", tmp.path()).is_err());
        assert!(validate_and_classify_source(
            "https://github.com/talos-hq/soul/blob/main/SOUL.md",
            tmp.path()
        )
        .is_err());

        // Local directories with spaces are accepted.
        let spaced = tmp.path().join("My Org Soul");
        std::fs::create_dir_all(&spaced).unwrap();
        assert_eq!(
            validate_and_classify_source(spaced.to_str().unwrap(), tmp.path())
                .unwrap()
                .1,
            SoulKind::LocalDir
        );
    }

    #[test]
    fn config_round_trips_atomically() {
        let tmp = TemporaryDirectory::new().unwrap();
        let mut cfg = SoulsConfig {
            default: Some(SoulBinding {
                source: "https://github.com/me/soul".into(),
                kind: SoulKind::Git,
                git_ref: None,
                updated_at: 42,
            }),
            ..Default::default()
        };
        cfg.orgs.insert(
            "talos-hq".into(),
            SoulBinding {
                source: github_org_default_source("Talos-HQ").unwrap(),
                kind: SoulKind::Git,
                git_ref: None,
                updated_at: 43,
            },
        );
        save_config(tmp.path(), &cfg).unwrap();
        let loaded = load_config(tmp.path()).unwrap();
        assert_eq!(loaded, cfg);
        assert_eq!(
            loaded.orgs["talos-hq"].source,
            "https://github.com/talos-hq/.github"
        );
    }

    #[test]
    fn auto_discover_defaults_true_and_respects_explicit_false_and_env() {
        assert!(SoulsConfig::default().auto_discover_github_org);
        let legacy_missing: SoulsConfig = serde_json::from_str(r#"{"version":1}"#).unwrap();
        assert!(legacy_missing.auto_discover_github_org);
        let explicit_off: SoulsConfig =
            serde_json::from_str(r#"{"version":1,"auto_discover_github_org":false}"#).unwrap();
        assert!(!explicit_off.auto_discover_github_org);
        assert!(!auto_org_effective_with_env(&legacy_missing, Some("0")));
        assert!(!auto_org_effective_with_env(&legacy_missing, Some("false")));
        assert!(auto_org_effective_with_env(&explicit_off, Some("1")));
        assert!(!auto_org_effective_with_env(&explicit_off, None));
    }
}
