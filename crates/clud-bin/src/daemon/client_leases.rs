use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

use crate::platform::host;
use crate::process_identity::ProcessIdentity;
use crate::sync::{Deadline, Mutex, MutexGuard, WaitError};

// The registry holds only process identities. A busy registry should return
// control to the listener well before the next one-second prune tick.
const LEASE_LOCK_BUDGET: Duration = Duration::from_millis(50);

#[derive(Debug, thiserror::Error)]
pub(super) enum AcquireError {
    #[error("client lease requires a PID start time")]
    MissingStartTime,
    #[error("client process identity is not live")]
    NotLive,
    #[error(transparent)]
    Busy(#[from] WaitError),
}

#[derive(Clone, Default)]
pub(super) struct ClientLeaseRegistry {
    identities: Arc<Mutex<HashSet<ProcessIdentity>>>,
}

impl ClientLeaseRegistry {
    fn lock(&self) -> Result<MutexGuard<'_, HashSet<ProcessIdentity>>, WaitError> {
        self.identities
            .lock_for(Deadline::after(LEASE_LOCK_BUDGET), LEASE_LOCK_BUDGET)
    }

    pub(super) fn acquire(&self, identity: ProcessIdentity) -> Result<usize, AcquireError> {
        if !identity.has_start_time() {
            return Err(AcquireError::MissingStartTime);
        }
        if !identity.is_live() {
            return Err(AcquireError::NotLive);
        }
        let mut identities = self.lock()?;
        identities.insert(identity);
        Ok(identities.len())
    }

    pub(super) fn release(&self, identity: ProcessIdentity) -> Result<usize, WaitError> {
        let mut identities = self.lock()?;
        identities.remove(&identity);
        Ok(identities.len())
    }

    fn snapshot(&self) -> Result<Vec<ProcessIdentity>, WaitError> {
        Ok(self.lock()?.iter().copied().collect())
    }

    pub(super) fn len(&self) -> Result<usize, WaitError> {
        Ok(self.lock()?.len())
    }

    pub(super) fn prune_dead(&self) -> Result<(Vec<ProcessIdentity>, usize), WaitError> {
        let sampled = self.snapshot()?;
        if sampled.is_empty() {
            return Ok((Vec::new(), 0));
        }
        if host::WINDOWS {
            // Probe direct process handles without holding the registry lock.
            self.prune_sample(sampled, |identity| identity.is_live())
        } else {
            let pids: Vec<Pid> = sampled
                .iter()
                .map(|identity| Pid::from_u32(identity.pid))
                .collect();
            let mut system = System::new();
            system.refresh_processes_specifics(
                ProcessesToUpdate::Some(&pids),
                true,
                ProcessRefreshKind::nothing(),
            );
            self.prune_sample(sampled, |identity| {
                ProcessIdentity::observe_in(&system, identity.pid)
                    .is_some_and(|observed| identity.matches(&observed))
            })
        }
    }

    fn prune_sample(
        &self,
        sampled: Vec<ProcessIdentity>,
        is_live: impl Fn(&ProcessIdentity) -> bool,
    ) -> Result<(Vec<ProcessIdentity>, usize), WaitError> {
        // Identities acquired after the snapshot were never checked.
        let mut dead: Vec<_> = sampled
            .into_iter()
            .filter(|identity| !is_live(identity))
            .collect();
        let mut identities = self.lock()?;
        dead.retain(|identity| identities.remove(identity));
        Ok((dead, identities.len()))
    }

    #[cfg(test)]
    fn acquire_for_test(&self, identity: ProcessIdentity) -> usize {
        let mut identities = self.lock().unwrap();
        identities.insert(identity);
        identities.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_acquire_and_release_are_idempotent() {
        let leases = ClientLeaseRegistry::default();
        let identity = ProcessIdentity::new(10, 100);
        assert_eq!(leases.acquire_for_test(identity), 1);
        assert_eq!(leases.acquire_for_test(identity), 1);
        assert_eq!(leases.release(identity).unwrap(), 0);
        assert_eq!(leases.release(identity).unwrap(), 0);
    }

    #[test]
    fn dead_identities_are_pruned() {
        let leases = ClientLeaseRegistry::default();
        let live = ProcessIdentity::new(10, 100);
        let dead = ProcessIdentity::new(20, 200);
        leases.acquire_for_test(live);
        leases.acquire_for_test(dead);

        assert_eq!(
            leases
                .prune_sample(vec![live, dead], |identity| *identity == live)
                .unwrap(),
            (vec![dead], 1)
        );
        assert_eq!(leases.snapshot().unwrap(), vec![live]);
    }

    #[test]
    fn pid_reuse_mismatch_cannot_release_another_lease() {
        let leases = ClientLeaseRegistry::default();
        let owner = ProcessIdentity::new(10, 100);
        leases.acquire_for_test(owner);

        assert_eq!(leases.release(ProcessIdentity::new(10, 101)).unwrap(), 1);
        assert_eq!(leases.snapshot().unwrap(), vec![owner]);
    }

    #[test]
    fn prune_keeps_identities_acquired_after_the_snapshot() {
        let leases = ClientLeaseRegistry::default();
        let old = ProcessIdentity::new(10, 100);
        let new = ProcessIdentity::new(20, 200);
        leases.acquire_for_test(old);
        let sampled = leases.snapshot().unwrap();
        leases.acquire_for_test(new);
        assert_eq!(
            leases.prune_sample(sampled, |_| false).unwrap(),
            (vec![old], 1)
        );
        assert_eq!(leases.snapshot().unwrap(), vec![new]);
    }

    #[test]
    fn busy_registry_returns_timeout_instead_of_looking_empty() {
        let leases = ClientLeaseRegistry::default();
        let _guard = leases.lock().unwrap();
        assert_eq!(leases.len(), Err(WaitError::TimedOut));
    }
}
