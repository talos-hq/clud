//! Agent message bulletin board (`/v1/board/messages`) and worktree-aware
//! agent occupancy directory (`/v1/board/agents`, `/v1/board/repos`).
//!
//! clud, Hermes and other agents post short messages addressed to an agent
//! (by its `CLUD_BOARD_ID` / `CLUD_SESSION_ID`) or to `all`. Alongside the
//! messages the board tracks each agent's cwd, canonical `worktree`, git
//! `repo`/`branch`, and a time-bounded activity lease so agents can see who is
//! actively working in which checkout and avoid stomping each other.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tiny_http::Method;

use super::http::Request;

use crate::sync::{wait_until, Condvar, Deadline, Mutex, WaitError};

pub(crate) use super::board_agents::{
    AgentCard, AgentCardView, AgentFilter, AgentUpdate, Agents, RepoOccupancy, StateFilter,
    UpsertResponse, MAX_LEASE_TTL_MS,
};
use super::http::http_response::{read_body, respond_json};

/// Recipient that every agent's read includes.
pub(crate) const BROADCAST: &str = "all";
const MAX_MESSAGES: usize = 1024;
const MAX_BODY_CHARS: usize = 16 * 1024;
const MAX_NAME_CHARS: usize = 256;
const MAX_PAGE: usize = 128;
const MAX_DELIVERY_RECIPIENTS: usize = 2048;
/// Maximum server-side event-wait budget for one `GET /v1/board/messages?wait_ms=...`.
const MAX_WAIT_MS: u64 = 60_000;
/// Cap concurrent long-polling waiter threads so `run_dashboard_loop` never blocks
/// and a burst of clients cannot exhaust OS threads.
const MAX_BOARD_WAITERS: usize = 64;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct BoardMessage {
    pub cursor: u64,
    pub at_ms: u64,
    pub from: String,
    pub to: String,
    pub body: String,
}

#[derive(Debug, Deserialize)]
struct PostDto {
    to: String,
    #[serde(default)]
    from: String,
    body: String,
}

#[derive(Debug, Serialize)]
struct PageDto {
    messages: Vec<BoardMessage>,
    next_cursor: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    claimed: Option<bool>,
}

fn agents() -> &'static Mutex<Agents> {
    static AGENTS: OnceLock<Mutex<Agents>> = OnceLock::new();
    AGENTS.get_or_init(|| Mutex::new(Agents::default()))
}

// These guards protect only bounded in-memory board pages and agent records.
const BOARD_LOCK_BUDGET: Duration = Duration::from_millis(250);
const BOARD_BUSY: &str = "board state is busy";

fn with_agents<R>(operation: impl FnOnce(&mut Agents) -> R) -> Result<R, WaitError> {
    with_board_state(agents(), operation)
}

#[track_caller]
fn with_board_state<T, R>(
    state: &Mutex<T>,
    operation: impl FnOnce(&mut T) -> R,
) -> Result<R, WaitError> {
    let mut state = state.lock_for(Deadline::after(BOARD_LOCK_BUDGET), BOARD_LOCK_BUDGET)?;
    Ok(operation(&mut state))
}

