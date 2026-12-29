//! `clud set-soul`: remote/local `SOUL.md` personas, org-level auto-attach,
//! session-scoped structured skills, and immutable disk + daemon HTTP caching.

pub mod auto_org;
pub mod cache;
pub mod config;
pub mod dashboard;
pub mod remote_org;

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

use crate::args::SetSoulArgs;

pub use cache::{copy_regular_tree, MaterializedSoul, SoulSkill};
pub use config::{SoulBinding, SoulKind, SoulsConfig};
pub use dashboard::{
    dashboard_snapshot, DashboardSoulEntry, DashboardSoulsView, SoulLayerSummary,
    SoulSessionSummary,
};
pub use remote_org::{detect_repo_org, validate_org_slug, RepoOrg};

pub const SOUL_ENV_PATH: &str = "CLUD_SOUL_PATH";
pub const SOUL_ENV_DIR: &str = "CLUD_SOUL_DIR";
pub const SOUL_ENV_SOURCE: &str = "CLUD_SOUL_SOURCE";
pub const SOUL_ENV_ORG: &str = "CLUD_SOUL_ORG";
pub const SOUL_ENV_SKILLS_DIR: &str = "CLUD_SOUL_SKILLS_DIR";
pub const NO_SOUL_ENV: &str = "CLUD_NO_SOUL";

/// Every soul env var stripped before re-applying the resolved soul for a child launch.
pub const SOUL_STRIP_ENV_KEYS: &[&str] = &[
    SOUL_ENV_PATH,
    SOUL_ENV_DIR,
    SOUL_ENV_SOURCE,
    SOUL_ENV_ORG,
    SOUL_ENV_SKILLS_DIR,
];

/// Case-insensitive match against [`SOUL_STRIP_ENV_KEYS`] (handles Windows
/// case-insensitive environment variable names).
#[must_use]
pub fn is_soul_strip_key(key: &str) -> bool {
    SOUL_STRIP_ENV_KEYS
        .iter()
        .any(|k| key.eq_ignore_ascii_case(k))
}

/// Hard ceiling on the injected system-prompt / developer-instructions line
/// so Windows `.cmd` wrappers stay safely under `cmd.exe`'s 8191-char cap.
pub const MAX_DIRECTIVE_CHARS: usize = 400;

/// One active soul layer (either the user's default soul or an org-bound soul).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSoulLayer {
    /// `None` for the user's default soul, `Some(org)` for an org-bound soul.
    pub org: Option<String>,
    /// True when loaded via zero-config GitHub `<org>/.github` auto-discovery.
    pub auto_discovered: bool,
    pub soul: MaterializedSoul,
}

/// The resolved soul bundle for one launch directory (`[default?, org?]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveSoulBundle {
    pub layers: Vec<ActiveSoulLayer>,
    /// Matched repository org, if `cwd` is inside a git repo.
    pub detected_org: Option<String>,
    /// Merged session-scoped Claude `--plugin-dir` when any layer has skills.
    pub claude_plugin_dir: Option<PathBuf>,
    /// Directory containing all deduplicated extra skills (org overrides default).
    pub skills_dir: Option<PathBuf>,
    /// Deduplicated structured skills across active layers.
    pub skills: Vec<SoulSkill>,
}

impl ActiveSoulBundle {
    /// Highest-precedence soul (org soul when present, else default soul).
    #[must_use]
    pub fn primary(&self) -> &ActiveSoulLayer {
        self.layers
            .last()
            .expect("ActiveSoulBundle always has at least one layer")
    }

    /// True if any remote layer's cache TTL has expired.
    #[must_use]
    pub fn has_stale_layer(&self) -> bool {
        self.layers.iter().any(|l| l.soul.stale)
    }

    /// Environment variables exported to the child harness.
    #[must_use]
    pub fn env_vars(&self) -> Vec<(String, String)> {
        let primary = self.primary();
        let mut vars = vec![
            (
                SOUL_ENV_PATH.to_string(),
                plain_str(&primary.soul.soul_path),
            ),
            (SOUL_ENV_DIR.to_string(), plain_str(&primary.soul.soul_dir)),
            (SOUL_ENV_SOURCE.to_string(), primary.soul.source.clone()),
        ];
        if let Some(org) = &primary.org {
            vars.push((SOUL_ENV_ORG.to_string(), org.clone()));
        }
        if let Some(skills_dir) = &self.skills_dir {
            vars.push((SOUL_ENV_SKILLS_DIR.to_string(), plain_str(skills_dir)));
        }
        vars
    }

