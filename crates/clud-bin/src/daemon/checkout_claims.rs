//! Live checkout presence and exclusive mutation claims (#1342).
//!
//! A presence belongs to a daemon connection. Dropping the connection
//! invalidates its claim without waiting for the registry lock.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::io_helpers::read_json_file;
use super::paths::daemon_info_path;
use super::types::DaemonInfo;
use crate::sync::{self, Deadline, DeadlineTcpStream, Mutex, MutexGuard, WaitError};

const CHECKOUT_RPC_TIMEOUT: Duration = Duration::from_secs(2);
const PRESENCE_POLL_INTERVAL: Duration = Duration::from_millis(500);
const PRESENCE_SHUTDOWN_BUDGET: Duration = Duration::from_millis(750);
const CLAIM_LOCK_BUDGET: Duration = Duration::from_millis(250);
pub(super) const CLAIM_REGISTRY_BUSY: &str = "checkout registry timed out";

fn claim_intent_path(state_dir: &Path, session_id: &str) -> PathBuf {
    let encoded = session_id
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    state_dir.join("checkout-claims").join(encoded)
}

fn set_claim_intent(path: &Path, claimed: bool) -> io::Result<()> {
    if claimed {
        fs::create_dir_all(path.parent().expect("claim intent has parent"))?;
        fs::write(path, b"claimed")
    } else if path.exists() {
        fs::remove_file(path)
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(super) struct CheckoutKey {
    pub(super) worktree: PathBuf,
    pub(super) common_git_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CheckoutOccupant {
    pub(crate) session_id: String,
    pub(super) pid: u32,
    pub(crate) tool: String,
    pub(crate) run: Option<String>,
    pub(super) started_at: u64,
    pub(super) claimed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tty: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) active: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) board_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ClaimRefusal {
    UnknownSession,
    StartupGrace,
    HeldBy(Box<CheckoutOccupant>),
    Wait(WaitError),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "checkout_op", rename_all = "snake_case")]
pub(super) enum CheckoutRequest {
    Present {
        checkout: CheckoutKey,
        occupant: CheckoutOccupant,
    },
    Who {
        checkout: CheckoutKey,
        exclude_session: Option<String>,
    },
    WhoAll,
    Claim {
        checkout: CheckoutKey,
        session_id: String,
        restoring: bool,
    },
    Release {
        checkout: CheckoutKey,
        session_id: String,
        force: bool,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "checkout_op", rename_all = "snake_case")]
pub(super) enum CheckoutReply {
    Present {
        others: Vec<CheckoutOccupant>,
    },
    Who {
        occupants: Vec<CheckoutOccupant>,
    },
    WhoAll {
        occupants: Vec<(CheckoutKey, CheckoutOccupant)>,
    },
    Claimed,
    Released {
        released: bool,
    },
    Refused {
        reason: String,
        holder: Option<CheckoutOccupant>,
    },
}

#[derive(Clone)]
pub(super) struct CheckoutClaimRegistry {
    inner: Arc<Mutex<ClaimState>>,
    grace_until: Instant,
}

#[derive(Default)]
struct ClaimState {
    connections: HashMap<u64, Presence>,
}

struct Presence {
    checkout: CheckoutKey,
    occupant: CheckoutOccupant,
    connection: Weak<()>,
}

impl CheckoutClaimRegistry {
    pub(super) fn new(restart_grace: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ClaimState::default())),
            grace_until: Instant::now() + restart_grace,
        }
    }

    // Connection handlers drop their token on every exit path. Prune expired
    // entries before inspecting or modifying ownership.
    fn lock_live(&self) -> Result<MutexGuard<'_, ClaimState>, WaitError> {
        let mut state = self
            .inner
            .lock_for(Deadline::after(CLAIM_LOCK_BUDGET), CLAIM_LOCK_BUDGET)?;
        state
            .connections
            .retain(|_, presence| presence.connection.strong_count() != 0);
        Ok(state)
    }

    fn register(
        &self,
        connection_id: u64,
        checkout: CheckoutKey,
        mut occupant: CheckoutOccupant,
    ) -> Result<(Vec<CheckoutOccupant>, Arc<()>), WaitError> {
        let mut state = self.lock_live()?;
        occupant.claimed = state.connections.values().any(|presence| {
            presence.occupant.session_id == occupant.session_id
                && presence.checkout == checkout
                && presence.occupant.claimed
        });
        let others = occupants_in(&state, &checkout, Some(&occupant.session_id));
        state
            .connections
            .retain(|_, presence| presence.occupant.session_id != occupant.session_id);
        let connection = Arc::new(());
        state.connections.insert(
            connection_id,
            Presence {
                checkout,
                occupant,
                connection: Arc::downgrade(&connection),
            },
        );
        Ok((others, connection))
    }

    pub(super) fn respond(
        &self,
        connection_id: u64,
        request: CheckoutRequest,
    ) -> Result<(CheckoutReply, Option<Arc<()>>), WaitError> {
        let reply = match request {
            CheckoutRequest::Present { checkout, occupant } => {
                let (others, connection) = self.register(connection_id, checkout, occupant)?;
                return Ok((CheckoutReply::Present { others }, Some(connection)));
            }
            CheckoutRequest::Who {
                checkout,
                exclude_session,
            } => CheckoutReply::Who {
                occupants: self.who(&checkout, exclude_session.as_deref())?,
            },
            CheckoutRequest::WhoAll => CheckoutReply::WhoAll {
                occupants: self.all()?,
            },
            CheckoutRequest::Claim {
                checkout,
                session_id,
                restoring,
            } => match self.claim(&session_id, &checkout, restoring) {
                Ok(()) => CheckoutReply::Claimed,
                Err(ClaimRefusal::UnknownSession) => CheckoutReply::Refused {
                    reason: "session has no live checkout connection".to_string(),
                    holder: None,
                },
                Err(ClaimRefusal::StartupGrace) => CheckoutReply::Refused {
                    reason: "daemon restart grace period; retry shortly".to_string(),
                    holder: None,
                },
                Err(ClaimRefusal::HeldBy(holder)) => CheckoutReply::Refused {
                    reason: "checkout is already claimed".to_string(),
                    holder: Some(*holder),
                },
                Err(ClaimRefusal::Wait(error)) => return Err(error),
            },
            CheckoutRequest::Release {
                checkout,
                session_id,
                force,
            } => CheckoutReply::Released {
                released: self.release(&session_id, &checkout, force)?,
            },
        };
        Ok((reply, None))
    }

    fn claim(
        &self,
        session_id: &str,
        checkout: &CheckoutKey,
        restoring: bool,
    ) -> Result<(), ClaimRefusal> {
        let mut state = self.lock_live().map_err(ClaimRefusal::Wait)?;
        let owner_id = state
            .connections
            .iter()
            .find(|(_, presence)| {
                presence.occupant.session_id == session_id && presence.checkout == *checkout
            })
            .map(|(id, _)| *id)
            .ok_or(ClaimRefusal::UnknownSession)?;
        if let Some(holder) = state.connections.values().find(|presence| {
            presence.checkout == *checkout
                && presence.occupant.claimed
                && presence.occupant.session_id != session_id
        }) {
            return Err(ClaimRefusal::HeldBy(Box::new(holder.occupant.clone())));
        }
        if !restoring && Instant::now() < self.grace_until {
            return Err(ClaimRefusal::StartupGrace);
        }
        if let Some(owner) = state.connections.get_mut(&owner_id) {
            owner.occupant.claimed = true;
        }
        Ok(())
    }

    fn release(
        &self,
        session_id: &str,
        checkout: &CheckoutKey,
        force: bool,
    ) -> Result<bool, WaitError> {
        let mut state = self.lock_live()?;
        let mut released = false;
        for presence in state.connections.values_mut() {
            if presence.checkout == *checkout
                && (force || presence.occupant.session_id == session_id)
            {
                released |= !force || presence.occupant.claimed;
                presence.occupant.claimed = false;
            }
        }
        Ok(released)
    }

    pub(super) fn who(
        &self,
        checkout: &CheckoutKey,
        exclude_session: Option<&str>,
    ) -> Result<Vec<CheckoutOccupant>, WaitError> {
        let state = self.lock_live()?;
        Ok(occupants_in(&state, checkout, exclude_session))
    }

    fn all(&self) -> Result<Vec<(CheckoutKey, CheckoutOccupant)>, WaitError> {
        let state = self.lock_live()?;
        let mut occupants: Vec<_> = state
            .connections
            .values()
            .map(|presence| (presence.checkout.clone(), presence.occupant.clone()))
            .collect();
        occupants.sort_by(|a, b| {
            a.0.worktree
                .cmp(&b.0.worktree)
                .then_with(|| a.1.session_id.cmp(&b.1.session_id))
        });
        Ok(occupants)
    }
}

