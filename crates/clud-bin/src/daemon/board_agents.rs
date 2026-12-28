//! Board agent directory with worktree-scoped occupancy and bounded leases.
//!
//! Each agent card records its working directory, canonical `worktree` root,
//! git `repo`/`branch`, and a time-bounded activity lease. Active/idle state
//! is always computed against the daemon's current wall-clock timestamp so
//! idle agents can never hold onto a checkout lease indefinitely.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::board::BROADCAST;
use super::board_location;

/// Most agent cards kept in memory; stalest idle cards are evicted first.
pub(crate) const MAX_AGENTS: usize = 512;
const MAX_NAME_CHARS: usize = 256;
const MAX_STATUS_CHARS: usize = 2048;
const MAX_CWD_CHARS: usize = 4096;

/// Default activity lease duration (5 minutes).
pub(crate) const DEFAULT_LEASE_TTL_MS: u64 = 300_000;
/// Shortest allowed lease TTL (1 second).
pub(crate) const MIN_LEASE_TTL_MS: u64 = 1_000;
/// Longest allowed lease TTL (15 minutes).
pub(crate) const MAX_LEASE_TTL_MS: u64 = 900_000;
/// Idle cards older than 4 hours are lazily pruned from the directory.
pub(crate) const IDLE_RETENTION_MS: u64 = 4 * 3_600_000;
/// Minimum interval between streaming-output lease renewals for a running turn.
pub(crate) const TURN_TOUCH_THROTTLE_MS: u64 = 30_000;

/// One agent's stored entry in the board's directory.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub(crate) struct AgentCard {
    pub id: String,
    /// Board id of the agent that spawned this one; empty for a root agent.
    #[serde(default)]
    pub parent: String,
    #[serde(default)]
    pub cwd: String,
    /// Canonical checkout root (git worktree top-level, else normalized `cwd`).
    #[serde(default)]
    pub worktree: String,
    /// `claude`, `codex`, a Claude Code subagent type, ...; informational.
    #[serde(default)]
    pub kind: String,
    /// GitHub `owner/repo` of the agent's checkout, when it has one.
    #[serde(default)]
    pub repo: String,
    /// Branch checked out in the agent's cwd.
    #[serde(default)]
    pub branch: String,
    /// The "what I'm working on now" slot.
    #[serde(default)]
    pub working_on: String,
    #[serde(default)]
    pub updated_ms: u64,
    /// Last epoch ms when this agent was actively working.
    #[serde(default)]
    pub last_active_ms: u64,
    /// Epoch ms when the current lease expires (`0` when explicitly released).
    #[serde(default)]
    pub lease_expires_ms: u64,
    /// Cross-platform canonical worktree comparison key.
    #[serde(skip)]
    pub(crate) worktree_key: String,
    /// Active daemon API turn id fencing streaming renewals and turn-end release.
    #[serde(skip)]
    pub(crate) active_turn: Option<String>,
}

impl AgentCard {
    pub(crate) fn is_active(&self, now_ms: u64) -> bool {
        self.lease_expires_ms > now_ms
    }

    pub(crate) fn idle_since_ms(&self) -> u64 {
        if self.lease_expires_ms > 0 {
            self.lease_expires_ms
        } else if self.last_active_ms > 0 {
            self.last_active_ms
        } else {
            self.updated_ms
        }
    }

    pub(crate) fn idle_ms(&self, now_ms: u64) -> u64 {
        if self.is_active(now_ms) {
            0
        } else {
            now_ms.saturating_sub(self.idle_since_ms())
        }
    }

    /// Compute the wire representation of this card at `now_ms`.
    #[must_use]
    pub(crate) fn view(&self, now_ms: u64) -> AgentCardView {
        let active = self.is_active(now_ms);
        let lease_remaining_ms = if active {
            self.lease_expires_ms
                .saturating_sub(now_ms)
                .min(MAX_LEASE_TTL_MS)
        } else {
            0
        };
        AgentCardView {
            id: self.id.clone(),
            parent: self.parent.clone(),
            cwd: self.cwd.clone(),
            worktree: self.worktree.clone(),
            kind: self.kind.clone(),
            repo: self.repo.clone(),
            branch: self.branch.clone(),
            working_on: self.working_on.clone(),
            updated_ms: self.updated_ms,
            last_active_ms: self.last_active_ms,
            lease_expires_ms: self.lease_expires_ms,
            state: if active {
                "active".to_string()
            } else {
                "idle".to_string()
            },
            lease_remaining_ms,
            idle_ms: self.idle_ms(now_ms),
        }
    }
}

