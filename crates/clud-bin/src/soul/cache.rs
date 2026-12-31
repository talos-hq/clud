//! Immutable revisioned soul cache, safe git/HTTP fetchers, skill discovery,
//! and session-scoped plugin materialization.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use running_process::ReadStatus;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::http_client::{AgentBuilder, Error as HttpError};
use crate::subprocess::ManagedSubprocess;
use crate::win_creation_flags::invisible_helper_creationflags;

use super::config::{is_valid_cache_key, source_key, SoulBinding, SoulKind};

/// Maximum `SOUL.md` or individual served markdown file size (1 MiB).
pub const MAX_SOUL_FILE_BYTES: u64 = 1_048_576;
/// Maximum skills discovered per soul repository.
const MAX_SKILLS: usize = 64;
/// Maximum regular files copied per skill directory.
const MAX_SKILL_FILES: usize = 64;
/// Maximum total materialized bytes per soul snapshot (10 MiB).
const MAX_MATERIALIZED_BYTES: u64 = 10 * 1024 * 1024;
/// Maximum directory depth inside a skill directory.
const MAX_WALK_DEPTH: usize = 8;
/// Stale-while-revalidate TTL for remote souls (15 minutes).
pub const CACHE_TTL_SECS: u64 = 900;
/// Negative cache TTL for non-existent auto-discovered GitHub org souls (6 hours).
pub const NEGATIVE_CACHE_TTL_SECS: u64 = 6 * 3600;
/// Timeout for git clone/fetch subprocesses.
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Timeout for HTTP single-file soul fetches.
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

/// Optional `soul.json` manifest (SoulSpec-compatible).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SoulManifest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    /// Custom relative path to the soul markdown file (defaults to `SOUL.md`).
    #[serde(default)]
    pub soul: Option<String>,
    /// Custom relative path to the skills directory (defaults to `skills`).
    #[serde(default)]
    pub skills_dir: Option<String>,
}

/// One discovered structured skill inside a soul package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoulSkill {
    /// Validated directory slug (`[a-zA-Z0-9_-]+`).
    pub slug: String,
    /// Display name from YAML frontmatter (falls back to `slug`).
    pub name: String,
    /// Single-line description from YAML frontmatter.
    pub description: String,
    /// Relative path inside the soul content root (e.g. `skills/my-skill/SKILL.md`).
    pub skill_relpath: String,
    /// Absolute local path to the skill directory containing `SKILL.md`.
    pub dir: PathBuf,
}

/// Metadata persisted atomically at `~/.clud/cache/souls/<key>/meta.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedSoulMeta {
    pub key: String,
    pub source: String,
    pub kind: SoulKind,
    pub current_rev: String,
    pub fetched_at_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Relative path to `SOUL.md` inside `<rev>/content/`.
    pub soul_relpath: String,
    /// Allowlisted relative paths under `<rev>/content/` servable via `/v1/souls/content/<key>/...`.
    #[serde(default)]
    pub allowed_relpaths: Vec<String>,
    #[serde(default)]
    pub skills: Vec<CachedSkillEntry>,
    /// Non-zero when negative-cached (e.g. opt-in org `.github` repo has no `SOUL.md`).
    #[serde(default)]
    pub not_found_at_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedSkillEntry {
    pub slug: String,
    pub name: String,
    pub description: String,
    pub skill_relpath: String,
}

/// A ready-to-use soul resolved from either local files or the immutable cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedSoul {
    pub key: String,
    pub source: String,
    pub kind: SoulKind,
    pub name: String,
    pub description: String,
    pub soul_path: PathBuf,
    pub soul_dir: PathBuf,
    pub soul_relpath: String,
    pub skills_dir: Option<PathBuf>,
    pub claude_plugin_dir: Option<PathBuf>,
    pub skills: Vec<SoulSkill>,
    pub fetched_at_unix: u64,
    pub stale: bool,
    pub rev_id: String,
}

#[derive(Debug, Serialize)]
struct ClaudePluginManifest<'a> {
    name: &'a str,
    version: &'a str,
    description: &'a str,
}