pub(super) fn all_live(state_dir: &Path) -> io::Result<Vec<(CheckoutKey, CheckoutOccupant)>> {
    let (_, reply) = checkout_rpc(state_dir, &CheckoutRequest::WhoAll)?;
    if let CheckoutReply::WhoAll { occupants } = reply {
        Ok(occupants)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected checkout list reply",
        ))
    }
}

pub struct ForegroundCheckoutPresence {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Option<String>>>,
    claim_intent_path: PathBuf,
}

impl Drop for ForegroundCheckoutPresence {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // The session has exited and restored the terminal by now, so the
        // presence thread's notice is printed here rather than over the
        // harness's live screen (#2163).
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            if let Ok(Some(notice)) = sync::join(thread, Deadline::after(PRESENCE_SHUTDOWN_BUDGET))
            {
                eprintln!("{notice}");
            }
        }
        let _ = fs::remove_file(&self.claim_intent_path);
    }
}

pub(super) fn checkout_from(cwd: &Path) -> io::Result<Option<CheckoutKey>> {
    if !crate::loop_spec::git_root_from(cwd).join(".git").exists() {
        return Ok(None);
    }
    let top = crate::worktrees::run_git(cwd, &["rev-parse", "--show-toplevel"])
        .map_err(io::Error::other)?;
    let common = crate::worktrees::run_git(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .map_err(io::Error::other)?;
    Ok(Some(CheckoutKey {
        worktree: fs::canonicalize(top.trim())?,
        common_git_dir: fs::canonicalize(common.trim())?,
    }))
}

/// Resolve `(tool, run, claim)` for a foreground checkout presence registration.
///
/// Exclusive subcommands (`grind`, `do`, `fix`) acquire a checkout claim under
/// their subcommand name; ordinary interactive sessions register non-claiming
/// presence under their resolved harness (`claude`, `codex`, `antigravity`,
/// `opencode`, `deepseek`).
pub fn checkout_presence_identity(
    command: Option<&crate::args::Command>,
    harness: crate::backend::Backend,
) -> (&'static str, Option<String>, bool) {
    match command {
        Some(crate::args::Command::Grind { url }) => ("grind", url.clone(), true),
        Some(crate::args::Command::Do { target }) => ("do", target.clone(), true),
        Some(crate::args::Command::Fix { url }) => ("fix", url.clone(), true),
        _ => (harness.settings_name(), None, false),
    }
}

const MAX_IDLE_SUMMARY_ITEMS: usize = 3;

fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

pub(super) fn format_age(started_at: u64, now_unix: u64) -> String {
    if started_at == crate::process_identity::UNKNOWN_START_TIME {
        return "unknown".to_string();
    }
    let elapsed = now_unix.saturating_sub(started_at);
    if elapsed < 60 {
        return "<1m".to_string();
    }
    let total_mins = elapsed / 60;
    if total_mins < 60 {
        return format!("{total_mins}m");
    }
    let total_hours = total_mins / 60;
    let mins = total_mins % 60;
    if total_hours < 24 {
        return if mins == 0 {
            format!("{total_hours}h")
        } else {
            format!("{total_hours}h {mins}m")
        };
    }
    let days = total_hours / 24;
    let hours = total_hours % 24;
    if hours == 0 {
        format!("{days}d")
    } else {
        format!("{days}d {hours}h")
    }
}

fn format_tool_and_run(occupant: &CheckoutOccupant) -> String {
    match occupant
        .run
        .as_deref()
        .map(str::trim)
        .filter(|run| !run.is_empty())
    {
        Some(run) => format!("{} {run}", occupant.tool),
        None => occupant.tool.clone(),
    }
}

fn clean_tty(occupant: &CheckoutOccupant) -> Option<&str> {
    occupant
        .tty
        .as_deref()
        .map(str::trim)
        .filter(|tty| !tty.is_empty())
}

fn format_detail_parens(
    occupant: &CheckoutOccupant,
    now_unix: u64,
    include_session: bool,
) -> String {
    let mut parts = vec![
        format!("pid={}", occupant.pid),
        format!("up {}", format_age(occupant.started_at, now_unix)),
    ];
    if let Some(tty) = clean_tty(occupant) {
        parts.push(tty.to_string());
    }
    if include_session {
        parts.push(occupant.session_id.clone());
    }
    parts.join(", ")
}

fn format_compact_idle_item(occupant: &CheckoutOccupant, now_unix: u64) -> String {
    let mut item = format!(
        "{} pid={} up {}",
        format_tool_and_run(occupant),
        occupant.pid,
        format_age(occupant.started_at, now_unix),
    );
    if let Some(tty) = clean_tty(occupant) {
        item.push(' ');
        item.push_str(tty);
    }
    item
}

fn sort_newest_first(list: &mut [&CheckoutOccupant]) {
    list.sort_by(|a, b| {
        b.started_at
            .cmp(&a.started_at)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
}

pub(super) fn format_presence_notices(others: &[CheckoutOccupant], now_unix: u64) -> Vec<String> {
    let mut claimed = Vec::new();
    let mut active = Vec::new();
    let mut idle = Vec::new();
    for other in others {
        if other.claimed {
            claimed.push(other);
        } else if other.active == Some(true) {
            active.push(other);
        } else {
            idle.push(other);
        }
    }
    sort_newest_first(&mut claimed);
    sort_newest_first(&mut active);
    sort_newest_first(&mut idle);

    let mut notices =
        Vec::with_capacity(claimed.len() + active.len() + usize::from(!idle.is_empty()));
    for other in claimed {
        notices.push(format!(
            "[clud] note: checkout is claimed by {} ({}) [CLAIMED]",
            format_tool_and_run(other),
            format_detail_parens(other, now_unix, true),
        ));
    }
    for other in active {
        notices.push(format!(
            "[clud] note: active session in this checkout: {} ({})",
            format_tool_and_run(other),
            format_detail_parens(other, now_unix, true),
        ));
    }
    if idle.len() == 1 {
        let other = idle[0];
        notices.push(format!(
            "[clud] note: 1 other open terminal in this checkout (idle): {} ({}) — run `clud claim who` to inspect",
            format_tool_and_run(other),
            format_detail_parens(other, now_unix, false),
        ));
    } else if idle.len() > 1 {
        let mut items: Vec<String> = idle
            .iter()
            .take(MAX_IDLE_SUMMARY_ITEMS)
            .map(|other| format_compact_idle_item(other, now_unix))
            .collect();
        if idle.len() > MAX_IDLE_SUMMARY_ITEMS {
            items.push(format!("+{} more", idle.len() - MAX_IDLE_SUMMARY_ITEMS));
        }
        notices.push(format!(
            "[clud] note: {} other open terminals in this checkout (idle): {} — run `clud claim who` to inspect",
            idle.len(),
            items.join(", "),
        ));
    }
    notices
}

pub(super) fn format_claim_who_line(occupant: &CheckoutOccupant, now_unix: u64) -> String {
    let mut parts = vec![
        occupant.session_id.clone(),
        format!("pid={}", occupant.pid),
        format_tool_and_run(occupant),
        format!("up {}", format_age(occupant.started_at, now_unix)),
    ];
    if let Some(tty) = clean_tty(occupant) {
        parts.push(tty.to_string());
    }
    let status = if occupant.claimed {
        "[CLAIMED]"
    } else if occupant.active == Some(true) {
        "active"
    } else {
        "idle"
    };
    parts.push(status.to_string());
    parts.join(" ")
}

fn checkout_worktree_key(checkout: &CheckoutKey) -> String {
    let canonical = crate::path_norm::canonicalize_lenient(&checkout.worktree);
    crate::path_norm::normalize_for_key(&canonical)
}

fn explicit_foreground_board_id() -> Option<String> {
    let non_empty = |key: &str| {
        std::env::var(key)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let in_clud = non_empty("IN_CLUD").as_deref() == Some("1");
    let board_id = non_empty("CLUD_BOARD_ID");
    let session_id = non_empty("CLUD_SESSION_ID");
    let owner_id = non_empty("CLUD_BOARD_OWNER");
    if in_clud {
        board_id.filter(|id| Some(id) != session_id.as_ref() && Some(id) != owner_id.as_ref())
    } else {
        board_id.or(session_id)
    }
}

fn board_id_matches_occupant(board_id: &str, occupant: &CheckoutOccupant) -> bool {
    if board_id.is_empty() {
        return false;
    }
    if board_id == occupant.session_id {
        return true;
    }
    if let Some(explicit) = occupant
        .board_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        if board_id == explicit
            || board_id
                .strip_prefix(explicit)
                .is_some_and(|rest| rest.starts_with('/'))
        {
            return true;
        }
    }
    let pid_prefix = format!("clud-{}-", occupant.pid);
    board_id.starts_with(&pid_prefix)
}

fn occupant_is_board_active(
    occupant: &CheckoutOccupant,
    active_agents: &[(String, String)],
) -> bool {
    active_agents.iter().any(|(id, parent)| {
        board_id_matches_occupant(id, occupant) || board_id_matches_occupant(parent, occupant)
    })
}

fn annotate_occupants_activity(
    occupants: &mut [CheckoutOccupant],
    active_agents: &[(String, String)],
) {
    for occupant in occupants {
        occupant.active = Some(occupant_is_board_active(occupant, active_agents));
    }
}

pub(super) fn enrich_reply_activity(
    reply: &mut CheckoutReply,
    checkout: Option<&CheckoutKey>,
    active_for_worktree: impl Fn(&str) -> Vec<(String, String)>,
) {
    match reply {
        CheckoutReply::Present { others } => {
            if !others.is_empty() {
                if let Some(checkout) = checkout {
                    let active = active_for_worktree(&checkout_worktree_key(checkout));
                    annotate_occupants_activity(others, &active);
                }
            }
        }
        CheckoutReply::Who { occupants } => {
            if !occupants.is_empty() {
                if let Some(checkout) = checkout {
                    let active = active_for_worktree(&checkout_worktree_key(checkout));
                    annotate_occupants_activity(occupants, &active);
                }
            }
        }
        CheckoutReply::WhoAll { occupants } => {
            let mut cache: HashMap<String, Vec<(String, String)>> = HashMap::new();
            for (checkout, occupant) in occupants {
                let wt_key = checkout_worktree_key(checkout);
                let active = cache
                    .entry(wt_key)
                    .or_insert_with_key(|key| active_for_worktree(key));
                occupant.active = Some(occupant_is_board_active(occupant, active));
            }
        }
        CheckoutReply::Claimed | CheckoutReply::Released { .. } | CheckoutReply::Refused { .. } => {
        }
    }
}

pub(super) fn enrich_reply_from_board(reply: &mut CheckoutReply, checkout: Option<&CheckoutKey>) {
    if let CheckoutReply::WhoAll { occupants } = reply {
        if occupants.is_empty() {
            return;
        }
        let mut by_worktree: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for (wt_key, id, parent) in super::board::active_agents_by_worktree() {
            by_worktree.entry(wt_key).or_default().push((id, parent));
        }
        enrich_reply_activity(reply, checkout, |wt_key| {
            by_worktree.get(wt_key).cloned().unwrap_or_default()
        });
    } else {
        enrich_reply_activity(reply, checkout, super::board::active_agents_in_worktree);
    }
}

/// This foreground process's session id, as recorded in its checkout claim.
pub fn foreground_session_id() -> String {
    format!(
        "clud-{}-{}",
        std::process::id(),
        crate::process_identity::self_start_time()
    )
}

pub fn start_foreground_presence(
    state_dir: &Path,
    cwd: &Path,
    tool: &str,
    run: Option<String>,
    claim: bool,
    interrupted: Arc<AtomicBool>,
) -> io::Result<Option<ForegroundCheckoutPresence>> {
    let Some(checkout) = checkout_from(cwd)? else {
        return if claim {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                "checkout claim requires a Git worktree",
            ))
        } else {
            Ok(None)
        };
    };
    let session_id = foreground_session_id();
    let occupant = CheckoutOccupant {
        session_id: session_id.clone(),
        pid: std::process::id(),
        tool: tool.to_string(),
        run,
        started_at: crate::process_identity::self_start_time(),
        claimed: false,
        tty: crate::platform::host::stdin_tty_name(),
        active: None,
        board_id: explicit_foreground_board_id(),
    };
    let (stream, others) = connect_presence(state_dir, &checkout, &occupant)?;
    let now_unix = now_unix_secs();
    for line in format_presence_notices(&others, now_unix) {
        eprintln!("{line}");
    }
    if claim {
        claim_until_ready(state_dir, &checkout, &session_id, false)?;
    }
    let claim_intent_path = claim_intent_path(state_dir, &session_id);
    if claim {
        set_claim_intent(&claim_intent_path, true)?;
    }
    // Keep checkout identity separate from the session ID used by trash and
    // other features, which may be set by the harness itself.
    std::env::set_var("CLUD_CHECKOUT_SESSION_ID", &session_id);
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let state_dir = state_dir.to_path_buf();
    let thread = thread::Builder::new()
        .name("clud-checkout-presence".to_string())
        .spawn(move || {
            let end = maintain_presence(stream, &state_dir, &checkout, &occupant, &thread_stop);
            if thread_stop.load(Ordering::SeqCst) {
                return None;
            }
            presence_end_notice(end, &interrupted)
        });
    let thread = match thread {
        Ok(thread) => thread,
        Err(error) => {
            if claim {
                let _ = fs::remove_file(&claim_intent_path);
            }
            return Err(error);
        }
    };
    Ok(Some(ForegroundCheckoutPresence {
        stop,
        thread: Some(thread),
        claim_intent_path,
    }))
}

pub(crate) fn claimed_by_other(
    state_dir: &Path,
    cwd: &Path,
    session_id: Option<&str>,
) -> io::Result<Option<CheckoutOccupant>> {
    let Some(checkout) = checkout_from(cwd)? else {
        return Ok(None);
    };
    let (_, reply) = checkout_rpc(
        state_dir,
        &CheckoutRequest::Who {
            checkout,
            exclude_session: session_id.map(str::to_string),
        },
    )?;
    match reply {
        CheckoutReply::Who { occupants } => Ok(occupants.into_iter().find(|person| person.claimed)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected checkout query reply",
        )),
    }
}