fn board_busy(request: Request) {
    error(request, 503, "board_busy", BOARD_BUSY);
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum RegisterAgentError {
    #[error(transparent)]
    Busy(#[from] WaitError),
    #[error("{0}")]
    Invalid(&'static str),
}

/// Record (or merge) an agent's card. Used by the daemon when it creates a
/// sub-agent session or handles `POST /v1/board/agents`.
pub(crate) fn register_agent(update: AgentUpdate) -> Result<UpsertResponse, RegisterAgentError> {
    with_agents(|agents| agents.upsert(update, now_ms()))?.map_err(RegisterAgentError::Invalid)
}

/// The stored card for `id`, if any.
pub(crate) fn agent_card(id: &str) -> Option<AgentCard> {
    with_agents(|agents| agents.get(id)).ok().flatten()
}

/// Activate (or re-hydrate) a daemon API session's board lease for `turn_id`.
pub(crate) fn activate_session_turn(record: &super::api_sessions::ApiSessionRecord, turn_id: &str) {
    let cwd = crate::path_norm::strip_verbatim(&record.cwd)
        .to_string_lossy()
        .into_owned();
    let update = AgentUpdate {
        id: record.id.clone(),
        cwd: Some(cwd),
        kind: Some(record.backend.as_str().to_string()),
        ..AgentUpdate::default()
    };
    let _ = with_agents(|agents| agents.activate_turn(update, turn_id, now_ms()));
}

/// Throttled lease renewal while `turn_id` is streaming output.
pub(crate) fn touch_session_turn(session_id: &str, turn_id: &str) {
    let _ = with_agents(|agents| agents.touch_turn(session_id, turn_id, now_ms()));
}

/// Release a daemon session's lease if `turn_id` is still its active turn.
pub(crate) fn release_session_turn(session_id: &str, turn_id: &str) {
    let _ = with_agents(|agents| agents.release_turn(session_id, turn_id, now_ms()));
}

/// Unconditionally release an agent's lease (e.g. on `kill` or `interrupt`).
pub(crate) fn release_lease(id: &str) -> Option<AgentCardView> {
    with_agents(|agents| agents.release(id, now_ms()))
        .ok()
        .flatten()
}

/// Options governing event-driven hook delivery, deduplicated reads, and peeks (#2955).
#[derive(Debug, Default, Clone)]
pub(crate) struct ReadOptions {
    /// Return only messages directly addressed to `to` (excluding broadcasts).
    pub direct_only: bool,
    /// Atomically claim attributed non-self direct messages so racing hooks
    /// and subsequent manual `board_read` calls never double-deliver them.
    pub claim: bool,
    /// Coordinate direct-message deduplication with automatic hook delivery:
    /// skips already-delivered direct messages (while preserving broadcasts)
    /// and marks newly returned direct messages as delivered unless `peek` is set.
    pub dedup_direct: bool,
    /// Read-only inspection: never advances `delivered_direct`.
    pub peek: bool,
    /// Optional exact-match sender allowlist for automatic delivery (`claim`).
    pub allow_from: Option<Vec<String>>,
}

#[derive(Default)]
pub(crate) struct Board {
    messages: VecDeque<BoardMessage>,
    last_cursor: u64,
    /// Per-recipient cursors of direct messages already delivered via hook or
    /// `board_read(dedup_direct=true)`. Pruned against the oldest retained
    /// message cursor so memory stays bounded by `MAX_MESSAGES`.
    delivered_direct: HashMap<String, BTreeSet<u64>>,
}

impl Board {
    fn oldest_cursor(&self) -> u64 {
        self.messages.front().map_or(u64::MAX, |m| m.cursor)
    }

    fn prune_delivered(&mut self) {
        let floor = self.oldest_cursor();
        self.delivered_direct.retain(|_, set| {
            set.retain(|&cursor| cursor >= floor);
            !set.is_empty()
        });
    }

    fn record_delivered(&mut self, recipient: &str, cursors: &[u64]) {
        if recipient.is_empty() || cursors.is_empty() {
            return;
        }
        if !self.delivered_direct.contains_key(recipient)
            && self.delivered_direct.len() >= MAX_DELIVERY_RECIPIENTS
        {
            self.prune_delivered();
            if self.delivered_direct.len() >= MAX_DELIVERY_RECIPIENTS {
                if let Some(evict) = self
                    .delivered_direct
                    .iter()
                    .min_by_key(|(_, set)| set.iter().next_back().copied().unwrap_or(0))
                    .map(|(k, _)| k.clone())
                {
                    self.delivered_direct.remove(&evict);
                }
            }
        }
        self.delivered_direct
            .entry(recipient.to_string())
            .or_default()
            .extend(cursors.iter().copied());
    }

    /// Append a message and return it with its assigned cursor.
    pub(crate) fn post(
        &mut self,
        from: &str,
        to: &str,
        body: &str,
        at_ms: u64,
    ) -> Result<BoardMessage, &'static str> {
        let to = to.trim();
        if to.is_empty() || to.chars().count() > MAX_NAME_CHARS {
            return Err("`to` must be a non-empty session id or \"all\"");
        }
        if from.chars().count() > MAX_NAME_CHARS {
            return Err("`from` is too long");
        }
        if body.trim().is_empty() || body.chars().count() > MAX_BODY_CHARS {
            return Err("`body` must be non-empty and at most 16384 characters");
        }
        self.last_cursor += 1;
        let message = BoardMessage {
            cursor: self.last_cursor,
            at_ms,
            from: from.trim().to_string(),
            to: to.to_string(),
            body: body.to_string(),
        };
        let evicted = self.messages.len() == MAX_MESSAGES;
        if evicted {
            self.messages.pop_front();
        }
        self.messages.push_back(message.clone());
        if evicted {
            self.prune_delivered();
        }
        Ok(message)
    }

    /// Messages after `after` addressed to `to` (plus broadcasts), oldest
    /// first, and the cursor to pass next time. An empty `to` reads them all.
    pub(crate) fn read(&self, to: &str, after: u64, limit: usize) -> (Vec<BoardMessage>, u64) {
        let limit = limit.clamp(1, MAX_PAGE);
        let page: Vec<BoardMessage> = self
            .messages
            .iter()
            .filter(|m| m.cursor > after)
            .filter(|m| to.is_empty() || m.to == to || m.to == BROADCAST)
            .take(limit)
            .cloned()
            .collect();
        // A short page means every newer message was examined, so the caller
        // can skip past messages addressed to someone else.
        let next = match page.last() {
            Some(last) if page.len() == limit => last.cursor,
            _ => after.max(self.last_cursor),
        };
        (page, next)
    }

    /// Read messages with optional direct-only filtering, sender allowlist,
    /// non-destructive peek, and atomic per-recipient direct-message dedup (#2955).
    pub(crate) fn read_with_options(
        &mut self,
        to: &str,
        after: u64,
        limit: usize,
        opts: &ReadOptions,
    ) -> (Vec<BoardMessage>, u64) {
        let direct_only = opts.direct_only || opts.claim;
        if !direct_only && !opts.dedup_direct && opts.allow_from.is_none() {
            return self.read(to, after, limit);
        }
        if direct_only && (to.is_empty() || to == BROADCAST) {
            return (Vec::new(), after.max(self.last_cursor));
        }
        let limit = limit.clamp(1, MAX_PAGE);
        let check_delivered = !to.is_empty() && (opts.claim || opts.dedup_direct);
        let delivered = if check_delivered {
            self.delivered_direct.get(to)
        } else {
            None
        };

        let page: Vec<BoardMessage> = self
            .messages
            .iter()
            .filter(|m| m.cursor > after)
            .filter(|m| message_matches_read_options(m, to, direct_only, opts, delivered))
            .take(limit)
            .cloned()
            .collect();

        let next = match page.last() {
            Some(last) if page.len() == limit => last.cursor,
            _ => after.max(self.last_cursor),
        };

        if !opts.peek && !to.is_empty() && (opts.claim || opts.dedup_direct) {
            let direct_cursors: Vec<u64> = page
                .iter()
                .filter(|m| m.to == to && m.to != BROADCAST)
                .map(|m| m.cursor)
                .collect();
            self.record_delivered(to, &direct_cursors);
        }

        (page, next)
    }
}

fn message_matches_read_options(
    message: &BoardMessage,
    to: &str,
    direct_only: bool,
    opts: &ReadOptions,
    delivered: Option<&BTreeSet<u64>>,
) -> bool {
    let addressed = if direct_only {
        message.to == to
    } else {
        to.is_empty() || message.to == to || message.to == BROADCAST
    };
    if !addressed {
        return false;
    }
    if opts.claim && (message.from.is_empty() || message.from == to) {
        return false;
    }
    if let Some(allowed) = opts.allow_from.as_ref() {
        if !allowed.iter().any(|sender| sender == &message.from) {
            return false;
        }
    }
    if message.to == to && message.to != BROADCAST {
        if let Some(seen) = delivered {
            if seen.contains(&message.cursor) {
                return false;
            }
        }
    }
    true
}

fn board_signal() -> &'static (Mutex<Board>, Condvar) {
    static BOARD: OnceLock<(Mutex<Board>, Condvar)> = OnceLock::new();
    BOARD.get_or_init(|| (Mutex::new(Board::default()), Condvar::new()))
}

static WAITER_COUNT: AtomicUsize = AtomicUsize::new(0);

struct BoardWaiterSlot;

impl BoardWaiterSlot {
    fn try_acquire() -> Option<Self> {
        let mut count = WAITER_COUNT.load(Ordering::Relaxed);
        while count < MAX_BOARD_WAITERS {
            match WAITER_COUNT.compare_exchange_weak(
                count,
                count + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self),
                Err(current) => count = current,
            }
        }
        None
    }
}

