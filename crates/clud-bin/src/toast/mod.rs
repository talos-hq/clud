//! In-terminal toast notifications (#1189).
//!
//! A toast is a short, keyed message ("cpu 287 % · …") that clud surfaces
//! while a harness TUI owns the screen. Before #1189 these were `eprintln!`s
//! written straight onto the terminal the child was drawing on, which
//! interleaved with the child's redraws and left garbage behind.
//!
//! This module separates *what* is shown from *how*:
//!
//! - [`ToastBoard`] / [`ToastHub`]: the model. One toast per topic key, with
//!   an optional expiry. Producers publish [`ToastEvent`]s through a
//!   [`ToastSink`]; nothing here touches a terminal.
//! - [`compositor::Compositor`]: runs inside the PTY pump's writer thread and
//!   renders the visible toast through the best tier the terminal supports
//!   ([`tier::ToastTier`]): kitty graphics, text cells on the alternate
//!   screen, or a fallback surface (Claude's status line, the terminal title).
//! - [`statusline`]: the fallback for subprocess mode, where clud never sees
//!   the child's bytes — a state file read by `clud statusline`, which Claude
//!   Code runs as its `statusLine` command.
//!
//! See `docs/architecture/toasts.md` for the full design and DD-071 for why
//! toasts are composited inside the terminal stream rather than drawn in an
//! external window.

pub mod compositor;
pub mod kitty;
pub mod launch;
pub mod mouse;
pub mod raster;
pub mod shadow_input;
pub mod statusline;
pub mod text_tier;
pub mod tier;
pub mod tracker;
mod usage_ledger;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::sync::{Deadline, Mutex, MutexGuard, WaitError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// How loudly a toast should render. Ordered: a higher severity wins when two
/// topics are visible at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warn,
    Alert,
}

/// Maximum characters kept in a sanitized toast body.
const MAX_TOAST_TEXT_CHARS: usize = 256;