/// Wire view of an [`AgentCard`] with server-computed activity & lease fields.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct AgentCardView {
    pub id: String,
    #[serde(default)]
    pub parent: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub worktree: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub working_on: String,
    #[serde(default)]
    pub updated_ms: u64,
    #[serde(default)]
    pub last_active_ms: u64,
    #[serde(default)]
    pub lease_expires_ms: u64,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub lease_remaining_ms: u64,
    #[serde(default)]
    pub idle_ms: u64,
}

/// Flat wire response for `POST /v1/board/agents`: card fields at top level
/// plus any other currently active agents occupying the same `worktree`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct UpsertResponse {
    #[serde(flatten)]
    pub card: AgentCardView,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<AgentCardView>,
}

/// Worktree-grouped occupancy row returned by `GET /v1/board/repos`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct RepoOccupancy {
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub worktree: String,
    #[serde(default)]
    pub occupied: bool,
    #[serde(default)]
    pub active_count: usize,
    #[serde(default)]
    pub idle_count: usize,
    #[serde(default)]
    pub agents: Vec<AgentCardView>,
}

/// A partial card update: absent fields keep their stored value.
#[derive(Debug, Deserialize, Default)]
pub(crate) struct AgentUpdate {
    pub id: String,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub worktree: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub working_on: Option<String>,
    #[serde(default)]
    pub lease_ttl_ms: Option<u64>,
    #[serde(default)]
    pub active: Option<bool>,
    #[serde(default)]
    pub release: Option<bool>,
    /// Optional suffix fallback (`-{short}`) used by `SubagentStop` when the
    /// harness omits `agent_type` and the exact board id is not present.
    #[serde(default)]
    pub release_match_suffix: Option<String>,
}

/// Filter for listing agents or repo occupancy.
#[derive(Debug, Default)]
pub(crate) struct AgentFilter<'a> {
    pub parent: Option<&'a str>,
    pub repo: Option<&'a str>,
    pub cwd: Option<&'a str>,
    pub worktree: Option<&'a str>,
    pub state: Option<StateFilter>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StateFilter {
    Active,
    Idle,
    All,
}

impl StateFilter {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "active" => Some(Self::Active),
            "idle" => Some(Self::Idle),
            "all" | "" => Some(Self::All),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaseIntent {
    Acquire(u64),
    Release,
    Preserve,
}

#[derive(Default)]
pub(crate) struct Agents {
    cards: BTreeMap<String, AgentCard>,
}

fn too_long(value: Option<&String>, max: usize) -> bool {
    value.is_some_and(|v| v.chars().count() > max)
}

fn validate_update(update: &AgentUpdate) -> Result<&str, &'static str> {
    let id = update.id.trim();
    if id.is_empty() || id.chars().count() > MAX_NAME_CHARS || id == BROADCAST {
        return Err("`id` must be a non-empty agent id other than \"all\"");
    }
    if update.active == Some(true) && update.release == Some(true) {
        return Err("cannot set both `active` and `release`");
    }
    let explicitly_releasing = update.release == Some(true) || update.active == Some(false);
    if explicitly_releasing && update.lease_ttl_ms.is_some() {
        return Err("cannot combine `lease_ttl_ms` with `release` or `active: false`");
    }
    let empty_work = update.working_on.as_deref().map(str::trim) == Some("");
    if empty_work && (update.active == Some(true) || update.lease_ttl_ms.is_some()) {
        return Err("cannot acquire a lease while clearing `working_on`");
    }
    if too_long(update.parent.as_ref(), MAX_NAME_CHARS)
        || too_long(update.kind.as_ref(), MAX_NAME_CHARS)
        || too_long(update.repo.as_ref(), MAX_NAME_CHARS)
        || too_long(update.branch.as_ref(), MAX_NAME_CHARS)
        || too_long(update.cwd.as_ref(), MAX_CWD_CHARS)
        || too_long(update.worktree.as_ref(), MAX_CWD_CHARS)
        || too_long(update.working_on.as_ref(), MAX_STATUS_CHARS)
        || too_long(update.release_match_suffix.as_ref(), MAX_NAME_CHARS)
    {
        return Err("a card field is too long");
    }
    Ok(id)
}

fn resolve_lease_intent(update: &AgentUpdate) -> LeaseIntent {
    if update.release == Some(true) || update.active == Some(false) {
        return LeaseIntent::Release;
    }
    let trimmed_work = update.working_on.as_deref().map(str::trim);
    if trimmed_work == Some("") {
        return LeaseIntent::Release;
    }
    if update.active == Some(true)
        || update.lease_ttl_ms.is_some()
        || trimmed_work.is_some_and(|w| !w.is_empty())
    {
        let ttl = update
            .lease_ttl_ms
            .unwrap_or(DEFAULT_LEASE_TTL_MS)
            .clamp(MIN_LEASE_TTL_MS, MAX_LEASE_TTL_MS);
        return LeaseIntent::Acquire(ttl);
    }
    LeaseIntent::Preserve
}

