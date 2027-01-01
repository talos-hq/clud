//! Toasts through Claude Code's own status line (#1189).
//!
//! In subprocess mode clud never sees the child's output, so it cannot draw
//! into the terminal grid. Claude Code, however, renders a `statusLine`
//! command's output in its own footer, anchored and never overlapping. clud
//! injects a `statusLine` that runs `clud statusline`, which:
//!
//! 1. runs the user's own status-line command (if any) with the same stdin
//!    and prints its output first, so the user's line is never replaced;
//! 2. appends clud's live toast, read from a small per-session state file
//!    that [`StatusStateWriter`] keeps current.
//!
//! Expiry is data, not a timer: the file carries `expires_ms`, and a toast
//! whose writer died is ignored once `updated_ms` goes stale.

use crate::backend::ProviderName;
use crate::sync::{Deadline, Mutex, MutexGuard, WaitError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use running_process::{
    CommandSpec, NativeProcess, ProcessConfig, ReadStatus, StderrMode, StdinMode, StreamKind,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Severity, ToastBoard, ToastEvent};

pub const SUBCOMMAND: &str = "statusline";

/// Claude Code's minimum `refreshInterval`-scale cadence that keeps an idle
/// session's toast current and lets expiry show within ~2 s.
pub const REFRESH_INTERVAL_SECS: u64 = 2;

/// A non-expiring toast whose writer has not refreshed it for this long is
/// treated as orphaned (its session died without cleaning up).
pub const STALE_AFTER: Duration = Duration::from_secs(90);

/// Upper bound on the user's chained status-line command.
const CHAIN_DEADLINE: Duration = Duration::from_secs(5);

/// Marker that identifies a status-line command clud generated, so a
/// discovered user command that is already clud's is never chained into
/// itself.
const MARKER: &str = " statusline --session-pid ";

/// Printed in place of the user's status line when Windows has no Git Bash
/// to run it (#1371). The command is authored for Git Bash, as Claude Code
/// runs it there; `cmd.exe` would mis-run it, so clud says why it is missing
/// instead of silently dropping it.
const NO_GIT_BASH_NOTICE: &str = "\x1b[38;5;214mclud \u{b7} statusLine skipped: Git Bash not found; set CLAUDE_CODE_GIT_BASH_PATH to Git's bin\\bash.exe\x1b[0m";

pub fn state_path(state_dir: &Path, session_pid: u32) -> PathBuf {
    state_dir.join("toasts").join(format!("{session_pid}.json"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusState {
    pub updated_ms: u64,
    #[serde(default)]
    pub owner_identity: Option<crate::process_identity::ProcessIdentity>,
    #[serde(default)]
    pub launch_nonce: String,
    #[serde(default)]
    pub provider_label: Option<String>,
    pub toast: Option<StatusToast>,
    /// Provider-reported usage observed by clud's own bridge. This is kept
    /// separate from transient toasts: the model/token strip is persistent
    /// session state, not an alert competing for the one toast slot.
    #[serde(default)]
    pub usage: Option<StatusUsage>,
    /// Aggregate gateway redaction counters; never contains tokens or credentials.
    #[serde(default)]
    pub redaction: Option<crate::secret_redaction::reversible::Counts>,
    /// Efforts of recent gateway/bridge requests (#1464), pruned to
    /// [`EFFORT_WINDOW`]. Only present when clud's gateway is in the path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<EffortEvent>,
}

/// How far back the per-agent effort mix looks.
pub const EFFORT_WINDOW: Duration = Duration::from_secs(10 * 60);
/// Upper bound on retained effort events, keeping the state file small.
const EFFORT_EVENT_CAP: usize = 256;

/// One request's `output_config.effort`, as the gateway saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffortEvent {
    pub ms: u64,
    pub level: String,
    /// Sent by a subagent (`x-claude-code-agent-id`) rather than the main
    /// session.
    #[serde(default)]
    pub agent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusToast {
    pub text: String,
    pub severity: Severity,
    pub expires_ms: Option<u64>,
}

/// A bounded, non-sensitive snapshot suitable for Claude's status-line
/// callback. All counts are provider terminal counts; callers must leave the
/// field absent instead of estimating from prompt text or status callbacks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusUsage {
    pub provider: ProviderName,
    pub model: String,
    pub request_count: u64,
    pub cached_input_tokens: u64,
    pub uncached_input_tokens: u64,
    pub output_tokens: u64,
    pub cache_health: String,
    /// Optional degradation indicator when an auxiliary (`agent`/`side`)
    /// conversation is `degraded` or `fuse_tripped` while `cache_health`
    /// remains scoped to `main` (#3397).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auxiliary_cache_health: Option<String>,
    /// Bumped when `/clear` resets the bridge totals (#2045); counts only
    /// increase within one generation.
    #[serde(default)]
    pub generation: u64,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[derive(Debug, Default)]
struct UsageSlot {
    generation: u64,
    usage: Option<StatusUsage>,
}

/// See [`StatusStateWriter::lock_state`].
const STATE_LOCK_BUDGET: Duration = Duration::from_secs(2);
/// See [`StatusStateWriter::write`].
const FILE_WRITE_BUDGET: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
struct StatusWriterState {
    board: ToastBoard,
    usage: UsageSlot,
    redaction: Option<crate::secret_redaction::reversible::Counts>,
    efforts: Vec<EffortEvent>,
}

/// Keeps a session's state file in step with its toasts. Removes the file on
/// drop so a finished session never leaves a toast behind.
#[derive(Debug)]
pub struct StatusStateWriter {
    path: PathBuf,
    owner_identity: Option<crate::process_identity::ProcessIdentity>,
    launch_nonce: String,
    provider_label: String,
    state: Mutex<StatusWriterState>,
    file_write: Mutex<()>,
}

impl StatusStateWriter {
    pub fn new(path: PathBuf) -> Self {
        Self::new_with_provider(path, &ProviderName::Claude)
    }

    pub fn new_with_provider(path: PathBuf, provider: &ProviderName) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_NONCE: AtomicU64 = AtomicU64::new(0);
        let mut random = [0u8; 16];
        let nonce = if kernal_api::random::SecureRandom::fill(&mut random).is_ok() {
            format!("{:032x}", u128::from_le_bytes(random))
        } else {
            format!(
                "{}-{}-{}",
                std::process::id(),
                now_ms(),
                NEXT_NONCE.fetch_add(1, Ordering::Relaxed)
            )
        };
        let writer = Self {
            path,
            owner_identity: crate::process_identity::ProcessIdentity::observe(std::process::id()),
            launch_nonce: nonce,
            provider_label: provider.to_string(),
            state: Mutex::new(StatusWriterState::default()),
            file_write: Mutex::new(()),
        };
        let _ = writer.write();
        writer
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return the newest bridge-owned snapshot without touching disk. The
    /// PTY compositor reads this shared value directly; only the Claude
    /// status-line callback needs the serialized state file.
    pub fn usage_snapshot(&self) -> Result<Option<StatusUsage>, WaitError> {
        Ok(self.lock_state()?.usage.usage.clone())
    }

    pub fn effective_usage_snapshot(&self) -> Result<Option<StatusUsage>, WaitError> {
        Ok(self
            .usage_snapshot()?
            .or_else(|| read_live_usage(&self.path, now_ms())))
    }

    /// Apply `event` and rewrite the file. Every publish refreshes
    /// `updated_ms`, which is the heartbeat that keeps a live toast fresh.
    pub fn publish(&self, event: ToastEvent) {
        let Ok(mut state) = self.lock_state() else {
            return;
        };
        state.board.apply(event);
        drop(state);
        let _ = self.write();
    }

    /// Replace the bridge-owned token snapshot and atomically refresh the
    /// state file. It deliberately accepts only aggregate counters and public
    /// model/provider labels, never transcript, identity, or credential data.
    pub fn publish_usage(&self, usage: StatusUsage) {
        {
            let Ok(mut state) = self.lock_state() else {
                return;
            };
            let slot = &mut state.usage;
            // Bridge completion workers can finish out of order. Within one
            // generation the ledger assigns a strictly increasing request
            // count, so never let a delayed snapshot make the visible totals
            // go backwards, or resurrect a generation `/clear` retired.
            if usage.generation < slot.generation
                || slot.usage.as_ref().is_some_and(|previous| {
                    previous.generation == usage.generation
                        && previous.request_count > usage.request_count
                })
            {
                return;
            }
            slot.generation = usage.generation;
            slot.usage = Some(usage);
        }
        let _ = self.write();
    }

    /// Drop the bridge-owned snapshot when `/clear` starts a new
    /// conversation (#2045). Snapshots from older generations are refused
    /// afterwards.
    pub fn reset_usage(&self, generation: u64) {
        {
            let Ok(mut state) = self.lock_state() else {
                return;
            };
            let slot = &mut state.usage;
            if generation <= slot.generation {
                return;
            }
            *slot = UsageSlot {
                generation,
                usage: None,
            };
        }
        let _ = self.write();
    }

    /// Publish only monotonic session counters, including unknown placeholders.
    pub fn publish_redaction(&self, counts: crate::secret_redaction::reversible::Counts) {
        {
            let Ok(mut state) = self.lock_state() else {
                return;
            };
            let previous = state.redaction.get_or_insert_with(Default::default);
            for (kind, count) in counts.kinds {
                let recorded = previous.kinds.entry(kind).or_default();
                *recorded = (*recorded).max(count);
            }
            previous.unknown_tokens = previous.unknown_tokens.max(counts.unknown_tokens);
        }
        let _ = self.write();
    }

    /// Record one gateway request's effort (#1464) and refresh the file.
    pub fn record_effort(&self, level: &str, agent: bool) {
        let level: String = level.chars().filter(|c| !c.is_control()).take(16).collect();
        if level.is_empty() {
            return;
        }
        let wall = now_ms();
        {
            let Ok(mut state) = self.lock_state() else {
                return;
            };
            state.efforts.push(EffortEvent {
                ms: wall,
                level,
                agent,
            });
            prune_efforts(&mut state.efforts, wall);
        }
        let _ = self.write();
    }

    /// The state lock guards only in-memory bookkeeping (no I/O), so a
    /// waiter is behind at most a few short critical sections. The budget
    /// stays far above that: a timeout silently drops the update, and a
    /// dropped usage snapshot undercounts the statusline (#3329).
    #[track_caller]
    fn lock_state(&self) -> Result<MutexGuard<'_, StatusWriterState>, WaitError> {
        self.state.lock_for(
            Deadline::after(STATE_LOCK_BUDGET),
            Duration::from_millis(100),
        )
    }

    fn write(&self) -> io::Result<()> {
        let timeout = |error| io::Error::new(io::ErrorKind::TimedOut, error);
        // Serialize the snapshot and rename together so an older publication
        // cannot overwrite a newer one or race on the shared temporary file.
        // The holder does filesystem I/O, which a loaded host can stall for
        // well over 100 ms. Losing this lock would leave the newest snapshot
        // unwritten, so the budget covers slow disks, not just contention.
        let _write = self
            .file_write
            .lock_for(Deadline::after(FILE_WRITE_BUDGET), Duration::from_secs(1))
            .map_err(timeout)?;
        let mut current = self.lock_state().map_err(timeout)?;
        let now = Instant::now();
        let wall = now_ms();
        current.board.expire(now);
        prune_efforts(&mut current.efforts, wall);
        let visible = current.board.visible(now);
        let state = StatusState {
            updated_ms: wall,
            owner_identity: self.owner_identity,
            launch_nonce: self.launch_nonce.clone(),
            provider_label: Some(self.provider_label.clone()),
            toast: visible.map(|toast| StatusToast {
                text: toast.text().to_owned(),
                severity: toast.severity,
                expires_ms: toast.expires_at.map(|at| {
                    wall.saturating_add(
                        u64::try_from(at.saturating_duration_since(now).as_millis())
                            .unwrap_or(u64::MAX),
                    )
                }),
            }),
            usage: current.usage.usage.clone(),
            redaction: current.redaction.clone(),
            efforts: current.efforts.clone(),
        };
        drop(current);
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(&state).map_err(io::Error::other)?)?;
        std::fs::rename(&tmp, &self.path)
    }
}

fn prune_efforts(efforts: &mut Vec<EffortEvent>, now_ms: u64) {
    let window = u64::try_from(EFFORT_WINDOW.as_millis()).unwrap_or(u64::MAX);
    efforts.retain(|event| now_ms.saturating_sub(event.ms) <= window);
    if efforts.len() > EFFORT_EVENT_CAP {
        let excess = efforts.len() - EFFORT_EVENT_CAP;
        efforts.drain(..excess);
    }
}

/// Ordinal of a named effort level; `None` for anything else (for example a
/// numeric token budget), which is shown but never ranked.
fn effort_rank(level: &str) -> Option<u8> {
    match level {
        "minimal" => Some(0),
        "low" => Some(1),
        "medium" => Some(2),
        "high" => Some(3),
        "xhigh" => Some(4),
        "max" => Some(5),
        _ => None,
    }
}

fn effort_is_high(level: &str) -> bool {
    effort_rank(level).is_some_and(|rank| rank >= 3)
}

/// The main session's effort from Claude Code's statusline stdin
/// (`effort.level`, documented since Claude Code added it to the schema).
fn stdin_effort(stdin: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(stdin).ok()?;
    let effort = value.get("effort")?;
    effort
        .get("level")
        .or(Some(effort))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|level| !level.is_empty())
        .map(safe_label)
}

/// The `effort: <level> · agents: N×<level>` segment, or `None` when no
/// source knows the effort and no agent ran above it.
pub fn render_effort(
    stdin: &[u8],
    env_effort: Option<&str>,
    events: &[EffortEvent],
    now_ms: u64,
) -> Option<String> {
    let window = u64::try_from(EFFORT_WINDOW.as_millis()).unwrap_or(u64::MAX);
    let recent = || {
        events
            .iter()
            .filter(move |event| now_ms.saturating_sub(event.ms) <= window)
    };
    let session = stdin_effort(stdin)
        .or_else(|| {
            env_effort
                .map(str::trim)
                .filter(|level| !level.is_empty())
                .map(safe_label)
        })
        .or_else(|| {
            recent()
                .rfind(|event| !event.agent)
                .map(|event| safe_label(&event.level))
        });
    let session_rank = session.as_deref().and_then(effort_rank);
    let mut agents: Vec<(String, u64)> = Vec::new();
    for event in recent().filter(|event| event.agent) {
        let Some(rank) = effort_rank(&event.level) else {
            continue;
        };
        if session_rank.is_some_and(|session| rank <= session) {
            continue;
        }
        match agents.iter_mut().find(|(level, _)| *level == event.level) {
            Some((_, count)) => *count += 1,
            None => agents.push((event.level.clone(), 1)),
        }
    }
    if session.is_none() && agents.is_empty() {
        return None;
    }
    agents.sort_by_key(|(level, _)| std::cmp::Reverse(effort_rank(level)));
    let colour = |level: &str| {
        if effort_is_high(level) {
            "\x1b[1;38;5;214m"
        } else {
            "\x1b[38;5;75m"
        }
    };
    let mut parts = Vec::new();
    if let Some(level) = session.as_deref() {
        parts.push(format!("{}effort: {level}\x1b[0m", colour(level)));
    }
    if !agents.is_empty() {
        let mix = agents
            .iter()
            .map(|(level, count)| format!("{count}\u{d7}{level}"))
            .collect::<Vec<_>>()
            .join(", ");
        let top = agents[0].0.as_str();
        parts.push(format!("{}agents: {mix}\x1b[0m", colour(top)));
    }
    Some(parts.join(" \u{b7} "))
}

impl Drop for StatusStateWriter {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        super::usage_ledger::cleanup(&self.path);
    }
}