pub fn run_claim_command(action: &crate::args::ClaimSubcommand) -> i32 {
    let result = (|| -> io::Result<()> {
        let state_dir = super::default_state_dir()?;
        let cwd = std::env::current_dir()?;
        let path = match action {
            crate::args::ClaimSubcommand::Release { checkout, .. } => checkout.as_path(),
            _ => cwd.as_path(),
        };
        let checkout = checkout_from(path)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no Git checkout found at that path",
            )
        })?;
        match action {
            crate::args::ClaimSubcommand::Who => {
                let (_, reply) = checkout_rpc(
                    &state_dir,
                    &CheckoutRequest::Who {
                        checkout,
                        exclude_session: None,
                    },
                )?;
                if let CheckoutReply::Who { occupants } = reply {
                    let now_unix = now_unix_secs();
                    for occupant in occupants {
                        println!("{}", format_claim_who_line(&occupant, now_unix));
                    }
                }
            }
            crate::args::ClaimSubcommand::Acquire => {
                let session_id = std::env::var("CLUD_CHECKOUT_SESSION_ID").map_err(|_| {
                    io::Error::other("no live clud session; start clud in this checkout first")
                })?;
                claim_until_ready(&state_dir, &checkout, &session_id, false)?;
                set_claim_intent(&claim_intent_path(&state_dir, &session_id), true)?;
                println!("Claimed {}", checkout.worktree.display());
            }
            crate::args::ClaimSubcommand::ReleaseOwn => {
                let session_id = std::env::var("CLUD_CHECKOUT_SESSION_ID")
                    .map_err(|_| io::Error::other("no live clud checkout session"))?;
                let reply = checkout_rpc(
                    &state_dir,
                    &CheckoutRequest::Release {
                        checkout,
                        session_id: session_id.clone(),
                        force: false,
                    },
                );
                set_claim_intent(&claim_intent_path(&state_dir, &session_id), false)?;
                let (_, reply) = reply?;
                if let CheckoutReply::Released { released } = reply {
                    println!(
                        "{}",
                        if released {
                            "Claim released"
                        } else {
                            "No own claim"
                        }
                    );
                }
            }
            crate::args::ClaimSubcommand::Release { yes, .. } => {
                release_claim(&state_dir, checkout, *yes)?;
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        eprintln!("[clud] claim: {error}");
        1
    } else {
        0
    }
}

