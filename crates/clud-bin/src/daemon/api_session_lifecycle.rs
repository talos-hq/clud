//! Serialized lifecycle controls for durable API sessions (#1043).
//! Legacy attach Ctrl-C and `DaemonRequest::Interrupt` do not use this module.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::thread;
use std::time::Duration;

use running_process::NativeProcess;
use sysinfo::Signal;

pub use super::headless_adapter::ManagedTurnPlan;
use crate::command::LaunchPlan;
use crate::sync::{Deadline, Mutex};

use super::activity::DaemonActivity;
use super::api_sessions::{
    ApiEventKind, ApiSessionState, ApiSessionStore, ApiTurnState, BeginApiTurn,
};
use super::api_turn_controller::launch_claimed_turn;
use super::process_utils::signal_process_tree_as;

pub const DEFAULT_INTERRUPT_GRACE: Duration = Duration::from_secs(5);
/// A terminal request must never inherit an unbounded process-table scan or
/// controller wait. The process may be slow to disappear, but the API caller
/// receives a durable terminal result within this bound.
pub const TERMINAL_KILL_TIMEOUT: Duration = Duration::from_secs(2);
pub const TREE_SIGNAL_TIMEOUT: Duration = Duration::from_secs(1);
const GATE_MAP_BUDGET: Duration = Duration::from_millis(250);
const SESSION_MUTATION_WAIT: Duration = Duration::from_secs(2);
const SUBMIT_HOLD_LIMIT: Duration = Duration::from_secs(15);
const CONTROL_HOLD_LIMIT: Duration = Duration::from_secs(10);
const EXIT_OBSERVATION_INTERVAL: Duration = Duration::from_secs(5);
pub(super) const LIFECYCLE_TIMEOUT_CODE: &str = "lifecycle_timeout";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleReply {
    Started { generation: u64, turn_id: String },
    Replayed { turn_id: String },
    SessionBusy,
    Interrupted { forced: bool },
    Terminated,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleError {
    NotFound,
    Terminated,
    ResumeUnavailable,
    IdempotencyConflict,
    KillTimeout,
    AdmissionTimeout,
    ReplacementTimeout,
    Launch(String),
}

type SessionGate = Mutex<Weak<ActiveTurn>>;

struct ActiveTurn {
    process: Arc<NativeProcess>,
    turn_id: String,
}

#[derive(Clone)]
pub struct ApiSessionLifecycle {
    store: ApiSessionStore,
    /// The map is only held while looking up a session's mutation gate.
    /// The gate owns the active-turn slot so publishing a launch never
    /// needs a second lock acquisition after the child has started.
    gates: Arc<Mutex<HashMap<String, Arc<SessionGate>>>>,
    grace: Duration,
    activity: Option<DaemonActivity>,
}

impl ApiSessionLifecycle {
    pub fn new(store: ApiSessionStore) -> Self {
        Self {
            store,
            gates: Arc::new(Mutex::new(HashMap::new())),
            grace: DEFAULT_INTERRUPT_GRACE,
            activity: None,
        }
    }
    pub(super) fn with_activity(store: ApiSessionStore, activity: DaemonActivity) -> Self {
        Self {
            activity: Some(activity),
            ..Self::new(store)
        }
    }
    pub(super) fn store(&self) -> ApiSessionStore {
        self.store.clone()
    }
    fn gate_for(&self, session_id: &str) -> Result<Arc<SessionGate>, LifecycleError> {
        let mut gates = self
            .gates
            .lock_for(Deadline::after(GATE_MAP_BUDGET), GATE_MAP_BUDGET)
            .map_err(|_| LifecycleError::AdmissionTimeout)?;
        Ok(gates
            .entry(session_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(Weak::new())))
            .clone())
    }

    pub fn submit(
        &self,
        session_id: &str,
        plan: LaunchPlan,
        key: Option<String>,
        fingerprint: String,
        replace: bool,
    ) -> Result<LifecycleReply, LifecycleError> {
        let plan = ManagedTurnPlan::from_launch(plan).map_err(LifecycleError::Launch)?;
        self.submit_managed(session_id, |_| Ok(plan), key, fingerprint, replace)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "complexity ratchet baseline (zackees/ci.yml#229); split this function"
    )]
    pub(super) fn submit_managed(
        &self,
        session_id: &str,
        build: impl FnOnce(
            &super::api_sessions::ApiSessionRecord,
        ) -> Result<ManagedTurnPlan, LifecycleError>,
        key: Option<String>,
        fingerprint: String,
        replace: bool,
    ) -> Result<LifecycleReply, LifecycleError> {
        let gate = self.gate_for(session_id)?;
        let mut active = gate
            .lock_for(Deadline::after(SESSION_MUTATION_WAIT), SUBMIT_HOLD_LIMIT)
            .map_err(|_| LifecycleError::AdmissionTimeout)?;
        let session = self
            .store
            .get(session_id)
            .map_err(|_| LifecycleError::NotFound)?;
        if session.state == ApiSessionState::Terminated {
            return Err(LifecycleError::Terminated);
        }
        if let Some(key) = key.as_ref() {
            if let Some(entry) = session.idempotency.iter().find(|entry| entry.key == *key) {
                return if entry.request_fingerprint == fingerprint {
                    Ok(LifecycleReply::Replayed {
                        turn_id: entry.turn_id.clone(),
                    })
                } else {
                    Err(LifecycleError::IdempotencyConflict)
                };
            }
        }
        // A duplicate checks the cached exit status without probing the OS.
        // Do not start a replacement while the previous child is still live.
        match active.upgrade() {
            Some(turn) if replace => {
                self.stop(session_id, &turn.process);
                if !exit_observed_within(&turn.process, TERMINAL_KILL_TIMEOUT) {
                    return Err(LifecycleError::ReplacementTimeout);
                }
            }
            Some(turn) if turn.process.returncode().is_none() => {
                return Ok(LifecycleReply::SessionBusy);
            }
            _ if matches!(
                session.state,
                ApiSessionState::Running | ApiSessionState::Interrupting
            ) =>
            {
                return Ok(LifecycleReply::SessionBusy);
            }
            _ => {}
        }
        // Re-read after stopping a previous turn. The drain can publish its
        // native identity while the lifecycle waits for the child to exit.
        let session = self
            .store
            .get(session_id)
            .map_err(|_| LifecycleError::NotFound)?;
        if session.needs_provider_identity() {
            return Err(LifecycleError::ResumeUnavailable);
        }
        let plan = build(&session)?;
        let turn_id = format!(
            "turn-{}-{}",
            session.generation.saturating_add(1),
            super::types::unix_millis_now()
        );
        let turn = match self
            .store
            .begin_idempotent_turn(session_id, turn_id, key, fingerprint)
        {
            Ok(BeginApiTurn::Started(turn)) => turn,
            Ok(BeginApiTurn::Replayed(turn_id)) => return Ok(LifecycleReply::Replayed { turn_id }),
            Ok(BeginApiTurn::Busy) => return Ok(LifecycleReply::SessionBusy),
            Ok(BeginApiTurn::Terminated) => return Err(LifecycleError::Terminated),
            Err(super::api_sessions::ApiSessionStoreError::IdempotencyConflict { .. }) => {
                return Err(LifecycleError::IdempotencyConflict)
            }
            Err(error) => return Err(LifecycleError::Launch(error.to_string())),
        };
        let process = match launch_claimed_turn(self.store.clone(), session_id, plan, turn.clone())
        {
            Ok(process) => process,
            Err(error) => {
                let _ = self.store.finish_turn(
                    session_id,
                    &turn.id,
                    ApiTurnState::Failed,
                    Some("launch_failed".to_string()),
                );
                super::board::release_session_turn(session_id, &turn.id);
                return Err(LifecycleError::Launch(error.to_string()));
            }
        };
        let observed = Arc::new(ActiveTurn {
            process,
            turn_id: turn.id.clone(),
        });
        *active = Arc::downgrade(&observed);
        // Dropping the observer's token invalidates this turn without
        // locking the gate or touching a new turn's slot.
        let observed_id = session_id.to_string();
        let activity = self.activity.as_ref().map(DaemonActivity::start_job);
        let lifecycle = self.clone();
        thread::spawn(move || {
            let _activity = activity;
            while !exit_observed_within(&observed.process, EXIT_OBSERVATION_INTERVAL) {}
            let observed_turn = observed.turn_id.clone();
            drop(observed);
            lifecycle.drain_after_turn(
                &observed_id,
                &observed_turn,
                super::api_session_http::turn_plan,
            );
        });
        Ok(LifecycleReply::Started {
            generation: turn.generation,
            turn_id: turn.id,
        })
    }
    pub fn interrupt(&self, session_id: &str) -> Result<LifecycleReply, LifecycleError> {
        let gate = self.gate_for(session_id)?;
        let active = gate
            .lock_for(Deadline::after(SESSION_MUTATION_WAIT), CONTROL_HOLD_LIMIT)
            .map_err(|_| LifecycleError::AdmissionTimeout)?;
        let turn = active.upgrade().ok_or(LifecycleError::NotFound)?;
        Ok(LifecycleReply::Interrupted {
            forced: self.stop(session_id, &turn.process),
        })
    }
    pub fn kill(&self, session_id: &str) -> Result<LifecycleReply, LifecycleError> {
        let gate = self.gate_for(session_id)?;
        let active = gate
            .lock_for(Deadline::after(SESSION_MUTATION_WAIT), CONTROL_HOLD_LIMIT)
            .map_err(|_| LifecycleError::AdmissionTimeout)?;
        // Seal terminal intent before any OS signal. The controller waiter
        // may observe the resulting nonzero exit immediately, but its late
        // `finish_turn(exit_-9)` cannot overwrite this terminal record.
        let sealed_turn = self
            .store
            .begin_terminal_kill(session_id)
            .map_err(|_| LifecycleError::NotFound)?;
        let _ = super::board::release_lease(session_id);
        if let Some(turn) = active.upgrade() {
            if let Some(identity) = sealed_turn.as_ref().and_then(|turn| turn.root_identity) {
                signal_tree_bounded(identity, Signal::Kill);
            }
            let root_kill_timed_out = kill_root_bounded(Arc::clone(&turn.process));
            let exited = exit_observed_within(&turn.process, TERMINAL_KILL_TIMEOUT);
            let timed_out = root_kill_timed_out || !exited;
            let disposition = if timed_out {
                "terminal_kill_timeout"
            } else {
                "terminal_kill"
            };
            // Keep the live slot on a timeout so a retry can still kill the
            // child and refine the existing terminal disposition.
            let _ = self
                .store
                .refine_terminal_kill(session_id, &turn.turn_id, disposition);
            return if timed_out {
                Err(LifecycleError::KillTimeout)
            } else {
                Ok(LifecycleReply::Terminated)
            };
        }
        if let Some(turn) = sealed_turn {
            let _ = self
                .store
                .refine_terminal_kill(session_id, &turn.id, "terminal_kill");
        }
        Ok(LifecycleReply::Terminated)
    }
    fn stop(&self, session_id: &str, process: &Arc<NativeProcess>) -> bool {
        let record = match self.store.get(session_id) {
            Ok(record) => record,
            Err(_) => return true,
        };
        let Some(turn_id) = record.current_turn_id.clone() else {
            return true;
        };
        let _ = self.store.begin_interrupt(session_id, &turn_id);
        let _ = self.store.append_event(
            session_id,
            Some(turn_id.clone()),
            ApiEventKind::InterruptRequested,
            serde_json::json!({"grace_ms": self.grace.as_millis()}),
        );
        if let Some(identity) = record
            .turns
            .iter()
            .find(|turn| turn.id == turn_id)
            .and_then(|turn| turn.root_identity)
        {
            signal_tree_bounded(identity, Signal::Interrupt);
        }
        let forced = !exit_observed_within(process, self.grace);
        if forced {
            if let Some(identity) = record
                .turns
                .iter()
                .find(|turn| turn.id == turn_id)
                .and_then(|turn| turn.root_identity)
            {
                signal_tree_bounded(identity, Signal::Kill);
            }
            let _ = kill_root_bounded(Arc::clone(process));
        }
        let disposition = if forced {
            "forced_interrupt"
        } else {
            "graceful_interrupt"
        };
        let _ = self.store.finish_turn(
            session_id,
            &turn_id,
            ApiTurnState::Interrupted,
            Some(disposition.to_string()),
        );
        let _ = super::board::release_lease(session_id);
        forced
    }
}