/// The toast to show at `now_ms`, or `None` when absent, expired, or orphaned.
///
/// Reconciles `StatusFile` sticky toasts (`expires_ms: None`) with `ToastHub`
/// (#3393): when `owner_identity` is recorded, a sticky toast stays visible as
/// long as the owning `clud` process is live, and disappears as soon as it
/// exits; legacy files without `owner_identity` fall back to `STALE_AFTER`.
pub fn read_live_toast(path: &Path, now_ms: u64) -> Option<StatusToast> {
    let state = read_state(path)?;
    if !state_owner_live(&state, now_ms) {
        return None;
    }
    let toast = state.toast?;
    match toast.expires_ms {
        Some(expires) if now_ms >= expires => None,
        Some(_) | None => Some(toast),
    }
}

/// Bridge usage follows the parent's heartbeat. The separately refreshed
/// transcript sidecar remains live even when a quiet parent has had no toast
/// or bridged request for more than 90 seconds.
pub fn read_live_usage(path: &Path, now_ms: u64) -> Option<StatusUsage> {
    let state = read_state(path)?;
    let live = state_owner_live(&state, now_ms);
    let bridge = live.then_some(state.usage).flatten();
    bridge.or_else(|| {
        live.then(|| super::usage_ledger::read_live(path, &state.launch_nonce, now_ms))
            .flatten()
    })
}

