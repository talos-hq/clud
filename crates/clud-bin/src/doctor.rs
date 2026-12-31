//! `clud doctor` (#1954): report hook and alias health that a launch cannot
//! see. Every alias in clud's own alias dirs must be the running build and
//! present, no retired alias may remain, and the first `clud-cmd-scan` on
//! PATH must be this build too. Files in those dirs that are not clud
//! aliases are listed, never deleted. Matcher coverage is computed from the
//! hook configs actually on disk, beside the fragment a clud launch passes,
//! so the compiled list is never mistaken for proof of delivery.

use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::{json, Value};

use crate::clud_hooks_compile::GUARDED_TOOLS;
use crate::hook_handshake::fingerprint;

/// One problem `clud doctor` reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// An alias whose build differs from the running `clud`.
    Stale { path: PathBuf, found: String },
    /// A retired alias name still on disk.
    Retired { path: PathBuf },
    /// An alias missing from a dir clud has populated.
    Missing { path: PathBuf },
    /// The first `clud-cmd-scan` on PATH is another build.
    ForeignScanner { path: PathBuf, found: String },
    /// The first `clud-cmd-scan` on PATH resolves to a script, which hands
    /// `clud` no alias name: every hook then runs as plain `clud`.
    ScriptScanner { path: PathBuf },
    /// This session runs another build's aliases than the running `clud`.
    SessionMismatch { path: PathBuf, active: PathBuf },
    /// The live daemon runs a different `clud` version than this CLI (#2981).
    DaemonVersionMismatch {
        path: PathBuf,
        pid: u32,
        running: String,
        cli: String,
    },
}

/// A [`Finding`]'s name in `clud doctor --json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum FindingKind {
    Stale,
    Retired,
    Missing,
    ForeignScanner,
    ScriptScanner,
    SessionMismatch,
    DaemonVersionMismatch,
}

impl Finding {
    /// The file the finding is about.
    pub fn path(&self) -> &Path {
        match self {
            Self::Stale { path, .. } | Self::Retired { path } | Self::Missing { path } => path,
            Self::ForeignScanner { path, .. }
            | Self::ScriptScanner { path }
            | Self::SessionMismatch { path, .. }
            | Self::DaemonVersionMismatch { path, .. } => path,
        }
    }

    fn kind(&self) -> FindingKind {
        match self {
            Self::Stale { .. } => FindingKind::Stale,
            Self::Retired { .. } => FindingKind::Retired,
            Self::Missing { .. } => FindingKind::Missing,
            Self::ForeignScanner { .. } => FindingKind::ForeignScanner,
            Self::ScriptScanner { .. } => FindingKind::ScriptScanner,
            Self::SessionMismatch { .. } => FindingKind::SessionMismatch,
            Self::DaemonVersionMismatch { .. } => FindingKind::DaemonVersionMismatch,
        }
    }
}

impl std::fmt::Display for Finding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let path = self.path().display();
        match self {
            Self::Stale { found, .. } => {
                let note = format!("build {found}");
                write!(f, "stale alias {path} ({note})")
            }
            Self::Retired { .. } => {
                let note = "remains";
                write!(f, "retired alias {path} {note}")
            }
            Self::Missing { .. } => write!(f, "alias {path} is missing"),
            Self::SessionMismatch { active, .. } => write!(
                f,
                "this session runs aliases from {path}, not {}; restart it to use this build",
                active.display()
            ),
            Self::DaemonVersionMismatch {
                pid, running, cli, ..
            } => {
                if crate::daemon::compare_daemon_versions(running, cli)
                    == Some(std::cmp::Ordering::Greater)
                {
                    write!(
                        f,
                        "running daemon pid {pid} is version {running}, newer than this clud \
                         {cli} ({path}); upgrade this clud (`uv tool upgrade clud`) or point \
                         callers at the newer binary (do not restart the daemon from an older clud)"
                    )
                } else {
                    write!(
                        f,
                        "running daemon pid {pid} is version {running}, differs from this clud \
                         {cli} ({path}); run `clud daemon restart` or start a new session to align \
                         them"
                    )
                }
            }
            Self::ScriptScanner { .. } => write!(
                f,
                "first clud-cmd-scan on PATH, {path}, resolves to a script that loses the alias \
                 name, so hooks run as plain clud; point it at the clud binary"
            ),
            Self::ForeignScanner { found, .. } => {
                let note = "hooks relay to the launcher";
                write!(
                    f,
                    "first clud-cmd-scan on PATH is {path} (build {found}); {note}"
                )
            }
        }
    }
}