/// Observe the exit status without joining the capture drain. The turn
/// controller owns output completion and the durable exit record.
fn exit_observed_within(process: &NativeProcess, budget: Duration) -> bool {
    let deadline = Deadline::after(budget);
    loop {
        if process.returncode().is_some() {
            return true;
        }
        let remaining = deadline.remaining();
        if remaining.is_zero() {
            return false;
        }
        thread::sleep(Duration::from_millis(25).min(remaining));
    }
}

/// `sysinfo` process enumeration is OS-owned and has no cancellation API.
/// Move it off the serialized API mutation path; callers continue with the
/// root-process kill even when tree enumeration exceeds its diagnostic budget.
fn signal_tree_bounded(identity: crate::process_identity::ProcessIdentity, signal: Signal) {
    let (sent, received) = std::sync::mpsc::sync_channel(1);
    thread::spawn(move || {
        signal_process_tree_as(&identity, signal);
        let _ = sent.send(());
    });
    let _ = received.recv_timeout(TREE_SIGNAL_TIMEOUT);
}

fn kill_root_bounded(process: Arc<NativeProcess>) -> bool {
    let (sent, received) = std::sync::mpsc::sync_channel(1);
    thread::spawn(move || {
        let _ = process.kill();
        let _ = sent.send(());
    });
    received.recv_timeout(TREE_SIGNAL_TIMEOUT).is_err()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;
    use std::time::Instant;

    #[test]
    fn mutation_gates_are_shared_per_session_but_not_globally() {
        let temp = TemporaryDirectory::new().unwrap();
        let lifecycle = ApiSessionLifecycle::new(ApiSessionStore::new(temp.path()));
        assert!(Arc::ptr_eq(
            &lifecycle.gate_for("one").unwrap(),
            &lifecycle.gate_for("one").unwrap()
        ));
        assert!(!Arc::ptr_eq(
            &lifecycle.gate_for("one").unwrap(),
            &lifecycle.gate_for("two").unwrap()
        ));
    }

    #[test]
    fn held_session_gate_times_out_before_terminal_intent_is_written() {
        use super::super::api_sessions::{
            ApiSessionBackend, CreateApiSession, ResolvedApiSessionSettings,
        };

        let temp = TemporaryDirectory::new().unwrap();
        let store = ApiSessionStore::new(temp.path());
        let session = store
            .create(CreateApiSession {
                backend: ApiSessionBackend::Codex,
                cwd: temp.path().to_owned(),
                name: None,
                origin: crate::session_origin::SessionOrigin::Test,
                resolved_settings: ResolvedApiSessionSettings {
                    model: None,
                    safe: false,
                    model_provider: None,
                    harness: None,
                    routing_mode: None,
                },
            })
            .unwrap();
        let lifecycle = ApiSessionLifecycle::new(store.clone());
        let gate = lifecycle.gate_for(&session.id).unwrap();
        let guard = gate
            .lock_for(Deadline::after(GATE_MAP_BUDGET), CONTROL_HOLD_LIMIT)
            .unwrap();

        assert_eq!(
            lifecycle.kill(&session.id),
            Err(LifecycleError::AdmissionTimeout)
        );
        assert_eq!(store.get(&session.id).unwrap().state, session.state);
        drop(guard);
        assert_eq!(lifecycle.kill(&session.id), Ok(LifecycleReply::Terminated));
    }

    #[test]
    fn antigravity_retry_plans_against_the_admitted_record() {
        use super::super::api_sessions::{
            ApiSessionBackend, CreateApiSession, ResolvedApiSessionSettings,
        };

        let temp = TemporaryDirectory::new().unwrap();
        let store = ApiSessionStore::new(temp.path());
        let session = store
            .create(CreateApiSession {
                backend: ApiSessionBackend::Antigravity,
                cwd: temp.path().to_owned(),
                name: None,
                origin: crate::session_origin::SessionOrigin::Test,
                resolved_settings: ResolvedApiSessionSettings {
                    model: None,
                    safe: false,
                    model_provider: None,
                    harness: None,
                    routing_mode: None,
                },
            })
            .unwrap();
        let first = store.begin_turn(&session.id, "first".into()).unwrap();
        store
            .finish_turn(&session.id, &first.id, ApiTurnState::Failed, None)
            .unwrap();
        let lifecycle = ApiSessionLifecycle::new(store.clone());
        let plan = |current: &super::super::api_sessions::ApiSessionRecord| {
            Err(LifecycleError::Launch(format!(
                "observed {:?}",
                current.provider_session_id
            )))
        };
        assert_eq!(
            lifecycle
                .submit_managed(&session.id, plan, None, "retry".into(), false)
                .unwrap_err(),
            LifecycleError::Launch("observed None".into())
        );
        store
            .set_provider_session_id(&session.id, "new-google-id".into())
            .unwrap();
        assert_eq!(
            lifecycle
                .submit_managed(&session.id, plan, None, "retry".into(), false)
                .unwrap_err(),
            LifecycleError::Launch("observed Some(\"new-google-id\")".into())
        );
    }

    #[test]
    fn activity_enabled_lifecycle_keeps_the_daemon_job_tracker_available() {
        let temp = TemporaryDirectory::new().unwrap();
        let activity = DaemonActivity::new(Instant::now());
        let lifecycle =
            ApiSessionLifecycle::with_activity(ApiSessionStore::new(temp.path()), activity.clone());
        assert!(lifecycle.activity.is_some());
        assert_eq!(activity.snapshot(Instant::now()).active_jobs, 0);
    }
}