#[derive(Debug, Deserialize, Default)]
struct SkillFrontmatter {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

/// Root directory for all soul caches: `~/.clud/cache/souls/`.
#[must_use]
pub fn cache_root(home: &Path) -> PathBuf {
    home.join(".clud").join("cache").join("souls")
}

#[must_use]
pub fn entry_dir(home: &Path, key: &str) -> PathBuf {
    cache_root(home).join(key)
}

#[must_use]
pub fn meta_path(home: &Path, key: &str) -> PathBuf {
    entry_dir(home, key).join("meta.json")
}

#[must_use]
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Load `meta.json` for `key`, if present and valid.
#[must_use]
pub fn load_meta(home: &Path, key: &str) -> Option<CachedSoulMeta> {
    if !is_valid_cache_key(key) {
        return None;
    }
    let raw = fs::read_to_string(meta_path(home, key)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Load a soul strictly from disk/cache with zero network I/O (<2 ms).
#[must_use]
pub fn resolve_cached_or_local(home: &Path, binding: &SoulBinding) -> Option<MaterializedSoul> {
    resolve_cached_or_local_with_mode(home, binding, true)
}

/// Load a soul strictly from disk/cache; when `write_cache` is `false` (e.g.
/// `--dry-run`), performs zero filesystem writes.
#[must_use]
pub fn resolve_cached_or_local_with_mode(
    home: &Path,
    binding: &SoulBinding,
    write_cache: bool,
) -> Option<MaterializedSoul> {
    match binding.kind {
        SoulKind::LocalDir => materialize_local_dir(home, &binding.source, write_cache).ok(),
        SoulKind::LocalFile => materialize_local_file(&binding.source).ok(),
        SoulKind::Git | SoulKind::HttpFile => {
            let key = source_key(&binding.source);
            let meta = load_meta(home, &key)?;
            if meta.not_found_at_unix > 0 || meta.current_rev.is_empty() {
                return None;
            }
            materialized_from_meta(home, &meta)
        }
    }
}

/// Fetch/refresh a soul source synchronously, writing an immutable revisioned
/// snapshot and atomically updating `meta.json`.
pub fn fetch_and_cache(
    home: &Path,
    binding: &SoulBinding,
    force: bool,
) -> Result<MaterializedSoul, String> {
    match binding.kind {
        SoulKind::LocalDir => materialize_local_dir(home, &binding.source, true),
        SoulKind::LocalFile => materialize_local_file(&binding.source),
        SoulKind::Git => fetch_git_soul(home, binding),
        SoulKind::HttpFile => fetch_http_soul(home, binding, force),
    }
}

/// Record a negative cache entry (for opt-in GitHub org `.github` discovery
/// when the org repo doesn't exist or has no `SOUL.md`).
pub fn record_negative_cache(home: &Path, source: &str) {
    let key = source_key(source);
    let now = now_unix_secs();
    let meta = CachedSoulMeta {
        key: key.clone(),
        source: source.to_string(),
        kind: SoulKind::Git,
        current_rev: String::new(),
        fetched_at_unix: now,
        etag: None,
        commit_sha: None,
        name: None,
        description: None,
        soul_relpath: String::new(),
        allowed_relpaths: Vec::new(),
        skills: Vec::new(),
        not_found_at_unix: now,
    };
    if let Ok(bytes) = serde_json::to_vec_pretty(&meta) {
        let _ = crate::fs_private::write_private_atomic(&meta_path(home, &key), &bytes);
    }
}

/// True when a negative cache entry is still fresh (within 6 hours).
#[must_use]
pub fn is_negatively_cached(home: &Path, source: &str) -> bool {
    let key = source_key(source);
    let Some(meta) = load_meta(home, &key) else {
        return false;
    };
    meta.not_found_at_unix > 0
        && now_unix_secs().saturating_sub(meta.not_found_at_unix) < NEGATIVE_CACHE_TTL_SECS
}

/// True when an opt-in GitHub org `.github` repo should be probed in the
/// background: no valid cached revision exists yet AND no fresh (<6h) negative
/// cache suppresses the probe.
#[must_use]
pub fn needs_auto_org_probe(home: &Path, source: &str) -> bool {
    let key = source_key(source);
    let has_valid_rev = load_meta(home, &key)
        .is_some_and(|meta| meta.not_found_at_unix == 0 && !meta.current_rev.is_empty());
    !has_valid_rev && !is_negatively_cached(home, source)
}

/// Why a cached soul file is not served.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ContentError {
    #[error("invalid cache key")]
    InvalidCacheKey,
    #[error("invalid relative path")]
    InvalidRelativePath,
    #[error("path escapes cache root")]
    PathEscapesCacheRoot,
    #[error("soul not cached")]
    SoulNotCached,
    #[error("soul not found")]
    SoulNotFound,
    #[error("path not in soul manifest allowlist")]
    PathNotAllowed,
    #[error("cache root missing")]
    CacheRootMissing,
    #[error("file not found")]
    FileNotFound,
    #[error("not a regular file")]
    NotRegularFile,
    #[error("file exceeds size limit")]
    FileTooLarge,
    #[error("read failed")]
    ReadFailed,
}

impl ContentError {
    /// Whether the request itself is malformed, rather than naming something
    /// that is not served.
    #[must_use]
    pub const fn is_invalid_request(self) -> bool {
        match self {
            Self::InvalidCacheKey | Self::InvalidRelativePath | Self::PathEscapesCacheRoot => true,
            Self::SoulNotCached
            | Self::SoulNotFound
            | Self::PathNotAllowed
            | Self::CacheRootMissing
            | Self::FileNotFound
            | Self::NotRegularFile
            | Self::FileTooLarge
            | Self::ReadFailed => false,
        }
    }
}

/// Serve a single allowlisted markdown/skill file from a cached revision,
/// enforcing hex key validation, single percent-decoding, allowlist check,
/// canonical root jailing, `!is_symlink()`, and 1 MiB size cap.
pub fn read_cached_content(home: &Path, key: &str, relpath: &str) -> Result<Vec<u8>, ContentError> {
    if !is_valid_cache_key(key) {
        return Err(ContentError::InvalidCacheKey);
    }
    let clean_rel = validate_relpath(relpath).ok_or(ContentError::InvalidRelativePath)?;
    let meta = load_meta(home, key).ok_or(ContentError::SoulNotCached)?;
    if meta.not_found_at_unix > 0 || meta.current_rev.is_empty() {
        return Err(ContentError::SoulNotFound);
    }
    if !meta.allowed_relpaths.iter().any(|p| p == &clean_rel) {
        return Err(ContentError::PathNotAllowed);
    }
    let content_root = entry_dir(home, key)
        .join("revs")
        .join(&meta.current_rev)
        .join("content");
    let canonical_root = crate::path_norm::canonicalize_plain(&content_root)
        .map_err(|_| ContentError::CacheRootMissing)?;
    let candidate = content_root.join(&clean_rel);
    let sym_meta = fs::symlink_metadata(&candidate).map_err(|_| ContentError::FileNotFound)?;
    if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
        return Err(ContentError::NotRegularFile);
    }
    if sym_meta.len() > MAX_SOUL_FILE_BYTES {
        return Err(ContentError::FileTooLarge);
    }
    let canonical_target =
        crate::path_norm::canonicalize_plain(&candidate).map_err(|_| ContentError::FileNotFound)?;
    if !canonical_target.starts_with(&canonical_root) {
        return Err(ContentError::PathEscapesCacheRoot);
    }
    fs::read(&canonical_target).map_err(|_| ContentError::ReadFailed)
}

fn validate_relpath(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.contains('\0')
        || raw.contains('\\')
        || raw.contains(':')
    {
        return None;
    }
    let mut parts = Vec::new();
    for segment in raw.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return None;
        }
        parts.push(segment);
    }
    Some(parts.join("/"))
}