/// What one alias dir holds against the names clud installs there.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DirReport {
    pub findings: Vec<Finding>,
    /// Entries that are neither a current nor a retired alias. Reported only:
    /// clud does not own them, so it never deletes them.
    pub unknown: Vec<PathBuf>,
    /// Mismatched scanner calls recorded in the retained hook logs.
    pub relayed_invocations: u64,
}

/// Count structured skew events in the hook's current log and single backup.
/// Retention is bounded by the hook logger; this is not a lifetime/session total.
fn hook_skew_count(home: Option<&Path>) -> u64 {
    use std::io::BufRead;

    let Some(home) = home else { return 0 };
    let log = home.join(crate::block_bad_cmd::LOG_REL_PATH);
    [log.clone(), log.with_extension("log.1")]
        .into_iter()
        .filter_map(|path| std::fs::File::open(path).ok())
        .flat_map(|file| std::io::BufReader::new(file).lines().map_while(Result::ok))
        .filter_map(|line| {
            // The logger prefixes each JSON event with a timestamp and PID.
            let start = line.find('{')?;
            serde_json::from_str::<Value>(&line[start..]).ok()
        })
        .filter(|event| event["event"] == "HOOK-SKEW")
        .count() as u64
}

/// Check the on-disk `files` and `retired` names in `dir` against the
/// running build `own`. With `owned`, the dir is clud's alone: a missing
/// alias is a finding and other entries are listed as unknown.
pub fn inspect_dir(
    dir: &Path,
    files: &[String],
    retired: &[String],
    own: &str,
    owned: bool,
) -> DirReport {
    let mut report = DirReport::default();
    let populated = owned && dir.is_dir();
    for file in files {
        let path = dir.join(file);
        match fingerprint(&path) {
            Some(found) if found != own => report.findings.push(Finding::Stale { path, found }),
            Some(_) => {}
            None if populated && std::fs::symlink_metadata(&path).is_err() => {
                report.findings.push(Finding::Missing { path });
            }
            None => {}
        }
    }
    for file in retired {
        let path = dir.join(file);
        if std::fs::symlink_metadata(&path).is_ok() {
            report.findings.push(Finding::Retired { path });
        }
    }
    if populated {
        report.unknown = unknown_entries(dir, files, retired);
    }
    report
}

/// Entries of `dir` that clud did not put there. A dot-file is an
/// installer's staging copy (`.<name>.<pid>.<n>.tmp`), possibly another
/// process's in flight, so it is not listed.
fn unknown_entries(dir: &Path, files: &[String], retired: &[String]) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut unknown: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            !name.starts_with('.') && !files.contains(&name) && !retired.contains(&name)
        })
        .map(|entry| entry.path())
        .collect();
    unknown.sort();
    unknown
}

fn file_names(names: &[&str]) -> Vec<String> {
    names
        .iter()
        .map(|name| crate::shim_registry::file_name(name))
        .collect()
}