impl Drop for BoardWaiterSlot {
    fn drop(&mut self) {
        WAITER_COUNT.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Best-effort system notice to one board address, never a broadcast.
pub(super) fn notify(to: &str, body: &str) {
    if to.trim() != "all" {
        let (lock, cv) = board_signal();
        let posted = with_board_state(lock, |board| board.post("clud", to, body, now_ms()));
        if matches!(posted, Ok(Ok(_))) {
            cv.notify_all();
        }
    }
}

/// Wall-clock epoch ms. Deliberately `SystemTime` (not `Instant`) so laptop
/// sleep/suspend naturally expires stale leases on wake.
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn query_value<'a>(url: &'a str, name: &str) -> Option<&'a str> {
    url.split_once('?')?.1.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (key == name).then_some(value)
    })
}

fn query_decoded(url: &str, name: &str) -> Option<String> {
    query_value(url, name)
        .map(|raw| percent_decode(raw, true))
        .filter(|v| !v.is_empty())
}

fn query_bool(url: &str, name: &str) -> bool {
    matches!(
        query_value(url, name)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("1" | "true" | "yes")
    )
}

fn parse_state_filter(url: &str) -> Result<Option<StateFilter>, &'static str> {
    if query_bool(url, "active_only") {
        return Ok(Some(StateFilter::Active));
    }
    match query_decoded(url, "state") {
        Some(raw) => StateFilter::parse(&raw)
            .map(Some)
            .ok_or("`state` must be \"active\", \"idle\", or \"all\""),
        None => Ok(None),
    }
}