fn has_metadata(update: &AgentUpdate) -> bool {
    update.cwd.is_some()
        || update.worktree.is_some()
        || update.kind.is_some()
        || update.repo.is_some()
        || update.branch.is_some()
        || update.working_on.is_some()
}

fn apply_lease(card: &mut AgentCard, intent: LeaseIntent, at_ms: u64) {
    match intent {
        LeaseIntent::Acquire(ttl) => {
            card.lease_expires_ms = at_ms.saturating_add(ttl);
            card.last_active_ms = at_ms;
        }
        LeaseIntent::Release => {
            if card.lease_expires_ms > at_ms {
                card.last_active_ms = at_ms;
                card.lease_expires_ms = 0;
            }
            card.active_turn = None;
        }
        LeaseIntent::Preserve => {}
    }
}

fn apply_metadata(card: &mut AgentCard, update: AgentUpdate) {
    if let Some(raw_cwd) = update.cwd {
        let loc = board_location::resolve_cwd(&raw_cwd);
        let moved = !card.worktree_key.is_empty() && card.worktree_key != loc.worktree_key;
        card.cwd = loc.cwd;
        if let Some(raw_wt) = update.worktree {
            let (display, key) = board_location::normalize_worktree(&raw_wt);
            card.worktree = display;
            card.worktree_key = key;
        } else {
            card.worktree = loc.worktree;
            card.worktree_key = loc.worktree_key;
        }
        if moved {
            card.repo = loc.repo;
            card.branch = loc.branch;
        } else if loc.in_git_repo {
            if !loc.repo.is_empty() {
                card.repo = loc.repo;
            }
            // Refresh branch unconditionally inside a real git repo so a
            // checkout to detached HEAD clears any stale branch name.
            card.branch = loc.branch;
        } else {
            if !loc.repo.is_empty() {
                card.repo = loc.repo;
            }
            if !loc.branch.is_empty() {
                card.branch = loc.branch;
            }
        }
    } else if let Some(raw_wt) = update.worktree {
        let (display, key) = board_location::normalize_worktree(&raw_wt);
        card.worktree = display;
        card.worktree_key = key;
    }

    let simple_fields = [
        (&mut card.parent, update.parent),
        (&mut card.kind, update.kind),
        (&mut card.repo, update.repo),
        (&mut card.branch, update.branch),
        (&mut card.working_on, update.working_on),
    ];
    for (slot, value) in simple_fields {
        if let Some(value) = value {
            *slot = value.trim().to_string();
        }
    }
}

fn sort_views(views: &mut [AgentCardView]) {
    views.sort_by(|a, b| {
        let a_active = a.state == "active";
        let b_active = b.state == "active";
        b_active
            .cmp(&a_active)
            .then_with(|| b.last_active_ms.cmp(&a.last_active_ms))
            .then_with(|| b.updated_ms.cmp(&a.updated_ms))
            .then_with(|| a.id.cmp(&b.id))
    });
}

impl Agents {
    /// Remove idle cards past [`IDLE_RETENTION_MS`].
    pub(crate) fn prune_expired(&mut self, now_ms: u64) {
        self.cards
            .retain(|_, card| card.is_active(now_ms) || card.idle_ms(now_ms) < IDLE_RETENTION_MS);
    }

    fn evict_if_full(&mut self, incoming_id: &str, now_ms: u64) {
        if self.cards.contains_key(incoming_id) || self.cards.len() < MAX_AGENTS {
            return;
        }
        let victim = self
            .cards
            .values()
            .filter(|card| !card.is_active(now_ms))
            .min_by_key(|card| card.updated_ms)
            .or_else(|| self.cards.values().min_by_key(|card| card.updated_ms))
            .map(|card| card.id.clone());
        if let Some(id) = victim {
            self.cards.remove(&id);
        }
    }

    fn active_conflicts(&self, card: &AgentCard, at_ms: u64) -> Vec<AgentCardView> {
        if !card.is_active(at_ms) || card.worktree_key.is_empty() {
            return Vec::new();
        }
        let mut conflicts: Vec<AgentCardView> = self
            .cards
            .values()
            .filter(|other| {
                other.id != card.id
                    && other.is_active(at_ms)
                    && other.worktree_key == card.worktree_key
            })
            .map(|other| other.view(at_ms))
            .collect();
        sort_views(&mut conflicts);
        conflicts
    }