/// Every finding for this machine.
pub fn inspect(exe: &Path, own: &str, home: Option<&Path>, path_env: &str) -> DirReport {
    use crate::shim_registry::{file_names_in, ShimDir};
    let scanners = file_names(&[
        crate::multicall::CMD_SCAN,
        crate::multicall::LEGACY_CMD_SCAN,
    ]);
    let retired = file_names(crate::shim_install::RETIRED_ALIASES);
    let mut report = DirReport::default();
    let mut add = |part: DirReport| {
        report.findings.extend(part.findings);
        report.unknown.extend(part.unknown);
    };
    if let Some(home) = home {
        if let Ok(build) = crate::version_dir::locate(home, exe) {
            let dirs = [
                (build.interpreter(), file_names_in(ShimDir::Interpreter)),
                (build.session(), file_names_in(ShimDir::Session)),
                (build.helper(), scanners.clone()),
            ];
            for (dir, files) in dirs {
                add(inspect_dir(&dir, &files, &retired, own, true));
            }
        }
        // Older sessions may still run these, so only a retired name counts.
        for dir in legacy_alias_dirs(home) {
            add(inspect_dir(&dir, &[], &retired, own, false));
        }
    }
    if let Some(beside) = exe.parent() {
        // A bin dir shared with real programs: never missing, never unknown.
        let mut files = scanners;
        files.push(crate::shim_registry::file_name(crate::multicall::SHIM));
        add(inspect_dir(beside, &files, &[], own, false));
    }
    let scanner = crate::shim_registry::file_name(crate::multicall::CMD_SCAN);
    if let Some(first) = crate::shim_resolve::which(&scanner, path_env) {
        if resolves_to_script(&first) {
            report.findings.retain(|finding| finding.path() != first);
            report.findings.push(Finding::ScriptScanner { path: first });
        } else if let Some(found) = fingerprint(&first).filter(|found| found != own) {
            if !report.findings.iter().any(|f| f.path() == first) {
                report
                    .findings
                    .push(Finding::ForeignScanner { path: first, found });
            }
        }
    }
    report.relayed_invocations = hook_skew_count(home);
    report
}

/// Whether `path`, through any symlinks, starts with a `#!` line.
fn resolves_to_script(path: &Path) -> bool {
    use std::io::Read;
    let mut magic = [0u8; 2];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut magic))
        .is_ok()
        && &magic == b"#!"
}

/// The tool names a hook harness may report for a guarded tool besides its
/// own: Codex reaches `apply_patch` through `Edit`/`Write`, `spawn_agent`
/// through `Agent`, and its shells through `Bash`.
fn matcher_aliases(tool: &str) -> &'static [&'static str] {
    match tool {
        "apply_patch" => &["Edit", "Write"],
        "spawn_agent" => &["Agent"],
        "exec_command" | "shell_command" | "run_command" => &["Bash"],
        _ => &[],
    }
}

/// Whether a PreToolUse `matcher` reaches `tool`: empty or `*` reaches every
/// tool, anything else is an anchored regex over the name or an alias.
pub fn matcher_reaches(matcher: &str, tool: &str) -> bool {
    if matcher.is_empty() || matcher == "*" {
        return true;
    }
    let Ok(regex) = Regex::new(&format!("^(?:{matcher})$")) else {
        return false;
    };
    regex.is_match(tool) || matcher_aliases(tool).iter().any(|a| regex.is_match(a))
}

/// Whether a hook command runs clud's scanner.
fn runs_scanner(command: &str) -> bool {
    ["clud-cmd-scan", "clud-block-bad-cmd", "__cmd-scan"]
        .iter()
        .any(|name| command.contains(name))
}

/// The PreToolUse matchers in a hook document whose entry runs the scanner.
/// Supports both Claude/Codex (`{"hooks": {"PreToolUse": [...]}}`) and
/// Antigravity's named-hook schema (`{"clud-cmd-scan": {"PreToolUse": [...]}}`).
pub fn scanner_matchers(document: &Value) -> Vec<String> {
    let mut matchers = Vec::new();
    if let Some(entries) = document["hooks"]["PreToolUse"].as_array() {
        collect_scanner_matchers(entries, &mut matchers);
    }
    if let Some(root) = document.as_object() {
        for (name, spec) in root {
            if name == "hooks" {
                continue;
            }
            let Some(spec) = spec.as_object() else {
                continue;
            };
            if spec.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            if let Some(entries) = spec.get("PreToolUse").and_then(Value::as_array) {
                collect_scanner_matchers(entries, &mut matchers);
            }
        }
    }
    matchers
}