fn materialized_from_meta(home: &Path, meta: &CachedSoulMeta) -> Option<MaterializedSoul> {
    let rev_dir = entry_dir(home, &meta.key)
        .join("revs")
        .join(&meta.current_rev);
    let content_dir = rev_dir.join("content");
    let soul_path = content_dir.join(&meta.soul_relpath);
    if !soul_path.is_file() {
        return None;
    }
    let plugin_dir = rev_dir.join("claude-plugin");
    let skills_root = plugin_dir.join("skills"); // skill-source-lint: allow (session-scoped soul plugin, never global ~/.claude/skills)
    let skills: Vec<SoulSkill> = meta
        .skills
        .iter()
        .map(|entry| SoulSkill {
            slug: entry.slug.clone(),
            name: entry.name.clone(),
            description: entry.description.clone(),
            skill_relpath: entry.skill_relpath.clone(),
            dir: skills_root.join(&entry.slug),
        })
        .collect();
    let has_skills = !skills.is_empty() && plugin_dir.is_dir();
    let stale = now_unix_secs().saturating_sub(meta.fetched_at_unix) >= CACHE_TTL_SECS;
    let name = meta
        .name
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| default_display_name(&meta.source));
    Some(MaterializedSoul {
        key: meta.key.clone(),
        source: meta.source.clone(),
        kind: meta.kind,
        name,
        description: meta.description.clone().unwrap_or_default(),
        soul_path,
        soul_dir: content_dir,
        soul_relpath: meta.soul_relpath.clone(),
        skills_dir: has_skills.then_some(skills_root),
        claude_plugin_dir: has_skills.then_some(plugin_dir),
        skills,
        fetched_at_unix: meta.fetched_at_unix,
        stale,
        rev_id: meta.current_rev.clone(),
    })
}

fn materialize_local_file(raw_path: &str) -> Result<MaterializedSoul, String> {
    let path = PathBuf::from(raw_path);
    let meta = fs::symlink_metadata(&path)
        .map_err(|err| format!("cannot read local soul `{raw_path}`: {err}"))?;
    if !meta.is_file() {
        return Err(format!("local soul `{raw_path}` is not a regular file"));
    }
    if meta.len() > MAX_SOUL_FILE_BYTES {
        return Err(format!(
            "local soul `{raw_path}` exceeds {MAX_SOUL_FILE_BYTES} byte limit"
        ));
    }
    let dir = path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let rel = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "SOUL.md".to_string());
    Ok(MaterializedSoul {
        key: source_key(raw_path),
        source: raw_path.to_string(),
        kind: SoulKind::LocalFile,
        name: default_display_name(raw_path),
        description: String::new(),
        soul_path: path,
        soul_dir: dir,
        soul_relpath: rel,
        skills_dir: None,
        claude_plugin_dir: None,
        skills: Vec::new(),
        fetched_at_unix: now_unix_secs(),
        stale: false,
        rev_id: "local".to_string(),
    })
}

fn materialize_local_dir(
    home: &Path,
    raw_dir: &str,
    write_cache: bool,
) -> Result<MaterializedSoul, String> {
    let root = PathBuf::from(raw_dir);
    let discovered = discover_soul_in_dir(&root)?;
    let key = source_key(raw_dir);
    let name = discovered
        .manifest
        .name
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| default_display_name(raw_dir));
    let description = discovered.manifest.description.clone().unwrap_or_default();

    let (plugin_dir, skills_dir, rev_id) = if discovered.skills.is_empty() {
        (None, None, "local".to_string())
    } else {
        let hash = hash_skills_content(&discovered.skills)?;
        let target_plugin = cache_root(home)
            .join("local-plugins")
            .join(&hash)
            .join("claude-plugin");
        if write_cache {
            ensure_plugin_dir(
                &target_plugin,
                "clud-soul",
                &hash[..8],
                &description,
                &discovered.skills,
            )?;
        }
        let skills_root = target_plugin.join("skills"); // skill-source-lint: allow (session-scoped soul plugin, never global ~/.claude/skills)
        (Some(target_plugin), Some(skills_root), hash)
    };

    Ok(MaterializedSoul {
        key,
        source: raw_dir.to_string(),
        kind: SoulKind::LocalDir,
        name,
        description,
        soul_path: root.join(&discovered.soul_relpath),
        soul_dir: root,
        soul_relpath: discovered.soul_relpath,
        skills_dir,
        claude_plugin_dir: plugin_dir,
        skills: discovered.skills,
        fetched_at_unix: now_unix_secs(),
        stale: false,
        rev_id,
    })
}

/// Materialize a deterministic content-addressed plugin dir combining multiple
/// active souls (later entries override earlier ones on slug collision).
/// When `write_cache` is `false` (`--dry-run`), computes deterministic paths
/// without writing to disk.
pub fn ensure_merged_plugin_dir(
    home: &Path,
    souls: &[MaterializedSoul],
    write_cache: bool,
) -> Option<(PathBuf, PathBuf, Vec<SoulSkill>)> {
    let mut by_slug: BTreeMap<String, SoulSkill> = BTreeMap::new();
    for soul in souls {
        for skill in &soul.skills {
            // Case-insensitive dedup prevents collisions on macOS APFS / Windows NTFS.
            by_slug.insert(skill.slug.to_ascii_lowercase(), skill.clone());
        }
    }
    if by_slug.is_empty() {
        return None;
    }
    let skills: Vec<SoulSkill> = by_slug.into_values().collect();
    if souls.len() == 1 {
        if let (Some(plugin), Some(sdir)) = (
            souls[0].claude_plugin_dir.clone(),
            souls[0].skills_dir.clone(),
        ) {
            return Some((plugin, sdir, skills));
        }
    }
    let hash = hash_skills_content(&skills).ok()?;
    let target_plugin = cache_root(home)
        .join("merged")
        .join(&hash)
        .join("claude-plugin");
    if write_cache {
        ensure_plugin_dir(
            &target_plugin,
            "clud-soul",
            &hash[..8],
            "Session-scoped clud soul skills",
            &skills,
        )
        .ok()?;
    }
    let skills_root = target_plugin.join("skills"); // skill-source-lint: allow (session-scoped soul plugin, never global ~/.claude/skills)
    let remapped = if write_cache {
        skills
            .into_iter()
            .map(|mut s| {
                s.dir = skills_root.join(&s.slug);
                s
            })
            .collect()
    } else {
        skills
    };
    Some((target_plugin, skills_root, remapped))
}