/// Strip ANSI escape sequences and C0/C1 control characters from toast text,
/// collapsing newlines/tabs/runs of whitespace into single spaces and capping
/// length (#3393). Enforced once at `Toast` construction so every rendering
/// tier (`text_tier`, `raster`, `compositor`, `statusline`) receives clean text.
pub(crate) fn sanitize_toast_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_TOAST_TEXT_CHARS));
    let mut chars = raw.chars();
    let mut prev_space = true;
    let mut count = 0usize;
    while let Some(c) = chars.next() {
        if count >= MAX_TOAST_TEXT_CHARS {
            break;
        }
        match c {
            '\u{1b}' => skip_ansi_escape(&mut chars),
            '\u{9b}' => skip_ansi_csi(&mut chars),
            '\r' | '\n' | '\t' | ' ' => {
                if !prev_space {
                    out.push(' ');
                    prev_space = true;
                    count += 1;
                }
            }
            c if c.is_control() => {}
            c => {
                out.push(c);
                prev_space = false;
                count += 1;
            }
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn skip_ansi_csi(chars: &mut std::str::Chars<'_>) {
    for c in chars.by_ref() {
        if ('\u{40}'..='\u{7e}').contains(&c) {
            break;
        }
    }
}

fn skip_ansi_escape(chars: &mut std::str::Chars<'_>) {
    match chars.next() {
        Some('[') => skip_ansi_csi(chars),
        Some(']' | 'P' | 'X' | '^' | '_') => {
            while let Some(c) = chars.next() {
                if c == '\u{7}' || c == '\u{9c}' {
                    break;
                }
                if c == '\u{1b}' {
                    let _ = chars.next();
                    break;
                }
            }
        }
        _ => {}
    }
}

/// One keyed message. Publishing a toast with a key that is already visible
/// replaces it in place, which is how a live reading updates without stacking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    pub key: String,
    text: String,
    pub severity: Severity,
    pub shown_at: Instant,
    /// `None` means "until closed": the producer owns the lifetime (a CPU
    /// episode that is still running). `Some` expires on its own.
    pub expires_at: Option<Instant>,
}

impl Toast {
    /// Preferred constructor for transient notices: always carries a finite TTL
    /// and sanitizes `text` at construction (#3393).
    pub fn expiring(
        key: impl Into<String>,
        text: impl AsRef<str>,
        severity: Severity,
        now: Instant,
        ttl: Duration,
    ) -> Self {
        Self::sticky(key, text, severity, now).expiring_after(ttl)
    }

    /// Explicit opt-in constructor for sticky (`expires_at: None`) alerts whose
    /// producer owns an explicit close/recovery path (or holds a
    /// [`StickyToastLease`]). Sanitizes `text` at construction (#3393).
    pub fn sticky(
        key: impl Into<String>,
        text: impl AsRef<str>,
        severity: Severity,
        now: Instant,
    ) -> Self {
        Self {
            key: key.into(),
            text: sanitize_toast_text(text.as_ref()),
            severity,
            shown_at: now,
            expires_at: None,
        }
    }

    /// Construct a toast with sanitized text. New callers should prefer
    /// [`Self::expiring`] or [`Self::sticky`] to make lifetime intent explicit.
    pub fn new(
        key: impl Into<String>,
        text: impl AsRef<str>,
        severity: Severity,
        now: Instant,
    ) -> Self {
        Self::sticky(key, text, severity, now)
    }

    /// Sanitized display text guaranteed free of ANSI escapes and C0/C1 control
    /// characters.
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub fn expiring_after(mut self, ttl: Duration) -> Self {
        self.expires_at = Some(self.shown_at + ttl);
        self
    }

    pub fn is_expired(&self, now: Instant) -> bool {
        self.expires_at.is_some_and(|at| now >= at)
    }

    /// Whether two toasts render identically. Timestamps are excluded so a
    /// republished-but-unchanged reading does not force a redraw.
    pub fn same_content(&self, other: &Toast) -> bool {
        self.key == other.key && self.text == other.text && self.severity == other.severity
    }
}

/// RAII lease for a sticky toast that automatically emits [`ToastEvent::Close`]
/// on drop so early returns, timeouts, or panics cannot strand a sticky alert
/// across iterations (#3393).
#[derive(Debug)]
#[must_use = "dropping a StickyToastLease immediately closes the toast"]
pub struct StickyToastLease {
    sink: ToastSink,
    key: String,
    active: bool,
}

impl StickyToastLease {
    pub fn show(
        sink: ToastSink,
        key: impl Into<String>,
        text: impl AsRef<str>,
        severity: Severity,
        now: Instant,
    ) -> Self {
        let key = key.into();
        let active = !sink.is_discard();
        if active {
            sink.publish(ToastEvent::Show(Toast::sticky(
                key.clone(),
                text,
                severity,
                now,
            )));
        }
        Self { sink, key, active }
    }

    pub fn update(&mut self, text: impl AsRef<str>, severity: Severity, now: Instant) {
        if !self.sink.is_discard() {
            self.active = true;
            self.sink.publish(ToastEvent::Show(Toast::sticky(
                self.key.clone(),
                text,
                severity,
                now,
            )));
        }
    }

    pub fn close(mut self) {
        self.close_inner();
    }

    fn close_inner(&mut self) {
        if self.active {
            self.active = false;
            self.sink.publish(ToastEvent::Close {
                key: self.key.clone(),
            });
        }
    }
}

impl Drop for StickyToastLease {
    fn drop(&mut self) {
        self.close_inner();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToastEvent {
    Show(Toast),
    Close { key: String },
}

/// Topic-keyed toast set with expiry. Pure: callers pass `now`.
#[derive(Debug, Default, Clone)]
pub struct ToastBoard {
    toasts: BTreeMap<String, Toast>,
}

impl ToastBoard {
    /// Apply one event. Returns whether anything visible could have changed.
    pub fn apply(&mut self, event: ToastEvent) -> bool {
        match event {
            ToastEvent::Show(toast) => {
                let unchanged = self.toasts.get(&toast.key).is_some_and(|existing| {
                    existing.same_content(&toast) && existing.expires_at == toast.expires_at
                });
                // Keep the original `shown_at` for an unchanged republish so a
                // live reading does not keep jumping to the top of the order.
                if unchanged {
                    return false;
                }
                self.toasts.insert(toast.key.clone(), toast);
                true
            }
            ToastEvent::Close { key } => self.toasts.remove(&key).is_some(),
        }
    }

    /// Drop expired toasts. Returns whether any were removed.
    pub fn expire(&mut self, now: Instant) -> bool {
        let before = self.toasts.len();
        self.toasts.retain(|_, toast| !toast.is_expired(now));
        before != self.toasts.len()
    }

    /// The toast to render: highest severity, then most recently shown.
    pub fn visible(&self, now: Instant) -> Option<&Toast> {
        self.toasts
            .values()
            .filter(|toast| !toast.is_expired(now))
            .max_by_key(|toast| (toast.severity, toast.shown_at))
    }

    /// Highest-priority toast other than `key`, for a dedicated overlay that
    /// must not suppress an unrelated notification.
    pub fn visible_except(&self, now: Instant, key: &str) -> Option<&Toast> {
        self.toasts
            .values()
            .filter(|toast| toast.key != key && !toast.is_expired(now))
            .max_by_key(|toast| (toast.severity, toast.shown_at))
    }

    pub fn get(&self, now: Instant, key: &str) -> Option<&Toast> {
        self.toasts.get(key).filter(|toast| !toast.is_expired(now))
    }

    pub fn is_empty(&self) -> bool {
        self.toasts.is_empty()
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.toasts.values().filter_map(|t| t.expires_at).min()
    }
}

/// Thread-safe board shared between producers (the CPU banner thread), the
/// compositor (PTY writer thread), and the stdin path (click-to-dismiss).
///
/// A monotonically increasing `version` lets the compositor detect changes
/// with one lock and no channel wiring, which matters because the compositor
/// is rebuilt for every PTY iteration while producers live for the session.
#[derive(Debug, Default)]
pub struct ToastHub {
    state: Mutex<HubState>,
    version: AtomicU64,
}

#[derive(Debug, Default)]
struct HubState {
    board: ToastBoard,
    version: u64,
}

/// What the compositor needs from the hub at one instant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubSnapshot {
    pub version: u64,
    pub visible: Option<Toast>,
    pub is_empty: bool,
}

/// A single atomic view of a dedicated keyed toast and the ordinary queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyedHubSnapshot {
    pub version: u64,
    pub keyed: Option<Toast>,
    pub other_visible: Option<Toast>,
    pub visible: Option<Toast>,
    pub is_empty: bool,
    pub next_deadline: Option<Instant>,
}

// PTY rendering and mouse input share this state. Acquisition stays tight
// (10 ms) so a stalled update cannot consume the compositor's 100 ms tick,
// while the hold-warning budget (250 ms, matching other in-memory state locks)
// absorbs ordinary OS scheduler preemptions on loaded hosts without false
// lock-watchdog alarms.
pub(super) const PTY_LOCK_ACQUIRE_BUDGET: Duration = Duration::from_millis(10);
pub(super) const PTY_LOCK_HOLD_BUDGET: Duration = Duration::from_millis(250);

#[track_caller]
fn lock_pty<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>, WaitError> {
    mutex.lock_for(
        Deadline::after(PTY_LOCK_ACQUIRE_BUDGET),
        PTY_LOCK_HOLD_BUDGET,
    )
}

impl ToastHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Monotonic version counter updated under the hub lock on every state
    /// change, allowing the compositor's PTY hot path to skip mutex
    /// acquisition when no toast changed and no expiry deadline is due.
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    fn bump_version(&self, state: &mut HubState) {
        state.version = state.version.wrapping_add(1);
        self.version.store(state.version, Ordering::Release);
    }

    pub fn publish(&self, event: ToastEvent) {
        let Ok(mut state) = lock_pty(&self.state) else {
            return;
        };
        if state.board.apply(event) {
            self.bump_version(&mut state);
        }
    }

    /// Close a set of iteration-scoped keys in one lock acquisition (#3393).
    pub fn close_keys(&self, keys: &[&str]) {
        let Ok(mut state) = lock_pty(&self.state) else {
            return;
        };
        let mut changed = false;
        for &key in keys {
            changed |= state.board.apply(ToastEvent::Close {
                key: key.to_string(),
            });
        }
        if changed {
            self.bump_version(&mut state);
        }
    }

    /// Close whatever is visible now — the click-to-dismiss path.
    pub fn dismiss_visible(&self, now: Instant) {
        let Ok(mut state) = lock_pty(&self.state) else {
            return;
        };
        let Some(key) = state.board.visible(now).map(|toast| toast.key.clone()) else {
            return;
        };
        if state.board.apply(ToastEvent::Close { key }) {
            self.bump_version(&mut state);
        }
    }

    /// Dismiss the ordinary visible toast without closing a dedicated HUD.
    pub fn dismiss_visible_except(&self, now: Instant, excluded_key: &str) {
        let Ok(mut state) = lock_pty(&self.state) else {
            return;
        };
        let Some(key) = state
            .board
            .visible_except(now, excluded_key)
            .map(|toast| toast.key.clone())
        else {
            return;
        };
        if state.board.apply(ToastEvent::Close { key }) {
            self.bump_version(&mut state);
        }
    }

    /// Expire due toasts and report the visible one.
    pub fn snapshot(&self, now: Instant) -> Result<HubSnapshot, WaitError> {
        let mut state = lock_pty(&self.state)?;
        if state.board.expire(now) {
            self.bump_version(&mut state);
        }
        Ok(HubSnapshot {
            version: state.version,
            visible: state.board.visible(now).cloned(),
            is_empty: state.board.is_empty(),
        })
    }

    /// Expire due toasts and read both the keyed HUD and ordinary toast in
    /// one lock acquisition, so their ordering cannot disagree.
    pub fn snapshot_with_key(
        &self,
        now: Instant,
        key: &str,
    ) -> Result<KeyedHubSnapshot, WaitError> {
        let mut state = lock_pty(&self.state)?;
        if state.board.expire(now) {
            self.bump_version(&mut state);
        }
        Ok(KeyedHubSnapshot {
            version: state.version,
            keyed: state.board.get(now, key).cloned(),
            other_visible: state.board.visible_except(now, key).cloned(),
            visible: state.board.visible(now).cloned(),
            is_empty: state.board.is_empty(),
            next_deadline: state.board.next_deadline(),
        })
    }

    #[cfg(test)]
    pub(super) fn hold_lock_for_test(&self) -> impl std::fmt::Debug + '_ {
        self.state
            .lock_for(
                Deadline::after(Duration::from_secs(1)),
                Duration::from_secs(1),
            )
            .expect("test lock")
    }
}