fn collect_scanner_matchers(entries: &[Value], out: &mut Vec<String>) {
    for entry in entries {
        let has_scanner = entry["hooks"].as_array().is_some_and(|hooks| {
            hooks
                .iter()
                .any(|hook| hook["command"].as_str().is_some_and(runs_scanner))
        });
        if has_scanner {
            out.push(entry["matcher"].as_str().unwrap_or_default().to_string());
        }
    }
}

/// Guarded tools none of `matchers` reaches.
pub fn uncovered(matchers: &[String]) -> Vec<&'static str> {
    GUARDED_TOOLS
        .iter()
        .copied()
        .filter(|tool| !matchers.iter().any(|m| matcher_reaches(m, tool)))
        .collect()
}

/// One hook config's scanner coverage.
#[derive(Debug, PartialEq, Eq)]
pub struct Coverage {
    pub source: String,
    pub matchers: Vec<String>,
    pub uncovered: Vec<&'static str>,
}

fn coverage(source: String, matchers: Vec<String>) -> Coverage {
    let uncovered = uncovered(&matchers);
    Coverage {
        source,
        matchers,
        uncovered,
    }
}

/// Scanner coverage of the launch fragment and of every hook config on
/// disk that registers the scanner. A config without a scanner entry is
/// left out: it neither adds nor removes coverage.
pub fn coverage_report(home: Option<&Path>, repo: Option<&Path>) -> Vec<Coverage> {
    let fragment = crate::clud_hooks_compile::deletion_safety_fragment();
    let mut report = vec![coverage(
        "clud launch --settings fragment".to_string(),
        scanner_matchers(&fragment),
    )];
    let mut files = Vec::new();
    if let Some(home) = home {
        files.push(home.join(".gemini/config/hooks.json"));
    }
    for root in [home, repo].into_iter().flatten() {
        files.push(root.join(".claude/settings.json"));
        files.push(root.join(".codex/hooks.json"));
        files.push(root.join(".agents/hooks.json"));
    }
    for file in files {
        let Some(document) = std::fs::read_to_string(&file)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        else {
            continue;
        };
        let matchers = scanner_matchers(&document);
        if !matchers.is_empty() {
            report.push(coverage(file.display().to_string(), matchers));
        }
    }
    report
}

/// MCP connector readiness for Antigravity (`agy`) sessions.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AntigravityMcpHealth {
    pub bridge_available: bool,
    pub bridge_notice: Option<String>,
    pub user_config: Option<PathBuf>,
    pub workspace_config: Option<PathBuf>,
}

/// Antigravity CLI (`agy`) installation, version, and MCP health reported by
/// top-level `clud doctor` (#3052).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AntigravityReport {
    pub installed: bool,
    pub executable: Option<PathBuf>,
    pub version: Option<String>,
    pub mcp: AntigravityMcpHealth,
}

/// Pure constructor for [`AntigravityReport`] so tests can verify both
/// installed and missing states without spawning `agy`.
pub fn inspect_antigravity_with(
    executable: Option<PathBuf>,
    version: Option<String>,
    home: Option<&Path>,
    repo: Option<&Path>,
    bridge_notice: Option<String>,
) -> AntigravityReport {
    let installed = executable.is_some();
    let user_config = home
        .map(|dir| dir.join(".gemini/config/mcp_config.json"))
        .filter(|path| path.is_file());
    let workspace_config = repo
        .map(|dir| dir.join(".agents/mcp_config.json"))
        .filter(|path| path.is_file());
    AntigravityReport {
        installed,
        executable,
        version: installed.then_some(version).flatten(),
        mcp: AntigravityMcpHealth {
            bridge_available: bridge_notice.is_none(),
            bridge_notice,
            user_config,
            workspace_config,
        },
    }
}

