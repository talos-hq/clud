//! Conservative stall / flake-loop soft-hint detector (#3280).
//!
//! Tracks sustained non-convergence across three high-specificity signals:
//!
//! 1. **CI retry / non-convergence loop (`PreToolUse`, all harnesses):**
//!    repeated `gh run rerun` / `ghd gh run rerun`, repeated `gh workflow run`
//!    / `ghd gh workflow run` dispatches, multi-cycle push + CI watch churn,
//!    or heavy CI watching (`gh`, `ghd pr-wait` / `ghd wait`, watch scripts)
//!    paired with retries/dispatches/cancels/failure-log inspections.
//! 2. **Narrow edit-verify whack-a-mole (`PreToolUse`, all harnesses):**
//!    alternating edit -> verify cycles touching the same `<= 2` files without
//!    broadening scope.
//! 3. **Consecutive tool failure streak (`PostToolUseFailure` + `PostToolUse`
//!    reset):** consecutive failing commands without an intervening passing
//!    verify.
//!
//! **Strictly advisory and fail-open:** this module NEVER denies a tool call,
//! NEVER exits 2, NEVER modifies `updatedInput`, and emits zero stdout bytes
//! when below threshold, opted out (`CLUD_STALL_HINT=0` / `hooks.stall_hint =
//! false`), or on any state/session error.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use kernal_api::hash::Sha256Hasher as Sha256;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::block_bad_cmd_repeat::{prune, write_fast};

/// Env var opt-out (`0` / `false` disables).
pub(super) const ENV_NAME: &str = "CLUD_STALL_HINT";
/// Settings key under `hooks.<key>` in `~/.clud/settings.json`.
pub(super) const SETTINGS_KEY: &str = "stall_hint";
/// Minimum `gh run rerun` / `ghd gh run rerun` count to trigger the CI loop hint.
pub(super) const RERUN_THRESHOLD: u32 = 2;
/// Minimum `gh workflow run` / `ghd gh workflow run` count to trigger the CI loop hint.
pub(super) const DISPATCH_THRESHOLD: u32 = 2;
/// Minimum `(pushes, ci_watches)` pair to trigger the push+watch churn hint.
pub(super) const PUSH_WATCH_THRESHOLD: u32 = 3;
/// Minimum CI watches paired with [`WATCH_FAILURE_ACTIONS_THRESHOLD`] failure actions.
pub(super) const WATCH_CHURN_THRESHOLD: u32 = 4;
/// Minimum `reruns + dispatches + cancels + log_inspections` paired with [`WATCH_CHURN_THRESHOLD`].
pub(super) const WATCH_FAILURE_ACTIONS_THRESHOLD: u32 = 2;
/// Maximum distinct edited files considered a narrow whack-a-mole scope.
pub(super) const NARROW_FILE_LIMIT: usize = 2;
/// Consecutive narrow edit -> verify cycles before hinting.
pub(super) const EDIT_VERIFY_THRESHOLD: u32 = 5;
/// Consecutive `PostToolUseFailure` events without a passing verify before hinting.
pub(super) const FAILURE_STREAK_THRESHOLD: u32 = 4;
/// Minimum PreToolUse calls between hints (unless [`COOLDOWN_MS`] elapsed).
pub(super) const COOLDOWN_CALLS: u64 = 25;
/// Minimum wall time between hints (15 minutes, unless [`COOLDOWN_CALLS`] elapsed).
pub(super) const COOLDOWN_MS: u64 = 15 * 60 * 1000;
/// Maximum soft hints emitted in a single session.
pub(super) const MAX_HINTS_PER_SESSION: u32 = 3;

const DIR_NAME: &str = "stall-hint";
const LOCK_DIR_NAME: &str = "stall-hint-locks";
const HASH_DOMAIN: &str = "clud-stall-hint-v1\0";
const MAX_SEEN: usize = 32;

const EDIT_TOOLS: &[&str] = &[
    "Write",
    "Edit",
    "MultiEdit",
    "NotebookEdit",
    "apply_patch",
    "write_file",
    "edit_file",
    "replace_file_content",
    "multi_replace_file_content",
];

const TEXT_PROGRAMS: &[&str] = &[
    "echo", "printf", "cat", "rg", "grep", "egrep", "fgrep", "sed", "awk",
];

const PREFIX_WORDS: &[&str] = &[
    "do", "then", "else", "if", "time", "sudo", "command", "exec", "env", "nice", "nohup",
];

const WATCH_SCRIPT_SUFFIXES: &[&str] = &["wait/until.py", "run_watch.py", "pr_merge_watch.py"];

const CARGO_VERIFY_VERBS: &[&str] = &["test", "nextest", "clippy", "check", "build"];

/// Persisted per-session stall-hint ledger.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Ledger {
    #[serde(default)]
    pub total_calls: u64,
    #[serde(default)]
    pub reruns: u32,
    #[serde(default)]
    pub dispatches: u32,
    #[serde(default)]
    pub cancels: u32,
    #[serde(default)]
    pub ci_watches: u32,
    #[serde(default)]
    pub log_inspections: u32,
    #[serde(default)]
    pub pushes: u32,
    #[serde(default)]
    pub narrow_files: Vec<String>,
    #[serde(default)]
    pub awaiting_verify: bool,
    #[serde(default)]
    pub edit_verify_cycles: u32,
    #[serde(default)]
    pub failure_streak: u32,
    #[serde(default)]
    pub hints_emitted: u32,
    #[serde(default)]
    pub last_hint_call: Option<u64>,
    #[serde(default)]
    pub last_hint_ms: Option<u64>,
    #[serde(default)]
    pub seen: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CiActions {
    rerun: bool,
    dispatch: bool,
    cancel: bool,
    watch: bool,
    log_inspection: bool,
    push: bool,
}

impl CiActions {
    fn any(self) -> bool {
        self.rerun || self.dispatch || self.cancel || self.watch || self.log_inspection || self.push
    }

    fn merge(&mut self, other: Self) {
        self.rerun |= other.rerun;
        self.dispatch |= other.dispatch;
        self.cancel |= other.cancel;
        self.watch |= other.watch;
        self.log_inspection |= other.log_inspection;
        self.push |= other.push;
    }
}