    /// Create or merge a card; returns the computed wire view and any active
    /// same-worktree conflicts.
    pub(crate) fn upsert(
        &mut self,
        update: AgentUpdate,
        at_ms: u64,
    ) -> Result<UpsertResponse, &'static str> {
        let id = validate_update(&update)?.to_string();
        self.prune_expired(at_ms);

        // Release-only update for an absent id must never insert a ghost card;
        // try the optional SubagentStop suffix fallback first.
        let is_explicit_release = update.release == Some(true) || update.active == Some(false);
        if is_explicit_release && !self.cards.contains_key(&id) {
            if let Some(suffix) = update.release_match_suffix.as_deref() {
                let parent = update.parent.as_deref().unwrap_or("");
                if let Some(released) = self.release_subagent_fallback(parent, suffix, at_ms) {
                    return Ok(UpsertResponse {
                        card: released,
                        conflicts: Vec::new(),
                    });
                }
            }
            if !has_metadata(&update) {
                let stub = AgentCard {
                    id,
                    updated_ms: at_ms,
                    ..AgentCard::default()
                };
                return Ok(UpsertResponse {
                    card: stub.view(at_ms),
                    conflicts: Vec::new(),
                });
            }
        }

        let intent = resolve_lease_intent(&update);
        self.evict_if_full(&id, at_ms);
        let card = self.cards.entry(id.clone()).or_insert_with(|| AgentCard {
            id: id.clone(),
            ..AgentCard::default()
        });
        apply_metadata(card, update);
        apply_lease(card, intent, at_ms);
        card.updated_ms = at_ms;
        let snapshot = card.clone();
        let conflicts = self.active_conflicts(&snapshot, at_ms);
        Ok(UpsertResponse {
            card: snapshot.view(at_ms),
            conflicts,
        })
    }

    /// Release an existing card's active lease without wiping `working_on`.
    pub(crate) fn release(&mut self, id: &str, at_ms: u64) -> Option<AgentCardView> {
        self.prune_expired(at_ms);
        let card = self.cards.get_mut(id)?;
        apply_lease(card, LeaseIntent::Release, at_ms);
        card.updated_ms = at_ms;
        Some(card.view(at_ms))
    }

    /// Fallback release for `SubagentStop` when `agent_type` was omitted:
    /// releases the unique active child of `parent` whose id ends with `suffix`.
    pub(crate) fn release_subagent_fallback(
        &mut self,
        parent: &str,
        suffix: &str,
        at_ms: u64,
    ) -> Option<AgentCardView> {
        let suffix = suffix.trim();
        if suffix.is_empty() {
            return None;
        }
        let matches: Vec<String> = self
            .cards
            .values()
            .filter(|card| {
                card.is_active(at_ms)
                    && (parent.is_empty() || card.parent == parent)
                    && card.id.ends_with(suffix)
            })
            .map(|card| card.id.clone())
            .collect();
        if matches.len() != 1 {
            return None;
        }
        self.release(&matches[0], at_ms)
    }

    /// Start (or re-hydrate) a daemon-managed turn's fenced lease.
    pub(crate) fn activate_turn(
        &mut self,
        update: AgentUpdate,
        turn_id: &str,
        at_ms: u64,
    ) -> Result<AgentCardView, &'static str> {
        let id = validate_update(&update)?.to_string();
        self.prune_expired(at_ms);
        self.evict_if_full(&id, at_ms);
        let card = self.cards.entry(id.clone()).or_insert_with(|| AgentCard {
            id: id.clone(),
            ..AgentCard::default()
        });
        apply_metadata(card, update);
        apply_lease(card, LeaseIntent::Acquire(DEFAULT_LEASE_TTL_MS), at_ms);
        card.active_turn = Some(turn_id.to_string());
        card.updated_ms = at_ms;
        Ok(card.view(at_ms))
    }

    /// Throttled lease renewal while a fenced daemon turn streams output.
    pub(crate) fn touch_turn(&mut self, session_id: &str, turn_id: &str, at_ms: u64) -> bool {
        let Some(card) = self.cards.get_mut(session_id) else {
            return false;
        };
        if card.active_turn.as_deref() != Some(turn_id) {
            return false;
        }
        if at_ms.saturating_sub(card.last_active_ms) < TURN_TOUCH_THROTTLE_MS
            && card.lease_expires_ms > at_ms
        {
            return false;
        }
        apply_lease(card, LeaseIntent::Acquire(DEFAULT_LEASE_TTL_MS), at_ms);
        card.updated_ms = at_ms;
        true
    }

    /// Release a daemon turn's lease only if `turn_id` is still the current fence.
    pub(crate) fn release_turn(&mut self, session_id: &str, turn_id: &str, at_ms: u64) -> bool {
        let Some(card) = self.cards.get_mut(session_id) else {
            return false;
        };
        if card.active_turn.as_deref() != Some(turn_id) {
            return false;
        }
        apply_lease(card, LeaseIntent::Release, at_ms);
        card.updated_ms = at_ms;
        true
    }

    pub(crate) fn get(&self, id: &str) -> Option<AgentCard> {
        self.cards.get(id).cloned()
    }

    pub(crate) fn get_view(&mut self, id: &str, now_ms: u64) -> Option<AgentCardView> {
        self.prune_expired(now_ms);
        self.cards.get(id).map(|card| card.view(now_ms))
    }

    /// Active board cards in `worktree_key` at `now_ms`, returning each card's
    /// `(id, parent)` pair.
    pub(crate) fn active_ids_in_worktree(
        &mut self,
        worktree_key: &str,
        now_ms: u64,
    ) -> Vec<(String, String)> {
        if worktree_key.is_empty() {
            return Vec::new();
        }
        self.prune_expired(now_ms);
        self.cards
            .values()
            .filter(|card| card.is_active(now_ms) && card.worktree_key == worktree_key)
            .map(|card| (card.id.clone(), card.parent.clone()))
            .collect()
    }

    /// All active board cards at `now_ms`, returning `(worktree_key, id, parent)`.
    pub(crate) fn active_cards_by_worktree(
        &mut self,
        now_ms: u64,
    ) -> Vec<(String, String, String)> {
        self.prune_expired(now_ms);
        self.cards
            .values()
            .filter(|card| card.is_active(now_ms) && !card.worktree_key.is_empty())
            .map(|card| {
                (
                    card.worktree_key.clone(),
                    card.id.clone(),
                    card.parent.clone(),
                )
            })
            .collect()
    }

    /// List cards matching `filter`, ordered active-first then newest-first,
    /// along with `(active_count, idle_count)` of the matched set.
    pub(crate) fn list_views(
        &mut self,
        filter: &AgentFilter<'_>,
        now_ms: u64,
    ) -> (Vec<AgentCardView>, usize, usize) {
        self.prune_expired(now_ms);
        let cwd_key = filter.cwd.map(board_location::worktree_key_for);
        let wt_key = filter
            .worktree
            .map(|raw| board_location::normalize_worktree(raw).1);
        let mut views: Vec<AgentCardView> = self
            .cards
            .values()
            .filter(|card| {
                matches_filter(card, filter, cwd_key.as_deref(), wt_key.as_deref(), now_ms)
            })
            .map(|card| card.view(now_ms))
            .collect();
        sort_views(&mut views);
        let active_count = views.iter().filter(|v| v.state == "active").count();
        let idle_count = views.len().saturating_sub(active_count);
        (views, active_count, idle_count)
    }

    /// Group matching cards by canonical `worktree_key`, ordered occupied-first.
    pub(crate) fn repos(&mut self, filter: &AgentFilter<'_>, now_ms: u64) -> Vec<RepoOccupancy> {
        self.prune_expired(now_ms);
        let cwd_key = filter.cwd.map(board_location::worktree_key_for);
        let wt_key = filter
            .worktree
            .map(|raw| board_location::normalize_worktree(raw).1);
        let mut grouped: BTreeMap<String, Vec<&AgentCard>> = BTreeMap::new();
        for card in self.cards.values() {
            if card.worktree_key.is_empty() {
                continue;
            }
            if !matches_filter(card, filter, cwd_key.as_deref(), wt_key.as_deref(), now_ms) {
                continue;
            }
            grouped
                .entry(card.worktree_key.clone())
                .or_default()
                .push(card);
        }
        let mut rows: Vec<RepoOccupancy> = grouped
            .into_values()
            .map(|cards| build_repo_row(&cards, now_ms))
            .collect();
        rows.sort_by(|a, b| {
            b.occupied
                .cmp(&a.occupied)
                .then_with(|| b.active_count.cmp(&a.active_count))
                .then_with(|| a.repo.cmp(&b.repo))
                .then_with(|| a.worktree.cmp(&b.worktree))
        });
        rows
    }
}