fn state_owner_live(state: &StatusState, now_ms: u64) -> bool {
    if let Some(identity) = state.owner_identity {
        return identity.is_live();
    }
    let stale_ms = u64::try_from(STALE_AFTER.as_millis()).unwrap_or(u64::MAX);
    now_ms.saturating_sub(state.updated_ms) <= stale_ms
}

fn read_state(path: &Path) -> Option<StatusState> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn render_line(toast: &StatusToast) -> String {
    let colour = match toast.severity {
        Severity::Info => "\x1b[38;5;75m",
        Severity::Warn => "\x1b[38;5;214m",
        Severity::Alert => "\x1b[1;38;5;203m",
    };
    let text = super::sanitize_toast_text(&toast.text);
    format!("{colour}clud \u{b7} {text}\x1b[0m")
}

/// Compact status-line representation. Keep cache reads and uncached input
/// visibly distinct: combining them hid the exact failure mode of #1226.
pub fn render_usage(usage: &StatusUsage) -> String {
    format!("\x1b[38;5;75m{}\x1b[0m", usage_summary(usage))
}

/// The same cumulative shape is used by Claude's status line and the PTY HUD.
pub fn usage_summary(usage: &StatusUsage) -> String {
    format!(
        "{} - read {} cached / {} uncached - write {}",
        safe_label(&usage.model),
        compact_tokens(usage.cached_input_tokens),
        compact_tokens(usage.uncached_input_tokens),
        compact_tokens(usage.output_tokens),
    )
}