fn fetch_git_soul(home: &Path, binding: &SoulBinding) -> Result<MaterializedSoul, String> {
    fetch_git_soul_with_timeout(home, binding, &binding.source, GIT_TIMEOUT)
}

pub(super) fn fetch_git_soul_with_timeout(
    home: &Path,
    binding: &SoulBinding,
    clone_source: &str,
    timeout: Duration,
) -> Result<MaterializedSoul, String> {
    let key = source_key(&binding.source);
    let revs_dir = entry_dir(home, &key).join("revs");
    fs::create_dir_all(&revs_dir).map_err(|e| format!("create cache dir: {e}"))?;
    let staging = revs_dir.join(unique_staging_name());
    let content_dir = staging.join("content");
    fs::create_dir_all(&content_dir).map_err(|e| format!("create staging dir: {e}"))?;

    let clone_res = run_safe_git_clone_with_timeout(
        clone_source,
        binding.git_ref.as_deref(),
        &content_dir,
        timeout,
    );
    if let Err(err) = clone_res {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }

    let commit_sha = read_git_head_sha(&content_dir);
    // Strip `.git` metadata from immutable snapshot so content dir stays small and clean.
    let _ = fs::remove_dir_all(content_dir.join(".git"));

    let discovered = match discover_soul_in_dir(&content_dir) {
        Ok(d) => d,
        Err(err) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(err);
        }
    };

    commit_staged_snapshot(home, &key, binding, &staging, discovered, commit_sha, None)
}