    /// Single-line directive (strictly `<= MAX_DIRECTIVE_CHARS`) injected into
    /// Claude `--append-system-prompt`, Codex `developer_instructions`, and
    /// Antigravity `.agents/rules/AGENTS.md`.
    #[must_use]
    pub fn directive(&self) -> String {
        let refs: Vec<String> = self
            .layers
            .iter()
            .map(|layer| {
                let path = sanitize_single_line(&plain_str(&layer.soul.soul_path));
                match &layer.org {
                    Some(org) => format!("[org:{org}] {path}"),
                    None => path,
                }
            })
            .collect();
        let mut text = format!(
            "Active soul: read {} at session start and follow its persona, values, and boundaries.",
            refs.join(" + ")
        );
        if !self.skills.is_empty() {
            let preview: Vec<&str> = self
                .skills
                .iter()
                .take(8)
                .map(|s| s.slug.as_str())
                .collect();
            let extra = self.skills.len().saturating_sub(preview.len());
            let dir_hint = self
                .skills_dir
                .as_deref()
                .map(|d| format!(" in {}", sanitize_single_line(&plain_str(d))))
                .unwrap_or_default();
            let more = if extra > 0 {
                format!(" (+{extra} more)")
            } else {
                String::new()
            };
            text.push_str(&format!(
                " Extra soul skills{dir_hint}: {}{more}.",
                preview.join(", ")
            ));
        }
        clamp_single_line(&text, MAX_DIRECTIVE_CHARS)
    }

    /// Format the launch stderr notification line (colored ANSI when `use_color` is true).
    #[must_use]
    pub fn format_notice(&self, use_color: bool) -> String {
        let has_auto = self.layers.iter().any(|l| l.auto_discovered);
        let layer_desc: Vec<String> = self
            .layers
            .iter()
            .map(|layer| {
                let name = sanitize_single_line(&layer.soul.name);
                let path = sanitize_single_line(&plain_str(&layer.soul.soul_path));
                match (&layer.org, layer.auto_discovered, use_color) {
                    (Some(org), true, true) => {
                        format!("\x1b[1m{name}\x1b[0m \x1b[35m[org:{org}, auto]\x1b[0m -> {path}")
                    }
                    (Some(org), true, false) => format!("{name} [org:{org}, auto] -> {path}"),
                    (Some(org), false, true) => {
                        format!("\x1b[1m{name}\x1b[0m \x1b[35m[org:{org}]\x1b[0m -> {path}")
                    }
                    (Some(org), false, false) => format!("{name} [org:{org}] -> {path}"),
                    (None, _, true) => format!("\x1b[1m{name}\x1b[0m -> {path}"),
                    (None, _, false) => format!("{name} -> {path}"),
                }
            })
            .collect();
        let skills_part = if self.skills.is_empty() {
            String::new()
        } else {
            let slugs: Vec<&str> = self
                .skills
                .iter()
                .take(6)
                .map(|s| s.slug.as_str())
                .collect();
            let extra = self.skills.len().saturating_sub(slugs.len());
            let more = if extra > 0 {
                format!(", +{extra} more")
            } else {
                String::new()
            };
            format!(
                " (+{} skills: {}{more})",
                self.skills.len(),
                slugs.join(", ")
            )
        };
        let auto_hint = if has_auto {
            " (disable: clud set-soul --auto-org false)"
        } else {
            ""
        };
        if use_color {
            format!(
                "\x1b[36m[clud] soul active:\x1b[0m {}{skills_part}{auto_hint}",
                layer_desc.join(" | ")
            )
        } else {
            format!(
                "[clud] soul active: {}{skills_part}{auto_hint}",
                layer_desc.join(" | ")
            )
        }
    }

    /// Emit the colored (or `NO_COLOR`/non-TTY plain) info notice to stderr.
    pub fn emit_launch_notice(&self) {
        let no_color = std::env::var_os("NO_COLOR").is_some();
        let use_color = !no_color && std::io::stderr().is_terminal();
        eprintln!("{}", self.format_notice(use_color));
    }
}

