//! Agent message bulletin board (`/v1/board/messages`) and worktree-aware
//! agent occupancy directory (`/v1/board/agents`, `/v1/board/repos`).
//!
//! clud, Hermes and other agents post short messages addressed to an agent
//! (by its `CLUD_BOARD_ID` / `CLUD_SESSION_ID`) or to `all`. Alongside the
//! messages the board tracks each agent's cwd, canonical `worktree`, git
//! `repo`/`branch`, and a time-bounded activity lease so agents can see who is
//! actively working in which checkout and avoid stomping each other.

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tiny_http::{Method, Request};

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
}

fn agents() -> &'static Mutex<Agents> {
    static AGENTS: OnceLock<Mutex<Agents>> = OnceLock::new();
    AGENTS.get_or_init(|| Mutex::new(Agents::default()))
}

/// Record (or merge) an agent's card. Used by the daemon when it creates a
/// sub-agent session or handles `POST /v1/board/agents`.
pub(crate) fn register_agent(update: AgentUpdate) -> Result<UpsertResponse, &'static str> {
    agents()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .upsert(update, now_ms())
}

/// The stored card for `id`, if any.
pub(crate) fn agent_card(id: &str) -> Option<AgentCard> {
    agents()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(id)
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
    let _ = agents()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .activate_turn(update, turn_id, now_ms());
}

/// Throttled lease renewal while `turn_id` is streaming output.
pub(crate) fn touch_session_turn(session_id: &str, turn_id: &str) {
    let _ = agents()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .touch_turn(session_id, turn_id, now_ms());
}

/// Release a daemon session's lease if `turn_id` is still its active turn.
pub(crate) fn release_session_turn(session_id: &str, turn_id: &str) {
    let _ = agents()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .release_turn(session_id, turn_id, now_ms());
}

/// Unconditionally release an agent's lease (e.g. on `kill` or `interrupt`).
pub(crate) fn release_lease(id: &str) -> Option<AgentCardView> {
    agents()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .release(id, now_ms())
}

#[derive(Default)]
pub(crate) struct Board {
    messages: VecDeque<BoardMessage>,
    last_cursor: u64,
}

impl Board {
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
        if self.messages.len() == MAX_MESSAGES {
            self.messages.pop_front();
        }
        self.messages.push_back(message.clone());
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
}

fn board() -> &'static Mutex<Board> {
    static BOARD: OnceLock<Mutex<Board>> = OnceLock::new();
    BOARD.get_or_init(|| Mutex::new(Board::default()))
}

/// Best-effort system notice to one board address, never a broadcast.
pub(super) fn notify(to: &str, body: &str) {
    if to.trim() != "all" {
        let _ = board()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .post("clud", to, body, now_ms());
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
    let posted = board()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .post(&dto.from, &dto.to, &dto.body, now_ms());
    match posted {
        Ok(message) => respond_serialized(request, 201, &message),
        Err(message) => error(request, 400, "invalid_request", message),
    }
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
    let (messages, next_cursor) = board()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .read(&to, after, limit);
    respond_serialized(
        request,
        200,
        &PageDto {
            messages,
            next_cursor,
        },
    );
}

/// Snapshot live worktree occupancy directly from the in-memory board directory
/// for `DashboardState` (`/state.json`) without doing any extra I/O.
pub(super) fn snapshot_repos() -> Vec<RepoOccupancy> {
    agents()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .repos(&AgentFilter::default(), now_ms())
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
    let repos = agents()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .repos(&filter, now_ms());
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
            let view = agents()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_view(&id, now_ms());
            match view {
                Some(card) => respond_serialized(request, 200, &card),
                None => error(request, 404, "not_found", "no such agent"),
            }
        }
        (Method::Delete, Some((id, true))) => match release_lease(&id) {
            Some(card) => respond_serialized(request, 200, &card),
            None => error(request, 404, "not_found", "no such agent"),
        },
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
                Err(message) => error(request, 400, "invalid_request", message),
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
    let (cards, active_count, idle_count) = agents()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .list_views(&filter, now_ms());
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
}