fn error(request: Request, status: u16, code: &str, message: &str) {
    let body = serde_json::json!({"code": code, "message": message});
    respond_json(request, status, body.to_string().as_bytes());
}

fn respond_serialized<T: Serialize>(request: Request, status: u16, value: &T) {
    respond_json(
        request,
        status,
        &serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec()),
    );
}

/// Route `/v1/board/*`; hands the request back when the path is not the board's.
pub(super) fn handle(request: Request, method: &Method, path: &str, url: &str) -> Option<Request> {
    if path == "/v1/board/repos" {
        handle_repos(request, method, url);
        return None;
    }
    if path == "/v1/board/agents" || path.starts_with("/v1/board/agents/") {
        handle_agents(request, method, path, url);
        return None;
    }
    if path != "/v1/board/messages" {
        return Some(request);
    }
    match method {
        Method::Post => handle_post_message(request),
        Method::Get => handle_get_messages(request, url),
        _ => error(request, 405, "method_not_allowed", "use GET or POST"),
    }
    None
}

fn handle_post_message(mut request: Request) {
    let Some(dto) = read_body(&mut request)
        .ok()
        .and_then(|body| serde_json::from_slice::<PostDto>(&body).ok())
    else {
        error(
            request,
            400,
            "invalid_request",
            "expected {to, body, from?}",
        );
        return;
    };
    let (lock, cv) = board_signal();
    let posted = with_board_state(lock, |board| {
        board.post(&dto.from, &dto.to, &dto.body, now_ms())
    });
    match posted {
        Ok(Ok(message)) => {
            cv.notify_all();
            respond_serialized(request, 201, &message);
        }
        Ok(Err(message)) => error(request, 400, "invalid_request", message),
        Err(_) => board_busy(request),
    }
}

fn parse_allow_from(url: &str) -> Option<Vec<String>> {
    let raw = query_decoded(url, "allow_from")?;
    let senders: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    (!senders.is_empty()).then_some(senders)
}

fn handle_get_messages(request: Request, url: &str) {
    let to = query_value(url, "to")
        .map(|raw| percent_decode(raw, true))
        .unwrap_or_default();
    let after = query_value(url, "after")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let limit = query_value(url, "limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(MAX_PAGE);
    let wait_ms = query_value(url, "wait_ms")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0)
        .min(MAX_WAIT_MS);
    let opts = ReadOptions {
        direct_only: query_bool(url, "direct_only"),
        claim: query_bool(url, "claim"),
        dedup_direct: query_bool(url, "dedup_direct"),
        peek: query_bool(url, "peek"),
        allow_from: parse_allow_from(url),
    };

    let claimed = (opts.claim && !opts.peek).then_some(true);
    let (lock, _) = board_signal();
    let Ok((messages, next_cursor)) = with_board_state(lock, |board| {
        board.read_with_options(&to, after, limit, &opts)
    }) else {
        return board_busy(request);
    };
    if !messages.is_empty() || wait_ms == 0 {
        respond_serialized(
            request,
            200,
            &PageDto {
                messages,
                next_cursor,
                claimed,
            },
        );
        return;
    }

    let Some(slot) = BoardWaiterSlot::try_acquire() else {
        respond_serialized(
            request,
            200,
            &PageDto {
                messages,
                next_cursor,
                claimed,
            },
        );
        return;
    };

    let spawn = std::thread::Builder::new()
        .name("clud-board-wait".to_string())
        .spawn(move || {
            let _slot = slot;
            wait_for_messages_and_respond(request, to, after, limit, opts, wait_ms);
        });
    if spawn.is_err() {
        // Thread creation failed; slot was already moved/dropped on error.
    }
}