/// Resolve active soul(s) for `cwd` strictly from disk/cache (<2 ms, no network).
#[must_use]
pub fn resolve_for_cwd(home: &Path, cwd: &Path) -> Option<ActiveSoulBundle> {
    let cfg = config::load_config(home).ok()?;
    resolve_with_config(home, cwd, &cfg)
}

/// Resolve active soul(s) against an already-loaded [`SoulsConfig`].
#[must_use]
pub fn resolve_with_config(home: &Path, cwd: &Path, cfg: &SoulsConfig) -> Option<ActiveSoulBundle> {
    let detected = detect_repo_org(cwd);
    resolve_with_detected(
        home,
        cfg,
        detected.as_ref(),
        true,
        cfg.auto_discover_github_org,
    )
}

fn resolve_with_detected(
    home: &Path,
    cfg: &SoulsConfig,
    detected: Option<&RepoOrg>,
    write_cache: bool,
    auto_org_enabled: bool,
) -> Option<ActiveSoulBundle> {
    let mut layers: Vec<ActiveSoulLayer> = Vec::new();

    if let Some(default_binding) = &cfg.default {
        if let Some(mat) =
            cache::resolve_cached_or_local_with_mode(home, default_binding, write_cache)
        {
            layers.push(ActiveSoulLayer {
                org: None,
                auto_discovered: false,
                soul: mat,
            });
        }
    }

    if let Some(repo_org) = detected {
        if let Some(org_binding) = cfg.orgs.get(&repo_org.org) {
            if let Some(mat) =
                cache::resolve_cached_or_local_with_mode(home, org_binding, write_cache)
            {
                layers.push(ActiveSoulLayer {
                    org: Some(repo_org.org.clone()),
                    auto_discovered: false,
                    soul: mat,
                });
            }
        } else if auto_org_enabled && repo_org.is_github() {
            if let Ok(auto_src) = config::github_org_default_source(&repo_org.org) {
                let synthetic = SoulBinding {
                    source: auto_src,
                    kind: SoulKind::Git,
                    git_ref: None,
                    updated_at: 0,
                };
                if let Some(mat) =
                    cache::resolve_cached_or_local_with_mode(home, &synthetic, write_cache)
                {
                    layers.push(ActiveSoulLayer {
                        org: Some(repo_org.org.clone()),
                        auto_discovered: true,
                        soul: mat,
                    });
                }
            }
        }
    }

    if layers.is_empty() {
        return None;
    }

    let souls: Vec<MaterializedSoul> = layers.iter().map(|l| l.soul.clone()).collect();
    let (claude_plugin_dir, skills_dir, skills) =
        match cache::ensure_merged_plugin_dir(home, &souls, write_cache) {
            Some((plugin, sdir, merged_skills)) => (Some(plugin), Some(sdir), merged_skills),
            None => (None, None, Vec::new()),
        };

    Some(ActiveSoulBundle {
        layers,
        detected_org: detected.map(|d| d.org.clone()),
        claude_plugin_dir,
        skills_dir,
        skills,
    })
}

/// Host launch resolver: returns `None` under `cfg!(test)` (preserving exact
/// unit-test argv pinning), when `--no-soul` / `CLUD_NO_SOUL=1` is set, or
/// when no soul matches `cwd`. When `dry_run` is `false` and GitHub org
/// auto-discovery applies on a cold cache, runs a bounded synchronous probe so
/// launch #1 immediately loads and announces `<org>/.github/SOUL.md`. When
/// `dry_run` is `true`, performs zero network I/O and zero cache writes.
#[must_use]
pub fn resolve_for_host_launch(
    cwd: Option<&Path>,
    no_soul: bool,
    dry_run: bool,
) -> Option<ActiveSoulBundle> {
    if cfg!(test) || no_soul || no_soul_env_enabled() {
        return None;
    }
    let home = crate::home::user_home()?;
    let target_cwd = cwd
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())?;
    let cfg = config::load_config(&home).ok()?;
    let auto_org = config::auto_org_effective(&cfg);
    let detected = detect_repo_org(&target_cwd);
    let mut bundle = resolve_with_detected(&home, &cfg, detected.as_ref(), !dry_run, auto_org);

    if !dry_run {
        let needs_cold_auto_org = auto_org
            && detected.as_ref().is_some_and(|repo_org| {
                repo_org.is_github()
                    && !cfg.orgs.contains_key(&repo_org.org)
                    && config::github_org_default_source(&repo_org.org)
                        .ok()
                        .is_some_and(|src| cache::needs_auto_org_probe(&home, &src))
            });
        if needs_cold_auto_org {
            if let Some(repo_org) = detected.as_ref() {
                if auto_org::probe_and_cache_github_org(&home, &repo_org.org).is_some() {
                    bundle = resolve_with_detected(&home, &cfg, detected.as_ref(), true, auto_org);
                }
            }
        }
        let needs_refresh = bundle
            .as_ref()
            .is_some_and(ActiveSoulBundle::has_stale_layer);
        if needs_refresh {
            trigger_background_daemon_refresh(&target_cwd);
        }
    }

    bundle
}