fn release_claim(state_dir: &Path, checkout: CheckoutKey, yes: bool) -> io::Result<()> {
    let (_, owners_reply) = checkout_rpc(
        state_dir,
        &CheckoutRequest::Who {
            checkout: checkout.clone(),
            exclude_session: None,
        },
    )?;
    let owners = match owners_reply {
        CheckoutReply::Who { occupants } => occupants
            .into_iter()
            .filter(|entry| entry.claimed)
            .collect::<Vec<_>>(),
        _ => return Err(io::Error::other("unexpected checkout query reply")),
    };
    if owners.is_empty() {
        println!("No live claim");
        return Ok(());
    }
    if !yes {
        let owners = owners
            .iter()
            .map(|entry| entry.session_id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        eprint!(
            "{}",
            crate::yes_no::question(
                &format!(
                    "Release claim held by {owners} for {}?",
                    checkout.worktree.display()
                ),
                crate::yes_no::Default::No,
            )
        );
        io::stderr().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        if !crate::yes_no::answer(&answer, crate::yes_no::Default::No) {
            return Err(io::Error::other("claim release cancelled"));
        }
    }
    let (_, reply) = checkout_rpc(
        state_dir,
        &CheckoutRequest::Release {
            checkout,
            session_id: owners[0].session_id.clone(),
            force: true,
        },
    )?;
    if let CheckoutReply::Released { released } = reply {
        if released {
            for occupant in owners {
                set_claim_intent(&claim_intent_path(state_dir, &occupant.session_id), false)?;
            }
        }
        println!(
            "{}",
            if released {
                "Claim released"
            } else {
                "No live claim"
            }
        );
    }
    Ok(())
}

/// Why the presence thread stopped.
#[derive(Debug)]
enum PresenceEnd {
    /// The session is shutting down.
    Stopped,
    /// Another session obtained this session's claim while the daemon was away.
    ClaimLost(io::Error),
    /// Reconnecting cannot succeed for the life of this process (#1981).
    Disabled(io::Error),
}

/// The notice to show once the session has exited, interrupting the session
/// when its claim was lost. The presence thread runs while the harness owns
/// the terminal, so it must never print itself (#2163).
fn presence_end_notice(end: PresenceEnd, interrupted: &AtomicBool) -> Option<String> {
    match end {
        PresenceEnd::Stopped => None,
        PresenceEnd::ClaimLost(error) => {
            interrupted.store(true, Ordering::SeqCst);
            Some(format!(
                "[clud] checkout claim lost after daemon restart: {error}; stopped this session"
            ))
        }
        PresenceEnd::Disabled(error) => Some(format!(
            "[clud] checkout presence was disabled during this session: {error}"
        )),
    }
}

fn maintain_presence(
    mut stream: DeadlineTcpStream,
    state_dir: &Path,
    checkout: &CheckoutKey,
    occupant: &CheckoutOccupant,
    stop: &AtomicBool,
) -> PresenceEnd {
    while !stop.load(Ordering::SeqCst) {
        stream.set_read_deadline(Deadline::after(PRESENCE_POLL_INTERVAL));
        let mut byte = [0u8; 1];
        match stream.read(&mut byte) {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            _ => {}
        }
        let reconnected = reconnect_with_backoff(
            stop,
            || reconnect_presence(state_dir, checkout, occupant, stop),
            |delay| {
                let deadline = Deadline::after(delay);
                while !stop.load(Ordering::SeqCst) && !deadline.remaining().is_zero() {
                    thread::park_timeout(deadline.remaining());
                }
            },
            presence_jitter,
        );
        match reconnected {
            Ok(PresenceReconnect::Connected(next)) => stream = next,
            Ok(PresenceReconnect::ClaimLost(error)) => return PresenceEnd::ClaimLost(error),
            Err(ReconnectEnd::Permanent(error)) => return PresenceEnd::Disabled(error),
            Err(ReconnectEnd::Stopped) => return PresenceEnd::Stopped,
        }
    }
    PresenceEnd::Stopped
}

/// Longest wait between presence reconnect attempts (#1981).
const PRESENCE_RECONNECT_CAP: Duration = Duration::from_secs(30);

enum PresenceReconnect {
    Connected(DeadlineTcpStream),
    ClaimLost(io::Error),
}

#[derive(Debug)]
enum ReconnectEnd {
    /// The session is shutting down.
    Stopped,
    /// Retrying cannot succeed for the life of this process.
    Permanent(io::Error),
}

/// One reconnect: make sure the daemon is ours, re-register presence, and
/// restore a claim this session held before the daemon went away.
fn reconnect_presence(
    state_dir: &Path,
    checkout: &CheckoutKey,
    occupant: &CheckoutOccupant,
    stop: &AtomicBool,
) -> io::Result<PresenceReconnect> {
    super::client::ensure_daemon(state_dir)?;
    if stop.load(Ordering::SeqCst) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let (next, _) = connect_presence(state_dir, checkout, occupant)?;
    if stop.load(Ordering::SeqCst) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    if claim_intent_path(state_dir, &occupant.session_id).exists() {
        match claim_until_ready(state_dir, checkout, &occupant.session_id, true) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Ok(PresenceReconnect::ClaimLost(error));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(PresenceReconnect::Connected(next))
}

/// Errors that no amount of retrying fixes while this process lives: a daemon
/// newer than this binary refuses it until the session restarts, and a mode
/// that may not spawn a daemon never gains that permission (#1981).
fn presence_error_is_permanent(error: &io::Error) -> bool {
    super::client::is_incompatible_daemon_error(error)
        || error.kind() == io::ErrorKind::PermissionDenied
}

/// Retry `attempt` with capped exponential backoff until it succeeds, `stop`
/// is set, or it fails permanently. Before #1981 this retried every 500 ms
/// forever, including against a newer daemon that refuses this binary for
/// good, and each attempt scanned the whole process table.
fn reconnect_with_backoff<T>(
    stop: &AtomicBool,
    mut attempt: impl FnMut() -> io::Result<T>,
    mut sleep: impl FnMut(Duration),
    mut jitter: impl FnMut(Duration) -> Duration,
) -> Result<T, ReconnectEnd> {
    let mut delay = PRESENCE_POLL_INTERVAL;
    while !stop.load(Ordering::SeqCst) {
        match attempt() {
            Ok(value) => return Ok(value),
            Err(error) if presence_error_is_permanent(&error) => {
                return Err(ReconnectEnd::Permanent(error));
            }
            Err(_) => {}
        }
        sleep(jitter(delay));
        delay = (delay * 2).min(PRESENCE_RECONNECT_CAP);
    }
    Err(ReconnectEnd::Stopped)
}

/// Spread `delay` over 75%..125% so sessions stranded by one daemon restart
/// do not reconnect in lockstep.
fn presence_jitter(delay: Duration) -> Duration {
    let mut byte = [0u8; 1];
    let _ = kernal_api::random::SecureRandom::fill(&mut byte);
    delay.mul_f64(0.75 + f64::from(byte[0]) / 510.0)
}

fn connect_presence(
    state_dir: &Path,
    checkout: &CheckoutKey,
    occupant: &CheckoutOccupant,
) -> io::Result<(DeadlineTcpStream, Vec<CheckoutOccupant>)> {
    let (stream, reply) = checkout_rpc(
        state_dir,
        &CheckoutRequest::Present {
            checkout: checkout.clone(),
            occupant: occupant.clone(),
        },
    )?;
    match reply {
        CheckoutReply::Present { others } => Ok((stream, others)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected checkout presence reply",
        )),
    }
}

fn claim_until_ready(
    state_dir: &Path,
    checkout: &CheckoutKey,
    session_id: &str,
    restoring: bool,
) -> io::Result<()> {
    let deadline = Deadline::after(Duration::from_secs(5));
    loop {
        let (_, reply) = checkout_rpc_with_deadline(
            state_dir,
            &CheckoutRequest::Claim {
                checkout: checkout.clone(),
                session_id: session_id.to_string(),
                restoring,
            },
            Deadline::after(deadline.remaining().min(CHECKOUT_RPC_TIMEOUT)),
        )?;
        match reply {
            CheckoutReply::Claimed => return Ok(()),
            CheckoutReply::Refused {
                reason,
                holder: None,
            } if reason.contains("grace period") => {
                let remaining = deadline.remaining();
                if remaining.is_zero() {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, reason));
                }
                thread::sleep(Duration::from_millis(100).min(remaining));
            }
            CheckoutReply::Refused { reason, holder } => {
                let kind = if holder.is_some() {
                    io::ErrorKind::AlreadyExists
                } else {
                    io::ErrorKind::Other
                };
                let holder = holder.map_or_else(String::new, |occupant| {
                    format!(
                        "; held by session {} ({}{})",
                        occupant.session_id,
                        occupant.tool,
                        occupant
                            .run
                            .map_or_else(String::new, |run| format!(" {run}"))
                    )
                });
                return Err(io::Error::new(kind, format!(
                    "{reason}{holder}; choose a new worktree, wait for the claim to release, or cancel"
                )));
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unexpected checkout claim reply",
                ));
            }
        }
    }
}