fn run_safe_git_clone_with_timeout(
    source: &str,
    git_ref: Option<&str>,
    target: &Path,
    timeout: Duration,
) -> Result<(), String> {
    let branch = git_ref.filter(|r| !r.trim().is_empty());
    if let Some(b) = branch {
        if b.starts_with('-') {
            return Err(format!("invalid git ref `{b}`"));
        }
    }
    let argv = crate::tools::ToolManifest::render(
        &crate::tools::git::GitManifest::ambient(),
        crate::tools::git::GitRequest::SafeShallowClone {
            source,
            branch,
            target,
        },
    )
    .to_argv();

    let mut env: Vec<(String, String)> = std::env::vars().collect();
    let has_ssh_cmd = env
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("GIT_SSH_COMMAND"));
    env.retain(|(k, _)| {
        !k.eq_ignore_ascii_case("GIT_TERMINAL_PROMPT")
            && !k.eq_ignore_ascii_case("GIT_LFS_SKIP_SMUDGE")
    });
    env.push(("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()));
    env.push(("GIT_LFS_SKIP_SMUDGE".to_string(), "1".to_string()));
    if !has_ssh_cmd {
        env.push((
            "GIT_SSH_COMMAND".to_string(),
            "ssh -o BatchMode=yes".to_string(),
        ));
    }

    let proc = ManagedSubprocess::start_without_stdin(
        argv,
        None,
        env,
        true,
        invisible_helper_creationflags(),
    )
    .map_err(|err| format!("failed to launch git clone: {err}"))?;

    let mut output = String::new();
    let started = std::time::Instant::now();
    loop {
        if started.elapsed() > timeout {
            let _ = proc.kill();
            return Err(format!(
                "git clone timed out after {}s for `{source}`",
                timeout.as_secs()
            ));
        }
        match proc.read_stdout(Some(Duration::from_millis(100))) {
            ReadStatus::Line(bytes) => {
                if output.len() < 4096 {
                    output.push_str(&String::from_utf8_lossy(&bytes));
                    output.push('\n');
                }
            }
            ReadStatus::Timeout => {
                if proc.returncode().is_some() {
                    break;
                }
            }
            ReadStatus::Eof => break,
        }
    }
    let code = proc.wait(Some(Duration::from_secs(2))).unwrap_or(1);
    if code != 0 {
        return Err(format!(
            "git clone failed (exit {code}) for `{source}`: {}",
            output.trim()
        ));
    }
    Ok(())
}

fn read_git_head_sha(repo_dir: &Path) -> Option<String> {
    let head = fs::read_to_string(repo_dir.join(".git").join("HEAD")).ok()?;
    let trimmed = head.trim();
    if let Some(ref_path) = trimmed.strip_prefix("ref:") {
        let ref_rel = ref_path.trim();
        let direct = repo_dir.join(".git").join(ref_rel);
        if let Ok(sha) = fs::read_to_string(direct) {
            return Some(sha.trim().to_string());
        }
        let packed = fs::read_to_string(repo_dir.join(".git").join("packed-refs")).ok()?;
        for line in packed.lines() {
            if let Some((sha, name)) = line.split_once(' ') {
                if name.trim() == ref_rel {
                    return Some(sha.trim().to_string());
                }
            }
        }
        None
    } else if trimmed.len() >= 7 {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn touch_existing_meta_on_304(
    home: &Path,
    key: &str,
    existing: Option<CachedSoulMeta>,
) -> Result<MaterializedSoul, String> {
    if let Some(mut meta) = existing {
        meta.fetched_at_unix = now_unix_secs();
        if let Ok(bytes) = serde_json::to_vec_pretty(&meta) {
            let _ = crate::fs_private::write_private_atomic(&meta_path(home, key), &bytes);
        }
        if let Some(mat) = materialized_from_meta(home, &meta) {
            return Ok(mat);
        }
    }
    Err("received 304 Not Modified with no cached snapshot".to_string())
}

pub(super) fn looks_like_html_body(text: &str) -> bool {
    let prefix: String = text
        .trim_start()
        .chars()
        .take(16)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    prefix.starts_with("<!doctype html") || prefix.starts_with("<html")
}

pub(super) fn commit_raw_soul_bytes(
    home: &Path,
    binding: &SoulBinding,
    bytes: &[u8],
    etag: Option<String>,
) -> Result<MaterializedSoul, String> {
    let key = source_key(&binding.source);
    let revs_dir = entry_dir(home, &key).join("revs");
    fs::create_dir_all(&revs_dir).map_err(|e| format!("create cache dir: {e}"))?;
    let staging = revs_dir.join(unique_staging_name());
    let content_dir = staging.join("content");
    fs::create_dir_all(&content_dir).map_err(|e| format!("create staging dir: {e}"))?;
    if let Err(err) = fs::write(content_dir.join("SOUL.md"), bytes) {
        let _ = fs::remove_dir_all(&staging);
        return Err(format!("write staged SOUL.md: {err}"));
    }

    let discovered = match discover_soul_in_dir(&content_dir) {
        Ok(d) => d,
        Err(err) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(err);
        }
    };
    commit_staged_snapshot(home, &key, binding, &staging, discovered, None, etag)
}

fn fetch_http_soul(
    home: &Path,
    binding: &SoulBinding,
    force: bool,
) -> Result<MaterializedSoul, String> {
    let key = source_key(&binding.source);
    let existing = load_meta(home, &key);
    let agent = AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout(HTTP_TIMEOUT)
        .build();
    let mut req = agent.get(&binding.source);
    if !force {
        if let Some(etag) = existing.as_ref().and_then(|m| m.etag.as_deref()) {
            req = req.set("If-None-Match", etag);
        }
    }
    let response = match req.call() {
        Ok(resp) if resp.status() == 304 => {
            return touch_existing_meta_on_304(home, &key, existing);
        }
        Ok(resp) if resp.status() == 200 => resp,
        Ok(resp) => {
            return Err(format!(
                "unexpected HTTP {} fetching `{}`",
                resp.status(),
                binding.source
            ));
        }
        Err(HttpError::Status(304, _)) => {
            return touch_existing_meta_on_304(home, &key, existing);
        }
        Err(HttpError::Status(code, _)) => {
            return Err(format!("HTTP {code} fetching `{}`", binding.source));
        }
        Err(err) => return Err(format!("HTTP fetch failed for `{}`: {err}", binding.source)),
    };

    let content_type = response
        .header("content-type")
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.contains("text/html") {
        return Err(format!(
            "`{}` returned HTML (`{content_type}`), not a SOUL.md file; pass a raw markdown URL or a git repository URL",
            binding.source
        ));
    }
    let etag = response.header("etag").map(str::to_string);
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(MAX_SOUL_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("reading `{}` failed: {err}", binding.source))?;
    if (bytes.len() as u64) > MAX_SOUL_FILE_BYTES {
        return Err(format!(
            "`{}` exceeds the {} byte SOUL.md size limit",
            binding.source, MAX_SOUL_FILE_BYTES
        ));
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| format!("`{}` is not valid UTF-8 markdown", binding.source))?;
    if looks_like_html_body(text) {
        return Err(format!(
            "`{}` appears to be an HTML page, not a SOUL.md file",
            binding.source
        ));
    }

    commit_raw_soul_bytes(home, binding, &bytes, etag)
}

fn commit_staged_snapshot(
    home: &Path,
    key: &str,
    binding: &SoulBinding,
    staging: &Path,
    discovered: DiscoveredSoul,
    commit_sha: Option<String>,
    etag: Option<String>,
) -> Result<MaterializedSoul, String> {
    let rev_id = build_rev_id(commit_sha.as_deref());
    let revs_dir = entry_dir(home, key).join("revs");
    let final_rev_dir = revs_dir.join(&rev_id);

    if !discovered.skills.is_empty() {
        let plugin_dir = staging.join("claude-plugin");
        let desc = discovered
            .manifest
            .description
            .as_deref()
            .unwrap_or("Session-scoped clud soul skills");
        if let Err(err) = ensure_plugin_dir(
            &plugin_dir,
            "clud-soul",
            &rev_id[..8.min(rev_id.len())],
            desc,
            &discovered.skills,
        ) {
            let _ = fs::remove_dir_all(staging);
            return Err(err);
        }
    }

    if let Err(err) = fs::rename(staging, &final_rev_dir) {
        let _ = fs::remove_dir_all(staging);
        return Err(format!(
            "commit revision {}: {err}",
            final_rev_dir.display()
        ));
    }

    let meta = CachedSoulMeta {
        key: key.to_string(),
        source: binding.source.clone(),
        kind: binding.kind,
        current_rev: rev_id.clone(),
        fetched_at_unix: now_unix_secs(),
        etag,
        commit_sha,
        name: discovered.manifest.name,
        description: discovered.manifest.description,
        soul_relpath: discovered.soul_relpath,
        allowed_relpaths: discovered.allowed_relpaths,
        skills: discovered
            .skills
            .into_iter()
            .map(|s| CachedSkillEntry {
                slug: s.slug,
                name: s.name,
                description: s.description,
                skill_relpath: s.skill_relpath,
            })
            .collect(),
        not_found_at_unix: 0,
    };
    let bytes = serde_json::to_vec_pretty(&meta).map_err(|e| format!("serialize meta: {e}"))?;
    crate::fs_private::write_private_atomic(&meta_path(home, key), &bytes)
        .map_err(|e| format!("write meta.json: {e}"))?;

    prune_old_revisions(&revs_dir, &rev_id);
    materialized_from_meta(home, &meta)
        .ok_or_else(|| "committed soul snapshot unreadable".to_string())
}

fn prune_old_revisions(revs_dir: &Path, keep_current: &str) {
    let Ok(entries) = fs::read_dir(revs_dir) else {
        return;
    };
    let mut others: Vec<(u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == keep_current || name.contains(".staging-") {
                return None;
            }
            let modified = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            Some((modified, entry.path()))
        })
        .collect();
    others.sort_by_key(|a| std::cmp::Reverse(a.0));
    // Keep one previous revision alive for in-flight sessions; best-effort remove older ones.
    for (_, path) in others.into_iter().skip(1) {
        let _ = fs::remove_dir_all(path);
    }
}

struct DiscoveredSoul {
    manifest: SoulManifest,
    soul_relpath: String,
    skills: Vec<SoulSkill>,
    allowed_relpaths: Vec<String>,
}

fn discover_soul_in_dir(root: &Path) -> Result<DiscoveredSoul, String> {
    let manifest = read_manifest(root);
    let soul_relpath = find_soul_file(root, manifest.soul.as_deref()).ok_or_else(|| {
        format!(
            "no SOUL.md (or soul.md / .soul/SOUL.md) found in `{}`",
            root.display()
        )
    })?;
    let canonical_root = crate::path_norm::canonicalize_lenient(root);
    let soul_abs = root.join(&soul_relpath);
    let soul_meta = fs::symlink_metadata(&soul_abs)
        .map_err(|e| format!("cannot stat `{}`: {e}", soul_abs.display()))?;
    if soul_meta.file_type().is_symlink() || !soul_meta.is_file() {
        return Err("SOUL.md must be a regular file, not a symlink".to_string());
    }
    if !crate::path_norm::canonicalize_lenient(&soul_abs).starts_with(&canonical_root) {
        return Err("SOUL.md resolves outside the soul root".to_string());
    }
    if soul_meta.len() > MAX_SOUL_FILE_BYTES {
        return Err(format!("SOUL.md exceeds {MAX_SOUL_FILE_BYTES} byte limit"));
    }

    let mut allowed: BTreeSet<String> = BTreeSet::new();
    allowed.insert(soul_relpath.clone());

    let skills_rel_dir = manifest
        .skills_dir
        .as_deref()
        .and_then(validate_relpath)
        .unwrap_or_else(|| "skills".to_string());
    let skills = discover_skills(root, &canonical_root, &skills_rel_dir, &mut allowed)?;

    Ok(DiscoveredSoul {
        manifest,
        soul_relpath,
        skills,
        allowed_relpaths: allowed.into_iter().collect(),
    })
}

fn read_manifest(root: &Path) -> SoulManifest {
    for candidate in ["soul.json", ".soul/soul.json"] {
        let path = root.join(candidate);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 65_536 {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(parsed) = serde_json::from_str::<SoulManifest>(&raw) {
                return parsed;
            }
        }
    }
    SoulManifest::default()
}

fn find_soul_file(root: &Path, explicit: Option<&str>) -> Option<String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(rel) = explicit.and_then(validate_relpath) {
        candidates.push(rel);
    }
    for default_rel in ["SOUL.md", "soul.md", ".soul/SOUL.md", ".soul/soul.md"] {
        candidates.push(default_rel.to_string());
    }
    for rel in candidates {
        let path = root.join(&rel);
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if !meta.file_type().is_symlink() && meta.is_file() {
                return Some(rel);
            }
        }
    }
    None
}