#[must_use]
pub fn no_soul_env_enabled() -> bool {
    crate::env::EnvKey::CludNoSoul.flag()
}

fn trigger_background_daemon_refresh(cwd: &Path) {
    let cwd_owned = plain_str(cwd);
    let _ = std::thread::Builder::new()
        .name("clud-soul-refresh".to_string())
        .spawn(move || {
            let Some(dir) = crate::daemon::resolve_board_state_dir(None) else {
                return;
            };
            let Ok(info) = crate::daemon::read_api_info(&dir) else {
                return;
            };
            let Some(endpoint) = info.endpoint() else {
                return;
            };
            let client = crate::daemon::ApiClient::with_timeout(
                endpoint,
                Some(Duration::from_millis(150)),
                Duration::from_millis(400),
            );
            let _ = client.post("/v1/souls/refresh", serde_json::json!({ "cwd": cwd_owned }));
        });
}

fn plain_str(path: &Path) -> String {
    crate::path_norm::strip_verbatim(path)
        .to_string_lossy()
        .into_owned()
}

fn sanitize_single_line(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

fn clamp_single_line(raw: &str, max_chars: usize) -> String {
    let clean = sanitize_single_line(raw);
    if clean.chars().count() <= max_chars {
        return clean;
    }
    let keep = max_chars.saturating_sub(3);
    let prefix: String = clean.chars().take(keep).collect();
    format!("{prefix}...")
}

#[derive(Serialize)]
struct ShowOutput {
    config_path: String,
    auto_discover_github_org: bool,
    default: Option<SoulBinding>,
    orgs: std::collections::BTreeMap<String, SoulBinding>,
    cwd_org: Option<String>,
    active: Vec<ShowActiveLayer>,
    skills: Vec<String>,
}

#[derive(Serialize)]
struct ShowActiveLayer {
    scope: String,
    name: String,
    source: String,
    soul_path: String,
    auto_discovered: bool,
    stale: bool,
    skill_count: usize,
}

/// Entry point for `clud set-soul`.
pub fn run_set_soul(args: &SetSoulArgs) -> i32 {
    let Some(home) = crate::home::user_home() else {
        eprintln!("error: could not resolve user home directory");
        return 1;
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match run_set_soul_at(&home, &cwd, args) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}

pub fn run_set_soul_at(home: &Path, cwd: &Path, args: &SetSoulArgs) -> Result<(), String> {
    let mut cfg = config::load_config(home).map_err(|e| format!("load souls config: {e}"))?;

    if let Some(auto_org) = args.auto_org {
        cfg.auto_discover_github_org = auto_org;
        config::save_config(home, &cfg).map_err(|e| format!("save souls config: {e}"))?;
        if args.json {
            println!(
                "{}",
                serde_json::json!({ "auto_discover_github_org": auto_org })
            );
        } else {
            println!(
                "[clud] GitHub org .github auto-discovery: {}",
                if auto_org { "enabled" } else { "disabled" }
            );
        }
        return Ok(());
    }

    if args.clear {
        return handle_clear(home, &mut cfg, args);
    }

    if args.refresh {
        return handle_refresh(home, &cfg, args);
    }

    if args.show || (args.source.is_none() && args.org.is_none()) {
        return handle_show(home, cwd, &cfg, args.json);
    }

    handle_set(home, cwd, &mut cfg, args)
}

fn handle_clear(home: &Path, cfg: &mut SoulsConfig, args: &SetSoulArgs) -> Result<(), String> {
    let normalized_org = args.org.as_deref().map(validate_org_slug).transpose()?;
    let removed = if let Some(ref org) = normalized_org {
        cfg.orgs.remove(org).is_some()
    } else {
        cfg.default.take().is_some()
    };
    config::save_config(home, cfg).map_err(|e| format!("save souls config: {e}"))?;
    if args.json {
        println!(
            "{}",
            serde_json::json!({ "cleared": removed, "org": normalized_org })
        );
    } else if let Some(ref org) = normalized_org {
        println!(
            "[clud] {}",
            if removed {
                format!("cleared soul binding for org `{org}`")
            } else {
                format!("no soul binding configured for org `{org}`")
            }
        );
    } else {
        println!(
            "[clud] {}",
            if removed {
                "cleared default soul"
            } else {
                "no default soul configured"
            }
        );
    }
    Ok(())
}

fn handle_refresh(home: &Path, cfg: &SoulsConfig, args: &SetSoulArgs) -> Result<(), String> {
    let mut targets: Vec<(String, SoulBinding)> = Vec::new();
    if let Some(raw_org) = &args.org {
        let org = validate_org_slug(raw_org)?;
        let binding = cfg
            .orgs
            .get(&org)
            .cloned()
            .ok_or_else(|| format!("no soul configured for org `{org}`"))?;
        targets.push((format!("org:{org}"), binding));
    } else {
        if let Some(default) = &cfg.default {
            targets.push(("default".to_string(), default.clone()));
        }
        for (org, binding) in &cfg.orgs {
            targets.push((format!("org:{org}"), binding.clone()));
        }
    }
    if targets.is_empty() {
        return Err("no souls configured; run `clud set-soul <url-or-path>` first".to_string());
    }
    let mut refreshed = Vec::new();
    for (scope, binding) in targets {
        let mat = cache::fetch_and_cache(home, &binding, true)?;
        refreshed.push(serde_json::json!({
            "scope": scope,
            "name": mat.name,
            "source": mat.source,
            "soul_path": plain_str(&mat.soul_path),
            "skills": mat.skills.iter().map(|s| s.slug.as_str()).collect::<Vec<_>>(),
        }));
    }
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "refreshed": refreshed }))
                .unwrap_or_else(|_| "{}".to_string())
        );
    } else {
        for row in &refreshed {
            println!(
                "[clud] refreshed {} ({}) -> {}",
                row["scope"].as_str().unwrap_or(""),
                row["name"].as_str().unwrap_or(""),
                row["soul_path"].as_str().unwrap_or("")
            );
        }
    }
    Ok(())
}