/// Inspect `agy` installation, version, and MCP bridge/config health on this machine.
pub fn inspect_antigravity(home: Option<&Path>, repo: Option<&Path>) -> AntigravityReport {
    let executable = crate::antigravity_cli::locate_installed();
    let version = executable
        .as_deref()
        .and_then(crate::antigravity_cli::probe_version);
    let bridge_notice = crate::antigravity_cli::mcp::host_bridge_missing_notice();
    inspect_antigravity_with(executable, version, home, repo, bridge_notice)
}

fn json_report(
    own: &str,
    exe: &Path,
    active: Option<&Path>,
    aliases: &DirReport,
    coverage: &[Coverage],
    antigravity: &AntigravityReport,
) -> Value {
    json!({
        "exe": exe.display().to_string(),
        "build": own,
        "version_dir": active.map(|dir| dir.display().to_string()),
        "guarded_tools": GUARDED_TOOLS,
        "hook_skew": {
            "relayed_invocations": aliases.relayed_invocations,
            "scope": "retained hook logs (current + .1)",
        },
        "findings": aliases.findings.iter().map(|f| json!({
            "kind": f.kind(),
            "path": f.path().display().to_string(),
            "message": f.to_string(),
        })).collect::<Vec<_>>(),
        "unknown": aliases.unknown.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        "coverage": coverage.iter().map(|c| json!({
            "source": c.source,
            "matchers": c.matchers,
            "uncovered": c.uncovered,
        })).collect::<Vec<_>>(),
        "antigravity": {
            "installed": antigravity.installed,
            "executable": antigravity.executable.as_ref().map(|p| p.display().to_string()),
            "version": antigravity.version,
            "mcp": {
                "bridge_available": antigravity.mcp.bridge_available,
                "bridge_notice": antigravity.mcp.bridge_notice,
                "user_config": antigravity.mcp.user_config.as_ref().map(|p| p.display().to_string()),
                "workspace_config": antigravity.mcp.workspace_config.as_ref().map(|p| p.display().to_string()),
            },
        },
    })
}

fn format_antigravity_lines(antigravity: &AntigravityReport) -> Vec<String> {
    let mut lines = Vec::new();
    match &antigravity.executable {
        Some(path) => {
            let version = antigravity
                .version
                .as_deref()
                .unwrap_or("version unavailable");
            lines.push(format!("antigravity: {} ({version})", path.display()));
            match &antigravity.mcp.bridge_notice {
                None => lines.push("antigravity mcp: clud bridge ready".to_string()),
                Some(notice) => lines.push(format!("antigravity mcp: {notice}")),
            }
            if let Some(config) = &antigravity.mcp.user_config {
                lines.push(format!("antigravity mcp user config: {}", config.display()));
            }
            if let Some(config) = &antigravity.mcp.workspace_config {
                lines.push(format!(
                    "antigravity mcp workspace config: {}",
                    config.display()
                ));
            }
        }
        None => {
            lines.push("antigravity: not installed (run `clud --antigravity install`)".to_string());
        }
    }
    lines
}

fn print_report(
    own: &str,
    exe: &Path,
    active: Option<&Path>,
    aliases: &DirReport,
    coverage: &[Coverage],
    antigravity: &AntigravityReport,
) {
    println!("clud {} (build {own})", exe.display());
    println!(
        "HOOK-SKEW: {} relayed/mismatched scanner invocations in retained hook logs (current + .1)",
        aliases.relayed_invocations
    );
    if let Some(active) = active {
        println!("version dir: {}", active.display());
    }
    for entry in coverage {
        let gaps = if entry.uncovered.is_empty() {
            "every guarded tool".to_string()
        } else {
            format!("misses {}", entry.uncovered.join(", "))
        };
        println!("hook coverage: {}: {gaps}", entry.source);
    }
    for line in format_antigravity_lines(antigravity) {
        println!("{line}");
    }
    for path in &aliases.unknown {
        println!(
            "note: {} is not a clud alias; left in place",
            path.display()
        );
    }
    if aliases.findings.is_empty() {
        println!("aliases: all current");
        return;
    }
    for finding in &aliases.findings {
        println!("problem: {finding}");
    }
    println!("a normal `clud` launch refreshes clud's own aliases and removes retired ones");
}