/// Expanded PTY-overlay details. These are still bounded public counters and
/// labels, never transcript or prompt text.
pub fn usage_details(usage: &StatusUsage) -> String {
    let total = usage
        .cached_input_tokens
        .saturating_add(usage.uncached_input_tokens);
    format!(
        "{} {}\nrequests {} - read {} ({} cached / {} uncached)\nwrite {} - cache {}",
        safe_label(usage.provider.wire()),
        safe_label(&usage.model),
        usage.request_count,
        compact_tokens(total),
        compact_tokens(usage.cached_input_tokens),
        compact_tokens(usage.uncached_input_tokens),
        compact_tokens(usage.output_tokens),
        safe_label(&usage.cache_health),
    )
}

/// Bounded title-fallback label for terminals without an in-grid HUD.
pub fn usage_title(usage: &StatusUsage) -> String {
    format!(
        "{} - {}",
        safe_label(&usage.model),
        safe_label(&usage.cache_health)
    )
}

fn safe_label(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).take(96).collect()
}

pub(crate) fn compact_tokens(value: u64) -> String {
    match value {
        0..=999 => value.to_string(),
        1_000..=999_999 => format_one_decimal(value, 1_000, "K"),
        1_000_000..=999_999_999 => format_one_decimal(value, 1_000_000, "M"),
        _ => format_one_decimal(value, 1_000_000_000, "B"),
    }
}