fn handle_set(
    home: &Path,
    cwd: &Path,
    cfg: &mut SoulsConfig,
    args: &SetSoulArgs,
) -> Result<(), String> {
    let org_slug = match &args.org {
        Some(raw) => Some(validate_org_slug(raw)?),
        None => None,
    };
    let raw_source = match (&args.source, &org_slug) {
        (Some(src), _) => src.clone(),
        (None, Some(org)) => config::github_org_default_source(org)?,
        (None, None) => unreachable!("handled by show branch"),
    };
    let (canonical_source, kind) = config::validate_and_classify_source(&raw_source, cwd)?;
    let binding = SoulBinding {
        source: canonical_source,
        kind,
        git_ref: args.git_ref.clone(),
        updated_at: cache::now_unix_secs(),
    };
    let mat = cache::fetch_and_cache(home, &binding, true)?;
    if let Some(ref org) = org_slug {
        cfg.orgs.insert(org.clone(), binding.clone());
    } else {
        cfg.default = Some(binding.clone());
    }
    config::save_config(home, cfg).map_err(|e| format!("save souls config: {e}"))?;

    let skill_slugs: Vec<&str> = mat.skills.iter().map(|s| s.slug.as_str()).collect();
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "scope": org_slug.as_deref().map_or("default".to_string(), |o| format!("org:{o}")),
                "source": mat.source,
                "kind": binding.kind,
                "name": mat.name,
                "soul_path": plain_str(&mat.soul_path),
                "skills": skill_slugs,
            }))
            .unwrap_or_else(|_| "{}".to_string())
        );
    } else {
        let scope = org_slug
            .as_deref()
            .map_or("default soul".to_string(), |o| format!("org `{o}` soul"));
        let skills_note = if skill_slugs.is_empty() {
            String::new()
        } else {
            format!(
                " (+{} skills: {})",
                skill_slugs.len(),
                skill_slugs.join(", ")
            )
        };
        println!(
            "[clud] set {scope}: {} ({}) -> {}{skills_note}",
            mat.name,
            mat.source,
            plain_str(&mat.soul_path)
        );
    }
    Ok(())
}