fn wait_for_messages_and_respond(
    request: Request,
    to: String,
    after: u64,
    limit: usize,
    opts: ReadOptions,
    wait_ms: u64,
) {
    let claimed = (opts.claim && !opts.peek).then_some(true);
    let deadline = Deadline::after(Duration::from_millis(wait_ms));
    let (lock, cv) = board_signal();
    let Ok(mut guard) = lock.lock_for(
        Deadline::after(BOARD_LOCK_BUDGET.min(deadline.remaining())),
        BOARD_LOCK_BUDGET,
    ) else {
        return board_busy(request);
    };
    let (messages, next_cursor) = loop {
        let page = guard.read_with_options(&to, after, limit, &opts);
        if !page.0.is_empty() || deadline.remaining().is_zero() {
            drop(guard);
            break page;
        }
        guard = match wait_until(cv, guard, deadline) {
            Ok(next) => next,
            Err(WaitError::TimedOut) => break page,
        };
    };
    respond_serialized(
        request,
        200,
        &PageDto {
            messages,
            next_cursor,
            claimed,
        },
    );
}

/// Snapshot live worktree occupancy directly from the in-memory board directory
/// for `DashboardState` (`/state.json`) without doing any extra I/O.
pub(super) fn snapshot_repos() -> Vec<RepoOccupancy> {
    with_agents(|agents| agents.repos(&AgentFilter::default(), now_ms())).unwrap_or_default()
}

/// Snapshot active board card `(id, parent)` pairs for one canonical worktree
/// key without extra I/O (used to annotate checkout-claim presence, #3542).
pub(super) fn active_agents_in_worktree(worktree_key: &str) -> Vec<(String, String)> {
    with_agents(|agents| agents.active_ids_in_worktree(worktree_key, now_ms())).unwrap_or_default()
}

/// Snapshot all active board card `(worktree_key, id, parent)` tuples without
/// extra I/O (used to annotate `WhoAll` checkout-claim listings, #3542).
pub(super) fn active_agents_by_worktree() -> Vec<(String, String, String)> {
    with_agents(|agents| agents.active_cards_by_worktree(now_ms())).unwrap_or_default()
}

fn handle_repos(request: Request, method: &Method, url: &str) {
    if !matches!(method, Method::Get) {
        error(request, 405, "method_not_allowed", "use GET");
        return;
    }
    let state = match parse_state_filter(url) {
        Ok(state) => state,
        Err(msg) => {
            error(request, 400, "invalid_request", msg);
            return;
        }
    };
    let repo = query_decoded(url, "repo");
    let cwd = query_decoded(url, "cwd");
    let worktree = query_decoded(url, "worktree");
    let filter = AgentFilter {
        parent: None,
        repo: repo.as_deref(),
        cwd: cwd.as_deref(),
        worktree: worktree.as_deref(),
        state,
    };
    let Ok(repos) = with_agents(|agents| agents.repos(&filter, now_ms())) else {
        return board_busy(request);
    };
    let body = serde_json::json!({ "repos": repos });
    respond_json(request, 200, body.to_string().as_bytes());
}

/// Parse `/v1/board/agents/...` into `(raw_id, is_lease_subresource)` BEFORE
/// percent-decoding so `%2F` inside subagent ids never collides with `/lease`.
/// Path segments keep literal `+` intact per RFC 3986.
fn parse_agent_subpath(path: &str) -> Option<(String, bool)> {
    let tail = path.strip_prefix("/v1/board/agents/")?;
    if let Some(raw_id) = tail.strip_suffix("/lease") {
        let id = percent_decode(raw_id, false);
        return (!id.is_empty()).then_some((id, true));
    }
    let id = percent_decode(tail, false);
    (!id.is_empty()).then_some((id, false))
}