fn format_one_decimal(value: u64, divisor: u64, suffix: &str) -> String {
    let tenths = value.saturating_mul(10) / divisor;
    let whole = tenths / 10;
    let fraction = tenths % 10;
    if fraction == 0 {
        format!("{whole}{suffix}")
    } else {
        format!("{whole}.{fraction}{suffix}")
    }
}

/// The `statusLine.command` string Claude Code runs. `None` when a path would
/// need quoting we cannot express portably. On Windows paths use forward
/// slashes, which both Git Bash and `cmd` accept.
pub fn statusline_command(
    exe: &Path,
    session_pid: u32,
    state_dir: &Path,
    chain: Option<&str>,
    windows: bool,
) -> Option<String> {
    let render = |path: &Path| {
        let text = path.to_string_lossy().into_owned();
        if windows {
            crate::path_norm::slash_separators(&text)
        } else {
            text
        }
    };
    let (exe, dir) = (render(exe), render(state_dir));
    if [&exe, &dir]
        .iter()
        .any(|s| s.contains('"') || s.contains('$') || s.contains('`'))
    {
        return None;
    }
    let mut command = format!("\"{exe}\"{MARKER}{session_pid} --state-dir \"{dir}\"");
    if let Some(chain) = chain {
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(chain);
        command.push_str(&format!(" --chain-b64 {encoded}"));
    }
    Some(command)
}

