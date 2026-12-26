//! Startup and `clud doctor` guard for oversized or divergent repo instruction
//! files (`AGENTS.md`, `CLAUDE.md`, `CODEX.md`). See talos-hq/clud#3521.
//!
//! Harnesses silently truncate large repo instruction files at turn 0
//! (Antigravity ~22 KB, Codex 32 KiB, Claude Code ~40 KB), hiding rules buried
//! near the bottom. This guard runs a sub-millisecond `stat` check at the repo
//! root, deduplicates symlinks by canonical path, flags divergent non-pointer
//! `AGENTS.md` + `CLAUDE.md` pairs, and prints a copy-pasteable one-line
//! decentralization fix prompt aligned with `ci.yml` GEN-044.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Value};

use crate::large_file_guard::ColorMode;

/// Candidate instruction filenames inspected at the repository root.
pub const CANDIDATE_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md", "CODEX.md"];

/// Default yellow warning threshold (`repo_docs.warn_bytes`): 16 KiB.
/// `0` disables the guard.
pub const DEFAULT_WARN_BYTES: u64 = 16 * 1024;

/// Red truncation-alert threshold: 20 KiB (just below Antigravity's ~22 KB
/// silent truncation cliff).
pub const DEFAULT_CRITICAL_BYTES: u64 = 20 * 1024;

/// Maximum size for a file to be classified as a thin pointer shim (e.g.
/// `@AGENTS.md` or a short redirect to `CLAUDE.md`).
pub const POINTER_MAX_BYTES: u64 = 1024;

/// Maximum line count for a file to be classified as a thin pointer shim.
pub const POINTER_MAX_LINES: usize = 25;

/// Copy-pasteable one-line decentralization fix prompt aligned with
/// `forge-ci/ci.yml` GEN-044.
pub const FIX_PROMPT: &str = "Decentralize AGENTS.md/CLAUDE.md under 16 KiB / 300 lines per ci.yml GEN-044: keep only hard invariants, commands, and a task-routing table in AGENTS.md, point CLAUDE.md to `@AGENTS.md`, and move deep architecture/runbooks into docs/ and an OKF docs/knowledge/ wiki bundle with an indexed docs/knowledge/index.md.";

const ANSI_RED: &str = "\u{1b}[31m";
const ANSI_YELLOW: &str = "\u{1b}[33m";
const ANSI_RESET: &str = "\u{1b}[0m";

/// Warning severity tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Warn,
    Critical,
}

/// Byte thresholds governing warning and critical severity tiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Thresholds {
    pub warn_bytes: u64,
    pub critical_bytes: u64,
}

impl Thresholds {
    /// Build thresholds from a configured `repo_docs.warn_bytes` value.
    /// `0` disables warnings; otherwise `critical_bytes` is at least
    /// `DEFAULT_CRITICAL_BYTES` and never below `warn_bytes`.
    pub fn from_warn_bytes(warn_bytes: u64) -> Self {
        Self {
            warn_bytes,
            critical_bytes: DEFAULT_CRITICAL_BYTES.max(warn_bytes),
        }
    }
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            warn_bytes: DEFAULT_WARN_BYTES,
            critical_bytes: DEFAULT_CRITICAL_BYTES,
        }
    }
}

/// One deduplicated repo instruction file that crossed the byte threshold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OversizedDocWarning {
    pub file: String,
    pub symlinked_from: Vec<String>,
    pub bytes: u64,
    pub lines: usize,
    pub severity: Severity,
}

impl OversizedDocWarning {
    /// Human-readable file label including any deduplicated symlink aliases.
    pub fn display_name(&self) -> String {
        if self.symlinked_from.is_empty() {
            self.file.clone()
        } else {
            format!(
                "{} (symlinked from {})",
                self.file,
                self.symlinked_from.join(", ")
            )
        }
    }
}