/// `/v1/board/agents`: `GET` lists cards (filterable by `parent`, `repo`,
/// `cwd`, `worktree`, `active_only`/`state`), `POST` upserts one and returns
/// any active same-worktree `conflicts`, `GET /v1/board/agents/<id>` reads
/// one, and `DELETE /v1/board/agents/<id>/lease` releases an active lease.
fn handle_agents(mut request: Request, method: &Method, path: &str, url: &str) {
    let sub = parse_agent_subpath(path);
    match (method, sub) {
        (Method::Get, Some((id, false))) => {
            match with_agents(|agents| agents.get_view(&id, now_ms())) {
                Ok(Some(card)) => respond_serialized(request, 200, &card),
                Ok(None) => error(request, 404, "not_found", "no such agent"),
                Err(_) => board_busy(request),
            }
        }
        (Method::Delete, Some((id, true))) => {
            match with_agents(|agents| agents.release(&id, now_ms())) {
                Ok(Some(card)) => respond_serialized(request, 200, &card),
                Ok(None) => error(request, 404, "not_found", "no such agent"),
                Err(_) => board_busy(request),
            }
        }
        (Method::Get, None) => handle_list_agents(request, url),
        (Method::Post, None) => {
            let Some(update) = read_body(&mut request)
                .ok()
                .and_then(|body| serde_json::from_slice::<AgentUpdate>(&body).ok())
            else {
                error(
                    request,
                    400,
                    "invalid_request",
                    "expected {id, parent?, cwd?, worktree?, kind?, repo?, branch?, working_on?, lease_ttl_ms?, active?, release?}",
                );
                return;
            };
            match register_agent(update) {
                Ok(response) => respond_serialized(request, 200, &response),
                Err(RegisterAgentError::Busy(_)) => board_busy(request),
                Err(RegisterAgentError::Invalid(message)) => {
                    error(request, 400, "invalid_request", message);
                }
            }
        }
        _ => error(
            request,
            405,
            "method_not_allowed",
            "use GET, POST, or DELETE /v1/board/agents/<id>/lease",
        ),
    }
}

fn handle_list_agents(request: Request, url: &str) {
    let state = match parse_state_filter(url) {
        Ok(state) => state,
        Err(msg) => {
            error(request, 400, "invalid_request", msg);
            return;
        }
    };
    let parent = query_decoded(url, "parent");
    let repo = query_decoded(url, "repo");
    let cwd = query_decoded(url, "cwd");
    let worktree = query_decoded(url, "worktree");
    let filter = AgentFilter {
        parent: parent.as_deref(),
        repo: repo.as_deref(),
        cwd: cwd.as_deref(),
        worktree: worktree.as_deref(),
        state,
    };
    let Ok((cards, active_count, idle_count)) =
        with_agents(|agents| agents.list_views(&filter, now_ms()))
    else {
        return board_busy(request);
    };
    let body = serde_json::json!({
        "agents": cards,
        "active_count": active_count,
        "idle_count": idle_count,
    });
    respond_json(request, 200, body.to_string().as_bytes());
}

