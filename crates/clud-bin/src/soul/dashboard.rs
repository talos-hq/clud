//! Read-only dashboard and launch-record projections for active `SOUL.md` state.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::cache::{self, CachedSoulMeta};
use super::config::{self, SoulBinding, SoulsConfig};
use super::ActiveSoulBundle;

const MAX_SCANNED_CACHE_ENTRIES: usize = 64;

/// Compact, public-safe summary of one active soul layer for a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoulLayerSummary {
    /// `"default"` or `"org:<slug>"`.
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    pub name: String,
    pub source: String,
    pub soul_path: String,
    #[serde(default)]
    pub auto_discovered: bool,
    #[serde(default)]
    pub skill_count: usize,
}

/// Active soul metadata persisted on `LaunchPlan`, `LaunchRecord`, and `SessionView`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoulSessionSummary {
    pub layers: Vec<SoulLayerSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
}

impl SoulSessionSummary {
    /// Short single-line label for toasts and window titles (e.g. `soul: Talos [org:talos-hq, auto]`).
    #[must_use]
    pub fn toast_label(&self) -> String {
        let Some(primary) = self.layers.last() else {
            return "soul active".to_string();
        };
        let scope_tag = match (&primary.org, primary.auto_discovered) {
            (Some(org), true) => format!(" [org:{org}, auto]"),
            (Some(org), false) => format!(" [org:{org}]"),
            (None, _) => String::new(),
        };
        let skills_tag = if self.skills.is_empty() {
            String::new()
        } else {
            format!(" · +{} skills", self.skills.len())
        };
        format!("soul: {}{scope_tag}{skills_tag}", primary.name)
    }
}

/// One configured or cached-auto-discovered soul row shown in the dashboard `Souls` tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashboardSoulEntry {
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    pub name: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soul_path: Option<String>,
    #[serde(default)]
    pub auto_discovered: bool,
    #[serde(default)]
    pub stale: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
}

/// Top-level `souls` block returned inside `/state.json` for the gear-icon dashboard.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashboardSoulsView {
    pub auto_discover_github_org: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<DashboardSoulEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub orgs: Vec<DashboardSoulEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cached_auto_orgs: Vec<DashboardSoulEntry>,
}

impl ActiveSoulBundle {
    /// Compact serializable summary attached to `LaunchPlan`, `LaunchRecord`, and `SessionView`.
    #[must_use]
    pub fn summary(&self) -> SoulSessionSummary {
        let layers = self
            .layers
            .iter()
            .map(|layer| SoulLayerSummary {
                scope: layer
                    .org
                    .as_deref()
                    .map_or("default".to_string(), |o| format!("org:{o}")),
                org: layer.org.clone(),
                name: layer.soul.name.clone(),
                source: layer.soul.source.clone(),
                soul_path: crate::path_norm::strip_verbatim(&layer.soul.soul_path)
                    .to_string_lossy()
                    .into_owned(),
                auto_discovered: layer.auto_discovered,
                skill_count: layer.soul.skills.len(),
            })
            .collect();
        let skills = self.skills.iter().map(|s| s.slug.clone()).collect();
        SoulSessionSummary { layers, skills }
    }
}

/// Build a strictly read-only snapshot of configured and auto-discovered cached souls.
#[must_use]
pub fn dashboard_snapshot(home: &Path) -> DashboardSoulsView {
    let cfg = config::load_config(home).unwrap_or_default();
    dashboard_snapshot_with_config(home, &cfg)
}

fn dashboard_snapshot_with_config(home: &Path, cfg: &SoulsConfig) -> DashboardSoulsView {
    let mut configured_keys: HashSet<String> = HashSet::new();
    let default = cfg.default.as_ref().map(|binding| {
        configured_keys.insert(config::source_key(&binding.source));
        entry_from_binding(home, "default", None, binding)
    });

    let mut orgs = Vec::with_capacity(cfg.orgs.len());
    for (org, binding) in &cfg.orgs {
        configured_keys.insert(config::source_key(&binding.source));
        orgs.push(entry_from_binding(
            home,
            &format!("org:{org}"),
            Some(org.clone()),
            binding,
        ));
    }

    let cached_auto_orgs = scan_cached_auto_orgs(home, &configured_keys);

    DashboardSoulsView {
        auto_discover_github_org: config::auto_org_effective(cfg),
        default,
        orgs,
        cached_auto_orgs,
    }
}