pub fn decode_chain(encoded: &str) -> Option<String> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded.trim())
        .ok()?;
    String::from_utf8(bytes).ok()
}

/// The user command to chain from a discovered `statusLine` setting.
pub fn chained_command(user: Option<&Value>) -> Option<String> {
    let user = user?;
    if user
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("command")
        != "command"
    {
        return None;
    }
    let command = user.get("command").and_then(Value::as_str)?.trim();
    (!command.is_empty() && !command.contains(MARKER)).then(|| command.to_string())
}

/// clud's `statusLine` value, keeping the user's other fields (padding and
/// friends) and never slowing a faster refresh the user already chose.
pub fn compose_setting(user: Option<&Value>, command: String) -> Value {
    let mut object = user.and_then(Value::as_object).cloned().unwrap_or_default();
    let refresh = object
        .get("refreshInterval")
        .and_then(Value::as_u64)
        .filter(|r| *r > 0)
        .map_or(REFRESH_INTERVAL_SECS, |r| r.min(REFRESH_INTERVAL_SECS));
    object.insert("type".into(), Value::from("command"));
    object.insert("command".into(), Value::from(command));
    object.insert("refreshInterval".into(), Value::from(refresh));
    Value::Object(object)
}

/// The user's effective `statusLine`, by Claude Code's precedence: an explicit
/// `--settings` document, then the project's `settings.local.json` and
/// `settings.json`, then `~/.claude/settings.json`.
pub fn discover_user_statusline(
    explicit_settings: Option<&Value>,
    project_dir: &Path,
    home: Option<&Path>,
) -> Option<Value> {
    if let Some(value) = explicit_settings.and_then(|s| s.get("statusLine")) {
        return Some(value.clone());
    }
    let home_claude = home.map(|h| h.join(".claude"));
    for dir in project_dir.ancestors() {
        let claude = dir.join(".claude");
        if home_claude.as_deref() == Some(claude.as_path()) {
            break;
        }
        let local = claude.join("settings.local.json");
        let shared = claude.join("settings.json");
        if !local.is_file() && !shared.is_file() {
            continue;
        }
        if let Some(found) = read_statusline(&local).or_else(|| read_statusline(&shared)) {
            return Some(found);
        }
        break;
    }
    home_claude.and_then(|dir| read_statusline(&dir.join("settings.json")))
}

fn read_statusline(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value.get("statusLine").cloned()
}

/// Arguments of the hidden `clud statusline` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunArgs {
    pub session_pid: u32,
    pub state_dir: PathBuf,
    pub chain_b64: Option<String>,
}

/// Entry point for `clud statusline`. Always exits 0: a failing status line
/// must never disturb the session that renders it.
pub fn run(args: &RunArgs) -> i32 {
    let mut input = Vec::new();
    let _ = io::stdin().read_to_end(&mut input);
    let mut out = Vec::new();
    render_into(&mut out, args, &input, now_ms());
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(&out);
    let _ = stdout.flush();
    0
}

/// Everything `run` prints, separated from stdio for tests.
pub fn render_into(out: &mut Vec<u8>, args: &RunArgs, stdin: &[u8], now_ms: u64) {
    let env_effort = std::env::var("CLAUDE_EFFORT").ok();
    render_into_with_effort_env(out, args, stdin, now_ms, env_effort.as_deref());
}