fn build_repo_row(cards: &[&AgentCard], now_ms: u64) -> RepoOccupancy {
    let mut views: Vec<AgentCardView> = cards.iter().map(|c| c.view(now_ms)).collect();
    sort_views(&mut views);
    let active_count = views.iter().filter(|v| v.state == "active").count();
    let idle_count = views.len().saturating_sub(active_count);
    let repo = views
        .iter()
        .find(|v| !v.repo.is_empty())
        .map(|v| v.repo.clone())
        .unwrap_or_default();
    let worktree = views
        .first()
        .map(|v| v.worktree.clone())
        .unwrap_or_default();
    RepoOccupancy {
        repo,
        worktree,
        occupied: active_count > 0,
        active_count,
        idle_count,
        agents: views,
    }
}

fn matches_filter(
    card: &AgentCard,
    filter: &AgentFilter<'_>,
    cwd_key: Option<&str>,
    wt_key: Option<&str>,
    now_ms: u64,
) -> bool {
    if let Some(parent) = filter.parent {
        if card.parent != parent {
            return false;
        }
    }
    if let Some(repo) = filter.repo {
        if !card.repo.eq_ignore_ascii_case(repo) {
            return false;
        }
    }
    if let Some(key) = cwd_key {
        if key.is_empty() || card.worktree_key != key {
            return false;
        }
    }
    if let Some(key) = wt_key {
        if key.is_empty() || card.worktree_key != key {
            return false;
        }
    }
    match filter.state.unwrap_or(StateFilter::All) {
        StateFilter::Active => card.is_active(now_ms),
        StateFilter::Idle => !card.is_active(now_ms),
        StateFilter::All => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;
    use std::fs;
    use std::path::Path;

    fn update(id: &str) -> AgentUpdate {
        AgentUpdate {
            id: id.to_string(),
            ..AgentUpdate::default()
        }
    }

    fn init_fake_repo(root: &Path, branch: &str, slug: &str) {
        let git_dir = root.join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        fs::write(git_dir.join("HEAD"), format!("ref: refs/heads/{branch}\n")).unwrap();
        fs::write(
            git_dir.join("config"),
            format!("[remote \"origin\"]\n\turl = https://github.com/{slug}.git\n"),
        )
        .unwrap();
    }

    #[test]
    fn lease_transitions_expiry_and_non_backward_double_release() {
        let mut agents = Agents::default();
        // Metadata-only upsert starts idle with no lease.
        let initial = agents
            .upsert(
                AgentUpdate {
                    cwd: Some("/repo".into()),
                    ..update("a1")
                },
                1_000,
            )
            .unwrap();
        assert_eq!(initial.card.state, "idle");
        assert_eq!(initial.card.lease_remaining_ms, 0);

        // Non-empty working_on acquires default 5m lease.
        let active = agents
            .upsert(
                AgentUpdate {
                    working_on: Some("fixing parser".into()),
                    ..update("a1")
                },
                2_000,
            )
            .unwrap();
        assert_eq!(active.card.state, "active");
        assert_eq!(active.card.lease_remaining_ms, DEFAULT_LEASE_TTL_MS);
        assert_eq!(active.card.idle_ms, 0);

        // After TTL expires, view reports idle with positive idle_ms.
        let after_expiry = agents
            .get_view("a1", 2_000 + DEFAULT_LEASE_TTL_MS + 5_000)
            .unwrap();
        assert_eq!(after_expiry.state, "idle");
        assert_eq!(after_expiry.lease_remaining_ms, 0);
        assert_eq!(after_expiry.idle_ms, 5_000);

        // Late release on an already-expired card must NOT jump idle_ms backward.
        let late = agents
            .release("a1", 2_000 + DEFAULT_LEASE_TTL_MS + 10_000)
            .unwrap();
        assert_eq!(late.state, "idle");
        assert_eq!(late.idle_ms, 10_000);
        assert_eq!(late.working_on, "fixing parser");
    }

    #[test]
    fn release_preserves_working_on_and_empty_working_on_clears_and_releases() {
        let mut agents = Agents::default();
        agents
            .upsert(
                AgentUpdate {
                    cwd: Some("/repo".into()),
                    working_on: Some("building".into()),
                    ..update("w1")
                },
                1_000,
            )
            .unwrap();

        let released = agents
            .upsert(
                AgentUpdate {
                    release: Some(true),
                    ..update("w1")
                },
                2_000,
            )
            .unwrap();
        assert_eq!(released.card.state, "idle");
        assert_eq!(released.card.working_on, "building");

        // Re-acquire then clear via whitespace-only working_on.
        agents
            .upsert(
                AgentUpdate {
                    working_on: Some("step 2".into()),
                    ..update("w1")
                },
                3_000,
            )
            .unwrap();
        let cleared = agents
            .upsert(
                AgentUpdate {
                    working_on: Some("   ".into()),
                    ..update("w1")
                },
                4_000,
            )
            .unwrap();
        assert_eq!(cleared.card.state, "idle");
        assert_eq!(cleared.card.working_on, "");
    }

    #[test]
    fn contradictory_flags_rejected_and_unknown_release_creates_no_ghost_card() {
        let mut agents = Agents::default();
        assert!(agents
            .upsert(
                AgentUpdate {
                    active: Some(true),
                    release: Some(true),
                    ..update("bad")
                },
                1_000,
            )
            .is_err());
        assert!(agents
            .upsert(
                AgentUpdate {
                    active: Some(false),
                    lease_ttl_ms: Some(5_000),
                    ..update("bad")
                },
                1_000,
            )
            .is_err());
        assert!(agents
            .upsert(
                AgentUpdate {
                    working_on: Some("".into()),
                    lease_ttl_ms: Some(5_000),
                    ..update("bad")
                },
                1_000,
            )
            .is_err());

        // active: false releases an active card cleanly (even when paired with a note)
        // and creates no ghost card for an unknown id.
        agents
            .upsert(
                AgentUpdate {
                    cwd: Some("/repo".into()),
                    working_on: Some("working".into()),
                    ..update("real")
                },
                1_000,
            )
            .unwrap();
        let deactivated = agents
            .upsert(
                AgentUpdate {
                    active: Some(false),
                    working_on: Some("done".into()),
                    ..update("real")
                },
                2_000,
            )
            .unwrap();
        assert_eq!(deactivated.card.state, "idle");
        assert_eq!(deactivated.card.working_on, "done");

        let ghost = agents
            .upsert(
                AgentUpdate {
                    release: Some(true),
                    ..update("never-registered")
                },
                2_000,
            )
            .unwrap();
        assert_eq!(ghost.card.state, "idle");
        assert!(agents.get("never-registered").is_none());
        let ghost2 = agents
            .upsert(
                AgentUpdate {
                    active: Some(false),
                    ..update("never-registered-2")
                },
                2_000,
            )
            .unwrap();
        assert_eq!(ghost2.card.state, "idle");
        assert!(agents.get("never-registered-2").is_none());
        assert!(agents.release("never-registered", 2_000).is_none());
    }

    #[test]
    fn same_worktree_subdirs_conflict_and_idle_does_not_conflict() {
        let tmp = TemporaryDirectory::new().unwrap();
        let repo = tmp.path().join("clud");
        let sub_a = repo.join("crates").join("a");
        let sub_b = repo.join("tests");
        fs::create_dir_all(&sub_a).unwrap();
        fs::create_dir_all(&sub_b).unwrap();
        init_fake_repo(&repo, "main", "talos-hq/clud");

        let mut agents = Agents::default();
        let first = agents
            .upsert(
                AgentUpdate {
                    cwd: Some(sub_a.to_string_lossy().into_owned()),
                    working_on: Some("editing crate a".into()),
                    lease_ttl_ms: Some(5_000),
                    ..update("worker-a")
                },
                10_000,
            )
            .unwrap();
        assert!(first.conflicts.is_empty());

        let second = agents
            .upsert(
                AgentUpdate {
                    cwd: Some(sub_b.to_string_lossy().into_owned()),
                    working_on: Some("editing tests".into()),
                    lease_ttl_ms: Some(5_000),
                    ..update("worker-b")
                },
                11_000,
            )
            .unwrap();
        assert_eq!(second.conflicts.len(), 1);
        assert_eq!(second.conflicts[0].id, "worker-a");

        // Repo occupancy groups both into one occupied worktree.
        let repos = agents.repos(&AgentFilter::default(), 11_500);
        assert_eq!(repos.len(), 1);
        assert!(repos[0].occupied);
        assert_eq!(repos[0].active_count, 2);
        assert_eq!(repos[0].repo, "talos-hq/clud");

        // After worker-a's lease expires, worker-c sees no conflict with worker-a.
        agents.release("worker-b", 12_000);
        let third = agents
            .upsert(
                AgentUpdate {
                    cwd: Some(repo.to_string_lossy().into_owned()),
                    working_on: Some("safe takeover".into()),
                    ..update("worker-c")
                },
                16_000,
            )
            .unwrap();
        assert!(third.conflicts.is_empty());
    }

    #[test]
    fn moving_cwd_to_non_git_dir_resets_stale_repo_and_branch() {
        let tmp = TemporaryDirectory::new().unwrap();
        let repo = tmp.path().join("repo-a");
        let scratch = tmp.path().join("scratch");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&scratch).unwrap();
        init_fake_repo(&repo, "feat/x", "talos-hq/clud");

        let mut agents = Agents::default();
        let a = agents
            .upsert(
                AgentUpdate {
                    cwd: Some(repo.to_string_lossy().into_owned()),
                    working_on: Some("in repo".into()),
                    ..update("mover")
                },
                1_000,
            )
            .unwrap();
        assert_eq!(a.card.repo, "talos-hq/clud");
        assert_eq!(a.card.branch, "feat/x");

        let b = agents
            .upsert(
                AgentUpdate {
                    cwd: Some(scratch.to_string_lossy().into_owned()),
                    working_on: Some("in scratch".into()),
                    ..update("mover")
                },
                2_000,
            )
            .unwrap();
        assert_eq!(b.card.repo, "");
        assert_eq!(b.card.branch, "");

        // Detached HEAD inside the same git repo clears stale branch name.
        agents
            .upsert(
                AgentUpdate {
                    cwd: Some(repo.to_string_lossy().into_owned()),
                    working_on: Some("back in repo".into()),
                    ..update("mover")
                },
                3_000,
            )
            .unwrap();
        fs::write(
            repo.join(".git").join("HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();
        let detached = agents
            .upsert(
                AgentUpdate {
                    cwd: Some(repo.to_string_lossy().into_owned()),
                    working_on: Some("detached".into()),
                    ..update("mover")
                },
                4_000,
            )
            .unwrap();
        assert_eq!(detached.card.repo, "talos-hq/clud");
        assert_eq!(detached.card.branch, "");
    }

    #[test]
    fn turn_fencing_blocks_stale_waiter_release_and_late_drain_resurrection() {
        let mut agents = Agents::default();
        agents
            .activate_turn(
                AgentUpdate {
                    cwd: Some("/repo".into()),
                    ..update("sess-1")
                },
                "turn-1",
                1_000,
            )
            .unwrap();

        // Interrupt starts turn-2 before turn-1's waiter calls release_turn.
        agents
            .activate_turn(
                AgentUpdate {
                    cwd: Some("/repo".into()),
                    ..update("sess-1")
                },
                "turn-2",
                2_000,
            )
            .unwrap();
        assert!(!agents.release_turn("sess-1", "turn-1", 2_500));
        assert_eq!(agents.get_view("sess-1", 2_500).unwrap().state, "active");

        // Kill releases unconditionally; late drain from turn-2 cannot resurrect.
        agents.release("sess-1", 3_000);
        assert!(!agents.touch_turn("sess-1", "turn-2", 40_000));
        assert_eq!(agents.get_view("sess-1", 40_000).unwrap().state, "idle");
    }

    #[test]
    fn subagent_suffix_fallback_releases_unique_active_child() {
        let mut agents = Agents::default();
        agents
            .upsert(
                AgentUpdate {
                    parent: Some("boss".into()),
                    cwd: Some("/repo".into()),
                    active: Some(true),
                    ..update("boss/explore-deadbeef")
                },
                1_000,
            )
            .unwrap();

        let res = agents
            .upsert(
                AgentUpdate {
                    parent: Some("boss".into()),
                    release: Some(true),
                    release_match_suffix: Some("-deadbeef".into()),
                    ..update("boss/agent-deadbeef")
                },
                2_000,
            )
            .unwrap();
        assert_eq!(res.card.id, "boss/explore-deadbeef");
        assert_eq!(res.card.state, "idle");
        assert!(agents.get("boss/agent-deadbeef").is_none());
    }

    #[test]
    fn prunes_stale_idle_cards_and_evicts_idle_before_active() {
        let mut agents = Agents::default();
        agents
            .upsert(
                AgentUpdate {
                    cwd: Some("/repo".into()),
                    ..update("old-idle")
                },
                1_000,
            )
            .unwrap();
        assert!(agents
            .get_view("old-idle", 1_000 + IDLE_RETENTION_MS)
            .is_none());

        // Fill MAX_AGENTS with 1 idle card and MAX_AGENTS-1 active cards;
        // inserting one more must evict the idle card, not an active one.
        agents
            .upsert(
                AgentUpdate {
                    cwd: Some("/repo".into()),
                    ..update("idle-victim")
                },
                100_000,
            )
            .unwrap();
        for i in 0..(MAX_AGENTS - 1) {
            agents
                .upsert(
                    AgentUpdate {
                        active: Some(true),
                        ..update(&format!("active-{i}"))
                    },
                    100_000 - (i as u64),
                )
                .unwrap();
        }
        agents
            .upsert(
                AgentUpdate {
                    active: Some(true),
                    ..update("newcomer")
                },
                100_001,
            )
            .unwrap();
        assert!(agents.get("idle-victim").is_none());
        assert!(agents.get("active-0").is_some());
        assert!(agents.get("newcomer").is_some());
    }
}