fn checkout_rpc(
    state_dir: &Path,
    request: &CheckoutRequest,
) -> io::Result<(DeadlineTcpStream, CheckoutReply)> {
    checkout_rpc_with_deadline(state_dir, request, Deadline::after(CHECKOUT_RPC_TIMEOUT))
}

fn checkout_rpc_with_deadline(
    state_dir: &Path,
    request: &CheckoutRequest,
    deadline: Deadline,
) -> io::Result<(DeadlineTcpStream, CheckoutReply)> {
    let info = read_json_file::<DaemonInfo>(&daemon_info_path(state_dir))?;
    let address = SocketAddr::from(([127, 0, 0, 1], info.port));
    let (stream, reply) = super::client::tcp_rpc::json_line_exchange(&address, request, deadline)?;
    if let CheckoutReply::Refused {
        reason,
        holder: None,
    } = &reply
    {
        if reason == CLAIM_REGISTRY_BUSY {
            return Err(io::Error::new(io::ErrorKind::TimedOut, CLAIM_REGISTRY_BUSY));
        }
    }
    Ok((stream, reply))
}

fn occupants_in(
    state: &ClaimState,
    checkout: &CheckoutKey,
    exclude_session: Option<&str>,
) -> Vec<CheckoutOccupant> {
    let mut occupants = state
        .connections
        .values()
        .filter(|presence| {
            presence.checkout == *checkout
                && exclude_session != Some(presence.occupant.session_id.as_str())
        })
        .map(|presence| presence.occupant.clone())
        .collect::<Vec<_>>();
    occupants.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    occupants
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpStream;

    fn checkout(path: &str) -> CheckoutKey {
        CheckoutKey {
            worktree: PathBuf::from(path),
            common_git_dir: PathBuf::from("/repo/.git"),
        }
    }

    fn occupant(session_id: &str) -> CheckoutOccupant {
        CheckoutOccupant {
            session_id: session_id.to_string(),
            pid: 42,
            tool: "grind".to_string(),
            run: Some("#1342".to_string()),
            started_at: 1,
            claimed: false,
            tty: None,
            active: None,
            board_id: None,
        }
    }

    #[test]
    fn claim_is_exclusive_and_disconnect_releases_it() {
        let registry = CheckoutClaimRegistry::new(Duration::ZERO);
        let key = checkout("/repo");
        let (_, _connection_1) = registry
            .register(1, key.clone(), occupant("first"))
            .unwrap();
        let (_, _connection_2) = registry
            .register(2, key.clone(), occupant("second"))
            .unwrap();
        assert_eq!(registry.claim("first", &key, false), Ok(()));
        assert_eq!(
            registry.claim("second", &key, false),
            Err(ClaimRefusal::HeldBy(Box::new(CheckoutOccupant {
                claimed: true,
                ..occupant("first")
            })))
        );
        drop(_connection_1);
        assert_eq!(registry.claim("second", &key, false), Ok(()));
    }

    #[test]
    fn dropping_presence_during_contention_releases_its_claim() {
        let registry = CheckoutClaimRegistry::new(Duration::ZERO);
        let key = checkout("/repo");
        let (_, first) = registry
            .register(1, key.clone(), occupant("first"))
            .unwrap();
        let (_, _second) = registry
            .register(2, key.clone(), occupant("second"))
            .unwrap();
        registry.claim("first", &key, false).unwrap();
        let lock = registry.lock_live().unwrap();
        drop(first);
        assert_eq!(
            registry.claim("second", &key, false),
            Err(ClaimRefusal::Wait(WaitError::TimedOut))
        );
        drop(lock);
        assert_eq!(registry.claim("second", &key, false), Ok(()));
    }

    #[test]
    fn worktrees_of_one_repo_are_independent() {
        let registry = CheckoutClaimRegistry::new(Duration::ZERO);
        let left = checkout("/repo");
        let right = checkout("/repo-worktree");
        let (_, _connection_1) = registry
            .register(1, left.clone(), occupant("first"))
            .unwrap();
        let (_, _connection_2) = registry
            .register(2, right.clone(), occupant("second"))
            .unwrap();
        assert_eq!(registry.claim("first", &left, false), Ok(()));
        assert_eq!(registry.claim("second", &right, false), Ok(()));
    }

    #[test]
    fn restart_grace_delays_new_claims_but_allows_restoration() {
        let registry = CheckoutClaimRegistry::new(Duration::from_secs(30));
        let key = checkout("/repo");
        let (_, _connection_1) = registry
            .register(1, key.clone(), occupant("first"))
            .unwrap();
        assert_eq!(
            registry.claim("first", &key, false),
            Err(ClaimRefusal::StartupGrace)
        );
        assert_eq!(registry.claim("first", &key, true), Ok(()));
    }

    #[test]
    fn listing_contains_only_live_connections_and_release_clears_claim() {
        let registry = CheckoutClaimRegistry::new(Duration::ZERO);
        let key = checkout("/repo");
        let (_, _connection_1) = registry
            .register(1, key.clone(), occupant("first"))
            .unwrap();
        let (_, _connection_2) = registry
            .register(2, key.clone(), occupant("second"))
            .unwrap();
        registry.claim("first", &key, false).unwrap();
        assert_eq!(registry.all().unwrap().len(), 2);
        assert!(registry.release("first", &key, true).unwrap());
        assert!(registry
            .who(&key, None)
            .unwrap()
            .iter()
            .all(|person| !person.claimed));
        drop(_connection_1);
        assert_eq!(registry.all().unwrap().len(), 1);
        assert_eq!(registry.all().unwrap()[0].1.session_id, "second");
    }

    fn newer_daemon_info(port: u16) -> DaemonInfo {
        let major = env!("CARGO_PKG_VERSION")
            .split('.')
            .next()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        DaemonInfo {
            pid: std::process::id(),
            pid_start: crate::process_identity::self_start_time(),
            port,
            dashboard_port: None,
            dashboard_token: None,
            api_token: None,
            version: Some(format!("{}.0.0", major + 1)),
            executable: None,
        }
    }

    /// #1981: a newer daemon refuses this binary for the rest of its life, so
    /// the presence thread gives up after one attempt instead of spinning.
    #[test]
    fn reconnect_stops_after_one_attempt_on_incompatible_daemon() {
        let stop = AtomicBool::new(false);
        let mut attempts = 0;
        let mut sleeps = 0;
        let result = reconnect_with_backoff::<()>(
            &stop,
            || {
                attempts += 1;
                Err(super::super::client::incompatible_daemon_error(
                    &newer_daemon_info(0),
                ))
            },
            |_| sleeps += 1,
            |delay| delay,
        );
        assert!(matches!(result, Err(ReconnectEnd::Permanent(ref error))
            if super::super::client::is_incompatible_daemon_error(error)));
        assert_eq!((attempts, sleeps), (1, 0));
    }

    #[test]
    fn reconnect_stops_on_permission_refusal() {
        let stop = AtomicBool::new(false);
        let mut attempts = 0;
        let result = reconnect_with_backoff::<()>(
            &stop,
            || {
                attempts += 1;
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "no spawn"))
            },
            |_| {},
            |delay| delay,
        );
        assert!(matches!(result, Err(ReconnectEnd::Permanent(_))));
        assert_eq!(attempts, 1);
    }

    /// #1981: transient failures back off exponentially up to the cap, so a
    /// minute of a dead daemon costs a handful of attempts, not 120.
    #[test]
    fn transient_failures_back_off_to_the_cap() {
        let stop = AtomicBool::new(false);
        let clock = std::cell::Cell::new(Duration::ZERO);
        let mut sleeps = Vec::new();
        let mut attempts_in_first_minute = 0;
        let result = reconnect_with_backoff(
            &stop,
            || {
                if clock.get() < Duration::from_secs(60) {
                    attempts_in_first_minute += 1;
                }
                if clock.get() >= Duration::from_secs(600) {
                    Ok("connected")
                } else {
                    Err(io::Error::from(io::ErrorKind::ConnectionRefused))
                }
            },
            |delay| {
                sleeps.push(delay);
                clock.set(clock.get() + delay);
            },
            |delay| delay,
        );
        assert_eq!(result.unwrap(), "connected");
        assert!(sleeps.windows(2).all(|pair| pair[1] >= pair[0]));
        assert_eq!(sleeps[0], PRESENCE_POLL_INTERVAL);
        assert_eq!(*sleeps.last().unwrap(), PRESENCE_RECONNECT_CAP);
        assert!(sleeps.iter().all(|delay| *delay <= PRESENCE_RECONNECT_CAP));
        assert!(
            attempts_in_first_minute <= 10,
            "{attempts_in_first_minute} attempts in 60 s"
        );
    }

    #[test]
    fn reconnect_honours_stop_between_attempts() {
        let stop = AtomicBool::new(false);
        let mut attempts = 0;
        let result = reconnect_with_backoff::<()>(
            &stop,
            || {
                attempts += 1;
                Err(io::Error::from(io::ErrorKind::ConnectionRefused))
            },
            |_| stop.store(true, Ordering::SeqCst),
            |delay| delay,
        );
        assert!(matches!(result, Err(ReconnectEnd::Stopped)));
        assert_eq!(attempts, 1);
    }

    #[test]
    fn jitter_stays_within_a_quarter_of_the_delay() {
        let delay = Duration::from_secs(4);
        for _ in 0..64 {
            let jittered = presence_jitter(delay);
            assert!(jittered >= Duration::from_secs(3) && jittered <= Duration::from_secs(5));
        }
    }

    /// #1981 upgrade scenario: an old session whose daemon was replaced by a
    /// newer build reconnects through the real `ensure_daemon`, gets refused,
    /// and disables presence after a single attempt.
    #[test]
    fn reconnect_against_newer_daemon_is_permanent() {
        let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let info = newer_daemon_info(listener.local_addr().unwrap().port());
        super::super::io_helpers::write_json_file(&daemon_info_path(tmp.path()), &info).unwrap();
        let stop = AtomicBool::new(false);
        let mut attempts = 0;
        let result = reconnect_with_backoff(
            &stop,
            || {
                attempts += 1;
                reconnect_presence(
                    tmp.path(),
                    &checkout("/repo"),
                    &occupant("old"),
                    &AtomicBool::new(false),
                )
            },
            |_| panic!("a permanent refusal must not sleep and retry"),
            |delay| delay,
        );
        assert!(matches!(result, Err(ReconnectEnd::Permanent(_))));
        assert_eq!(attempts, 1);
    }

    /// #1981 upgrade scenario, end to end through the presence thread: the
    /// session holds a live presence connection, the daemon is replaced by a
    /// newer build, and the thread must disable presence after exactly one
    /// probe of the new daemon instead of probing it twice a second forever.
    #[test]
    fn presence_thread_disables_itself_when_a_newer_daemon_replaces_its_own() {
        let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let old_daemon = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let client = TcpStream::connect(old_daemon.local_addr().unwrap()).unwrap();
        let deadline = Deadline::after(CHECKOUT_RPC_TIMEOUT);
        let client = DeadlineTcpStream::from_stream(client, deadline, deadline);
        let (old_connection, _) = old_daemon.accept().unwrap();

        let (ended_tx, ended_rx) = std::sync::mpsc::channel();
        let state_dir = tmp.path().to_path_buf();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let presence = thread::spawn(move || {
            let end = maintain_presence(
                client,
                &state_dir,
                &checkout("/repo"),
                &occupant("old"),
                &thread_stop,
            );
            ended_tx.send(end).unwrap();
        });

        // The upgrade: a newer daemon publishes itself, the old one goes away.
        let new_daemon = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let info = newer_daemon_info(new_daemon.local_addr().unwrap().port());
        super::super::io_helpers::write_json_file(&daemon_info_path(tmp.path()), &info).unwrap();
        drop(old_connection);
        drop(old_daemon);

        let end = ended_rx
            .recv_timeout(crate::test_env::scaled(Duration::from_secs(10)))
            .unwrap_or_else(|_| {
                stop.store(true, Ordering::SeqCst);
                panic!("presence thread kept retrying against a newer daemon")
            });
        presence.join().unwrap();
        assert!(
            matches!(end, PresenceEnd::Disabled(ref error)
                if super::super::client::is_incompatible_daemon_error(error)),
            "{end:?}"
        );

        // The thread has exited, so it costs nothing from here on. Before the
        // fix it reconnected every 500 ms: count the new daemon's probes over
        // a few of those intervals to prove only the one attempt happened.
        thread::sleep(PRESENCE_POLL_INTERVAL * 4);
        new_daemon.set_nonblocking(true).unwrap();
        let probes = std::iter::from_fn(|| new_daemon.accept().ok()).count();
        assert_eq!(probes, 1, "the new daemon was probed {probes} times");
    }

    #[test]
    fn only_a_lost_claim_interrupts_the_session() {
        let interrupted = AtomicBool::new(false);
        assert_eq!(
            presence_end_notice(PresenceEnd::Stopped, &interrupted),
            None
        );
        let disabled = presence_end_notice(
            PresenceEnd::Disabled(io::Error::other("newer daemon")),
            &interrupted,
        );
        assert!(disabled.is_some_and(|notice| notice.contains("newer daemon")));
        assert!(!interrupted.load(Ordering::SeqCst));
        let lost = presence_end_notice(
            PresenceEnd::ClaimLost(io::Error::from(io::ErrorKind::AlreadyExists)),
            &interrupted,
        );
        assert!(lost.is_some_and(|notice| notice.contains("claim lost")));
        assert!(interrupted.load(Ordering::SeqCst));
    }

    /// #3542: interactive foreground launches register their resolved harness
    /// name rather than a generic `"clud"`, while exclusive subcommands keep
    /// their subcommand name and `claim = true`.
    #[test]
    fn checkout_presence_identity_uses_resolved_harness_for_interactive_sessions() {
        use crate::args::Command;
        use crate::backend::Backend;

        for (harness, expected) in [
            (Backend::Claude, "claude"),
            (Backend::Codex, "codex"),
            (Backend::Antigravity, "antigravity"),
            (Backend::OpenCode, "opencode"),
            (Backend::DeepSeek, "deepseek"),
        ] {
            assert_eq!(
                checkout_presence_identity(None, harness),
                (expected, None, false),
                "interactive launch for {harness:?}"
            );
        }

        assert_eq!(
            checkout_presence_identity(
                Some(&Command::Grind {
                    url: Some("#3542".into()),
                }),
                Backend::Claude,
            ),
            ("grind", Some("#3542".into()), true)
        );
        assert_eq!(
            checkout_presence_identity(
                Some(&Command::Do {
                    target: Some("fix bug".into()),
                }),
                Backend::Codex,
            ),
            ("do", Some("fix bug".into()), true)
        );
        assert_eq!(
            checkout_presence_identity(
                Some(&Command::Fix {
                    url: Some("https://example.com/1".into()),
                }),
                Backend::Antigravity,
            ),
            ("fix", Some("https://example.com/1".into()), true)
        );
    }

    /// #3542: age formatting covers seconds, minutes, hours, days, and unknown.
    #[test]
    fn format_age_renders_human_readable_durations() {
        let now = 1_800_000_000;
        assert_eq!(format_age(0, now), "unknown");
        assert_eq!(format_age(now, now), "<1m");
        assert_eq!(format_age(now - 59, now), "<1m");
        assert_eq!(format_age(now - 12 * 60, now), "12m");
        assert_eq!(format_age(now - (3 * 3600 + 40 * 60), now), "3h 40m");
        assert_eq!(format_age(now - 3 * 3600, now), "3h");
        assert_eq!(format_age(now - (6 * 86_400 + 21 * 3600), now), "6d 21h");
        assert_eq!(format_age(now - 2 * 86_400, now), "2d");
    }

    /// #3542: idle unclaimed terminals never claim `"is also active"` or
    /// `"(clud)"`; they surface harness, pid, age, optional tty, collapse
    /// multiple idle entries cleanly, and point to `clud claim who`.
    #[test]
    fn format_presence_notices_collapses_idle_terminals_without_claiming_active() {
        let now = 1_800_000_000;
        let single_idle = CheckoutOccupant {
            session_id: "clud-17388-1797821207".into(),
            pid: 17_388,
            tool: "claude".into(),
            run: None,
            started_at: now - (6 * 86_400 + 21 * 3600),
            claimed: false,
            tty: Some("pts/18".into()),
            active: Some(false),
            board_id: None,
        };
        let notices = format_presence_notices(std::slice::from_ref(&single_idle), now);
        assert_eq!(notices.len(), 1);
        let line = &notices[0];
        assert!(
            !line.contains("is also active in this checkout"),
            "idle notice must not claim active: {line}"
        );
        assert!(
            !line.contains("(clud)"),
            "idle notice must show harness, not (clud): {line}"
        );
        assert!(
            line.contains("1 other open terminal in this checkout (idle)"),
            "{line}"
        );
        assert!(line.contains("claude"), "{line}");
        assert!(line.contains("pid=17388"), "{line}");
        assert!(line.contains("up 6d 21h"), "{line}");
        assert!(line.contains("pts/18"), "{line}");
        assert!(line.contains("clud claim who"), "{line}");

        let many_idle = vec![
            single_idle,
            CheckoutOccupant {
                session_id: "clud-17416-1797821207".into(),
                pid: 17_416,
                tool: "codex".into(),
                run: None,
                started_at: now - (2 * 86_400),
                claimed: false,
                tty: Some("pts/19".into()),
                active: Some(false),
                board_id: None,
            },
            CheckoutOccupant {
                session_id: "clud-17417-1797821207".into(),
                pid: 17_417,
                tool: "antigravity".into(),
                run: None,
                started_at: now - 3600,
                claimed: false,
                tty: Some("pts/20".into()),
                active: None,
                board_id: None,
            },
            CheckoutOccupant {
                session_id: "clud-2369915-1798165387".into(),
                pid: 2_369_915,
                tool: "opencode".into(),
                run: None,
                started_at: now - 300,
                claimed: false,
                tty: None,
                active: Some(false),
                board_id: None,
            },
        ];
        let collapsed = format_presence_notices(&many_idle, now);
        assert_eq!(collapsed.len(), 1);
        let summary = &collapsed[0];
        assert!(
            !summary.contains("is also active in this checkout"),
            "{summary}"
        );
        assert!(
            summary.contains("4 other open terminals in this checkout (idle)"),
            "{summary}"
        );
        // Newest-first ordering puts opencode (5m), antigravity (1h), codex (2d) first,
        // and summarizes the 4th oldest entry as `+1 more`.
        assert!(summary.contains("opencode pid=2369915 up 5m"), "{summary}");
        assert!(
            summary.contains("antigravity pid=17417 up 1h pts/20"),
            "{summary}"
        );
        assert!(
            summary.contains("codex pid=17416 up 2d pts/19"),
            "{summary}"
        );
        assert!(summary.contains("+1 more"), "{summary}");
        assert!(summary.contains("clud claim who"), "{summary}");
    }

    /// #3542: claimed and board-active sessions emit distinct individual
    /// notices ahead of any collapsed idle summary.
    #[test]
    fn format_presence_notices_highlights_claimed_and_board_active_sessions() {
        let now = 1_800_000_000;
        let occupants = vec![
            CheckoutOccupant {
                session_id: "clud-100-1".into(),
                pid: 100,
                tool: "claude".into(),
                run: None,
                started_at: now - 7200,
                claimed: false,
                tty: Some("pts/1".into()),
                active: Some(false),
                board_id: None,
            },
            CheckoutOccupant {
                session_id: "clud-200-2".into(),
                pid: 200,
                tool: "codex".into(),
                run: None,
                started_at: now - 600,
                claimed: false,
                tty: Some("pts/2".into()),
                active: Some(true),
                board_id: None,
            },
            CheckoutOccupant {
                session_id: "clud-300-3".into(),
                pid: 300,
                tool: "grind".into(),
                run: Some("#3542".into()),
                started_at: now - 120,
                claimed: true,
                tty: Some("pts/3".into()),
                active: Some(true),
                board_id: None,
            },
        ];
        let notices = format_presence_notices(&occupants, now);
        assert_eq!(notices.len(), 3, "{notices:?}");
        assert!(
            notices[0].contains("checkout is claimed by grind #3542"),
            "{}",
            notices[0]
        );
        assert!(notices[0].contains("pid=300"), "{}", notices[0]);
        assert!(notices[0].contains("up 2m"), "{}", notices[0]);
        assert!(notices[0].contains("pts/3"), "{}", notices[0]);
        assert!(notices[0].contains("[CLAIMED]"), "{}", notices[0]);

        assert!(
            notices[1].contains("active session in this checkout: codex"),
            "{}",
            notices[1]
        );
        assert!(notices[1].contains("pid=200"), "{}", notices[1]);
        assert!(notices[1].contains("up 10m"), "{}", notices[1]);
        assert!(notices[1].contains("pts/2"), "{}", notices[1]);

        assert!(
            notices[2].contains("1 other open terminal in this checkout (idle)"),
            "{}",
            notices[2]
        );
        assert!(notices[2].contains("claude"), "{}", notices[2]);
    }

    /// #3542: `clud claim who` formats session id, pid, harness/run, age,
    /// optional tty, and status (`[CLAIMED]`, `active`, or `idle`).
    #[test]
    fn format_claim_who_line_includes_harness_age_tty_and_status() {
        let now = 1_800_000_000;
        let idle = CheckoutOccupant {
            session_id: "clud-17388-1797821207".into(),
            pid: 17_388,
            tool: "claude".into(),
            run: None,
            started_at: now - (6 * 86_400 + 21 * 3600),
            claimed: false,
            tty: Some("pts/18".into()),
            active: Some(false),
            board_id: None,
        };
        assert_eq!(
            format_claim_who_line(&idle, now),
            "clud-17388-1797821207 pid=17388 claude up 6d 21h pts/18 idle"
        );

        let active = CheckoutOccupant {
            session_id: "clud-17416-1797821207".into(),
            pid: 17_416,
            tool: "codex".into(),
            run: None,
            started_at: now - 12 * 60,
            claimed: false,
            tty: None,
            active: Some(true),
            board_id: None,
        };
        assert_eq!(
            format_claim_who_line(&active, now),
            "clud-17416-1797821207 pid=17416 codex up 12m active"
        );

        let claimed = CheckoutOccupant {
            session_id: "clud-17417-1797821207".into(),
            pid: 17_417,
            tool: "grind".into(),
            run: Some("#3542".into()),
            started_at: now - 300,
            claimed: true,
            tty: Some("ttys003".into()),
            active: Some(false),
            board_id: None,
        };
        assert_eq!(
            format_claim_who_line(&claimed, now),
            "clud-17417-1797821207 pid=17417 grind #3542 up 5m ttys003 [CLAIMED]"
        );
    }

    /// #3542: wire compatibility — legacy `CheckoutOccupant` and
    /// `CheckoutRequest::Present` JSON payloads omitting `tty` and `active`
    /// deserialize cleanly.
    #[test]
    fn checkout_wire_types_deserialize_legacy_payloads_without_tty_or_active() {
        let legacy_occupant = r#"{
            "session_id": "clud-99-1700000000",
            "pid": 99,
            "tool": "clud",
            "run": null,
            "started_at": 1700000000,
            "claimed": false
        }"#;
        let parsed: CheckoutOccupant = serde_json::from_str(legacy_occupant).unwrap();
        assert_eq!(parsed.session_id, "clud-99-1700000000");
        assert_eq!(parsed.pid, 99);
        assert_eq!(parsed.tty, None);
        assert_eq!(parsed.active, None);
        assert_eq!(parsed.board_id, None);

        let legacy_present = r#"{
            "checkout_op": "present",
            "checkout": {
                "worktree": "/repo",
                "common_git_dir": "/repo/.git"
            },
            "occupant": {
                "session_id": "clud-99-1700000000",
                "pid": 99,
                "tool": "clud",
                "run": null,
                "started_at": 1700000000,
                "claimed": false
            }
        }"#;
        let req: CheckoutRequest = serde_json::from_str(legacy_present).unwrap();
        assert!(matches!(
            req,
            CheckoutRequest::Present { occupant, .. }
                if occupant.session_id == "clud-99-1700000000"
                    && occupant.tty.is_none()
                    && occupant.active.is_none()
        ));
    }

    fn test_occupant(session_id: &str, pid: u32, tool: &str, started_at: u64) -> CheckoutOccupant {
        CheckoutOccupant {
            session_id: session_id.into(),
            pid,
            tool: tool.into(),
            run: None,
            started_at,
            claimed: false,
            tty: Some(format!("pts/{pid}")),
            active: None,
            board_id: None,
        }
    }

    fn seeded_board_agents(now_ms: u64) -> super::super::board_agents::Agents {
        use super::super::board_agents::{AgentUpdate, Agents};

        let mut agents = Agents::default();
        for (id, parent, wt) in [
            ("clud-101-999999999-0", None, "/repo"),
            ("clud-102-999999999-0", None, "/repo"),
            ("clud-103-999999999-0", None, "/other-repo"),
            (
                "clud-104-999999999-0/explore-ab12",
                Some("clud-104-999999999-0"),
                "/repo",
            ),
            ("worker-alpha", None, "/repo"),
        ] {
            agents
                .upsert(
                    AgentUpdate {
                        id: id.into(),
                        parent: parent.map(str::to_string),
                        worktree: Some(wt.into()),
                        active: Some(true),
                        ..AgentUpdate::default()
                    },
                    now_ms,
                )
                .unwrap();
        }
        agents.release("clud-102-999999999-0", now_ms + 10);
        agents
    }

    /// #3542: daemon board enrichment marks occupants active only when a live,
    /// non-idle board lease matches the occupant in the same canonical worktree.
    #[test]
    fn enrich_reply_activity_correlates_active_and_idle_board_leases() {
        let now_ms = 1_000_000;
        let mut agents = seeded_board_agents(now_ms);
        let key = checkout("/repo");
        let mut named = test_occupant("clud-105-1700000006", 105, "codex", 1_700_000_006);
        named.board_id = Some("worker-alpha".into());
        let mut reply = CheckoutReply::Who {
            occupants: vec![
                test_occupant("clud-101-1700000001", 101, "claude", 1_700_000_001),
                test_occupant("clud-102-1700000002", 102, "codex", 1_700_000_002),
                test_occupant("clud-103-1700000003", 103, "antigravity", 1_700_000_003),
                test_occupant("clud-104-1700000004", 104, "claude", 1_700_000_004),
                test_occupant("clud-10-1700000005", 10, "claude", 1_700_000_005),
                named,
            ],
        };

        let repo_key = super::super::board_location::normalize_worktree("/repo").1;
        let active_in_repo = agents.active_ids_in_worktree(&repo_key, now_ms + 100);
        enrich_reply_activity(&mut reply, Some(&key), |wt_key| {
            if wt_key == repo_key {
                active_in_repo.clone()
            } else {
                Vec::new()
            }
        });

        let CheckoutReply::Who { occupants } = reply else {
            panic!("expected Who reply");
        };
        assert_eq!(occupants[0].active, Some(true), "pid 101 active in /repo");
        assert_eq!(occupants[1].active, Some(false), "pid 102 released -> idle");
        assert_eq!(
            occupants[2].active,
            Some(false),
            "pid 103 active only in /other-repo"
        );
        assert_eq!(
            occupants[3].active,
            Some(true),
            "pid 104 active via child subagent in /repo"
        );
        assert_eq!(
            occupants[4].active,
            Some(false),
            "pid 10 must not prefix-collide with pid 101"
        );
        assert_eq!(
            occupants[5].active,
            Some(true),
            "explicit CLUD_BOARD_ID matches worker-alpha in /repo"
        );
    }

    /// #3542: `WhoAll` enrichment matches each occupant against its own worktree.
    #[test]
    fn enrich_reply_activity_correlates_who_all_across_worktrees() {
        let now_ms = 1_000_000;
        let mut agents = seeded_board_agents(now_ms);
        let mut who_all = CheckoutReply::WhoAll {
            occupants: vec![
                (
                    checkout("/repo"),
                    test_occupant("clud-101-1700000001", 101, "claude", 1_700_000_001),
                ),
                (
                    checkout("/other-repo"),
                    test_occupant("clud-103-1700000003", 103, "antigravity", 1_700_000_003),
                ),
            ],
        };
        let mut by_wt: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for (wt_key, id, parent) in agents.active_cards_by_worktree(now_ms + 100) {
            by_wt.entry(wt_key).or_default().push((id, parent));
        }
        enrich_reply_activity(&mut who_all, None, |wt_key| {
            by_wt.get(wt_key).cloned().unwrap_or_default()
        });
        let CheckoutReply::WhoAll { occupants } = who_all else {
            panic!("expected WhoAll reply");
        };
        assert_eq!(occupants[0].1.active, Some(true), "pid 101 active in /repo");
        assert_eq!(
            occupants[1].1.active,
            Some(true),
            "pid 103 active in /other-repo"
        );
    }
}