/// The shared alias dirs from before DD-203.
fn legacy_alias_dirs(home: &Path) -> [PathBuf; 3] {
    [
        home.join(crate::shim_registry::INTERPRETER_SUBDIR),
        home.join(crate::shim_registry::SESSION_SUBDIR),
        home.join(".clud/state/helper-bin"),
    ]
}

/// The dirs under `home` that hold only clud's aliases: this build's and the
/// legacy ones.
fn owned_alias_dirs(home: &Path, exe: &Path) -> Vec<PathBuf> {
    let mut dirs = legacy_alias_dirs(home).to_vec();
    if let Ok(build) = crate::version_dir::locate(home, exe) {
        dirs.extend([build.interpreter(), build.session(), build.helper()]);
    }
    dirs
}

/// `clud doctor --fix`: replace each stale or missing alias with the running
/// `exe`. A foreign scanner is replaced only inside one of clud's own alias
/// dirs; anywhere else it belongs to the user and is left alone. Retired
/// aliases are left to the launch, which already removes them. Returns one
/// line per action.
pub fn repair(exe: &Path, report: &DirReport, home: Option<&Path>) -> Vec<String> {
    let owned = home
        .map(|home| owned_alias_dirs(home, exe))
        .unwrap_or_default();
    // Link the pinned image when there is one, so a symlink stays on this build.
    let source = home
        .and_then(|home| crate::version_dir::locate(home, exe).ok())
        .map(|build| build.image())
        .filter(|image| image.is_file())
        .unwrap_or_else(|| exe.to_path_buf());
    let in_owned_dir = |path: &Path| {
        path.parent()
            .is_some_and(|dir| owned.iter().any(|own| same_dir(dir, own)))
    };
    let mut actions = Vec::new();
    for finding in &report.findings {
        let path = finding.path();
        let replace = match finding {
            Finding::Stale { .. } | Finding::Missing { .. } => true,
            Finding::ForeignScanner { .. } | Finding::ScriptScanner { .. } => in_owned_dir(path),
            Finding::Retired { .. }
            | Finding::SessionMismatch { .. }
            | Finding::DaemonVersionMismatch { .. } => continue,
        };
        if !replace {
            actions.push(format!(
                "left alone: {} is not in a clud alias dir; remove it or reorder PATH yourself",
                path.display()
            ));
            continue;
        }
        actions.push(match crate::alias_link::install_alias(&source, path) {
            Ok(_) => format!("fixed: {} now runs {}", path.display(), exe.display()),
            Err(error) => format!("could not fix {}: {error}", path.display()),
        });
    }
    actions
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The finding when the session's alias dir (`CLUD_RM_SHIM_DIR`) is not the
/// running build's. Reported, never repaired: a session stays on its build.
pub fn session_mismatch(session: Option<&Path>, active: &Path) -> Option<Finding> {
    let session = session?;
    if same_dir(session, active) {
        return None;
    }
    Some(Finding::SessionMismatch {
        path: session.to_path_buf(),
        active: active.to_path_buf(),
    })
}

/// The finding when a live daemon runs a different `clud` version than this
/// binary (#2981). Reported, never restarted/downgraded by `--fix`.
pub fn daemon_version_mismatch(state_dir: &Path, cli_version: &str) -> Option<Finding> {
    let live = crate::daemon::live_daemon_version(state_dir)?;
    let running = live.version.unwrap_or_else(|| "<unknown>".to_string());
    if running == cli_version {
        return None;
    }
    Some(Finding::DaemonVersionMismatch {
        path: live.info_path,
        pid: live.pid,
        running,
        cli: cli_version.to_string(),
    })
}

/// Discovery is read-only: do not create a target merely to diagnose it.
fn asset_warnings(home: &Path) -> Vec<String> {
    let targets = crate::skills::active_targets(home);
    if targets.is_empty() {
        return vec![
            "No harness directory found for bundled skills; run clud setup or launch a harness"
                .into(),
        ];
    }
    let mut warnings = Vec::new();
    for spec in targets {
        let root = spec.skills_dir(home);
        let mut missing: Vec<_> = crate::skills::supported_skills(spec)
            .into_iter()
            .filter(|skill| {
                !root
                    .join(skill.name)
                    .join("SKILL.md")
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.len() > 0)
            })
            .map(|skill| skill.name)
            .collect();
        if spec.installs_claude_files {
            let config = home.join(spec.skills_parent_rel);
            missing.extend(
                crate::claude_files::BUNDLED_CLAUDE_FILES
                    .iter()
                    .filter(|file| !config.join(file.rel_path).is_file())
                    .map(|file| file.rel_path),
            );
        }
        if !missing.is_empty() {
            warnings.push(format!(
                "{}: missing bundled skills or companion files: {}; run clud install-assets",
                spec.display_name,
                missing.join(", ")
            ));
        }
    }
    warnings
}