/// Separate non-pointer `AGENTS.md` and `CLAUDE.md` files that can drift apart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DivergentPairWarning {
    pub agents_bytes: u64,
    pub agents_lines: usize,
    pub claude_bytes: u64,
    pub claude_lines: usize,
}

/// Structured result of inspecting a repository root's instruction docs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RepoDocReport {
    pub oversized: Vec<OversizedDocWarning>,
    pub divergent_pair: Option<DivergentPairWarning>,
    pub fix_prompt: Option<String>,
}

impl RepoDocReport {
    pub fn is_empty(&self) -> bool {
        self.oversized.is_empty() && self.divergent_pair.is_none()
    }
}

struct ProbedDoc {
    name: &'static str,
    path: PathBuf,
    canonical: PathBuf,
    bytes: u64,
    is_symlink: bool,
}

struct CanonicalGroup {
    primary_name: &'static str,
    primary_is_symlink: bool,
    path: PathBuf,
    canonical: PathBuf,
    bytes: u64,
    symlinked_from: Vec<String>,
}

/// Run the startup guard for `cwd`. Silent when disabled or clean. Errors are
/// swallowed so a failed `stat` can never block a launch.
pub fn run(cwd: &Path) {
    let root = crate::loop_spec::git_root_from(cwd);
    let report = inspect_for_home(&root, crate::home::user_home().as_deref());
    emit(&report);
}

/// Inspect `project_root` using `repo_docs.warn_bytes` from `home` (lock-free,
/// failure-silent read; absent/unreadable settings fall back to
/// [`DEFAULT_WARN_BYTES`]).
pub fn inspect_for_home(project_root: &Path, home: Option<&Path>) -> RepoDocReport {
    let warn_bytes = home
        .map(crate::clud_settings::peek_repo_docs_warn_bytes_at)
        .unwrap_or(DEFAULT_WARN_BYTES);
    inspect_at(project_root, warn_bytes)
}

/// Inspect `project_root` with the given `warn_bytes` (`0` disables).
pub fn inspect_at(project_root: &Path, warn_bytes: u64) -> RepoDocReport {
    inspect_with_thresholds(project_root, Thresholds::from_warn_bytes(warn_bytes))
}

/// Inspect `project_root` with explicit warning and critical byte thresholds.
pub fn inspect_with_thresholds(project_root: &Path, thresholds: Thresholds) -> RepoDocReport {
    if thresholds.warn_bytes == 0 {
        return RepoDocReport::default();
    }

    let probes = probe_candidates(project_root);
    let groups = deduplicate_probes(&probes);

    let mut oversized = Vec::new();
    for group in &groups {
        if group.bytes < thresholds.warn_bytes {
            continue;
        }
        let lines = count_file_lines(&group.path);
        let severity = if group.bytes >= thresholds.critical_bytes {
            Severity::Critical
        } else {
            Severity::Warn
        };
        oversized.push(OversizedDocWarning {
            file: group.primary_name.to_string(),
            symlinked_from: group.symlinked_from.clone(),
            bytes: group.bytes,
            lines,
            severity,
        });
    }

    let divergent_pair = detect_divergent_pair(&probes);
    let fix_prompt =
        (!oversized.is_empty() || divergent_pair.is_some()).then(|| FIX_PROMPT.to_string());

    RepoDocReport {
        oversized,
        divergent_pair,
        fix_prompt,
    }
}