/// Whether the detector is enabled given env and global settings.
/// [`ENV_NAME`] wins, then `hooks.stall_hint`, then `true` by default.
pub(super) fn enabled_from(env: Option<&str>, settings: Option<&Value>) -> bool {
    if let Some(raw) = env {
        match raw.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "off" | "no" => return false,
            "1" | "true" | "on" | "yes" => return true,
            _ => {}
        }
    }
    settings
        .and_then(|doc| doc.get("hooks"))
        .and_then(|hooks| hooks.get(SETTINGS_KEY))
        .is_none_or(|val| match val {
            Value::Bool(flag) => *flag,
            Value::Number(num) => num.as_u64() != Some(0),
            _ => true,
        })
}

fn effective_enabled() -> bool {
    let settings = crate::clud_settings::home_dir_path()
        .ok()
        .and_then(|home| std::fs::read(crate::clud_settings::settings_path_at(&home)).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    enabled_from(std::env::var(ENV_NAME).ok().as_deref(), settings.as_ref())
}

fn split_segments(command: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    for ch in command.chars() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (None, '\'' | '"') => quote = Some(ch),
            (None, '|' | '&' | ';' | '\n' | '(' | ')') => {
                if !current.trim().is_empty() {
                    segments.push(std::mem::take(&mut current));
                }
                continue;
            }
            _ => {}
        }
        current.push(ch);
    }
    if !current.trim().is_empty() {
        segments.push(current);
    }
    segments
}

fn normalized_words(segment: &str) -> Vec<String> {
    let raw: Vec<String> = segment
        .split_whitespace()
        .map(|w| w.trim_matches(&['\'', '"'][..]).to_string())
        .filter(|w| !w.is_empty())
        .collect();
    let mut idx = 0;
    while idx < raw.len() {
        let word = raw[idx].as_str();
        let assignment = word.contains('=') && !word.contains(['/', '\\', ' ']);
        if assignment || PREFIX_WORDS.contains(&word) {
            idx += 1;
            continue;
        }
        if crate::block_bad_cmd::block_bad_cmd_shell::program_name(word) == "timeout" {
            idx += 1;
            while idx < raw.len() && raw[idx].starts_with('-') {
                idx += 1;
            }
            idx = idx.saturating_add(1);
            continue;
        }
        break;
    }
    raw.into_iter().skip(idx).collect()
}

fn is_push_script_token(token: &str) -> bool {
    let normalized = crate::path_norm::display_slash(Path::new(token));
    normalized == "./push" || normalized == "push" || normalized.ends_with("/push")
}

fn is_git_push(words: &[String]) -> bool {
    let mut idx = 1;
    while let Some(word) = words.get(idx) {
        match word.as_str() {
            "-C" | "-c" | "--work-tree" | "--git-dir" => idx += 2,
            flag if flag.starts_with('-') => idx += 1,
            verb => return verb == "push",
        }
    }
    false
}

fn classify_gh_segment(words: &[String]) -> CiActions {
    let mut actions = CiActions::default();
    let noun = words.get(1).map_or("", String::as_str);
    let verb = words.get(2).map_or("", String::as_str);
    let has_flag = |name: &str| {
        let eq = format!("{name}=");
        words
            .iter()
            .skip(2)
            .any(|w| w == name || w.starts_with(&eq))
    };
    if noun == "run" {
        match verb {
            "rerun" => actions.rerun = true,
            "cancel" => actions.cancel = true,
            "watch" => actions.watch = true,
            "view" if has_flag("--log-failed") || has_flag("--job") => {
                actions.log_inspection = true;
            }
            _ => {}
        }
    } else if noun == "workflow" && verb == "run" {
        actions.dispatch = true;
    } else if noun == "pr" && verb == "checks" && has_flag("--watch") {
        actions.watch = true;
    }
    if has_flag("--log-failed") {
        actions.log_inspection = true;
    }
    actions
}

fn classify_ghd_segment(words: &[String]) -> CiActions {
    let Some(second) = words.get(1) else {
        return CiActions::default();
    };
    match crate::block_bad_cmd::block_bad_cmd_shell::program_name(second).as_str() {
        "gh" => classify_gh_segment(&words[1..]),
        "pr-wait" | "wait" => CiActions {
            watch: true,
            ..CiActions::default()
        },
        _ => CiActions::default(),
    }
}

fn classify_segment_ci(words: &[String]) -> CiActions {
    let Some(first) = words.first() else {
        return CiActions::default();
    };
    let program = crate::block_bad_cmd::block_bad_cmd_shell::program_name(first);
    if TEXT_PROGRAMS.contains(&program.as_str()) {
        return CiActions::default();
    }
    let mut actions = match program.as_str() {
        "gh" => classify_gh_segment(words),
        "ghd" => classify_ghd_segment(words),
        "git" => CiActions {
            push: is_git_push(words),
            ..CiActions::default()
        },
        "bash" | "sh" => CiActions {
            push: words
                .iter()
                .skip(1)
                .find(|w| !w.starts_with('-'))
                .is_some_and(|arg| is_push_script_token(arg)),
            ..CiActions::default()
        },
        _ => CiActions {
            push: is_push_script_token(first),
            ..CiActions::default()
        },
    };
    if words.iter().any(|w| {
        let norm = crate::path_norm::display_slash(Path::new(w));
        WATCH_SCRIPT_SUFFIXES.iter().any(|suf| norm.ends_with(suf))
    }) {
        actions.watch = true;
    }
    actions
}

fn classify_ci_actions(command: &str) -> CiActions {
    let mut total = CiActions::default();
    for segment in split_segments(command) {
        let words = normalized_words(&segment);
        total.merge(classify_segment_ci(&words));
    }
    total
}

fn is_verify_segment(words: &[String]) -> bool {
    let Some(first) = words.first() else {
        return false;
    };
    let program = crate::block_bad_cmd::block_bad_cmd_shell::program_name(first);
    if TEXT_PROGRAMS.contains(&program.as_str()) {
        return false;
    }
    let second = words.get(1).map_or("", String::as_str);
    let third = words.get(2).map_or("", String::as_str);
    let first_norm = crate::path_norm::display_slash(Path::new(first));
    if program == "soldr" || program == "pytest" {
        return true;
    }
    if program == "cargo" && CARGO_VERIFY_VERBS.contains(&second) {
        return true;
    }
    if program == "npm"
        && (second == "test" || (second == "run" && matches!(third, "test" | "lint")))
    {
        return true;
    }
    if matches!(program.as_str(), "bash" | "sh") {
        if let Some(arg) = words.iter().skip(1).find(|w| !w.starts_with('-')) {
            let norm = crate::path_norm::display_slash(Path::new(arg));
            return is_push_script_token(&norm)
                || norm == "./lint"
                || norm == "lint"
                || norm.ends_with("/lint")
                || norm == "./test"
                || norm == "test"
                || norm.ends_with("/test");
        }
    }
    is_push_script_token(&first_norm)
        || first_norm == "./lint"
        || first_norm.ends_with("/lint")
        || first_norm == "./test"
        || first_norm.ends_with("/test")
        || words.iter().any(|w| {
            let norm = crate::path_norm::display_slash(Path::new(w));
            norm.ends_with("ci/lint.py") || norm == "pytest"
        })
}