fn entry_from_binding(
    home: &Path,
    scope: &str,
    org: Option<String>,
    binding: &SoulBinding,
) -> DashboardSoulEntry {
    match cache::resolve_cached_or_local_with_mode(home, binding, false) {
        Some(mat) => DashboardSoulEntry {
            scope: scope.to_string(),
            org,
            name: mat.name,
            source: binding.source.clone(),
            soul_path: Some(
                crate::path_norm::strip_verbatim(&mat.soul_path)
                    .to_string_lossy()
                    .into_owned(),
            ),
            auto_discovered: false,
            stale: mat.stale,
            skills: mat.skills.into_iter().map(|s| s.slug).collect(),
        },
        None => DashboardSoulEntry {
            scope: scope.to_string(),
            org,
            name: fallback_name(&binding.source),
            source: binding.source.clone(),
            soul_path: None,
            auto_discovered: false,
            stale: true,
            skills: Vec::new(),
        },
    }
}

fn scan_cached_auto_orgs(
    home: &Path,
    configured_keys: &HashSet<String>,
) -> Vec<DashboardSoulEntry> {
    let root = cache::cache_root(home);
    let Ok(entries) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten().take(MAX_SCANNED_CACHE_ENTRIES) {
        let key = entry.file_name().to_string_lossy().into_owned();
        if configured_keys.contains(&key) || !config::is_valid_cache_key(&key) {
            continue;
        }
        let Some(meta) = cache::load_meta(home, &key) else {
            continue;
        };
        if let Some(row) = auto_org_entry_from_meta(home, &meta) {
            out.push(row);
        }
    }
    out.sort_by(|a, b| a.scope.cmp(&b.scope));
    out
}

fn auto_org_entry_from_meta(home: &Path, meta: &CachedSoulMeta) -> Option<DashboardSoulEntry> {
    if meta.not_found_at_unix > 0 || meta.current_rev.is_empty() {
        return None;
    }
    let org = extract_github_dotgithub_org(&meta.source)?;
    let soul_path = cache::entry_dir(home, &meta.key)
        .join("revs")
        .join(&meta.current_rev)
        .join("content")
        .join(&meta.soul_relpath);
    if !soul_path.is_file() {
        return None;
    }
    let now = cache::now_unix_secs();
    let stale = now.saturating_sub(meta.fetched_at_unix) >= cache::CACHE_TTL_SECS;
    let name = meta
        .name
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("{org} soul"));
    Some(DashboardSoulEntry {
        scope: format!("org:{org}"),
        org: Some(org),
        name,
        source: meta.source.clone(),
        soul_path: Some(
            crate::path_norm::strip_verbatim(&soul_path)
                .to_string_lossy()
                .into_owned(),
        ),
        auto_discovered: true,
        stale,
        skills: meta.skills.iter().map(|s| s.slug.clone()).collect(),
    })
}

fn extract_github_dotgithub_org(source: &str) -> Option<String> {
    let rest = source.strip_prefix("https://github.com/")?;
    let org = rest.strip_suffix("/.github")?;
    super::remote_org::validate_org_slug(org).ok()
}

fn fallback_name(source: &str) -> String {
    source
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\', ':'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("soul")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::soul::config::SoulKind;
    use kernal_api::platform::fs::TemporaryDirectory;

    #[test]
    fn dashboard_snapshot_lists_explicit_and_cached_auto_orgs_and_skips_negative_cache() {
        let tmp = TemporaryDirectory::new().unwrap();
        let home = tmp.path().join("home");
        let local_soul = tmp.path().join("local-soul");
        fs::create_dir_all(&local_soul).unwrap();
        fs::write(local_soul.join("SOUL.md"), "# Personal\n").unwrap();

        let cfg = SoulsConfig {
            auto_discover_github_org: true,
            default: Some(SoulBinding {
                source: local_soul.to_string_lossy().into_owned(),
                kind: SoulKind::LocalDir,
                git_ref: None,
                updated_at: 1,
            }),
            ..Default::default()
        };
        config::save_config(&home, &cfg).unwrap();

        // Populate one cached auto-discovered GitHub org soul and one negative cache.
        let auto_binding = SoulBinding {
            source: "https://github.com/talos-hq/.github".into(),
            kind: SoulKind::Git,
            git_ref: None,
            updated_at: 0,
        };
        cache::commit_raw_soul_bytes(&home, &auto_binding, b"# Talos Org\n", None).unwrap();
        cache::record_negative_cache(&home, "https://github.com/missing-org/.github");

        let snap = dashboard_snapshot_with_config(&home, &cfg);
        assert!(snap.default.is_some());
        assert_eq!(snap.cached_auto_orgs.len(), 1);
        assert_eq!(snap.cached_auto_orgs[0].org.as_deref(), Some("talos-hq"));
        assert!(snap.cached_auto_orgs[0].auto_discovered);
        assert!(snap.cached_auto_orgs[0].soul_path.is_some());
    }
}