/// `clud doctor`: print the report; exit 1 when an alias is wrong. With
/// `fix`, repair first and report what remains.
pub fn run(as_json: bool, fix: bool, state_dir: Option<&Path>) -> i32 {
    let Ok(exe) = std::env::current_exe() else {
        eprintln!("clud doctor: cannot resolve the running executable");
        return 2;
    };
    let Some(own) = fingerprint(&exe) else {
        eprintln!("clud doctor: cannot stat {}", exe.display());
        return 2;
    };
    let home = crate::home::user_home();
    let path_env = std::env::var("PATH").unwrap_or_default();
    let mut aliases = inspect(&exe, &own, home.as_deref(), &path_env);
    if fix && !aliases.findings.is_empty() {
        for action in repair(&exe, &aliases, home.as_deref()) {
            eprintln!("{action}");
        }
        aliases = inspect(&exe, &own, home.as_deref(), &path_env);
    }
    let build = home
        .as_deref()
        .and_then(|home| crate::version_dir::locate(home, &exe).ok());
    if let Some(build) = &build {
        let session = std::env::var_os(crate::shim_registry::SESSION_DIR_KEY).map(PathBuf::from);
        aliases
            .findings
            .extend(session_mismatch(session.as_deref(), &build.session()));
    }
    if let Ok(state_dir) = crate::daemon::default_state_dir() {
        aliases.findings.extend(daemon_version_mismatch(
            &state_dir,
            env!("CARGO_PKG_VERSION"),
        ));
    }
    let assets = home.as_deref().map(asset_warnings).unwrap_or_default();
    let active = build.as_ref().map(|build| build.root.as_path());
    let repo = std::env::current_dir()
        .ok()
        .and_then(|cwd| crate::block_bad_cmd::nearest_repo_root_public(&cwd));
    let coverage = coverage_report(home.as_deref(), repo.as_deref());
    let antigravity = inspect_antigravity(home.as_deref(), repo.as_deref());
    let census = state_dir
        .map(Path::to_path_buf)
        .or_else(|| crate::daemon::default_state_dir().ok())
        .map(|dir| crate::daemon::census(&dir))
        .unwrap_or_default();
    if as_json {
        let mut report = json_report(&own, &exe, active, &aliases, &coverage, &antigravity);
        report["asset_warnings"] = serde_json::json!(assets);
        report["session_census"] = serde_json::to_value(&census).expect("serializable census");
        println!("{report}");
    } else {
        print_report(&own, &exe, active, &aliases, &coverage, &antigravity);
        for warning in assets {
            println!("Warning: {warning}");
        }
        println!(
            "Session census: {} orphaned children, {} stale records, {} unregistered children",
            census.orphan_count(),
            census.stale_sessions.len(),
            census.unregistered_children.len()
        );
        for (session, count) in &census.orphans_by_session {
            println!("  {session}: {count} orphaned children");
        }
    }
    i32::from(!aliases.findings.is_empty() || census.has_findings())
}

#[cfg(test)]
#[path = "doctor_tests.rs"]
mod tests;
