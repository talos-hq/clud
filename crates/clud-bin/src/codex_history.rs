//! Canonical, in-memory Responses transcripts for the Claude-to-Codex bridge.
//!
//! A Messages request is a replayable view, not an authoritative Responses
//! transcript: it loses server-generated item ids and reasoning
//! `encrypted_content`.  This store consequently accepts already-translated
//! input plus verbatim upstream output items, and never rebuilds either from
//! display text.  One [`ConversationStore::with_history`] closure owns a whole
//! turn so another request for the same conversation cannot observe a partial
//! compaction replacement.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::sync::{Deadline, Mutex, MutexGuard};

use kernal_api::hash::Sha256Hasher as Sha256;
use serde_json::Value;

/// Deterministic identity for a Messages client that provides no conversation
/// identity. A bridge is owned by one foreground harness session, so this
/// fallback is stable for that bridge's lifetime and is evicted at shutdown.
pub const BRIDGE_SESSION_CONVERSATION: &str = "bridge-session";

/// Provider-private transcript ownership inside a unified gateway session.
///
/// Claude and DeepSeek receive the caller's complete Anthropic transcript on
/// every request. Codex additionally retains opaque Responses items, so that
/// canonical history is valid only while consecutive requests stay on the
/// Codex route. Crossing any provider boundary starts a new route epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationRoute {
    Claude,
    Codex,
    DeepSeek,
    Kimi,
    OpenRouter,
}

impl ConversationRoute {
    /// Stable, non-sensitive name for logs, notices, and `clud route status`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::DeepSeek => "deepseek",
            Self::Kimi => "kimi",
            Self::OpenRouter => "openrouter",
        }
    }
}

/// A bounded, non-sensitive key for one Claude session and (when present) one
/// sub-agent. Raw Claude identifiers never enter the history map or logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationKey {
    pub id: String,
    pub session_prefix: String,
}

impl ConversationKey {
    pub fn from_headers(session_id: Option<&str>, agent_id: Option<&str>) -> Self {
        match session_id {
            Some(session_id) if !session_id.is_empty() => {
                let prefix = format!("session-{}-", digest(session_id));
                let id = match agent_id.filter(|agent| !agent.is_empty()) {
                    Some(agent_id) => format!("{prefix}agent-{}", digest(agent_id)),
                    None => format!("{prefix}main"),
                };
                Self {
                    id,
                    session_prefix: prefix,
                }
            }
            _ => match agent_id.filter(|agent| !agent.is_empty()) {
                Some(agent_id) => Self {
                    id: format!("{BRIDGE_SESSION_CONVERSATION}-agent-{}", digest(agent_id)),
                    session_prefix: format!("{BRIDGE_SESSION_CONVERSATION}-"),
                },
                None => Self {
                    id: BRIDGE_SESSION_CONVERSATION.to_string(),
                    session_prefix: BRIDGE_SESSION_CONVERSATION.to_string(),
                },
            },
        }
    }

    /// Derive a headerless conversation beneath this bridge's random fallback
    /// root. The root is generated once per listener, so it remains stable for
    /// an ordinary headerless turn while never sharing an upstream cache key
    /// with another bridge launch.
    pub fn bridge_fallback(random_root: &str, agent_id: Option<&str>) -> Self {
        let prefix = format!("bridge-{random_root}-");
        let id = match agent_id.filter(|agent| !agent.is_empty()) {
            Some(agent_id) => format!("{prefix}agent-{}", digest(agent_id)),
            None => format!("{prefix}main"),
        };
        Self {
            id,
            session_prefix: prefix,
        }
    }

    /// Unlike the diagnostic scope, the HUD needs to distinguish auxiliary
    /// requests even when the client omitted its session header.
    pub(crate) fn auxiliary_role(&self) -> Option<ConversationScope> {
        let scope = self.scope();
        scope.is_auxiliary().then_some(scope)
    }

    /// Fixed, non-sensitive scope label for forensic diagnostics (#3397).
    pub fn scope(&self) -> ConversationScope {
        scope_for_key(&self.id)
    }
}

/// Which conversation of a session a hashed key names. The label is fixed and
/// non-sensitive, safe for forensic logs without exposing raw session
/// identifiers (#3396).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationScope {
    Main,
    Fallback,
    Agent,
    Side,
}

impl ConversationScope {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Fallback => "fallback",
            Self::Agent => "agent",
            Self::Side => "side",
        }
    }

    /// A subagent or side request, whose usage must not replace the main
    /// conversation's status.
    #[must_use]
    pub const fn is_auxiliary(self) -> bool {
        match self {
            Self::Agent | Self::Side => true,
            Self::Main | Self::Fallback => false,
        }
    }
}

impl std::fmt::Display for ConversationScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.pad(self.label())
    }
}

/// The scope of a hashed conversation key.
pub fn scope_for_key(key: &str) -> ConversationScope {
    if key.contains("-side-") {
        ConversationScope::Side
    } else if key.contains("-agent-") {
        ConversationScope::Agent
    } else if key == BRIDGE_SESSION_CONVERSATION || key.starts_with("bridge-") {
        ConversationScope::Fallback
    } else {
        ConversationScope::Main
    }
}

fn is_auxiliary_key(key: &str) -> bool {
    scope_for_key(key).is_auxiliary()
}