fn percent_decode(raw: &str, plus_as_space: bool) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                match std::str::from_utf8(&bytes[i + 1..i + 3])
                    .ok()
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                {
                    Some(byte) => {
                        out.push(byte);
                        i += 3;
                        continue;
                    }
                    None => out.push(b'%'),
                }
            }
            b'+' if plus_as_space => out.push(b' '),
            byte => out.push(byte),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::board_agents::MAX_AGENTS;
    use std::time::Instant;

    #[test]
    fn board_lock_contention_returns_a_typed_timeout() {
        let board = Mutex::new(Board::default());
        let held = board
            .lock_for(
                Deadline::after(Duration::from_secs(1)),
                Duration::from_secs(1),
            )
            .unwrap();
        assert_eq!(with_board_state(&board, |_| ()), Err(WaitError::TimedOut));
        drop(held);
        assert_eq!(with_board_state(&board, |_| ()), Ok(()));
    }

    fn update(id: &str) -> AgentUpdate {
        AgentUpdate {
            id: id.to_string(),
            ..AgentUpdate::default()
        }
    }

    #[test]
    fn agent_cards_merge_partial_updates() {
        let mut agents = Agents::default();
        agents
            .upsert(
                AgentUpdate {
                    parent: Some("main".into()),
                    cwd: Some("/repo".into()),
                    kind: Some("codex".into()),
                    repo: Some("zackees/clud".into()),
                    branch: Some("feat/x".into()),
                    ..update("sub-1")
                },
                1,
            )
            .unwrap();
        let res = agents
            .upsert(
                AgentUpdate {
                    working_on: Some("fixing the parser".into()),
                    ..update("sub-1")
                },
                2,
            )
            .unwrap();
        assert_eq!(res.card.parent, "main");
        assert_eq!(res.card.working_on, "fixing the parser");
        assert_eq!(res.card.repo, "zackees/clud");
        assert_eq!(res.card.branch, "feat/x");
        assert_eq!(res.card.updated_ms, 2);
        assert_eq!(res.card.state, "active");
        agents.upsert(update("other"), 3).unwrap();
        let (children, _, _) = agents.list_views(
            &AgentFilter {
                parent: Some("main"),
                ..AgentFilter::default()
            },
            3,
        );
        assert_eq!(
            children.into_iter().map(|c| c.id).collect::<Vec<_>>(),
            ["sub-1"]
        );
        assert_eq!(agents.list_views(&AgentFilter::default(), 3).0.len(), 2);
    }

    #[test]
    fn agent_cards_reject_bad_ids_and_evict_the_stalest() {
        let mut agents = Agents::default();
        assert!(agents.upsert(update(" "), 0).is_err());
        assert!(agents.upsert(update(BROADCAST), 0).is_err());
        for i in 0..MAX_AGENTS {
            agents
                .upsert(update(&format!("a{i}")), i as u64 + 10)
                .unwrap();
        }
        agents.upsert(update("newest"), 10_000).unwrap();
        assert_eq!(
            agents.list_views(&AgentFilter::default(), 10_000).0.len(),
            MAX_AGENTS
        );
        assert!(agents.get("a0").is_none());
        assert!(agents.get("newest").is_some());
    }

    #[test]
    fn subpath_parses_encoded_subagent_ids_and_lease_suffix_before_decoding() {
        assert_eq!(
            parse_agent_subpath("/v1/board/agents/boss%2Fexplore-1234/lease"),
            Some(("boss/explore-1234".to_string(), true))
        );
        assert_eq!(
            parse_agent_subpath("/v1/board/agents/boss%2Flease"),
            Some(("boss/lease".to_string(), false))
        );
        assert_eq!(
            parse_agent_subpath("/v1/board/agents/boss%2Flease/lease"),
            Some(("boss/lease".to_string(), true))
        );
        assert_eq!(
            parse_agent_subpath("/v1/board/agents/worker+1"),
            Some(("worker+1".to_string(), false))
        );
        assert_eq!(
            parse_agent_subpath("/v1/board/agents/worker+1/lease"),
            Some(("worker+1".to_string(), true))
        );
    }

    #[test]
    fn read_returns_own_and_broadcast_messages_after_the_cursor() {
        let mut board = Board::default();
        board.post("hermes", "a", "for a", 1).unwrap();
        board.post("hermes", "b", "for b", 2).unwrap();
        board.post("clud", BROADCAST, "everyone", 3).unwrap();
        let (page, next) = board.read("a", 0, 10);
        let bodies: Vec<_> = page.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(bodies, ["for a", "everyone"]);
        assert_eq!(next, 3);
        let (page, next) = board.read("a", next, 10);
        assert!(page.is_empty());
        assert_eq!(next, 3);
    }

    #[test]
    fn a_full_page_does_not_skip_unread_messages() {
        let mut board = Board::default();
        for i in 0..3 {
            board.post("x", "a", &format!("m{i}"), 0).unwrap();
        }
        board.post("x", "b", "other", 0).unwrap();
        let (page, next) = board.read("a", 0, 2);
        assert_eq!(page.len(), 2);
        assert_eq!(next, 2);
        let (page, next) = board.read("a", next, 2);
        assert_eq!(
            page.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(),
            ["m2"]
        );
        assert_eq!(next, 4);
    }

    #[test]
    fn invalid_posts_are_rejected() {
        let mut board = Board::default();
        assert!(board.post("x", " ", "hi", 0).is_err());
        assert!(board.post("x", "a", "  ", 0).is_err());
        assert!(board
            .post("x", "a", &"y".repeat(MAX_BODY_CHARS + 1), 0)
            .is_err());
    }

    #[test]
    fn the_board_is_bounded() {
        let mut board = Board::default();
        for _ in 0..MAX_MESSAGES + 5 {
            board.post("x", "a", "m", 0).unwrap();
        }
        assert_eq!(board.messages.len(), MAX_MESSAGES);
        assert_eq!(board.messages.front().unwrap().cursor, 6);
    }

    #[test]
    fn query_values_decode() {
        let url = "/v1/board/messages?to=sess%2D1&after=4";
        assert_eq!(
            query_value(url, "to")
                .map(|raw| percent_decode(raw, true))
                .unwrap(),
            "sess-1"
        );
        assert_eq!(query_value(url, "after"), Some("4"));
        assert_eq!(query_value(url, "limit"), None);
    }

    #[test]
    fn claim_and_dedup_direct_prevent_duplicates_while_preserving_broadcasts() {
        let mut board = Board::default();
        board.post("clud", BROADCAST, "everyone-1", 1).unwrap();
        board.post("clud", "a", "direct-1", 2).unwrap();
        board.post("rogue", "a", "unlisted-1", 3).unwrap();
        board.post("", "a", "anonymous-1", 4).unwrap();
        board.post("a", "a", "self-note", 5).unwrap();

        let hook_opts = ReadOptions {
            direct_only: true,
            claim: true,
            allow_from: Some(vec!["clud".to_string()]),
            ..ReadOptions::default()
        };
        // First hook claim gets only the authorized non-self direct message.
        let (claimed, _) = board.read_with_options("a", 0, 10, &hook_opts);
        assert_eq!(
            claimed.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(),
            ["direct-1"]
        );
        // Second racing hook sees nothing.
        let (claimed_again, _) = board.read_with_options("a", 0, 10, &hook_opts);
        assert!(claimed_again.is_empty());

        // Non-destructive peek sees remaining unread direct messages without consuming them.
        let peek_opts = ReadOptions {
            direct_only: true,
            dedup_direct: true,
            peek: true,
            ..ReadOptions::default()
        };
        let (peeked, _) = board.read_with_options("a", 0, 10, &peek_opts);
        assert_eq!(
            peeked.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(),
            ["unlisted-1", "anonymous-1", "self-note"]
        );

        // Manual board_read(after=-1 -> dedup_direct=true) gets broadcasts + unclaimed direct
        // mail, and never duplicates `direct-1`.
        let manual_opts = ReadOptions {
            dedup_direct: true,
            ..ReadOptions::default()
        };
        let (manual, next) = board.read_with_options("a", 0, 10, &manual_opts);
        assert_eq!(
            manual.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(),
            ["everyone-1", "unlisted-1", "anonymous-1", "self-note"]
        );
        assert_eq!(next, 5);

        // A later hook claim with no allowlist still sees zero duplicates for messages
        // already returned by manual board_read.
        let any_sender_hook = ReadOptions {
            direct_only: true,
            claim: true,
            ..ReadOptions::default()
        };
        let (after_manual, _) = board.read_with_options("a", 0, 10, &any_sender_hook);
        assert!(after_manual.is_empty());

        // Explicit history replay (no dedup_direct/claim) still returns the full backlog.
        let (replay, _) = board.read_with_options("a", 0, 10, &ReadOptions::default());
        assert_eq!(replay.len(), 5);
    }

    #[test]
    fn claim_without_direct_only_still_enforces_direct_sender_and_allowlist() {
        let mut board = Board::default();
        board.post("clud", BROADCAST, "broadcast", 1).unwrap();
        board.post("", "a", "anon", 2).unwrap();
        board.post("a", "a", "self", 3).unwrap();
        board.post("rogue", "a", "unlisted", 4).unwrap();
        board.post("clud", "a", "allowed", 5).unwrap();

        // Even if a caller omits `direct_only`, `claim=true` must still imply
        // direct-only and reject broadcasts, anonymous, self, and unlisted senders.
        let claim_only = ReadOptions {
            claim: true,
            allow_from: Some(vec!["clud".to_string()]),
            ..ReadOptions::default()
        };
        let (claimed, _) = board.read_with_options("a", 0, 10, &claim_only);
        assert_eq!(
            claimed.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(),
            ["allowed"]
        );
        // Empty/broadcast recipient under claim=true must return nothing.
        assert!(board.read_with_options("", 0, 10, &claim_only).0.is_empty());
        assert!(board
            .read_with_options(BROADCAST, 0, 10, &claim_only)
            .0
            .is_empty());

        // Standalone `allow_from` without `claim` or `direct_only` still filters by sender.
        let sender_only = ReadOptions {
            allow_from: Some(vec!["rogue".to_string()]),
            ..ReadOptions::default()
        };
        let (filtered, _) = board.read_with_options("a", 0, 10, &sender_only);
        assert_eq!(
            filtered.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(),
            ["unlisted"]
        );
    }

    #[test]
    fn board_condvar_wakes_waiter_immediately_on_post() {
        let pair = std::sync::Arc::new((Mutex::new(Board::default()), Condvar::new()));
        let poster = std::sync::Arc::clone(&pair);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            let (lock, cv) = &*poster;
            with_board_state(lock, |board| board.post("clud", "waiter", "ping", 10))
                .unwrap()
                .unwrap();
            cv.notify_all();
        });

        let started = Instant::now();
        let (lock, cv) = &*pair;
        let deadline = Deadline::after(Duration::from_secs(5));
        let mut guard = lock.lock_for(deadline, BOARD_LOCK_BUDGET).unwrap();
        let received = loop {
            let (messages, _) = guard.read("waiter", 0, 10);
            if !messages.is_empty() {
                break messages;
            }
            guard = wait_until(cv, guard, deadline).expect("timed out waiting for board wakeup");
        };
        drop(guard);
        crate::sync::join(handle, deadline).expect("poster finished before the test deadline");

        assert_eq!(received.len(), 1);
        assert_eq!(received[0].body, "ping");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "expected prompt wakeup, took {:?}",
            started.elapsed()
        );
    }
}