/// Where a producer's toasts go. Cheap to clone; producers never know which
/// surface ends up rendering.
#[derive(Clone, Default)]
pub enum ToastSink {
    /// No surface for this launch (toasts disabled, or no harness surface).
    #[default]
    Discard,
    /// PTY mode: the compositor renders from this hub.
    Hub(Arc<ToastHub>),
    /// Subprocess mode: `clud statusline` renders from this state file.
    StatusFile(Arc<statusline::StatusStateWriter>),
    /// Tests: record every event in order.
    #[cfg(test)]
    Recorder(Arc<std::sync::Mutex<Vec<ToastEvent>>>),
}

impl ToastSink {
    pub fn publish(&self, event: ToastEvent) {
        match self {
            Self::Discard => {}
            Self::Hub(hub) => hub.publish(event),
            Self::StatusFile(writer) => writer.publish(event),
            #[cfg(test)]
            Self::Recorder(events) => events.lock().unwrap_or_else(|e| e.into_inner()).push(event),
        }
    }

    pub fn is_discard(&self) -> bool {
        matches!(self, Self::Discard)
    }
}

impl std::fmt::Debug for ToastSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Discard => "Discard",
            Self::Hub(_) => "Hub",
            Self::StatusFile(_) => "StatusFile",
            #[cfg(test)]
            Self::Recorder(_) => "Recorder",
        };
        f.write_str(name)
    }
}

/// Per-launch toast configuration, resolved once in `main.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToastLaunchCfg {
    /// Any toast producer is active and `[foreground.toasts] enabled` is on.
    pub enabled: bool,
    /// Inject a chained `statusLine` into Claude launches.
    pub claude_statusline: bool,
}

impl ToastLaunchCfg {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            claude_statusline: false,
        }
    }
}

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;