fn discover_skills(
    root: &Path,
    canonical_root: &Path,
    skills_rel_dir: &str,
    allowed: &mut BTreeSet<String>,
) -> Result<Vec<SoulSkill>, String> {
    let dir = root.join(skills_rel_dir);
    let Ok(meta) = fs::symlink_metadata(&dir) else {
        return Ok(Vec::new());
    };
    if meta.file_type().is_symlink()
        || !meta.is_dir()
        || !crate::path_norm::canonicalize_lenient(&dir).starts_with(canonical_root)
    {
        return Ok(Vec::new());
    }
    let Ok(read_dir) = fs::read_dir(&dir) else {
        return Ok(Vec::new());
    };
    let mut entries: Vec<(String, PathBuf)> = read_dir
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let valid_slug = !name.is_empty()
                && name.len() <= 80
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
            if !valid_slug {
                return None;
            }
            let path = e.path();
            let sym = fs::symlink_metadata(&path).ok()?;
            if sym.file_type().is_symlink() || !sym.is_dir() {
                return None;
            }
            Some((name, path))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut skills = Vec::new();
    for (slug, skill_dir) in entries.into_iter().take(MAX_SKILLS) {
        let skill_md = skill_dir.join("SKILL.md");
        let Ok(sm) = fs::symlink_metadata(&skill_md) else {
            continue;
        };
        if sm.file_type().is_symlink() || !sm.is_file() || sm.len() > MAX_SOUL_FILE_BYTES {
            continue;
        }
        let body = fs::read_to_string(&skill_md).unwrap_or_default();
        let fm = parse_skill_frontmatter(&body);
        let skill_rel = format!("{skills_rel_dir}/{slug}/SKILL.md");
        allowed.insert(skill_rel.clone());
        collect_skill_relpaths(&skill_dir, &format!("{skills_rel_dir}/{slug}"), 0, allowed);
        skills.push(SoulSkill {
            name: fm
                .name
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| slug.clone()),
            description: fm.description.unwrap_or_default().trim().to_string(),
            slug,
            skill_relpath: skill_rel,
            dir: skill_dir,
        });
    }
    Ok(skills)
}

fn collect_skill_relpaths(dir: &Path, prefix: &str, depth: usize, allowed: &mut BTreeSet<String>) {
    if depth >= MAX_WALK_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten().take(MAX_SKILL_FILES) {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = format!("{prefix}/{name}");
        if meta.is_file() && meta.len() <= MAX_SOUL_FILE_BYTES {
            allowed.insert(rel);
        } else if meta.is_dir() {
            collect_skill_relpaths(&path, &rel, depth + 1, allowed);
        }
    }
}