fn is_verify_command(command: &str) -> bool {
    if command.trim().is_empty() {
        return false;
    }
    split_segments(command)
        .iter()
        .any(|seg| is_verify_segment(&normalized_words(seg)))
}

fn is_edit_tool(tool_name: &str) -> bool {
    let base = super::block_bad_cmd_gate::tool_basename(tool_name);
    EDIT_TOOLS
        .iter()
        .any(|name| name.eq_ignore_ascii_case(tool_name) || name.eq_ignore_ascii_case(&base))
}

fn normalize_path_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| crate::path_norm::normalize_for_key(Path::new(trimmed)))
}

fn extract_patch_paths(text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let path = trimmed
            .strip_prefix("*** Update File:")
            .or_else(|| trimmed.strip_prefix("*** Add File:"))
            .or_else(|| trimmed.strip_prefix("*** Delete File:"));
        if let Some(p) = path.and_then(normalize_path_key) {
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
    }
    paths
}

fn edited_paths(tool_input: Option<&Value>, command: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(input) = tool_input {
        for key in ["file_path", "notebook_path", "path", "Path", "TargetFile"] {
            if let Some(p) = input
                .get(key)
                .and_then(Value::as_str)
                .and_then(normalize_path_key)
            {
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
        for key in ["patch", "input", "Patch"] {
            if let Some(text) = input.get(key).and_then(Value::as_str) {
                for p in extract_patch_paths(text) {
                    if !out.contains(&p) {
                        out.push(p);
                    }
                }
            }
        }
    }
    if out.is_empty() && !command.is_empty() {
        out.extend(extract_patch_paths(command));
    }
    out
}

fn cooldown_ready(ledger: &Ledger, now_ms: u64) -> bool {
    if ledger.hints_emitted >= MAX_HINTS_PER_SESSION {
        return false;
    }
    match (ledger.last_hint_call, ledger.last_hint_ms) {
        (Some(last_call), Some(last_ms)) => {
            ledger.total_calls.saturating_sub(last_call) >= COOLDOWN_CALLS
                || now_ms.saturating_sub(last_ms) >= COOLDOWN_MS
        }
        _ => true,
    }
}

fn mark_hint_emitted(ledger: &mut Ledger, now_ms: u64) {
    ledger.hints_emitted = ledger.hints_emitted.saturating_add(1);
    ledger.last_hint_call = Some(ledger.total_calls);
    ledger.last_hint_ms = Some(now_ms);
}

fn format_hint(observation: &str) -> String {
    format!(
        "[clud stall-hint] Observed {observation} without convergence.\n\
         Consider activating `/clud-step-back` (or, if unavailable, pause single-symptom retries, \
         query recent CI failure history via `ghd`, fan out parallel read-only investigators \
         across all failing logs/artifacts to separate real root causes from flakes, then launch \
         a full-sweep fixer subagent to eliminate all sibling instances and fast-track under \
         Relaxed Merge Rules, or roll up a meta-issue).\n\
         Advisory only (not a block); set {ENV_NAME}=0 or `hooks.{SETTINGS_KEY} = false` to disable."
    )
}

fn ci_loop_reason(ledger: &Ledger) -> Option<String> {
    if ledger.reruns >= RERUN_THRESHOLD {
        return Some(format!(
            "{} `gh run rerun` retries (pushes={}, ci_watches={})",
            ledger.reruns, ledger.pushes, ledger.ci_watches
        ));
    }
    if ledger.dispatches >= DISPATCH_THRESHOLD {
        return Some(format!(
            "{} `gh workflow run` dispatches (pushes={}, ci_watches={}, cancels={})",
            ledger.dispatches, ledger.pushes, ledger.ci_watches, ledger.cancels
        ));
    }
    if ledger.pushes >= PUSH_WATCH_THRESHOLD && ledger.ci_watches >= PUSH_WATCH_THRESHOLD {
        return Some(format!(
            "{} push+CI-watch cycles (pushes={}, ci_watches={}, reruns={})",
            ledger.pushes.min(ledger.ci_watches),
            ledger.pushes,
            ledger.ci_watches,
            ledger.reruns
        ));
    }
    let failure_actions = ledger
        .reruns
        .saturating_add(ledger.dispatches)
        .saturating_add(ledger.cancels)
        .saturating_add(ledger.log_inspections);
    if ledger.ci_watches >= WATCH_CHURN_THRESHOLD
        && failure_actions >= WATCH_FAILURE_ACTIONS_THRESHOLD
    {
        return Some(format!(
            "{} CI watches with {failure_actions} retries/dispatches/cancels/log inspections \
             (reruns={}, dispatches={}, cancels={}, log_inspections={})",
            ledger.ci_watches,
            ledger.reruns,
            ledger.dispatches,
            ledger.cancels,
            ledger.log_inspections
        ));
    }
    None
}

fn update_narrow_edit(ledger: &mut Ledger, paths: &[String]) {
    if paths.is_empty() || paths.len() > NARROW_FILE_LIMIT {
        ledger.narrow_files.clear();
        ledger.edit_verify_cycles = 0;
        ledger.awaiting_verify = false;
        return;
    }
    let mut union = ledger.narrow_files.clone();
    for path in paths {
        if !union.contains(path) {
            union.push(path.clone());
        }
    }
    if union.len() <= NARROW_FILE_LIMIT {
        ledger.narrow_files = union;
        ledger.awaiting_verify = true;
    } else {
        ledger.narrow_files = paths.to_vec();
        ledger.edit_verify_cycles = 0;
        ledger.awaiting_verify = true;
    }
}

fn apply_pre_tool_use(
    previous: &Ledger,
    tool_name: &str,
    command: &str,
    tool_input: Option<&Value>,
    dedupe_id: Option<&str>,
    now_ms: u64,
) -> (Ledger, Option<String>) {
    let mut ledger = previous.clone();
    if let Some(id) = dedupe_id {
        if ledger.seen.iter().any(|s| s == id) {
            return (ledger, None);
        }
        if ledger.seen.len() >= MAX_SEEN {
            ledger.seen.remove(0);
        }
        ledger.seen.push(id.to_string());
    }
    ledger.total_calls = ledger.total_calls.saturating_add(1);

    let mut trigger_reason: Option<String> = None;
    let ci = classify_ci_actions(command);
    if ci.any() {
        ledger.reruns = ledger.reruns.saturating_add(u32::from(ci.rerun));
        ledger.dispatches = ledger.dispatches.saturating_add(u32::from(ci.dispatch));
        ledger.cancels = ledger.cancels.saturating_add(u32::from(ci.cancel));
        ledger.ci_watches = ledger.ci_watches.saturating_add(u32::from(ci.watch));
        ledger.log_inspections = ledger
            .log_inspections
            .saturating_add(u32::from(ci.log_inspection));
        ledger.pushes = ledger.pushes.saturating_add(u32::from(ci.push));
        trigger_reason = ci_loop_reason(&ledger);
    }

    if is_edit_tool(tool_name) {
        let paths = edited_paths(tool_input, command);
        update_narrow_edit(&mut ledger, &paths);
    } else if is_verify_command(command)
        && ledger.awaiting_verify
        && !ledger.narrow_files.is_empty()
    {
        ledger.awaiting_verify = false;
        ledger.edit_verify_cycles = ledger.edit_verify_cycles.saturating_add(1);
        if trigger_reason.is_none() && ledger.edit_verify_cycles >= EDIT_VERIFY_THRESHOLD {
            let file_count = ledger.narrow_files.len();
            let noun = if file_count == 1 { "file" } else { "files" };
            trigger_reason = Some(format!(
                "{} consecutive narrow edit-verify cycles on {file_count} {noun}",
                ledger.edit_verify_cycles
            ));
        }
    }

    if let Some(reason) = trigger_reason {
        if cooldown_ready(&ledger, now_ms) {
            mark_hint_emitted(&mut ledger, now_ms);
            return (ledger, Some(format_hint(&reason)));
        }
    }
    (ledger, None)
}

fn post_tool_use_has_error(raw: &Value) -> bool {
    if raw.get("is_error").and_then(Value::as_bool) == Some(true)
        || raw.get("isError").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }
    for container in ["tool_response", "toolResponse", "toolResult"] {
        if let Some(obj) = raw.get(container).and_then(Value::as_object) {
            if obj.get("is_error").and_then(Value::as_bool) == Some(true)
                || obj.get("isError").and_then(Value::as_bool) == Some(true)
            {
                return true;
            }
            for code_key in ["exit_code", "exitCode"] {
                if obj
                    .get(code_key)
                    .and_then(Value::as_i64)
                    .is_some_and(|c| c != 0)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn session_file(state_dir: &Path, session_id: &str) -> PathBuf {
    let digest = Sha256::digest(format!("{HASH_DOMAIN}session\0{session_id}").as_bytes());
    let hash: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    state_dir.join(DIR_NAME).join(format!("{hash}.json"))
}

fn lock_path(ledger: &Path) -> PathBuf {
    let root = ledger.parent().and_then(Path::parent).unwrap_or(ledger);
    root.join(LOCK_DIR_NAME)
        .join(ledger.file_name().unwrap_or_default())
        .with_extension("lock")
}

struct SessionLock(Option<std::fs::File>);

impl SessionLock {
    fn acquire(path: &Path) -> Self {
        use crate::file_lock::FileExt;
        let lock = lock_path(path);
        if let Some(dir) = lock.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock)
            .ok()
            .filter(|file| {
                // A hook must never stall the agent: on contention past this
                // budget the hint is skipped for this call (#3213).
                FileExt::lock_exclusive_until(
                    file,
                    crate::sync::Deadline::after(std::time::Duration::from_secs(2)),
                )
                .is_ok()
            });
        Self(file)
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        use crate::file_lock::FileExt;
        if let Some(file) = &self.0 {
            let _ = FileExt::unlock(file);
        }
    }
}

fn load(path: &Path) -> (Option<Vec<u8>>, Ledger) {
    let existing = std::fs::read(path).ok();
    let ledger = existing
        .as_deref()
        .and_then(|bytes| serde_json::from_slice::<Ledger>(bytes).ok())
        .unwrap_or_default();
    (existing, ledger)
}

fn store(path: &Path, ledger: &Ledger, fresh: bool) -> Option<()> {
    let bytes = serde_json::to_vec(ledger).ok()?;
    write_fast(path, &bytes, fresh).ok()?;
    if fresh {
        if let Some(dir) = path.parent() {
            prune(dir, SystemTime::now());
        }
    }
    Some(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn tool_use_id(raw: &Value) -> Option<String> {
    raw.get("tool_use_id")
        .or_else(|| raw.get("toolUseId"))
        .or_else(|| raw.get("toolCall").and_then(|tc| tc.get("id")))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

fn session_id_from_raw(stdin: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(stdin).ok()?;
    value
        .get("session_id")
        .or_else(|| value.get("sessionId"))
        .or_else(|| value.get("conversationId"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

/// One `PreToolUse` observation passed to [`observe_pre_tool_use_at`].
pub(super) struct PreToolEvent<'a> {
    pub tool_name: &'a str,
    pub command: &'a str,
    pub tool_input: Option<&'a Value>,
    pub dedupe_id: Option<&'a str>,
    pub now_ms: u64,
}

/// Observe one `PreToolUse` event against `state_dir`.
pub(super) fn observe_pre_tool_use_at(
    state_dir: &Path,
    session_id: &str,
    event: &PreToolEvent<'_>,
    enabled: bool,
) -> Option<String> {
    if !enabled || session_id.is_empty() {
        return None;
    }
    let path = session_file(state_dir, session_id);
    let _guard = SessionLock::acquire(&path);
    let (existing, previous) = load(&path);
    let (ledger, hint) = apply_pre_tool_use(
        &previous,
        event.tool_name,
        event.command,
        event.tool_input,
        event.dedupe_id,
        event.now_ms,
    );
    store(&path, &ledger, existing.is_none())?;
    hint
}

/// Record one `PostToolUse` event against `state_dir`.
pub(super) fn record_post_tool_use_at(
    state_dir: &Path,
    session_id: &str,
    tool_name: &str,
    command: &str,
    raw: &Value,
) {
    if session_id.is_empty()
        || is_edit_tool(tool_name)
        || post_tool_use_has_error(raw)
        || !is_verify_command(command)
    {
        return;
    }
    let path = session_file(state_dir, session_id);
    let _guard = SessionLock::acquire(&path);
    let (existing, mut ledger) = load(&path);
    if existing.is_none() {
        return;
    }
    ledger.failure_streak = 0;
    ledger.edit_verify_cycles = 0;
    ledger.narrow_files.clear();
    ledger.awaiting_verify = false;
    let _ = store(&path, &ledger, false);
}

/// Record one `PostToolUseFailure` event against `state_dir`, optionally returning a soft hint.
pub(super) fn record_post_tool_failure_at(
    state_dir: &Path,
    session_id: &str,
    now_ms: u64,
    enabled: bool,
) -> Option<String> {
    if !enabled || session_id.is_empty() {
        return None;
    }
    let path = session_file(state_dir, session_id);
    let _guard = SessionLock::acquire(&path);
    let (existing, mut ledger) = load(&path);
    ledger.failure_streak = ledger.failure_streak.saturating_add(1);
    let hint =
        if ledger.failure_streak >= FAILURE_STREAK_THRESHOLD && cooldown_ready(&ledger, now_ms) {
            mark_hint_emitted(&mut ledger, now_ms);
            Some(format_hint(&format!(
                "{} consecutive tool failures without a passing verify",
                ledger.failure_streak
            )))
        } else {
            None
        };
    store(&path, &ledger, existing.is_none())?;
    hint
}

/// Reset active stall streaks for `session_id` (e.g. on `UserPromptSubmit`).
pub(super) fn reset_streak_at(state_dir: &Path, session_id: &str) {
    if session_id.is_empty() {
        return;
    }
    let path = session_file(state_dir, session_id);
    let _guard = SessionLock::acquire(&path);
    let (existing, mut ledger) = load(&path);
    if existing.is_none() {
        return;
    }
    ledger.reruns = 0;
    ledger.dispatches = 0;
    ledger.cancels = 0;
    ledger.ci_watches = 0;
    ledger.log_inspections = 0;
    ledger.pushes = 0;
    ledger.narrow_files.clear();
    ledger.awaiting_verify = false;
    ledger.edit_verify_cycles = 0;
    ledger.failure_streak = 0;
    let _ = store(&path, &ledger, false);
}

/// Remove persisted state for `session_id` (e.g. on `SessionEnd`).
pub(super) fn cleanup_at(state_dir: &Path, session_id: &str) {
    if session_id.is_empty() {
        return;
    }
    let path = session_file(state_dir, session_id);
    let _ = std::fs::remove_file(path);
}

/// Production `PreToolUse` entry.
pub(super) fn advisory_note(payload: &super::HookPayloadView, raw: &Value) -> Option<String> {
    let session_id = payload.session_id.as_deref()?;
    let enabled = effective_enabled();
    if !enabled {
        return None;
    }
    let state_dir = crate::daemon::default_state_dir().ok()?;
    let dedupe = tool_use_id(raw);
    observe_pre_tool_use_at(
        &state_dir,
        session_id,
        &PreToolEvent {
            tool_name: &payload.tool_name,
            command: &payload.command,
            tool_input: payload.tool_input.as_ref(),
            dedupe_id: dedupe.as_deref(),
            now_ms: now_ms(),
        },
        enabled,
    )
}

/// Production `PostToolUse` entry.
pub(super) fn record_post_tool_use(payload: &super::HookPayloadView, raw: &Value) {
    let Some(session_id) = payload.session_id.as_deref() else {
        return;
    };
    if let Ok(state_dir) = crate::daemon::default_state_dir() {
        record_post_tool_use_at(
            &state_dir,
            session_id,
            &payload.tool_name,
            &payload.command,
            raw,
        );
    }
}

/// Production `PostToolUseFailure` entry.
pub(super) fn record_post_tool_failure(
    payload: &super::HookPayloadView,
    _raw: &Value,
) -> Option<String> {
    let session_id = payload.session_id.as_deref()?;
    let enabled = effective_enabled();
    if !enabled {
        return None;
    }
    let state_dir = crate::daemon::default_state_dir().ok()?;
    record_post_tool_failure_at(&state_dir, session_id, now_ms(), enabled)
}

/// Production `UserPromptSubmit` reset entry from raw stdin JSON.
pub(super) fn reset_from_raw(stdin: &str) {
    let Some(session_id) = session_id_from_raw(stdin) else {
        return;
    };
    if let Ok(state_dir) = crate::daemon::default_state_dir() {
        reset_streak_at(&state_dir, &session_id);
    }
}

/// Production `SessionEnd` cleanup entry from raw stdin JSON.
pub(super) fn cleanup_from_raw(stdin: &str) {
    let Some(session_id) = session_id_from_raw(stdin) else {
        return;
    };
    if let Ok(state_dir) = crate::daemon::default_state_dir() {
        cleanup_at(&state_dir, &session_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;
    use serde_json::json;

    fn pre_cmd(dir: &Path, sid: &str, cmd: &str, now_ms: u64) -> Option<String> {
        observe_pre_tool_use_at(
            dir,
            sid,
            &PreToolEvent {
                tool_name: "Bash",
                command: cmd,
                tool_input: None,
                dedupe_id: None,
                now_ms,
            },
            true,
        )
    }

    fn pre_edit(dir: &Path, sid: &str, tool: &str, input: &Value, now_ms: u64) -> Option<String> {
        observe_pre_tool_use_at(
            dir,
            sid,
            &PreToolEvent {
                tool_name: tool,
                command: "",
                tool_input: Some(input),
                dedupe_id: None,
                now_ms,
            },
            true,
        )
    }

    #[test]
    fn healthy_single_long_ci_watch_emits_none() {
        let dir = TemporaryDirectory::new().unwrap();
        let sid = "s-healthy-watch";
        assert_eq!(pre_cmd(dir.path(), sid, "./push", 1_000), None);
        assert_eq!(
            pre_cmd(dir.path(), sid, "gh run watch 12345 --exit-status", 2_000),
            None
        );
        for i in 0..10 {
            assert_eq!(
                pre_cmd(dir.path(), sid, "gh pr checks 4974", 3_000 + i * 1_000),
                None,
                "read-only status check #{i} must not trigger stall hint"
            );
        }
    }

    #[test]
    fn one_legitimate_fix_and_retry_emits_none() {
        let dir = TemporaryDirectory::new().unwrap();
        let sid = "s-legit-fix";
        for (idx, cmd) in [
            "./push",
            "gh run watch 100",
            "git push origin HEAD",
            "gh pr checks 42 --watch",
        ]
        .iter()
        .enumerate()
        {
            assert_eq!(
                pre_cmd(dir.path(), sid, cmd, (idx as u64 + 1) * 1_000),
                None,
                "legitimate fix+retry step {cmd} must stay silent"
            );
        }
    }

    #[test]
    fn two_gh_run_reruns_emit_self_contained_soft_hint_and_dedupe_tool_id() {
        let dir = TemporaryDirectory::new().unwrap();
        let sid = "s-rerun";
        let rerun = |id: &str, now_ms: u64| {
            observe_pre_tool_use_at(
                dir.path(),
                sid,
                &PreToolEvent {
                    tool_name: "Bash",
                    command: "gh run rerun 111 --failed",
                    tool_input: None,
                    dedupe_id: Some(id),
                    now_ms,
                },
                true,
            )
        };
        assert_eq!(rerun("id-1", 1_000), None);
        // Redelivering the same tool_use_id must not double-count.
        assert_eq!(rerun("id-1", 1_500), None);
        let hint = rerun("id-2", 2_000).expect("second gh run rerun must emit soft hint");
        assert!(hint.contains("[clud stall-hint]"), "{hint}");
        assert!(hint.contains("2"), "{hint}");
        assert!(hint.contains("/clud-step-back"), "{hint}");
        assert!(
            hint.contains("parallel read-only") && hint.contains("meta-issue"),
            "hint must carry inline fallback for SessionOnly launches: {hint}"
        );
        assert!(hint.contains(ENV_NAME), "{hint}");
    }

    #[test]
    fn three_push_and_watch_cycles_emit_soft_hint() {
        let dir = TemporaryDirectory::new().unwrap();
        let sid = "s-push-watch";
        let mut t = 1_000;
        for cycle in 0..2 {
            assert_eq!(pre_cmd(dir.path(), sid, "./push", t), None, "cycle {cycle}");
            t += 1_000;
            assert_eq!(
                pre_cmd(
                    dir.path(),
                    sid,
                    "clud tool run github/pr_merge_watch.py -- 4974",
                    t,
                ),
                None,
                "cycle {cycle} watch"
            );
            t += 1_000;
        }
        assert_eq!(
            pre_cmd(dir.path(), sid, "git -C /repo push origin feat", t),
            None
        );
        let hint = pre_cmd(
            dir.path(),
            sid,
            "clud tool run wait/until.py -- --cmd 'gh pr checks'",
            t + 1_000,
        )
        .expect("3rd push+watch cycle must emit soft hint");
        assert!(hint.contains("[clud stall-hint]"), "{hint}");
        assert!(hint.contains("/clud-step-back"), "{hint}");
    }

    #[test]
    fn four_watches_with_cancels_and_log_inspections_emit_soft_hint() {
        let dir = TemporaryDirectory::new().unwrap();
        let sid = "s-watch-churn";
        for (i, cmd) in [
            "gh run watch 1",
            "gh run cancel 1",
            "gh run watch 2",
            "gh run view 2 --log-failed",
            "gh run watch 3",
        ]
        .iter()
        .enumerate()
        {
            assert_eq!(
                pre_cmd(dir.path(), sid, cmd, (i as u64 + 1) * 1_000),
                None,
                "step {i} ({cmd}) should still be below threshold"
            );
        }
        let hint = pre_cmd(dir.path(), sid, "python run_watch.py 4", 9_000)
            .expect("4th watch with cancel+log-failed must emit soft hint");
        assert!(hint.contains("[clud stall-hint]"), "{hint}");
    }

    #[test]
    fn narrow_edit_verify_whack_a_mole_fires_at_five_on_one_file() {
        let dir = TemporaryDirectory::new().unwrap();
        let sid = "s-narrow";
        let edit_a = json!({"file_path": "/repo/src/lib.rs"});
        let mut t = 1_000;
        for cycle in 1..=4 {
            assert_eq!(pre_edit(dir.path(), sid, "Edit", &edit_a, t), None);
            t += 1_000;
            assert_eq!(
                pre_cmd(dir.path(), sid, "soldr cargo test -p core", t),
                None,
                "cycle {cycle} must be below threshold"
            );
            t += 1_000;
        }
        assert_eq!(pre_edit(dir.path(), sid, "Edit", &edit_a, t), None);
        let hint = pre_cmd(dir.path(), sid, "soldr cargo test -p core", t + 1_000)
            .expect("5th narrow edit-verify cycle must emit soft hint");
        assert!(hint.contains("5"), "{hint}");
        assert!(hint.contains("/clud-step-back"), "{hint}");
    }

    #[test]
    fn narrow_apply_patch_fires_across_two_files_and_resets_when_broadening_to_three() {
        let dir = TemporaryDirectory::new().unwrap();
        let patch_a = json!({"input": "*** Begin Patch\n*** Update File: src/a.rs\n*** End Patch"});
        let patch_b = json!({"input": "*** Begin Patch\n*** Update File: src/b.rs\n*** End Patch"});
        for cycle in 1..=5_u64 {
            let patch = if cycle % 2 == 1 { &patch_a } else { &patch_b };
            assert_eq!(
                pre_edit(dir.path(), "s-patch", "apply_patch", patch, cycle * 2_000),
                None
            );
            let res = observe_pre_tool_use_at(
                dir.path(),
                "s-patch",
                &PreToolEvent {
                    tool_name: "exec_command",
                    command: "npm test",
                    tool_input: None,
                    dedupe_id: None,
                    now_ms: cycle * 2_000 + 500,
                },
                true,
            );
            assert_eq!(res.is_some(), cycle == 5, "cycle {cycle}");
        }

        // Broadening to 3 distinct files resets the narrow streak.
        let files = [
            json!({"file_path": "/repo/src/a.rs"}),
            json!({"file_path": "/repo/src/b.rs"}),
            json!({"file_path": "/repo/src/c.rs"}),
            json!({"file_path": "/repo/src/a.rs"}),
            json!({"file_path": "/repo/src/b.rs"}),
        ];
        for (i, input) in files.iter().enumerate() {
            let t = (i as u64 + 1) * 2_000;
            assert_eq!(pre_edit(dir.path(), "s-broad", "Edit", input, t), None);
            assert_eq!(
                pre_cmd(dir.path(), "s-broad", "pytest tests/unit", t + 500),
                None,
                "broadening across 3 files must not trip narrow-file hint at step {i}"
            );
        }
    }

    #[test]
    fn consecutive_failures_fire_at_four_and_passing_verify_resets_but_edit_does_not() {
        let dir = TemporaryDirectory::new().unwrap();
        let sid = "s-fail-streak";
        for i in 1..=3 {
            assert_eq!(
                record_post_tool_failure_at(dir.path(), sid, i * 1_000, true),
                None
            );
            // Intervening Edit PostToolUse must NOT clear the failure streak.
            record_post_tool_use_at(dir.path(), sid, "Edit", "", &json!({}));
        }
        let hint = record_post_tool_failure_at(dir.path(), sid, 4_000, true)
            .expect("4th consecutive failure must emit soft hint");
        assert!(hint.contains("[clud stall-hint]"), "{hint}");
        assert!(hint.contains("4"), "{hint}");

        let sid2 = "s-fail-reset";
        for i in 1..=3 {
            assert_eq!(
                record_post_tool_failure_at(dir.path(), sid2, i * 1_000, true),
                None
            );
        }
        record_post_tool_use_at(dir.path(), sid2, "Bash", "soldr cargo test", &json!({}));
        for i in 4..=6 {
            assert_eq!(
                record_post_tool_failure_at(dir.path(), sid2, i * 1_000, true),
                None,
                "after passing verify reset, failure #{i} must not trigger"
            );
        }
    }

    #[test]
    fn cooldown_and_max_hints_per_session_are_enforced() {
        let dir = TemporaryDirectory::new().unwrap();
        let sid = "s-cooldown";
        assert_eq!(pre_cmd(dir.path(), sid, "gh run rerun 1", 1_000), None);
        assert!(pre_cmd(dir.path(), sid, "gh run rerun 1", 2_000).is_some());
        // Within cooldown (<25 calls AND <15 min): suppressed.
        assert_eq!(pre_cmd(dir.path(), sid, "gh run rerun 1", 3_000), None);
        // After 15 min elapsed -> hint #2 fires.
        assert!(pre_cmd(dir.path(), sid, "gh run rerun 1", 2_000 + COOLDOWN_MS).is_some());
        // After 25 calls -> hint #3 fires.
        let mut t = 2_000 + COOLDOWN_MS + 1_000;
        for _ in 0..COOLDOWN_CALLS - 1 {
            let read_ev = PreToolEvent {
                tool_name: "Read",
                command: "",
                tool_input: None,
                dedupe_id: None,
                now_ms: t,
            };
            assert_eq!(
                observe_pre_tool_use_at(dir.path(), sid, &read_ev, true),
                None
            );
            t += 100;
        }
        assert!(pre_cmd(dir.path(), sid, "gh run rerun 1", t + 100).is_some());
        // Hint #4 is blocked forever by MAX_HINTS_PER_SESSION (3).
        assert_eq!(
            pre_cmd(dir.path(), sid, "gh run rerun 1", t + COOLDOWN_MS * 2),
            None
        );
    }

    #[test]
    fn user_prompt_reset_and_session_end_cleanup_clear_counters() {
        let dir = TemporaryDirectory::new().unwrap();
        assert_eq!(
            pre_cmd(dir.path(), "s-reset", "gh run rerun 1", 1_000),
            None
        );
        reset_streak_at(dir.path(), "s-reset");
        assert_eq!(
            pre_cmd(dir.path(), "s-reset", "gh run rerun 1", 2_000),
            None,
            "UserPromptSubmit reset must clear prior rerun count"
        );

        assert_eq!(
            pre_cmd(dir.path(), "s-clean", "gh run rerun 1", 1_000),
            None
        );
        cleanup_at(dir.path(), "s-clean");
        assert_eq!(
            pre_cmd(dir.path(), "s-clean", "gh run rerun 1", 2_000),
            None,
            "SessionEnd cleanup must remove prior state"
        );
    }

    #[test]
    fn opt_out_fail_open_and_text_segments_never_emit() {
        let disabled_settings = json!({"hooks": {"stall_hint": false}});
        let enabled_settings = json!({"hooks": {"stall_hint": true}});
        assert!(!enabled_from(Some("0"), Some(&enabled_settings)));
        assert!(!enabled_from(Some("false"), Some(&enabled_settings)));
        assert!(enabled_from(Some("1"), Some(&disabled_settings)));
        assert!(!enabled_from(None, Some(&disabled_settings)));
        assert!(enabled_from(None, None));

        let dir = TemporaryDirectory::new().unwrap();
        let rerun = |t| PreToolEvent {
            tool_name: "Bash",
            command: "gh run rerun 1",
            tool_input: None,
            dedupe_id: None,
            now_ms: t,
        };
        assert_eq!(
            observe_pre_tool_use_at(dir.path(), "s-off", &rerun(1_000), false),
            None
        );
        assert_eq!(
            observe_pre_tool_use_at(dir.path(), "s-off", &rerun(2_000), false),
            None
        );
        assert_eq!(
            observe_pre_tool_use_at(dir.path(), "", &rerun(1_000), true),
            None
        );

        let corrupt_path = session_file(dir.path(), "s-corrupt");
        std::fs::create_dir_all(corrupt_path.parent().unwrap()).unwrap();
        std::fs::write(&corrupt_path, b"{not valid json").unwrap();
        assert_eq!(
            pre_cmd(dir.path(), "s-corrupt", "gh run rerun 1", 1_000),
            None
        );

        for i in 1..=4 {
            assert_eq!(
                pre_cmd(dir.path(), "s-echo", "echo 'gh run rerun 123'", i * 1_000),
                None
            );
            assert_eq!(
                pre_cmd(
                    dir.path(),
                    "s-echo-dispatch",
                    "echo 'ghd gh workflow run auto-release.yml'",
                    i * 1_000,
                ),
                None
            );
        }
    }

    #[test]
    fn two_gh_workflow_run_dispatches_emit_soft_hint_with_ghd_and_fixer_guidance() {
        let dir = TemporaryDirectory::new().unwrap();
        let sid = "s-workflow-dispatch";
        assert_eq!(
            pre_cmd(
                dir.path(),
                sid,
                "gh workflow run auto-release.yml -f tag=2.8.89",
                1_000,
            ),
            None
        );
        let hint = pre_cmd(
            dir.path(),
            sid,
            "gh workflow run auto-release.yml -f tag=2.8.89",
            2_000,
        )
        .expect("second gh workflow run dispatch must emit soft hint");
        assert!(hint.contains("[clud stall-hint]"), "{hint}");
        assert!(hint.contains('2'), "{hint}");
        assert!(hint.contains("/clud-step-back"), "{hint}");
        assert!(
            hint.contains("parallel read-only") && hint.contains("meta-issue"),
            "hint must preserve inline fallback guidance: {hint}"
        );
        assert!(hint.contains(ENV_NAME), "{hint}");
        assert!(
            hint.contains("ghd") && hint.to_ascii_lowercase().contains("failure history"),
            "hint must mention ghd failure-history queries: {hint}"
        );
        assert!(
            hint.to_ascii_lowercase().contains("fixer subagent")
                && hint.to_ascii_lowercase().contains("sibling instances"),
            "hint must mention launching a fixer subagent for all sibling instances: {hint}"
        );
        assert!(
            hint.to_ascii_lowercase().contains("relaxed merge rules"),
            "hint must mention Relaxed Merge Rules: {hint}"
        );
    }

    #[test]
    fn two_ghd_gh_workflow_run_dispatches_emit_soft_hint_and_reset_clears_counter() {
        let dir = TemporaryDirectory::new().unwrap();
        let sid = "s-ghd-dispatch";
        assert_eq!(
            pre_cmd(
                dir.path(),
                sid,
                "ghd gh workflow run auto-release.yml -f tag=2.8.89",
                1_000,
            ),
            None
        );
        let hint = pre_cmd(
            dir.path(),
            sid,
            "/usr/local/bin/ghd gh workflow run auto-release.yml -f tag=2.8.89",
            2_000,
        )
        .expect("second ghd gh workflow run dispatch must emit soft hint");
        assert!(hint.contains("[clud stall-hint]"), "{hint}");
        assert!(hint.contains("ghd"), "{hint}");

        // Mixed gh + ghd gh workflow dispatches share the same counter.
        let sid_mixed = "s-mixed-dispatch";
        assert_eq!(
            pre_cmd(
                dir.path(),
                sid_mixed,
                "gh workflow run auto-release.yml",
                1_000,
            ),
            None
        );
        assert!(
            pre_cmd(
                dir.path(),
                sid_mixed,
                "ghd gh workflow run auto-release.yml",
                2_000,
            )
            .is_some(),
            "gh + ghd gh workflow dispatches must share the same counter"
        );

        // UserPromptSubmit reset clears the dispatch counter.
        let sid_reset = "s-dispatch-reset";
        assert_eq!(
            pre_cmd(
                dir.path(),
                sid_reset,
                "ghd gh workflow run auto-release.yml",
                1_000,
            ),
            None
        );
        reset_streak_at(dir.path(), sid_reset);
        assert_eq!(
            pre_cmd(
                dir.path(),
                sid_reset,
                "ghd gh workflow run auto-release.yml",
                2_000,
            ),
            None,
            "UserPromptSubmit reset must clear prior dispatch count"
        );
    }

    #[test]
    fn ghd_gh_ci_commands_and_waits_classify_identically_to_gh() {
        for (ghd_cmd, gh_cmd) in [
            ("ghd gh run rerun 111 --failed", "gh run rerun 111 --failed"),
            ("ghd gh run cancel 111", "gh run cancel 111"),
            ("ghd gh run watch 111", "gh run watch 111"),
            (
                "ghd gh run view 111 --log-failed",
                "gh run view 111 --log-failed",
            ),
            ("ghd gh pr checks 42 --watch", "gh pr checks 42 --watch"),
            (
                "ghd gh workflow run auto-release.yml",
                "gh workflow run auto-release.yml",
            ),
        ] {
            let ghd_actions = classify_ci_actions(ghd_cmd);
            let gh_actions = classify_ci_actions(gh_cmd);
            assert!(
                gh_actions.any(),
                "expected `{gh_cmd}` to classify as a CI action"
            );
            assert_eq!(
                ghd_actions, gh_actions,
                "`{ghd_cmd}` must classify identically to `{gh_cmd}`"
            );
        }

        assert!(classify_ci_actions("ghd pr-wait talos-hq/clud#42 --timeout 1800").watch);
        assert!(classify_ci_actions("ghd wait run talos-hq/clud#123 --until completed").watch);

        // Two ghd gh run reruns emit the soft hint just like gh run rerun.
        let dir = TemporaryDirectory::new().unwrap();
        let sid = "s-ghd-rerun";
        assert_eq!(
            pre_cmd(dir.path(), sid, "ghd gh run rerun 111 --failed", 1_000),
            None
        );
        let hint = pre_cmd(dir.path(), sid, "ghd gh run rerun 222 --failed", 2_000)
            .expect("second ghd gh run rerun must emit soft hint");
        assert!(hint.contains("[clud stall-hint]"), "{hint}");

        // Watch churn counts ghd waits + ghd gh cancels + dispatches.
        let sid_churn = "s-ghd-watch-churn";
        for (i, cmd) in [
            "ghd pr-wait talos-hq/clud#42",
            "ghd gh run cancel 1",
            "ghd wait run talos-hq/clud#2 --until completed",
            "ghd gh workflow run auto-release.yml",
            "ghd pr-wait talos-hq/clud#42",
        ]
        .iter()
        .enumerate()
        {
            assert_eq!(
                pre_cmd(dir.path(), sid_churn, cmd, (i as u64 + 1) * 1_000),
                None,
                "step {i} ({cmd}) should still be below watch-churn threshold"
            );
        }
        let churn_hint = pre_cmd(
            dir.path(),
            sid_churn,
            "ghd wait run talos-hq/clud#3 --until completed",
            9_000,
        )
        .expect("4th ghd watch with cancel+dispatch must emit soft hint");
        assert!(churn_hint.contains("[clud stall-hint]"), "{churn_hint}");
    }

    #[test]
    fn legacy_ledger_without_dispatches_deserializes_cleanly() {
        let raw = r#"{"total_calls":3,"reruns":1,"cancels":0,"ci_watches":1,"log_inspections":0,"pushes":1}"#;
        let ledger: Ledger = serde_json::from_str(raw).expect("legacy ledger must deserialize");
        assert_eq!(ledger.total_calls, 3);
        assert_eq!(ledger.reruns, 1);
        assert_eq!(ledger.dispatches, 0);
    }
}
