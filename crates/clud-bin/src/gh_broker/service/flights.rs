//! In-memory flight registry. The watchdog never runs broker or store code.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{ReadError, Served};
use crate::gh_broker::upstream::ProcessStage;
use crate::sync::{wait_until, Condvar, Deadline, Mutex, MutexGuard, WaitError};

// Flight state only copies a stage, a timestamp or an Arc under its lock.
const STATE_BUDGET: Duration = Duration::from_secs(1);
const IDLE_TICK: Duration = Duration::from_secs(60);

fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>, WaitError> {
    mutex.lock_for(Deadline::after(STATE_BUDGET), STATE_BUDGET)
}

pub(crate) const DEFAULT_FLIGHT_LIMIT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Stage {
    StoreOpen,
    StoreGet,
    Budget,
    FetchUpstream {
        process: Option<ProcessStage>,
    },
    CollectionPage {
        page: usize,
        max_pages: usize,
        verifying: bool,
        process: Option<ProcessStage>,
    },
    StorePut,
}

impl Stage {
    pub(super) fn with_process(self, process: ProcessStage) -> Self {
        match self {
            Self::CollectionPage {
                page,
                max_pages,
                verifying,
                ..
            } => Self::CollectionPage {
                page,
                max_pages,
                verifying,
                process: Some(process),
            },
            _ => Self::FetchUpstream {
                process: Some(process),
            },
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct FlightInfo {
    pub key: String,
    pub endpoint: String,
    pub age_ms: u64,
    pub stage: Stage,
    pub joiners: usize,
}

struct State {
    stage: Stage,
    result: Option<Served>,
}

pub(super) struct Flight {
    key: String,
    endpoint: String,
    started_at: Instant,
    state: Mutex<State>,
    ready: Condvar,
    joiners: AtomicUsize,
}

impl Flight {
    fn new(key: &str, endpoint: String) -> Self {
        Self {
            key: key.to_owned(),
            endpoint,
            started_at: Instant::now(),
            state: Mutex::new(State {
                stage: Stage::StoreOpen,
                result: None,
            }),
            ready: Condvar::new(),
            joiners: AtomicUsize::new(0),
        }
    }

    pub(super) fn stage(&self, stage: Stage) -> Result<(), ReadError> {
        let mut state = lock(&self.state).map_err(ReadError::Synchronization)?;
        if state.result.is_some() {
            return Err(ReadError::TimedOut);
        }
        state.stage = stage;
        Ok(())
    }

    fn info(&self, stage: Stage) -> FlightInfo {
        FlightInfo {
            key: self.key.clone(),
            endpoint: self.endpoint.clone(),
            age_ms: self.started_at.elapsed().as_millis() as u64,
            stage,
            joiners: self.joiners.load(Ordering::Relaxed),
        }
    }

    fn snapshot(&self) -> Option<FlightInfo> {
        let state = lock(&self.state).ok()?;
        Some(self.info(state.stage))
    }

    fn expire(&self) -> Option<FlightInfo> {
        let mut state = lock(&self.state).ok()?;
        if state.result.is_some() {
            return None;
        }
        state.result = Some(Served::failed(ReadError::TimedOut, 0, None));
        self.ready.notify_all();
        Some(self.info(state.stage))
    }

    pub(super) fn finish(&self, served: Served) -> Served {
        let Ok(mut state) = lock(&self.state) else {
            // Joiners still end on the watchdog's deadline.
            return served;
        };
        let served = state.result.get_or_insert(served).clone();
        self.ready.notify_all();
        served
    }
}

/// A counted joiner, registered before releasing the registry lock.
pub(super) struct Joiner(Arc<Flight>);

impl Joiner {
    pub(super) fn wait(&self, limit: Duration) -> Served {
        let flight = &self.0;
        let deadline = Deadline::after(limit);
        let timed_out = || Served::failed(ReadError::TimedOut, 0, None);
        let Ok(mut state) = flight.state.lock_for(deadline, STATE_BUDGET) else {
            return timed_out();
        };
        loop {
            if let Some(result) = &state.result {
                return result.clone();
            }
            state = match wait_until(&flight.ready, state, deadline) {
                Ok(state) => state,
                Err(_) => return timed_out(),
            };
        }
    }
}

impl Drop for Joiner {
    fn drop(&mut self) {
        self.0.joiners.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct Registry {
    active: HashMap<String, Arc<Flight>>,
    // Invalidation stops new readers joining these flights. Their existing
    // joiners still get a result or expire on the original deadline.
    detached: Vec<Arc<Flight>>,
}

pub(super) struct Flights {
    registry: Arc<Mutex<Registry>>,
    // Wakes the watchdog for a new deadline. Dropping the sender stops it.
    wake: mpsc::SyncSender<()>,
}

impl Flights {
    pub(super) fn new(limit: Duration) -> Self {
        let registry = Arc::new(Mutex::new(Registry::default()));
        let (wake, events) = mpsc::sync_channel(1);
        let watched = Arc::clone(&registry);
        if let Err(error) = std::thread::Builder::new()
            .name("clud-gh-flight-watchdog".into())
            .spawn(move || {
                watchdog(&watched, limit, &events);
            })
        {
            eprintln!("[clud] WARNING: could not start gh broker flight watchdog: {error}");
        }
        Self { registry, wake }
    }

    pub(super) fn join(
        &self,
        key: &str,
        endpoint: impl FnOnce() -> String,
    ) -> Result<Arc<Flight>, Joiner> {
        let Ok(mut registry) = lock(&self.registry) else {
            // Untracked: this read leads alone rather than waiting on the registry.
            return Ok(Arc::new(Flight::new(key, endpoint())));
        };
        if let Some(flight) = registry.active.get(key) {
            flight.joiners.fetch_add(1, Ordering::Relaxed);
            return Err(Joiner(Arc::clone(flight)));
        }
        let flight = Arc::new(Flight::new(key, endpoint()));
        registry.active.insert(key.to_owned(), Arc::clone(&flight));
        let _ = self.wake.try_send(());
        Ok(flight)
    }

    pub(super) fn complete(&self, flight: &Arc<Flight>, served: Served) -> Served {
        let Ok(mut registry) = lock(&self.registry) else {
            return flight.finish(served);
        };
        if registry
            .active
            .get(&flight.key)
            .is_some_and(|current| Arc::ptr_eq(current, flight))
        {
            registry.active.remove(&flight.key);
        } else {
            registry
                .detached
                .retain(|current| !Arc::ptr_eq(current, flight));
        }
        flight.finish(served)
    }

    pub(super) fn detach(&self) {
        let Ok(mut registry) = lock(&self.registry) else {
            eprintln!("[clud] WARNING: gh broker flight registry busy; flights stay joinable");
            return;
        };
        let active = std::mem::take(&mut registry.active);
        registry.detached.extend(active.into_values());
    }

    pub(super) fn snapshot(&self) -> Vec<FlightInfo> {
        let Ok(registry) = lock(&self.registry) else {
            return Vec::new();
        };
        let mut flights: Vec<_> = registry
            .active
            .values()
            .chain(&registry.detached)
            .filter_map(|flight| flight.snapshot())
            .collect();
        flights.sort_by_key(|flight| std::cmp::Reverse(flight.age_ms));
        flights
    }
}

fn watchdog(registry: &Mutex<Registry>, limit: Duration, events: &mpsc::Receiver<()>) {
    loop {
        let (expired, next) = sweep(registry, limit);
        for flight in expired {
            eprintln!(
                "[clud] WARNING: gh broker flight expired after {} ms, key={} endpoint={:?} stage={:?} joiners={}",
                flight.age_ms, flight.key, flight.endpoint, flight.stage, flight.joiners,
            );
        }
        let event = match next {
            Some(deadline) => {
                events.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            }
            // No flight to watch: an idle tick keeps the wait bounded.
            None => events.recv_timeout(IDLE_TICK),
        };
        if event == Err(mpsc::RecvTimeoutError::Disconnected) {
            return;
        }
    }
}

fn sweep(registry: &Mutex<Registry>, limit: Duration) -> (Vec<FlightInfo>, Option<Instant>) {
    let Ok(mut registry) = lock(registry) else {
        return (Vec::new(), Some(Instant::now() + STATE_BUDGET));
    };
    let mut expired = Vec::new();
    let now = Instant::now();
    let mut next = None;
    let mut keep = |flight: &Arc<Flight>| {
        let deadline = flight.started_at + limit;
        if now < deadline {
            next = Some(next.map_or(deadline, |next: Instant| next.min(deadline)));
            return true;
        }
        expired.extend(flight.expire());
        false
    };
    registry.active.retain(|_, flight| keep(flight));
    registry.detached.retain(keep);
    (expired, next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_evicts_an_unjoined_flight_and_a_late_leader_cannot_remove_its_replacement() {
        let flights = Flights::new(Duration::from_millis(200));
        let old = flights.join("key", || "endpoint".into()).ok().unwrap();
        let deadline = Deadline::after(Duration::from_secs(3));
        let mut state = old.state.lock_for(deadline, STATE_BUDGET).unwrap();
        while state.result.is_none() {
            state = wait_until(&old.ready, state, deadline).unwrap();
        }
        assert!(matches!(
            state.result.as_ref().map(|served| &served.result),
            Some(Err(ReadError::TimedOut))
        ));
        drop(state);

        let replacement = flights.join("key", || "endpoint".into()).ok().unwrap();
        let joined = flights.join("key", String::new).err().unwrap();
        assert_eq!(flights.snapshot()[0].joiners, 1);
        drop(joined);
        flights.complete(&old, Served::failed(ReadError::Deferred, 0, None));
        assert_eq!(flights.snapshot()[0].joiners, 0);
        assert!(!Arc::ptr_eq(&old, &replacement));
    }
}