fn parse_skill_frontmatter(body: &str) -> SkillFrontmatter {
    let trimmed = body.trim_start_matches('\u{feff}');
    let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
    else {
        return SkillFrontmatter::default();
    };
    let end = rest.find("\n---").or_else(|| rest.find("\r\n---"));
    let Some(end_idx) = end else {
        return SkillFrontmatter::default();
    };
    serde_yaml::from_str::<SkillFrontmatter>(&rest[..end_idx]).unwrap_or_default()
}

fn ensure_plugin_dir(
    plugin_dir: &Path,
    plugin_name: &str,
    version_tag: &str,
    description: &str,
    skills: &[SoulSkill],
) -> Result<(), String> {
    if plugin_dir
        .join(".claude-plugin")
        .join("plugin.json")
        .is_file()
    {
        return Ok(());
    }
    let parent = plugin_dir
        .parent()
        .ok_or_else(|| "plugin dir has no parent".to_string())?;
    fs::create_dir_all(parent).map_err(|e| format!("create plugin parent: {e}"))?;
    let staging = parent.join(unique_staging_name());
    let manifest_dir = staging.join(".claude-plugin");
    let skills_root = staging.join("skills"); // skill-source-lint: allow (session-scoped soul plugin, never global ~/.claude/skills)
    fs::create_dir_all(&manifest_dir).map_err(|e| format!("create manifest dir: {e}"))?;
    fs::create_dir_all(&skills_root).map_err(|e| format!("create plugin skills dir: {e}"))?;

    let version = format!("0.0.0-{version_tag}");
    let manifest = ClaudePluginManifest {
        name: plugin_name,
        version: &version,
        description,
    };
    let manifest_bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|e| format!("serialize plugin.json: {e}"))?;
    fs::write(manifest_dir.join("plugin.json"), manifest_bytes)
        .map_err(|e| format!("write plugin.json: {e}"))?;

    let mut total_bytes = 0_u64;
    let mut total_files = 0_usize;
    for skill in skills.iter().take(MAX_SKILLS) {
        let dest = skills_root.join(&skill.slug);
        if let Err(err) =
            copy_regular_tree(&skill.dir, &dest, 0, &mut total_bytes, &mut total_files)
        {
            let _ = fs::remove_dir_all(&staging);
            return Err(err);
        }
    }

    match fs::rename(&staging, plugin_dir) {
        Ok(()) => Ok(()),
        Err(_)
            if plugin_dir
                .join(".claude-plugin")
                .join("plugin.json")
                .is_file() =>
        {
            let _ = fs::remove_dir_all(&staging);
            Ok(())
        }
        Err(err) => {
            let _ = fs::remove_dir_all(&staging);
            Err(format!("commit plugin dir {}: {err}", plugin_dir.display()))
        }
    }
}