fn handle_show(home: &Path, cwd: &Path, cfg: &SoulsConfig, as_json: bool) -> Result<(), String> {
    let bundle = resolve_with_config(home, cwd, cfg);
    let cwd_org = detect_repo_org(cwd).map(|o| o.org);
    let active: Vec<ShowActiveLayer> = bundle
        .as_ref()
        .map(|b| {
            b.layers
                .iter()
                .map(|l| ShowActiveLayer {
                    scope: l
                        .org
                        .as_deref()
                        .map_or("default".to_string(), |o| format!("org:{o}")),
                    name: l.soul.name.clone(),
                    source: l.soul.source.clone(),
                    soul_path: plain_str(&l.soul.soul_path),
                    auto_discovered: l.auto_discovered,
                    stale: l.soul.stale,
                    skill_count: l.soul.skills.len(),
                })
                .collect()
        })
        .unwrap_or_default();
    let skills: Vec<String> = bundle
        .as_ref()
        .map(|b| b.skills.iter().map(|s| s.slug.clone()).collect())
        .unwrap_or_default();

    let out = ShowOutput {
        config_path: plain_str(&config::config_path(home)),
        auto_discover_github_org: config::auto_org_effective(cfg),
        default: cfg.default.clone(),
        orgs: cfg.orgs.clone(),
        cwd_org,
        active,
        skills,
    };
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| "{}".to_string())
        );
        return Ok(());
    }
    if out.default.is_none() && out.orgs.is_empty() && out.active.is_empty() {
        println!("[clud] no soul configured. Set one with `clud set-soul <url-or-path>` or `clud set-soul --org <github-org>`.");
        return Ok(());
    }
    if let Some(def) = &out.default {
        println!("default: {}", def.source);
    }
    for (org, binding) in &out.orgs {
        println!("org:{org}: {}", binding.source);
    }
    if let Some(org) = &out.cwd_org {
        println!("cwd org: {org}");
    }
    if !out.active.is_empty() {
        for layer in &out.active {
            let auto_tag = if layer.auto_discovered { ", auto" } else { "" };
            println!(
                "active [{}{auto_tag}]: {} -> {} ({} skills{})",
                layer.scope,
                layer.name,
                layer.soul_path,
                layer.skill_count,
                if layer.stale { ", stale" } else { "" }
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;
    use std::fs;

    fn write_soul_repo(dir: &Path, name: &str, skills: &[(&str, &str)]) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("SOUL.md"), format!("# {name}\nBe direct.\n")).unwrap();
        fs::write(
            dir.join("soul.json"),
            serde_json::json!({ "name": name }).to_string(),
        )
        .unwrap();
        for (slug, desc) in skills {
            let sdir = dir.join("skills").join(slug); // skill-source-lint: allow (unit test fixture)
            fs::create_dir_all(&sdir).unwrap();
            fs::write(
                sdir.join("SKILL.md"),
                format!("---\nname: {slug}\ndescription: {desc}\n---\n# {slug}\n"),
            )
            .unwrap();
        }
    }

    #[test]
    fn org_soul_layers_over_default_and_overrides_same_named_skill() {
        let tmp = TemporaryDirectory::new().unwrap();
        let home = tmp.path().join("home");
        let default_dir = tmp.path().join("default-soul");
        let org_dir = tmp.path().join("org-soul");
        let work_repo = tmp.path().join("work-repo");

        write_soul_repo(
            &default_dir,
            "Personal Soul",
            &[
                ("shared-skill", "personal version"),
                ("personal-only", "only personal"),
            ],
        );
        write_soul_repo(
            &org_dir,
            "Talos Org Soul",
            &[("shared-skill", "org version"), ("org-only", "only org")],
        );
        fs::create_dir_all(work_repo.join(".git")).unwrap();
        fs::write(
            work_repo.join(".git").join("config"),
            "[remote \"origin\"]\n\turl = https://github.com/talos-hq/demo.git\n",
        )
        .unwrap();

        let mut cfg = SoulsConfig {
            default: Some(SoulBinding {
                source: default_dir.to_string_lossy().into_owned(),
                kind: SoulKind::LocalDir,
                git_ref: None,
                updated_at: 1,
            }),
            ..Default::default()
        };
        cfg.orgs.insert(
            "talos-hq".into(),
            SoulBinding {
                source: org_dir.to_string_lossy().into_owned(),
                kind: SoulKind::LocalDir,
                git_ref: None,
                updated_at: 2,
            },
        );

        let bundle = resolve_with_config(&home, &work_repo, &cfg).unwrap();
        assert_eq!(bundle.layers.len(), 2);
        assert_eq!(bundle.primary().org.as_deref(), Some("talos-hq"));
        let by_slug: std::collections::BTreeMap<_, _> = bundle
            .skills
            .iter()
            .map(|s| (s.slug.as_str(), s.description.as_str()))
            .collect();
        assert_eq!(by_slug["shared-skill"], "org version");
        assert_eq!(by_slug["personal-only"], "only personal");
        assert_eq!(by_slug["org-only"], "only org");

        let directive = bundle.directive();
        assert!(directive.chars().count() <= MAX_DIRECTIVE_CHARS);
        assert!(!directive.contains('\n'));
        assert!(directive.contains("[org:talos-hq]"));

        let colored = bundle.format_notice(true);
        assert!(colored.contains("\x1b[36m[clud] soul active:\x1b[0m"));
        assert!(colored.contains("\x1b[35m[org:talos-hq]\x1b[0m"));
        let plain = bundle.format_notice(false);
        assert!(!plain.contains('\x1b'));
        assert!(plain.contains("[org:talos-hq]"));
    }

    #[test]
    fn auto_discovered_org_layer_is_tagged_in_notice_and_summary() {
        let tmp = TemporaryDirectory::new().unwrap();
        let home = tmp.path().join("home");
        let work_repo = tmp.path().join("work-repo");
        fs::create_dir_all(work_repo.join(".git")).unwrap();
        fs::write(
            work_repo.join(".git").join("config"),
            "[remote \"origin\"]\n\turl = https://github.com/forge-ci/soldr.git\n",
        )
        .unwrap();

        let auto_binding = SoulBinding {
            source: "https://github.com/forge-ci/.github".into(),
            kind: SoulKind::Git,
            git_ref: None,
            updated_at: 0,
        };
        cache::commit_raw_soul_bytes(&home, &auto_binding, b"# Forge CI Soul\n", None).unwrap();

        let cfg = SoulsConfig::default();
        let bundle = resolve_with_config(&home, &work_repo, &cfg).unwrap();
        assert_eq!(bundle.layers.len(), 1);
        assert!(bundle.layers[0].auto_discovered);
        let notice = bundle.format_notice(false);
        assert!(notice.contains("[org:forge-ci, auto]"), "{notice}");
        assert!(
            notice.contains("clud set-soul --auto-org false"),
            "{notice}"
        );
        let summary = bundle.summary();
        assert_eq!(summary.layers.len(), 1);
        assert!(summary.layers[0].auto_discovered);
        assert!(summary.toast_label().contains("[org:forge-ci, auto]"));
    }

    #[test]
    fn no_soul_env_recognizes_on_and_rejects_off() {
        let _guard = crate::test_env::home_lock();
        let prev = crate::env::EnvKey::CludNoSoul.get_os();
        crate::env::EnvKey::CludNoSoul.set_var("on");
        assert!(no_soul_env_enabled());
        crate::env::EnvKey::CludNoSoul.set_var("0");
        assert!(!no_soul_env_enabled());
        crate::env::EnvKey::CludNoSoul.set_var("false");
        assert!(!no_soul_env_enabled());
        match prev {
            Some(v) => crate::env::EnvKey::CludNoSoul.set_var(v),
            None => crate::env::EnvKey::CludNoSoul.remove_var(),
        }
    }
}