fn digest(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    hasher
        .finalize()
        .as_bytes()
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

const DEFAULT_MAX_CONVERSATIONS: usize = 32;
const DEFAULT_MAX_ITEMS_PER_CONVERSATION: usize = 16_384;
const DEFAULT_MAX_BYTES_PER_CONVERSATION: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryLimits {
    pub max_conversations: usize,
    pub max_items_per_conversation: usize,
    pub max_bytes_per_conversation: usize,
}

impl Default for HistoryLimits {
    fn default() -> Self {
        Self {
            max_conversations: DEFAULT_MAX_CONVERSATIONS,
            max_items_per_conversation: DEFAULT_MAX_ITEMS_PER_CONVERSATION,
            max_bytes_per_conversation: DEFAULT_MAX_BYTES_PER_CONVERSATION,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HistoryError {
    #[error("bridge conversation synchronization failed: {0}")]
    Synchronization(crate::sync::WaitError),
    #[error("invalid bridge conversation id")]
    InvalidConversationId,
    #[error("bridge conversation capacity reached")]
    ConversationLimit,
    #[error("Responses history item exceeds capacity")]
    ItemTooLarge,
    #[error("Responses history capacity reached")]
    HistoryLimit,
}

const INDEX_LOCK_BUDGET: Duration = Duration::from_millis(100);
const INDEX_HOLD_BUDGET: Duration = Duration::from_millis(250);
// A holder deliberately spans upstream model I/O. Give a queued turn two
// default five-minute stream phases to acquire its conversation.
const TURN_LOCK_BUDGET: Duration = Duration::from_secs(600);
const TURN_HOLD_BUDGET: Duration = Duration::from_secs(600);

#[derive(Debug, Default)]
struct StoreInner {
    map: HashMap<String, Arc<Mutex<ConversationHistory>>>,
    recency: VecDeque<String>,
}

/// Thread-safe collection of per-conversation transcripts.
///
/// There is intentionally no long-lived global singleton. The bridge owns this
/// value and calls [`Self::clear`] as its listener stops, making the lifetime
/// both bounded and explicit.
#[derive(Debug, Clone)]
pub struct ConversationStore {
    limits: HistoryLimits,
    conversations: Arc<Mutex<StoreInner>>,
    /// Store-wide monotonic epoch counter shared with every
    /// [`ConversationHistory`] so creations, mutations, and post-eviction
    /// recreations never reuse an older `boundary_epoch` (#3396).
    epoch_counter: Arc<AtomicU64>,
}

impl Default for ConversationStore {
    fn default() -> Self {
        Self::new(HistoryLimits::default())
    }
}

impl ConversationStore {
    pub fn new(limits: HistoryLimits) -> Self {
        Self {
            limits,
            conversations: Arc::new(Mutex::new(StoreInner::default())),
            epoch_counter: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Run one indivisible conversation operation.
    ///
    /// The closure intentionally executes while the per-conversation mutex is
    /// held. Network callers use it for the entire request/replace/append
    /// lifecycle, which prevents concurrent turns from interleaving their
    /// input/output pairs or observing half of a compaction replacement.
    pub fn with_history<T>(
        &self,
        conversation_id: &str,
        operation: impl FnOnce(&mut ConversationHistory) -> Result<T, HistoryError>,
    ) -> Result<T, HistoryError> {
        self.with_history_on_evict(conversation_id, |_| {}, operation)
    }

    /// Like [`Self::with_history`], invoking `on_evict` immediately after the
    /// index lock is released and *before* acquiring the per-conversation lock
    /// or running `operation` (#3396). Each evicted key is paired with a
    /// freshly allocated monotonic `eviction_epoch` guaranteed `<` any later
    /// recreation's epoch, so concurrent resumptions can never be clobbered
    /// and errors in `operation` never drop eviction notifications.
    pub fn with_history_on_evict<T>(
        &self,
        conversation_id: &str,
        on_evict: impl FnOnce(&[(String, u64)]),
        operation: impl FnOnce(&mut ConversationHistory) -> Result<T, HistoryError>,
    ) -> Result<T, HistoryError> {
        self.with_history_until(
            conversation_id,
            Deadline::after(TURN_LOCK_BUDGET),
            on_evict,
            operation,
        )
    }

    fn with_history_until<T>(
        &self,
        conversation_id: &str,
        deadline: Deadline,
        on_evict: impl FnOnce(&[(String, u64)]),
        operation: impl FnOnce(&mut ConversationHistory) -> Result<T, HistoryError>,
    ) -> Result<T, HistoryError> {
        validate_conversation_id(conversation_id)?;
        let (conversation, evicted) = {
            let mut store = self.lock_index()?;
            let mut evicted = Vec::new();
            let conversation = if let Some(conversation) = store.map.get(conversation_id).cloned() {
                touch_recency(&mut store.recency, conversation_id);
                conversation
            } else {
                if self.limits.max_conversations == 0 {
                    return Err(HistoryError::ConversationLimit);
                }
                while store.map.len() >= self.limits.max_conversations {
                    let Some(evicted_key) = evict_lru_idle(&mut store) else {
                        return Err(HistoryError::ConversationLimit);
                    };
                    let eviction_epoch = self.epoch_counter.fetch_add(1, Ordering::Relaxed);
                    evicted.push((evicted_key, eviction_epoch));
                }
                let conversation = Arc::new(Mutex::new(ConversationHistory::new_with_counter(
                    self.limits,
                    Arc::clone(&self.epoch_counter),
                )));
                store
                    .map
                    .insert(conversation_id.to_string(), Arc::clone(&conversation));
                store.recency.push_back(conversation_id.to_string());
                conversation
            };
            (conversation, evicted)
        };
        if !evicted.is_empty() {
            on_evict(&evicted);
        }
        let mut history = conversation
            .lock_for(deadline, TURN_HOLD_BUDGET)
            .map_err(HistoryError::Synchronization)?;
        operation(&mut history)
    }

    /// Evict all history at the bridge session boundary.
    pub fn clear(&self) -> Result<(), HistoryError> {
        let mut store = self.lock_index()?;
        store.map.clear();
        store.recency.clear();
        Ok(())
    }

    /// Evict every child key belonging to one Claude session.
    pub fn clear_session(&self, session_prefix: &str) -> Result<(), HistoryError> {
        let mut store = self.lock_index()?;
        store.map.retain(|key, _| !key.starts_with(session_prefix));
        store.recency.retain(|key| !key.starts_with(session_prefix));
        Ok(())
    }

    #[track_caller]
    fn lock_index(&self) -> Result<MutexGuard<'_, StoreInner>, HistoryError> {
        self.conversations
            .lock_for(Deadline::after(INDEX_LOCK_BUDGET), INDEX_HOLD_BUDGET)
            .map_err(HistoryError::Synchronization)
    }

    #[cfg(test)]
    fn conversation_count(&self) -> usize {
        self.lock_index().unwrap().map.len()
    }
}

fn touch_recency(recency: &mut VecDeque<String>, conversation_id: &str) {
    if let Some(pos) = recency.iter().position(|key| key == conversation_id) {
        recency.remove(pos);
    }
    recency.push_back(conversation_id.to_string());
}

fn evict_lru_idle(store: &mut StoreInner) -> Option<String> {
    let is_idle = |key: &String| {
        store
            .map
            .get(key)
            .is_some_and(|entry| Arc::strong_count(entry) == 1)
    };
    // Prefer evicting idle side/agent conversations before `main` so a burst
    // of >=32 subagents never silently drops `main`'s canonical history (#3396).
    let victim_pos = store
        .recency
        .iter()
        .position(|key| is_auxiliary_key(key) && is_idle(key))
        .or_else(|| store.recency.iter().position(is_idle))?;
    let key = store.recency.remove(victim_pos)?;
    store.map.remove(&key);
    Some(key)
}

/// One ordered canonical Responses transcript.
#[derive(Debug)]
pub struct ConversationHistory {
    limits: HistoryLimits,
    items: Vec<StoredItem>,
    bytes: usize,
    route: Option<ConversationRoute>,
    reset_after_harness_compaction: bool,
    provider_compaction_len: Option<usize>,
    /// Set when an in-pipeline compaction replacement immediately failed its
    /// single bounded retry with `context_length_exceeded` (#3596). Cleared on
    /// any subsequent successful turn, route switch, clear, or compaction reset.
    compaction_retry_failed: bool,
    failed_turn: Option<FailedTurn>,
    proxy_replay_start: Option<ReplayAnchor>,
    /// Maps sanitized or provisional downstream `tool_use_id`s back to the
    /// raw upstream `function_call.call_id` stored in canonical history (#3277).
    sanitized_call_ids: HashMap<String, String>,
    /// Monotonic boundary epoch advanced automatically by every
    /// history-invalidating mutation (`clear`, `enter_route` switch,
    /// `replace_history`, `install_provider_compaction`, `finish_compaction`,
    /// `begin_harness_compaction_fallback`, `finish_harness_compaction_fallback`)
    /// so `CacheHealthTracker` synchronizes automatically without manual
    /// boundary drift (#3396).
    boundary_epoch: u64,
    epoch_counter: Arc<AtomicU64>,
}

/// Content-anchored boundary in the harness Messages replay (#3588).
///
/// Anchors a positional replay start (`pending_start`) to a SHA-256 digest of
/// `messages[..anchor_end]`, covering both the committed prefix
/// (`messages[..pending_start]`) and the boundary turn's pending messages
/// (`messages[pending_start..anchor_end]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReplayAnchor {
    pub pending_start: usize,
    pub anchor_end: usize,
    pub prefix_digest: [u8; 32],
}

/// Positions in the harness replay, independent of assistant message text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FailedTurn {
    pub anchor: ReplayAnchor,
    pub assistant_positions: Vec<usize>,
}

#[derive(Debug)]
struct StoredItem {
    value: Value,
    bytes: usize,
}

impl ConversationHistory {
    #[cfg(test)]
    fn new(limits: HistoryLimits) -> Self {
        Self::new_with_counter(limits, Arc::new(AtomicU64::new(1)))
    }

    fn new_with_counter(limits: HistoryLimits, epoch_counter: Arc<AtomicU64>) -> Self {
        let boundary_epoch = epoch_counter.fetch_add(1, Ordering::Relaxed);
        Self {
            limits,
            items: Vec::new(),
            bytes: 0,
            route: None,
            reset_after_harness_compaction: false,
            provider_compaction_len: None,
            compaction_retry_failed: false,
            failed_turn: None,
            proxy_replay_start: None,
            sanitized_call_ids: HashMap::new(),
            boundary_epoch,
            epoch_counter,
        }
    }

    /// Current monotonic cache-boundary epoch for this conversation (#3396).
    pub fn boundary_epoch(&self) -> u64 {
        self.boundary_epoch
    }

    /// Advance the cache-boundary epoch explicitly (for example, on an
    /// external `SessionStart(compact)` hook that arrives without a prior
    /// `PreCompact`).
    pub fn advance_boundary_epoch(&mut self) -> u64 {
        self.boundary_epoch = self.epoch_counter.fetch_add(1, Ordering::Relaxed);
        self.boundary_epoch
    }

    /// Enter one provider route while the conversation lock is held.
    ///
    /// A caller-selected provider change invalidates private items from the
    /// previous epoch. Automatic failover uses the original selection, so a
    /// bounce back to Codex retains its canonical items.
    pub fn enter_route(&mut self, route: ConversationRoute) -> bool {
        let changed = self.route.is_some_and(|previous| previous != route);
        if changed {
            self.clear();
        }
        self.route = Some(route);
        changed
    }

    /// Clear this transcript while its conversation mutex remains held.
    ///
    /// A client-visible turn that cannot fit calls this after its reply has
    /// committed. The next replay then seeds fresh history instead of extending
    /// stale canonical state.
    pub fn clear(&mut self) {
        self.clear_items();
        self.reset_after_harness_compaction = false;
        self.provider_compaction_len = None;
        self.advance_boundary_epoch();
    }

    /// Fall back from provider-side compaction to Claude's own compaction.
    ///
    /// Claude's compaction inference may replay the old Messages transcript
    /// and temporarily extend or repopulate this cache. The matching
    /// `SessionStart(compact)` control must clear it so the next
    /// ordinary turn seeds from Claude's compacted transcript instead.
    /// Valid history stays intact for the summary inference's cached prefix;
    /// callers discard it immediately only when canonical validation fails.
    pub fn begin_harness_compaction_fallback(&mut self, invalid_history: bool) {
        if invalid_history {
            self.clear_items();
        }
        self.reset_after_harness_compaction = true;
        self.provider_compaction_len = None;
        self.advance_boundary_epoch();
    }

    /// Complete a pending harness-compaction fallback.
    ///
    /// Returns whether a reset was pending, allowing the HTTP boundary to log
    /// only real state transitions.
    pub fn finish_harness_compaction_fallback(&mut self) -> bool {
        if !self.reset_after_harness_compaction {
            return false;
        }
        self.clear_items();
        self.reset_after_harness_compaction = false;
        self.advance_boundary_epoch();
        true
    }

    /// Finish either lifecycle path, removing only the temporary summary turn
    /// after provider success while preserving its opaque compact output.
    pub fn finish_compaction(&mut self) -> bool {
        if let Some(len) = self.provider_compaction_len.take() {
            self.failed_turn = None;
            self.proxy_replay_start = None;
            self.compaction_retry_failed = false;
            self.items.truncate(len);
            self.bytes = self.items.iter().map(|item| item.bytes).sum();
            self.advance_boundary_epoch();
            return true;
        }
        self.finish_harness_compaction_fallback()
    }

    fn clear_items(&mut self) {
        self.failed_turn = None;
        self.proxy_replay_start = None;
        self.compaction_retry_failed = false;
        self.sanitized_call_ids.clear();
        self.items.clear();
        self.bytes = 0;
    }

    /// Rewrite any sanitized or provisional `call_id`s on incoming translated
    /// `function_call_output` / `function_call` items back to the canonical
    /// upstream `call_id` stored in history (#3277).
    pub fn remap_sanitized_call_ids(&self, items: &mut [Value]) {
        if self.sanitized_call_ids.is_empty() {
            return;
        }
        for item in items {
            let kind = item.get("type").and_then(Value::as_str);
            if !matches!(kind, Some("function_call_output" | "function_call")) {
                continue;
            }
            if let Some(current) = item.get("call_id").and_then(Value::as_str) {
                if let Some(raw) = self.sanitized_call_ids.get(current) {
                    item["call_id"] = Value::String(raw.clone());
                }
            }
        }
    }

    fn record_call_id_aliases(&mut self, output: &[Value]) {
        for item in output {
            if item.get("type").and_then(Value::as_str) != Some("function_call") {
                continue;
            }
            let Some(raw_call_id) = item
                .get("call_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let sanitized = crate::codex_sse::sanitize_tool_id(raw_call_id);
            if sanitized != raw_call_id {
                self.sanitized_call_ids
                    .insert(sanitized, raw_call_id.to_string());
            }
            if let Some(item_id) = item
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty() && *id != raw_call_id)
            {
                self.sanitized_call_ids
                    .insert(item_id.to_string(), raw_call_id.to_string());
                let sanitized_item = crate::codex_sse::sanitize_tool_id(item_id);
                if sanitized_item != raw_call_id {
                    self.sanitized_call_ids
                        .insert(sanitized_item, raw_call_id.to_string());
                }
            }
        }
    }

    /// Failed upstream attempts leave canonical items untouched. Retain their
    /// replay boundaries until a successful append or a lifecycle reset.
    pub(crate) fn failed_turn(&self) -> Option<&FailedTurn> {
        self.failed_turn.as_ref()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(crate) fn compaction_retry_failed(&self) -> bool {
        self.compaction_retry_failed
    }

    pub(crate) fn mark_compaction_retry_failed(&mut self) {
        self.compaction_retry_failed = true;
    }

    pub(crate) fn proxy_replay_start(&self) -> Option<ReplayAnchor> {
        self.proxy_replay_start
    }

    /// The proxy answered this turn; its visible reply is real, not a synthetic
    /// failed-Codex assistant. Replay it on the next Codex continuation.
    pub(crate) fn record_proxy_turn(&mut self, anchor: ReplayAnchor, replay_end: usize) {
        self.compaction_retry_failed = false;
        let preserve_existing = self
            .proxy_replay_start
            .is_some_and(|previous| previous == anchor || anchor.anchor_end < previous.anchor_end);
        if !preserve_existing {
            self.proxy_replay_start = Some(anchor);
        }
        if let Some(failed) = &mut self.failed_turn {
            if failed.anchor == anchor {
                failed
                    .assistant_positions
                    .retain(|position| *position != replay_end);
                if failed.assistant_positions.is_empty() {
                    self.failed_turn = None;
                }
            }
        }
    }

    pub(crate) fn begin_turn(&mut self, anchor: ReplayAnchor, replay_end: usize) {
        if let Some(existing) = &mut self.failed_turn {
            if existing.anchor == anchor
                && existing
                    .assistant_positions
                    .last()
                    .is_none_or(|end| replay_end >= *end)
            {
                if existing.assistant_positions.last() != Some(&replay_end) {
                    existing.assistant_positions.push(replay_end);
                }
                return;
            }
            // Do not let a shorter variant request (such as Claude Code's
            // stripped-messages retry) clobber an active longer FailedTurn
            // anchor while canonical history is populated (#3588).
            if !self.items.is_empty()
                && existing
                    .assistant_positions
                    .last()
                    .is_some_and(|end| replay_end < *end)
            {
                return;
            }
        }
        self.failed_turn = Some(FailedTurn {
            anchor,
            assistant_positions: vec![replay_end],
        });
    }

    /// Copy the complete canonical transcript. Values are opaque Responses
    /// items; callers must not deserialize and reconstruct them.
    pub fn snapshot(&self) -> Vec<Value> {
        self.items.iter().map(|item| item.value.clone()).collect()
    }

    /// Append a successful turn atomically, input before output.
    ///
    /// The caller must invoke this only after upstream completed successfully.
    /// A failed attempt therefore contributes neither speculative input nor
    /// partial output to the authoritative transcript.
    pub fn append_successful_turn(
        &mut self,
        input: &[Value],
        output: &[Value],
    ) -> Result<(), HistoryError> {
        let mut turn = Vec::with_capacity(input.len() + output.len());
        turn.extend(input.iter().cloned());
        turn.extend(output.iter().cloned());
        self.append_items(turn)?;
        self.record_call_id_aliases(output);
        self.failed_turn = None;
        self.proxy_replay_start = None;
        self.compaction_retry_failed = false;
        Ok(())
    }

    /// Atomically replace all old history with upstream's compact output.
    pub fn replace_history(&mut self, compact_output: &[Value]) -> Result<(), HistoryError> {
        let replacement = self.encode_replacement(compact_output.iter().cloned())?;
        self.bytes = replacement.iter().map(|item| item.bytes).sum();
        self.items = replacement;
        self.sanitized_call_ids.clear();
        self.record_call_id_aliases(compact_output);
        self.provider_compaction_len = None;
        self.compaction_retry_failed = false;
        self.advance_boundary_epoch();
        Ok(())
    }

    /// Install a provider-side lifecycle compaction and cancel any stale
    /// harness-fallback reset left by a missed `SessionStart(compact)` hook.
    /// Remember the boundary until finish removes Claude's summary inference.
    pub fn install_provider_compaction(
        &mut self,
        compact_output: &[Value],
    ) -> Result<(), HistoryError> {
        self.replace_history(compact_output)?;
        self.reset_after_harness_compaction = false;
        self.provider_compaction_len = Some(self.items.len());
        Ok(())
    }

    fn append_items(&mut self, values: Vec<Value>) -> Result<(), HistoryError> {
        let encoded = self.encode_items(values)?;
        self.bytes += encoded.iter().map(|item| item.bytes).sum::<usize>();
        self.items.extend(encoded);
        Ok(())
    }

    fn encode_items(
        &self,
        values: impl IntoIterator<Item = Value>,
    ) -> Result<Vec<StoredItem>, HistoryError> {
        let encoded = encode(values)?;
        let item_count = self.items.len() + encoded.len();
        let total_bytes = self.bytes + encoded.iter().map(|(_, bytes)| bytes).sum::<usize>();
        validate_encoded(&encoded, self.limits)?;
        if item_count > self.limits.max_items_per_conversation
            || total_bytes > self.limits.max_bytes_per_conversation
        {
            return Err(HistoryError::HistoryLimit);
        }
        Ok(to_stored(encoded))
    }

    fn encode_replacement(
        &self,
        values: impl IntoIterator<Item = Value>,
    ) -> Result<Vec<StoredItem>, HistoryError> {
        let encoded = encode(values)?;
        validate_encoded(&encoded, self.limits)?;
        if encoded.len() > self.limits.max_items_per_conversation
            || encoded.iter().map(|(_, bytes)| bytes).sum::<usize>()
                > self.limits.max_bytes_per_conversation
        {
            return Err(HistoryError::HistoryLimit);
        }
        Ok(to_stored(encoded))
    }
}

fn encode(values: impl IntoIterator<Item = Value>) -> Result<Vec<(Value, usize)>, HistoryError> {
    values
        .into_iter()
        .map(|value| {
            let bytes = serde_json::to_vec(&value)
                .map(|encoded| encoded.len())
                .map_err(|_| HistoryError::ItemTooLarge)?;
            Ok((value, bytes))
        })
        .collect()
}

fn validate_encoded(encoded: &[(Value, usize)], limits: HistoryLimits) -> Result<(), HistoryError> {
    if encoded
        .iter()
        .any(|(_, bytes)| *bytes > limits.max_bytes_per_conversation)
    {
        return Err(HistoryError::ItemTooLarge);
    }
    Ok(())
}

fn to_stored(encoded: Vec<(Value, usize)>) -> Vec<StoredItem> {
    encoded
        .into_iter()
        .map(|(value, bytes)| StoredItem { value, bytes })
        .collect()
}

fn validate_conversation_id(conversation_id: &str) -> Result<(), HistoryError> {
    (!conversation_id.is_empty()
        && conversation_id.len() <= 128
        && conversation_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')))
    .then_some(())
    .ok_or(HistoryError::InvalidConversationId)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn busy_conversation_obeys_the_acquisition_deadline() {
        let store = ConversationStore::default();
        store
            .with_history("busy", |_| {
                let result = store.with_history_until(
                    "busy",
                    Deadline::after(Duration::from_millis(10)),
                    |_| {},
                    |_| panic!("contending operation must not run"),
                );
                assert_eq!(
                    result,
                    Err::<(), _>(HistoryError::Synchronization(
                        crate::sync::WaitError::TimedOut
                    ))
                );
                Ok(())
            })
            .unwrap();
        assert_eq!(store.with_history("busy", |_| Ok(42)).unwrap(), 42);
    }
    use std::thread;

    fn item(kind: &str, fields: serde_json::Value) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("type".into(), Value::String(kind.into()));
        object.extend(fields.as_object().unwrap().clone());
        Value::Object(object)
    }

    fn test_anchor(pending_start: usize, anchor_end: usize, tag: u8) -> ReplayAnchor {
        ReplayAnchor {
            pending_start,
            anchor_end,
            prefix_digest: [tag; 32],
        }
    }

    /// #2565: recovery state belongs to the bridge and ends at commit.
    #[test]
    fn failed_turn_prompt_marker_clears_only_on_success_or_reset() {
        let mut history = ConversationHistory::new(HistoryLimits::default());
        let first = test_anchor(2, 3, 1);
        history.begin_turn(first, 3);
        history.begin_turn(first, 5);
        let failed = history.failed_turn().unwrap();
        assert_eq!(failed.anchor, first);
        assert_eq!(failed.assistant_positions, [3, 5]);
        assert!(history.snapshot().is_empty());
        let short = test_anchor(0, 1, 2);
        history.begin_turn(short, 1);
        let independent = history.failed_turn().unwrap();
        assert_eq!(independent.anchor, short);
        assert_eq!(independent.assistant_positions, [1]);
        history
            .append_successful_turn(&[item("message", serde_json::json!({"role": "user"}))], &[])
            .unwrap();
        assert!(history.failed_turn().is_none());
        history.begin_turn(test_anchor(6, 7, 3), 7);
        history.clear();
        assert!(history.failed_turn().is_none());
    }

    /// #2565: positions in the old display transcript cannot outlive compaction.
    #[test]
    fn failed_turn_prompt_marker_clears_when_provider_compaction_finishes() {
        let mut history = ConversationHistory::new(HistoryLimits::default());
        history.begin_turn(test_anchor(2, 3, 1), 3);
        history
            .install_provider_compaction(&[item("compaction", serde_json::json!({}))])
            .unwrap();
        assert!(history.failed_turn().is_some());
        assert!(history.finish_compaction());
        assert!(history.failed_turn().is_none());
    }

    /// #3588: a shorter stripped-messages variant on a populated conversation
    /// must not overwrite an active longer FailedTurn anchor.
    #[test]
    fn shorter_variant_does_not_overwrite_longer_failed_turn_when_history_populated() {
        let mut history = ConversationHistory::new(HistoryLimits::default());
        history
            .append_successful_turn(&[item("message", serde_json::json!({"role": "user"}))], &[])
            .unwrap();
        let full = test_anchor(8, 9, 0xaa);
        let stripped = test_anchor(2, 3, 0xbb);
        history.begin_turn(full, 9);
        history.begin_turn(stripped, 3);
        let failed = history.failed_turn().unwrap();
        assert_eq!(failed.anchor, full);
        assert_eq!(failed.assistant_positions, [9]);
    }

    /// #3588: a shorter stripped-messages proxy turn must not pull an active
    /// proxy replay anchor backwards.
    #[test]
    fn shorter_variant_does_not_pull_proxy_replay_anchor_backwards() {
        let mut history = ConversationHistory::new(HistoryLimits::default());
        let full = test_anchor(8, 9, 0xaa);
        let stripped = test_anchor(2, 3, 0xbb);
        history.record_proxy_turn(full, 9);
        history.record_proxy_turn(stripped, 3);
        assert_eq!(history.proxy_replay_start(), Some(full));
    }

    #[test]
    fn claude_identity_keys_isolate_agents_without_retaining_raw_ids() {
        let main = ConversationKey::from_headers(Some("session-raw-123456"), None);
        let child =
            ConversationKey::from_headers(Some("session-raw-123456"), Some("agent-raw-abcdef"));
        let sibling =
            ConversationKey::from_headers(Some("session-raw-123456"), Some("agent-raw-123456"));
        let other_session =
            ConversationKey::from_headers(Some("session-other-654321"), Some("agent-raw-abcdef"));
        assert_ne!(main.id, child.id);
        assert_ne!(child.id, sibling.id);
        assert_ne!(child.id, other_session.id);
        assert_eq!(main.scope(), ConversationScope::Main);
        assert_eq!(child.scope(), ConversationScope::Agent);
        assert_eq!(sibling.scope(), ConversationScope::Agent);
        assert_eq!(
            ConversationKey::from_headers(None, None).scope(),
            ConversationScope::Fallback
        );
        for raw in ["session-raw-123456", "agent-raw-abcdef", "agent-raw-123456"] {
            assert!(!child.id.contains(raw));
        }
        assert!(child.id.len() <= 128);
    }

    #[test]
    fn side_call_key_reports_side_scope_3397() {
        let session_side = ConversationKey {
            id: "session-12345678-main-side-abcdef01".to_string(),
            session_prefix: "session-12345678-".to_string(),
        };
        let fallback_side = ConversationKey {
            id: "bridge-12345678-main-side-abcdef01".to_string(),
            session_prefix: "bridge-12345678-".to_string(),
        };
        assert_eq!(session_side.scope(), ConversationScope::Side);
        assert_eq!(fallback_side.scope(), ConversationScope::Side);
        for scope in [
            ConversationScope::Main,
            ConversationScope::Fallback,
            ConversationScope::Agent,
            ConversationScope::Side,
        ] {
            assert_eq!(serde_json::json!(scope), scope.label());
        }
    }

    #[test]
    fn clearing_a_session_evicts_all_agent_descendants_only() {
        let store = ConversationStore::default();
        let session_a = ConversationKey::from_headers(Some("session-a"), None);
        let child_a = ConversationKey::from_headers(Some("session-a"), Some("agent-a"));
        let child_b = ConversationKey::from_headers(Some("session-b"), Some("agent-b"));
        for key in [&session_a, &child_a, &child_b] {
            store
                .with_history(&key.id, |history| {
                    history.append_successful_turn(&[item("message", serde_json::json!({}))], &[])
                })
                .unwrap();
        }
        store.clear_session(&session_a.session_prefix).unwrap();
        assert_eq!(store.conversation_count(), 1);
        assert!(
            store
                .with_history(&child_b.id, |history| Ok(history.snapshot().len()))
                .unwrap()
                > 0
        );
        assert_eq!(
            store
                .with_history(&child_a.id, |history| Ok(history.snapshot().len()))
                .unwrap(),
            0
        );
    }

    #[test]
    fn sequential_turns_retain_verbatim_responses_items_in_order() {
        let store = ConversationStore::default();
        let encrypted = "gAAAAABopaque-reasoning";
        let first_input = item(
            "message",
            serde_json::json!({
                "role": "user", "content": [{"type": "input_text", "text": "weather?"}]
            }),
        );
        let assistant = item(
            "message",
            serde_json::json!({
                "id": "msg_server_1", "role": "assistant",
                "content": [{"type": "output_text", "text": "checking"}]
            }),
        );
        let call = item(
            "function_call",
            serde_json::json!({
                "id": "fc_server_1", "call_id": "call_1", "name": "weather", "arguments": "{}"
            }),
        );
        let tool_output = item(
            "function_call_output",
            serde_json::json!({
                "call_id": "call_1", "output": "18C"
            }),
        );
        let reasoning = item(
            "reasoning",
            serde_json::json!({
                "id": "rs_server_1", "encrypted_content": encrypted, "summary": []
            }),
        );

        store
            .with_history(BRIDGE_SESSION_CONVERSATION, |history| {
                history.append_successful_turn(
                    std::slice::from_ref(&first_input),
                    &[assistant.clone(), call.clone()],
                )?;
                history.append_successful_turn(
                    std::slice::from_ref(&tool_output),
                    std::slice::from_ref(&reasoning),
                )
            })
            .unwrap();

        let history = store
            .with_history(
                BRIDGE_SESSION_CONVERSATION,
                |history| Ok(history.snapshot()),
            )
            .unwrap();
        assert_eq!(
            history,
            vec![first_input, assistant, call, tool_output, reasoning]
        );
        assert_eq!(history[4]["encrypted_content"], encrypted);
        assert_eq!(history[1]["id"], "msg_server_1");
    }

    #[test]
    fn provider_boundary_starts_a_fresh_route_epoch() {
        let store = ConversationStore::default();
        let key = ConversationKey::from_headers(Some("session-route"), None);
        store
            .with_history(&key.id, |history| {
                history.enter_route(ConversationRoute::Codex);
                history.append_successful_turn(
                    &[item("message", serde_json::json!({"text": "input"}))],
                    &[item(
                        "reasoning",
                        serde_json::json!({"encrypted_content": "opaque"}),
                    )],
                )
            })
            .unwrap();
        store
            .with_history(&key.id, |history| {
                history.enter_route(ConversationRoute::Claude);
                assert!(history.snapshot().is_empty());
                history.enter_route(ConversationRoute::DeepSeek);
                assert!(history.snapshot().is_empty());
                history.enter_route(ConversationRoute::Codex);
                assert!(history.snapshot().is_empty());
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn compaction_replacement_is_atomic_before_pending_input_is_appended() {
        let store = ConversationStore::default();
        let old = item("message", serde_json::json!({"id": "old"}));
        let compact = item(
            "compaction",
            serde_json::json!({
                "id": "cmp_1", "encrypted_content": "opaque-summary"
            }),
        );
        let pending = item(
            "function_call_output",
            serde_json::json!({
                "call_id": "call_1", "output": "result"
            }),
        );
        store
            .with_history(BRIDGE_SESSION_CONVERSATION, |history| {
                history.append_successful_turn(std::slice::from_ref(&old), &[])?;
                history.replace_history(std::slice::from_ref(&compact))?;
                history.append_successful_turn(std::slice::from_ref(&pending), &[])
            })
            .unwrap();
        assert_eq!(
            store
                .with_history(
                    BRIDGE_SESSION_CONVERSATION,
                    |history| Ok(history.snapshot())
                )
                .unwrap(),
            vec![compact, pending]
        );
    }

    #[test]
    fn harness_compaction_fallback_clears_the_temporary_replay_once() {
        let mut history = ConversationHistory::new(HistoryLimits::default());
        history
            .append_successful_turn(&[item("message", serde_json::json!({"id": "old"}))], &[])
            .unwrap();
        history.begin_harness_compaction_fallback(true);
        assert!(history.snapshot().is_empty());
        history
            .append_successful_turn(
                &[item(
                    "message",
                    serde_json::json!({"id": "temporary-replay"}),
                )],
                &[],
            )
            .unwrap();

        assert!(history.finish_harness_compaction_fallback());
        assert!(history.snapshot().is_empty());
        assert!(!history.finish_harness_compaction_fallback());
    }

    #[test]
    fn harness_compaction_fallback_defers_valid_history_clear_until_finished() {
        let mut history = ConversationHistory::new(HistoryLimits::default());
        let prior = item("message", serde_json::json!({"id": "canonical"}));
        history
            .append_successful_turn(std::slice::from_ref(&prior), &[])
            .unwrap();
        history.begin_harness_compaction_fallback(false);
        assert_eq!(history.snapshot(), vec![prior]);
        assert!(history.finish_harness_compaction_fallback());
        assert!(history.snapshot().is_empty());
        assert!(!history.finish_harness_compaction_fallback());
    }

    #[test]
    fn provider_compaction_cancels_a_stale_harness_fallback_reset() {
        let mut history = ConversationHistory::new(HistoryLimits::default());
        history.begin_harness_compaction_fallback(true);
        history
            .append_successful_turn(
                &[item(
                    "message",
                    serde_json::json!({"id": "temporary-replay"}),
                )],
                &[],
            )
            .unwrap();
        let compact = item(
            "compaction",
            serde_json::json!({"encrypted_content": "opaque"}),
        );

        history
            .install_provider_compaction(std::slice::from_ref(&compact))
            .unwrap();
        assert!(!history.finish_harness_compaction_fallback());
        assert_eq!(history.snapshot(), vec![compact]);
    }

    #[test]
    fn concurrent_operations_cannot_observe_half_replaced_history() {
        let store = Arc::new(ConversationStore::default());
        #[expect(
            clippy::disallowed_types,
            reason = "test-only rendezvous barrier synchronizing parallel worker threads"
        )]
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let old = item("message", serde_json::json!({"id": "old"}));
        store
            .with_history(BRIDGE_SESSION_CONVERSATION, |history| {
                history.append_successful_turn(&[old], &[])
            })
            .unwrap();

        let replacing_store = Arc::clone(&store);
        let replacing_barrier = Arc::clone(&barrier);
        let replace = thread::spawn(move || {
            replacing_store
                .with_history(BRIDGE_SESSION_CONVERSATION, |history| {
                    history.replace_history(&[item(
                        "compaction",
                        serde_json::json!({"id": "compact"}),
                    )])?;
                    replacing_barrier.wait();
                    history.append_successful_turn(
                        &[item("message", serde_json::json!({"id": "pending"}))],
                        &[],
                    )
                })
                .unwrap();
        });
        let reading_store = Arc::clone(&store);
        let reading = thread::spawn(move || {
            barrier.wait();
            reading_store
                .with_history(
                    BRIDGE_SESSION_CONVERSATION,
                    |history| Ok(history.snapshot()),
                )
                .unwrap()
        });
        replace.join().unwrap();
        let observed = reading.join().unwrap();
        assert_eq!(
            observed,
            vec![
                item("compaction", serde_json::json!({"id": "compact"})),
                item("message", serde_json::json!({"id": "pending"})),
            ]
        );
    }

    #[test]
    fn failed_attempt_is_not_recorded_and_session_end_evicts_history() {
        let store = ConversationStore::default();
        // Failed attempts deliberately do not call append_successful_turn.
        store
            .with_history(
                BRIDGE_SESSION_CONVERSATION,
                |history| Ok(history.snapshot()),
            )
            .unwrap();
        assert_eq!(store.conversation_count(), 1);
        store.clear().unwrap();
        assert_eq!(store.conversation_count(), 0);
    }

    #[test]
    fn capacity_rejection_can_clear_a_conversation_before_the_next_replay() {
        let store = ConversationStore::new(HistoryLimits {
            max_conversations: 1,
            max_items_per_conversation: 1,
            max_bytes_per_conversation: 1024,
        });
        store
            .with_history(BRIDGE_SESSION_CONVERSATION, |history| {
                history.append_successful_turn(&[item("message", serde_json::json!({}))], &[])
            })
            .unwrap();
        store
            .with_history(BRIDGE_SESSION_CONVERSATION, |history| {
                assert_eq!(
                    history
                        .append_successful_turn(
                            &[item("message", serde_json::json!({"id": "too-many"}))],
                            &[]
                        )
                        .unwrap_err(),
                    HistoryError::HistoryLimit
                );
                history.clear();
                Ok(())
            })
            .unwrap();
        assert!(store
            .with_history(
                BRIDGE_SESSION_CONVERSATION,
                |history| Ok(history.snapshot())
            )
            .unwrap()
            .is_empty());
    }

    #[test]
    fn conversation_and_history_limits_are_explicit() {
        let zero_store = ConversationStore::new(HistoryLimits {
            max_conversations: 0,
            max_items_per_conversation: 1,
            max_bytes_per_conversation: 1024,
        });
        assert_eq!(
            zero_store.with_history("one", |_| Ok(())).unwrap_err(),
            HistoryError::ConversationLimit
        );

        let store = ConversationStore::new(HistoryLimits {
            max_conversations: 1,
            max_items_per_conversation: 1,
            max_bytes_per_conversation: 1024,
        });
        store
            .with_history("one", |history| {
                history.append_successful_turn(&[item("message", serde_json::json!({}))], &[])
            })
            .unwrap();
        // #3277: inserting past capacity evicts the least-recently-used idle
        // conversation instead of permanently returning ConversationLimit.
        store.with_history("two", |_| Ok(())).unwrap();
        assert_eq!(store.conversation_count(), 1);
        assert!(store
            .with_history("one", |history| Ok(history.snapshot()))
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .with_history("one", |history| {
                    history.append_successful_turn(
                        &[
                            item("message", serde_json::json!({"id": "a"})),
                            item("message", serde_json::json!({"id": "b"})),
                        ],
                        &[],
                    )
                })
                .unwrap_err(),
            HistoryError::HistoryLimit
        );
    }

    #[test]
    fn sanitized_and_provisional_call_ids_remap_back_to_raw_upstream_id() {
        let store = ConversationStore::default();
        store
            .with_history("sess-remap", |history| {
                history.append_successful_turn(
                    &[],
                    &[serde_json::json!({
                        "type": "function_call",
                        "id": "fc_provisional_1",
                        "call_id": "call:abc.123",
                        "name": "Bash",
                        "arguments": "{}"
                    })],
                )?;
                let sanitized = crate::codex_sse::sanitize_tool_id("call:abc.123");
                assert_ne!(sanitized, "call:abc.123");
                let mut items = vec![
                    serde_json::json!({
                        "type": "function_call_output",
                        "call_id": sanitized,
                        "output": "ok"
                    }),
                    serde_json::json!({
                        "type": "function_call_output",
                        "call_id": "fc_provisional_1",
                        "output": "ok2"
                    }),
                ];
                history.remap_sanitized_call_ids(&mut items);
                assert_eq!(items[0]["call_id"], "call:abc.123");
                assert_eq!(items[1]["call_id"], "call:abc.123");
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn conversation_store_evicts_least_recently_used_entry() {
        let store = ConversationStore::new(HistoryLimits {
            max_conversations: 2,
            max_items_per_conversation: 8,
            max_bytes_per_conversation: 4096,
        });
        store
            .with_history("a", |h| {
                h.append_successful_turn(&[item("message", serde_json::json!({"id": "a"}))], &[])
            })
            .unwrap();
        store
            .with_history("b", |h| {
                h.append_successful_turn(&[item("message", serde_json::json!({"id": "b"}))], &[])
            })
            .unwrap();
        // Touch "a" so "b" becomes least recently used.
        store.with_history("a", |_| Ok(())).unwrap();
        store.with_history("c", |_| Ok(())).unwrap();
        assert_eq!(store.conversation_count(), 2);
        assert_eq!(
            store.with_history("a", |h| Ok(h.snapshot().len())).unwrap(),
            1
        );
        assert!(store
            .with_history("b", |h| Ok(h.snapshot().is_empty()))
            .unwrap());
    }

    #[test]
    fn subagent_burst_preserves_idle_main_over_idle_agents_3396() {
        let store = ConversationStore::default();
        store
            .with_history("session-burst-main", |h| {
                h.append_successful_turn(
                    &[item("message", serde_json::json!({"id": "main-turn"}))],
                    &[],
                )
            })
            .unwrap();
        for idx in 0..33 {
            let key = format!("session-burst-agent-{idx}");
            store
                .with_history(&key, |h| {
                    h.append_successful_turn(
                        &[item("message", serde_json::json!({"id": idx}))],
                        &[],
                    )
                })
                .unwrap();
        }
        assert_eq!(
            store
                .with_history("session-burst-main", |h| Ok(h.snapshot().len()))
                .unwrap(),
            1,
            "idle main conversation must not be evicted before idle subagents"
        );
    }

    #[test]
    fn evicting_main_when_all_idle_reports_evicted_key_and_advances_epoch_3396() {
        let store = ConversationStore::new(HistoryLimits {
            max_conversations: 2,
            max_items_per_conversation: 8,
            max_bytes_per_conversation: 4096,
        });
        let mut evicted0 = Vec::new();
        let first_epoch = store
            .with_history_on_evict(
                "session-1-main",
                |e| evicted0.extend_from_slice(e),
                |h| Ok(h.boundary_epoch()),
            )
            .unwrap();
        assert!(evicted0.is_empty());
        let mut evicted1 = Vec::new();
        let _e2 = store
            .with_history_on_evict(
                "session-2-main",
                |e| evicted1.extend_from_slice(e),
                |h| Ok(h.boundary_epoch()),
            )
            .unwrap();
        assert!(evicted1.is_empty());
        // Third main session must evict the oldest idle main session and report it
        // with a strictly newer eviction_epoch before the operation runs.
        let mut evicted2 = Vec::new();
        let _e3 = store
            .with_history_on_evict(
                "session-3-main",
                |e| evicted2.extend_from_slice(e),
                |h| Ok(h.boundary_epoch()),
            )
            .unwrap();
        assert_eq!(evicted2.len(), 1);
        assert_eq!(evicted2[0].0, "session-1-main");
        assert!(evicted2[0].1 > first_epoch);
        // Recreating session-1-main assigns a strictly newer boundary_epoch than eviction_epoch.
        let recreated_epoch = store
            .with_history("session-1-main", |h| Ok(h.boundary_epoch()))
            .unwrap();
        assert!(recreated_epoch > evicted2[0].1);
    }

    #[test]
    fn boundary_epoch_advances_on_every_history_invalidating_mutation_3396() {
        let store = ConversationStore::default();
        store
            .with_history("session-ep-main", |h| {
                let mut epoch = h.boundary_epoch();
                assert!(epoch >= 1);

                // Normal append must NOT bump boundary_epoch.
                h.append_successful_turn(&[item("message", serde_json::json!({"id": 1}))], &[])?;
                assert_eq!(h.boundary_epoch(), epoch);

                // Entering initial route does not invalidate; switching routes does.
                assert!(!h.enter_route(ConversationRoute::Codex));
                assert_eq!(h.boundary_epoch(), epoch);
                assert!(h.enter_route(ConversationRoute::Claude));
                assert!(h.boundary_epoch() > epoch);
                epoch = h.boundary_epoch();

                // clear() advances epoch.
                h.clear();
                assert!(h.boundary_epoch() > epoch);
                epoch = h.boundary_epoch();

                // replace_history() advances epoch.
                h.replace_history(&[item("message", serde_json::json!({"id": 2}))])?;
                assert!(h.boundary_epoch() > epoch);
                epoch = h.boundary_epoch();

                // install_provider_compaction() and finish_compaction() each advance epoch.
                h.install_provider_compaction(&[item("message", serde_json::json!({"id": 3}))])?;
                assert!(h.boundary_epoch() > epoch);
                epoch = h.boundary_epoch();
                assert!(h.finish_compaction());
                assert!(h.boundary_epoch() > epoch);
                epoch = h.boundary_epoch();

                // Harness compaction fallback begin + finish each advance epoch.
                h.begin_harness_compaction_fallback(false);
                assert!(h.boundary_epoch() > epoch);
                epoch = h.boundary_epoch();
                assert!(h.finish_harness_compaction_fallback());
                assert!(h.boundary_epoch() > epoch);
                Ok(())
            })
            .unwrap();
    }
}