/// [`render_into`] with `CLAUDE_EFFORT` injected, so tests never mutate the
/// process environment.
pub fn render_into_with_effort_env(
    out: &mut Vec<u8>,
    args: &RunArgs,
    stdin: &[u8],
    now_ms: u64,
    env_effort: Option<&str>,
) {
    if let Some(chain) = args.chain_b64.as_deref().and_then(decode_chain) {
        render_chain(out, chain_spec(&chain), stdin);
    }
    let path = state_path(&args.state_dir, args.session_pid);
    let state = read_state(&path);
    let usage = state
        .as_ref()
        .filter(|state| state_owner_live(state, now_ms))
        .and_then(|state| state.usage.clone())
        .or_else(|| {
            let state = state.as_ref()?;
            if !state_owner_live(state, now_ms) {
                return None;
            }
            let value: Value = serde_json::from_slice(stdin).ok()?;
            let transcript = value.get("transcript_path")?.as_str()?;
            let model = claude_status_model(stdin).unwrap_or_default();
            super::usage_ledger::update(
                &path,
                &state.launch_nonce,
                Path::new(transcript),
                &state
                    .provider_label
                    .as_deref()
                    .map_or(ProviderName::Claude, ProviderName::from),
                &model,
                now_ms,
            )
        });
    if let Some(usage) = usage {
        out.extend_from_slice(render_usage(&usage).as_bytes());
        out.push(b'\n');
    } else if let Some(model) = claude_status_model(stdin) {
        out.extend_from_slice(format!("\x1b[38;5;75m{}\x1b[0m", safe_label(&model)).as_bytes());
        out.push(b'\n');
    }
    if let Some(counts) = state
        .as_ref()
        .filter(|state| state_owner_live(state, now_ms))
        .and_then(|state| state.redaction.as_ref())
    {
        let total = counts
            .kinds
            .values()
            .fold(0_u64, |sum, count| sum.saturating_add(*count));
        out.extend_from_slice(
            format!(
                "secrets tokenized: {total} · unknown placeholders: {}\n",
                counts.unknown_tokens
            )
            .as_bytes(),
        );
    }
    let events = state
        .as_ref()
        .filter(|state| state_owner_live(state, now_ms))
        .map(|state| state.efforts.as_slice())
        .unwrap_or_default();
    if let Some(effort) = render_effort(stdin, env_effort, events, now_ms) {
        out.extend_from_slice(effort.as_bytes());
        out.push(b'\n');
    }
    if let Some(toast) = read_live_toast(&path, now_ms) {
        out.extend_from_slice(render_line(&toast).as_bytes());
        out.push(b'\n');
    }
}

/// The user's line, or [`NO_GIT_BASH_NOTICE`] when there is no shell that can
/// run it (`spec` is `None`).
fn render_chain(out: &mut Vec<u8>, spec: Option<CommandSpec>, stdin: &[u8]) {
    let Some(spec) = spec else {
        out.extend_from_slice(NO_GIT_BASH_NOTICE.as_bytes());
        out.push(b'\n');
        return;
    };
    if let Some(user) = run_chain_spec(spec, stdin) {
        let trimmed = trim_trailing_newlines(&user);
        if !trimmed.is_empty() {
            out.extend_from_slice(trimmed);
            out.push(b'\n');
        }
    }
}

fn claude_status_model(stdin: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(stdin).ok()?;
    value
        .pointer("/model/display_name")
        .or_else(|| value.pointer("/model/id"))
        .and_then(Value::as_str)
        .filter(|model| !model.trim().is_empty())
        .map(str::to_string)
}