fn probe_candidates(project_root: &Path) -> Vec<ProbedDoc> {
    let mut probes = Vec::new();
    for &name in CANDIDATE_FILES {
        let path = project_root.join(name);
        let Ok(sym_meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        probes.push(ProbedDoc {
            name,
            path,
            canonical,
            bytes: meta.len(),
            is_symlink: sym_meta.file_type().is_symlink(),
        });
    }
    probes
}

fn deduplicate_probes(probes: &[ProbedDoc]) -> Vec<CanonicalGroup> {
    let mut groups: Vec<CanonicalGroup> = Vec::new();
    for probe in probes {
        if let Some(existing) = groups.iter_mut().find(|g| g.canonical == probe.canonical) {
            if existing.primary_is_symlink && !probe.is_symlink {
                let old_primary = existing.primary_name.to_string();
                existing.primary_name = probe.name;
                existing.primary_is_symlink = false;
                existing.path = probe.path.clone();
                existing.bytes = probe.bytes;
                existing.symlinked_from.insert(0, old_primary);
            } else {
                existing.symlinked_from.push(probe.name.to_string());
            }
        } else {
            groups.push(CanonicalGroup {
                primary_name: probe.name,
                primary_is_symlink: probe.is_symlink,
                path: probe.path.clone(),
                canonical: probe.canonical.clone(),
                bytes: probe.bytes,
                symlinked_from: Vec::new(),
            });
        }
    }
    groups
}

fn detect_divergent_pair(probes: &[ProbedDoc]) -> Option<DivergentPairWarning> {
    let agents = probes.iter().find(|p| p.name == "AGENTS.md")?;
    let claude = probes.iter().find(|p| p.name == "CLAUDE.md")?;
    if agents.canonical == claude.canonical {
        return None;
    }
    if agents.bytes == 0 || claude.bytes == 0 {
        return None;
    }
    if is_pointer_file(&agents.path, agents.bytes, "CLAUDE.md")
        || is_pointer_file(&claude.path, claude.bytes, "AGENTS.md")
    {
        return None;
    }
    Some(DivergentPairWarning {
        agents_bytes: agents.bytes,
        agents_lines: count_file_lines(&agents.path),
        claude_bytes: claude.bytes,
        claude_lines: count_file_lines(&claude.path),
    })
}

fn is_pointer_file(path: &Path, bytes: u64, target_name: &str) -> bool {
    if bytes > POINTER_MAX_BYTES {
        return false;
    }
    let Ok(raw) = std::fs::read(path) else {
        return false;
    };
    if count_lines(&raw) > POINTER_MAX_LINES {
        return false;
    }
    String::from_utf8_lossy(&raw)
        .to_ascii_lowercase()
        .contains(&target_name.to_ascii_lowercase())
}

fn count_file_lines(path: &Path) -> usize {
    std::fs::read(path)
        .map(|raw| count_lines(&raw))
        .unwrap_or(0)
}

fn count_lines(raw: &[u8]) -> usize {
    if raw.is_empty() {
        return 0;
    }
    let newlines = raw.iter().filter(|&&b| b == b'\n').count();
    if raw.last() == Some(&b'\n') {
        newlines
    } else {
        newlines + 1
    }
}

/// Format bytes as kibibytes with one decimal place (e.g. `74.3 KiB`).
pub fn format_kib(bytes: u64) -> String {
    format!("{:.1} KiB", (bytes as f64) / 1024.0)
}

fn ansi_wrap(color: ColorMode, severity: Severity) -> (&'static str, &'static str) {
    match (color, severity) {
        (ColorMode::Plain, _) => ("", ""),
        (ColorMode::Ansi, Severity::Critical) => (ANSI_RED, ANSI_RESET),
        (ColorMode::Ansi, Severity::Warn) => (ANSI_YELLOW, ANSI_RESET),
    }
}

fn oversized_message(warning: &OversizedDocWarning, color: ColorMode) -> String {
    let (open, close) = ansi_wrap(color, warning.severity);
    let risk = match warning.severity {
        Severity::Critical => {
            "exceeds prompt truncation limit (Antigravity ~22 KB, Codex 32 KiB, Claude ~40 KB); \
             rules near the bottom will be silently truncated at turn 0."
        }
        Severity::Warn => {
            "approaching prompt truncation limits (Antigravity ~22 KB, Codex 32 KiB, Claude ~40 KB); \
             rules near the bottom risk silent truncation at turn 0."
        }
    };
    format!(
        "{open}{} is {} ({} bytes, {} lines){close} \u{2014} {risk}",
        warning.display_name(),
        format_kib(warning.bytes),
        warning.bytes,
        warning.lines,
    )
}

fn divergent_pair_message(pair: &DivergentPairWarning, color: ColorMode) -> String {
    let (open, close) = ansi_wrap(color, Severity::Warn);
    format!(
        "{open}AGENTS.md ({}, {} bytes, {} lines) and CLAUDE.md ({}, {} bytes, {} lines) \
         are separate non-pointer instruction files{close} \u{2014} drift risk across harnesses; \
         keep AGENTS.md as the single source of truth and point CLAUDE.md to `@AGENTS.md` (or symlink them).",
        format_kib(pair.agents_bytes),
        pair.agents_bytes,
        pair.agents_lines,
        format_kib(pair.claude_bytes),
        pair.claude_bytes,
        pair.claude_lines,
    )
}

/// Compose the full startup stderr warning block into one string, or `None`
/// when there is nothing to report. Single-buffer output preserves ConPTY
/// visibility on Windows (#515).
pub fn format_report(report: &RepoDocReport, color: ColorMode) -> Option<String> {
    if report.is_empty() {
        return None;
    }
    let mut out = String::new();
    for warning in &report.oversized {
        out.push_str("[clud] warning: ");
        out.push_str(&oversized_message(warning, color));
        out.push('\n');
    }
    if let Some(pair) = &report.divergent_pair {
        out.push_str("[clud] warning: ");
        out.push_str(&divergent_pair_message(pair, color));
        out.push('\n');
    }
    if let Some(prompt) = &report.fix_prompt {
        out.push_str(&format!("[clud]   Fix prompt: \"{prompt}\"\n"));
    }
    Some(out)
}

/// Plain-text lines rendered inside `clud doctor` human output.
pub fn format_doctor_lines(report: &RepoDocReport) -> Vec<String> {
    if report.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    for warning in &report.oversized {
        lines.push(format!(
            "repo doc warning: {}",
            oversized_message(warning, ColorMode::Plain)
        ));
    }
    if let Some(pair) = &report.divergent_pair {
        lines.push(format!(
            "repo doc warning: {}",
            divergent_pair_message(pair, ColorMode::Plain)
        ));
    }
    if let Some(prompt) = &report.fix_prompt {
        lines.push(format!("  Fix prompt: \"{prompt}\""));
    }
    lines
}

/// Machine-readable array for `clud doctor --json` (`repo_doc_warnings`).
pub fn doctor_json_warnings(report: &RepoDocReport) -> Value {
    let mut items = Vec::new();
    for warning in &report.oversized {
        items.push(json!({
            "kind": "oversized",
            "severity": warning.severity,
            "file": warning.file,
            "symlinked_from": warning.symlinked_from,
            "bytes": warning.bytes,
            "lines": warning.lines,
            "message": oversized_message(warning, ColorMode::Plain),
            "fix_prompt": FIX_PROMPT,
        }));
    }
    if let Some(pair) = &report.divergent_pair {
        items.push(json!({
            "kind": "divergent_pair",
            "severity": Severity::Warn,
            "files": ["AGENTS.md", "CLAUDE.md"],
            "agents_bytes": pair.agents_bytes,
            "agents_lines": pair.agents_lines,
            "claude_bytes": pair.claude_bytes,
            "claude_lines": pair.claude_lines,
            "message": divergent_pair_message(pair, ColorMode::Plain),
            "fix_prompt": FIX_PROMPT,
        }));
    }
    Value::Array(items)
}

/// Write the composed warning block to stderr in a single locked, flushed
/// `write_all` (ConPTY-safe, #515).
fn emit(report: &RepoDocReport) {
    let Some(message) = format_report(report, ColorMode::for_stderr()) else {
        return;
    };
    let stderr = std::io::stderr();
    let mut handle = stderr.lock();
    let _ = handle.write_all(message.as_bytes());
    let _ = handle.flush();
}

#[cfg(test)]
#[path = "repo_doc_guard_tests.rs"]
mod tests;