/// Copy a skill directory into `dest` using regular files only (no symlinks),
/// bounded by `MAX_WALK_DEPTH`, `MAX_SKILL_FILES` (total across tree), and
/// `MAX_MATERIALIZED_BYTES`.
pub fn copy_regular_tree(
    src: &Path,
    dest: &Path,
    depth: usize,
    total_bytes: &mut u64,
    total_files: &mut usize,
) -> Result<(), String> {
    if depth >= MAX_WALK_DEPTH {
        return Ok(());
    }
    fs::create_dir_all(dest).map_err(|e| format!("mkdir {}: {e}", dest.display()))?;
    let entries = fs::read_dir(src).map_err(|e| format!("readdir {}: {e}", src.display()))?;
    for entry in entries.flatten() {
        if *total_files >= MAX_SKILL_FILES {
            return Err(format!(
                "soul skill files exceed the {MAX_SKILL_FILES} file limit"
            ));
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let target = dest.join(entry.file_name());
        if meta.is_file() {
            let len = meta.len();
            if len > MAX_SOUL_FILE_BYTES || total_bytes.saturating_add(len) > MAX_MATERIALIZED_BYTES
            {
                return Err(format!(
                    "soul skill files exceed the {} MiB materialization limit",
                    MAX_MATERIALIZED_BYTES / (1024 * 1024)
                ));
            }
            fs::copy(&path, &target).map_err(|e| format!("copy {}: {e}", path.display()))?;
            *total_bytes = total_bytes.saturating_add(len);
            *total_files = total_files.saturating_add(1);
        } else if meta.is_dir() {
            copy_regular_tree(&path, &target, depth + 1, total_bytes, total_files)?;
        }
    }
    Ok(())
}

fn hash_skills_content(skills: &[SoulSkill]) -> Result<String, String> {
    let mut hasher = Sha256::new();
    for skill in skills {
        hasher.update(skill.slug.as_bytes());
        hasher.update(b"\0");
        hash_dir_into(&skill.dir, 0, &mut hasher)?;
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(32);
    for b in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

fn hash_dir_into(dir: &Path, depth: usize, hasher: &mut Sha256) -> Result<(), String> {
    if depth >= MAX_WALK_DEPTH {
        return Ok(());
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("readdir {}: {e}", dir.display()))?
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    for path in entries.into_iter().take(MAX_SKILL_FILES) {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if let Some(name) = path.file_name() {
            hasher.update(name.to_string_lossy().as_bytes());
        }
        if meta.is_file() && meta.len() <= MAX_SOUL_FILE_BYTES {
            if let Ok(bytes) = fs::read(&path) {
                hasher.update(&bytes);
            }
        } else if meta.is_dir() {
            hash_dir_into(&path, depth + 1, hasher)?;
        }
    }
    Ok(())
}

fn build_rev_id(commit_sha: Option<&str>) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let ts = now_unix_secs();
    let pid = std::process::id();
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    match commit_sha.filter(|s| s.len() >= 7) {
        Some(sha) => format!("{}-{ts}-{pid}-{seq}", &sha[..7]),
        None => format!("rev-{ts}-{pid}-{seq}"),
    }
}

fn unique_staging_name() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "rev.staging-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn default_display_name(source: &str) -> String {
    let trimmed = source.trim_end_matches(['/', '\\']);
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    trimmed
        .rsplit(['/', '\\', ':'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("soul")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;

    #[test]
    fn discovers_soul_and_skills_and_materializes_safe_plugin_manifest() {
        let tmp = TemporaryDirectory::new().unwrap();
        let home = tmp.path().join("home");
        let soul_dir = tmp.path().join("my-soul");
        let skill_dir = soul_dir.join("skills").join("rust-guard"); // skill-source-lint: allow (unit test fixture)
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(soul_dir.join("SOUL.md"), "# Direct Engineering Soul\n").unwrap();
        fs::write(
            soul_dir.join("soul.json"),
            r#"{"name":"Talos \"Quote\" Soul","description":"Strict \"json\" escape test"}"#,
        )
        .unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: rust-guard\ndescription: Strict Rust review rules\n---\n# Rust Guard\n",
        )
        .unwrap();

        let binding = SoulBinding {
            source: soul_dir.to_string_lossy().into_owned(),
            kind: SoulKind::LocalDir,
            git_ref: None,
            updated_at: 1,
        };
        let mat = resolve_cached_or_local(&home, &binding).unwrap();
        assert_eq!(mat.name, "Talos \"Quote\" Soul");
        assert_eq!(mat.skills.len(), 1);
        assert_eq!(mat.skills[0].slug, "rust-guard");
        assert_eq!(mat.skills[0].description, "Strict Rust review rules");

        let plugin = mat.claude_plugin_dir.as_ref().unwrap();
        let manifest_raw =
            fs::read_to_string(plugin.join(".claude-plugin").join("plugin.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&manifest_raw).unwrap();
        assert_eq!(parsed["name"], "clud-soul");
        assert_eq!(parsed["description"], "Strict \"json\" escape test");
        assert!(parsed.get("hooks").is_none());
    }

    #[test]
    fn content_reader_enforces_allowlist_and_blocks_traversal() {
        let tmp = TemporaryDirectory::new().unwrap();
        let home = tmp.path().join("home");
        let key = source_key("https://example.com/SOUL.md");
        let rev_content = entry_dir(&home, &key)
            .join("revs")
            .join("rev-1")
            .join("content");
        fs::create_dir_all(&rev_content).unwrap();
        fs::write(rev_content.join("SOUL.md"), "# Cached Soul\n").unwrap();
        fs::write(rev_content.join("secret.txt"), "not allowlisted").unwrap();

        let meta = CachedSoulMeta {
            key: key.clone(),
            source: "https://example.com/SOUL.md".into(),
            kind: SoulKind::HttpFile,
            current_rev: "rev-1".into(),
            fetched_at_unix: now_unix_secs(),
            etag: None,
            commit_sha: None,
            name: None,
            description: None,
            soul_relpath: "SOUL.md".into(),
            allowed_relpaths: vec!["SOUL.md".into()],
            skills: Vec::new(),
            not_found_at_unix: 0,
        };
        crate::fs_private::write_private_atomic(
            &meta_path(&home, &key),
            &serde_json::to_vec(&meta).unwrap(),
        )
        .unwrap();

        assert_eq!(
            read_cached_content(&home, &key, "SOUL.md").unwrap(),
            b"# Cached Soul\n"
        );
        assert!(read_cached_content(&home, &key, "secret.txt").is_err());
        assert!(read_cached_content(&home, &key, "../meta.json").is_err());
        assert!(read_cached_content(&home, "not-hex!", "SOUL.md").is_err());
    }

    #[test]
    fn html_body_sniff_is_case_insensitive() {
        assert!(looks_like_html_body("<!DOCTYPE html><html></html>"));
        assert!(looks_like_html_body("  <!doctype html>\n<html>"));
        assert!(looks_like_html_body("<HTML lang=\"en\">"));
        assert!(!looks_like_html_body("# Soul\nBe concise.\n"));
    }

    #[test]
    fn copy_regular_tree_enforces_total_file_count_across_subdirs() {
        let tmp = TemporaryDirectory::new().unwrap();
        let src = tmp.path().join("src");
        let dest = tmp.path().join("dest");
        fs::create_dir_all(src.join("a")).unwrap();
        fs::create_dir_all(src.join("b")).unwrap();
        for i in 0..35 {
            fs::write(src.join("a").join(format!("f{i}.txt")), "x").unwrap();
            fs::write(src.join("b").join(format!("g{i}.txt")), "x").unwrap();
        }
        let mut total_bytes = 0_u64;
        let mut total_files = 0_usize;
        let err = copy_regular_tree(&src, &dest, 0, &mut total_bytes, &mut total_files)
            .expect_err("must reject trees exceeding MAX_SKILL_FILES across subdirs");
        assert!(err.contains("file limit"), "{err}");
    }

    #[test]
    fn negative_cache_suppresses_until_ttl_expires_then_allows_reprobe() {
        let tmp = TemporaryDirectory::new().unwrap();
        let home = tmp.path();
        let src = "https://github.com/talos-hq/.github";
        assert!(needs_auto_org_probe(home, src));

        // Fresh negative cache suppresses re-probe.
        record_negative_cache(home, src);
        assert!(is_negatively_cached(home, src));
        assert!(!needs_auto_org_probe(home, src));

        // Expired negative cache (>= 6 hours old) re-enables probing.
        let key = source_key(src);
        let mut meta = load_meta(home, &key).unwrap();
        meta.not_found_at_unix = now_unix_secs().saturating_sub(NEGATIVE_CACHE_TTL_SECS + 10);
        crate::fs_private::write_private_atomic(
            &meta_path(home, &key),
            &serde_json::to_vec(&meta).unwrap(),
        )
        .unwrap();
        assert!(!is_negatively_cached(home, src));
        assert!(needs_auto_org_probe(home, src));
    }
}