fn trim_trailing_newlines(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && matches!(bytes[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    &bytes[..end]
}

/// Run the user's status-line command with Claude's session JSON on stdin and
/// return its stdout. Stderr is captured separately and dropped, as Claude
/// Code itself ignores a status line's stderr. `None` when it could not run,
/// including on Windows without Git Bash.
pub fn run_chain(command: &str, stdin: &[u8]) -> Option<Vec<u8>> {
    run_chain_spec(chain_spec(command)?, stdin)
}

fn run_chain_spec(command: CommandSpec, stdin: &[u8]) -> Option<Vec<u8>> {
    let config = ProcessConfig {
        command,
        cwd: None,
        env: None,
        capture: true,
        stderr_mode: StderrMode::Pipe,
        creationflags: crate::win_creation_flags::invisible_helper_creationflags(),
        create_process_group: false,
        stdin_mode: StdinMode::Piped,
        nice: None,
        address_space_limit_bytes: None,
    };
    let process = NativeProcess::new(config);
    process.start().ok()?;
    let _ = process.write_stdin(stdin);
    let started = Instant::now();
    let mut buf = Vec::new();
    loop {
        match process.read_combined(Some(Duration::from_millis(50))) {
            ReadStatus::Line(event) => {
                if event.stream == StreamKind::Stdout {
                    buf.extend_from_slice(&event.line);
                    buf.push(b'\n');
                }
            }
            ReadStatus::Timeout => {
                if process.returncode().is_some() {
                    break;
                }
                if started.elapsed() >= CHAIN_DEADLINE {
                    let _ = process.kill();
                    break;
                }
            }
            ReadStatus::Eof => break,
        }
    }
    // Exit is not end of output: the last lines can reach the capture queue
    // after the exit code on a loaded machine. `wait` runs running-process's
    // bounded capture drain, so the queue is complete once it returns (#2159).
    crate::subprocess::wait_for_capture_drain(
        &process,
        Duration::from_secs(2),
        "toast statusline chain",
    );
    for event in process.drain_combined() {
        if event.stream == StreamKind::Stdout {
            buf.extend_from_slice(&event.line);
            buf.push(b'\n');
        }
    }
    Some(buf)
}

/// POSIX runs the command with `sh -c`, as Claude Code does. Windows runs it
/// with Git Bash, Claude Code's own shell there, and `None` means none was
/// found: the command is never handed to `cmd.exe` instead (#1371).
fn chain_spec(command: &str) -> Option<CommandSpec> {
    if crate::platform::host::WINDOWS {
        windows_chain_spec(
            command,
            std::env::var_os("CLAUDE_CODE_GIT_BASH_PATH"),
            locate_git_bash,
        )
    } else {
        Some(CommandSpec::Argv(vec![
            "sh".into(),
            "-c".into(),
            command.into(),
        ]))
    }
}

/// Windows shell resolution for [`chain_spec`], kept pure and compiled on
/// every platform so Linux CI covers it: a `CLAUDE_CODE_GIT_BASH_PATH` that
/// names an existing file wins, then whatever `locate_bash` finds. With no
/// bash at all it returns `None` rather than falling back to `cmd.exe`: the
/// command is POSIX shell, and `cmd` would silently mis-run it.
fn windows_chain_spec(
    command: &str,
    git_bash_env: Option<std::ffi::OsString>,
    locate_bash: impl FnOnce() -> Option<PathBuf>,
) -> Option<CommandSpec> {
    let bash = git_bash_env
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(locate_bash)?;
    Some(CommandSpec::Argv(vec![
        bash.to_string_lossy().into_owned(),
        "-c".into(),
        command.into(),
    ]))
}

/// Where Git for Windows keeps `bash.exe`, most specific first: beside the
/// `git.exe` found on PATH (the installer's default PATH entry is `Git\cmd`,
/// which holds `git.exe` but not `bash.exe`), then the default install under
/// `%ProgramFiles%`. Both resolve to `<Git>\bin\bash.exe`, the path
/// `CLAUDE_CODE_GIT_BASH_PATH` names.
fn git_bash_candidates(git_exe: Option<&Path>, program_files: Option<&Path>) -> Vec<PathBuf> {
    let beside_git = git_exe
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map(|root| root.join("bin").join("bash.exe"));
    let installed = program_files.map(|dir| dir.join("Git").join("bin").join("bash.exe"));
    beside_git.into_iter().chain(installed).collect()
}

/// Git Bash when `CLAUDE_CODE_GIT_BASH_PATH` is unset: the Git for Windows
/// install, then any `bash` on PATH. Only called on Windows.
fn locate_git_bash() -> Option<PathBuf> {
    let git = which::which("git").ok();
    let program_files = std::env::var_os("ProgramFiles").map(PathBuf::from);
    git_bash_candidates(git.as_deref(), program_files.as_deref())
        .into_iter()
        .find(|path| path.is_file())
        .or_else(|| which::which("bash").ok())
}

#[cfg(test)]
#[path = "statusline_tests.rs"]
mod tests;
