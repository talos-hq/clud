//! Tracks worker processes without owning their lifetime.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Weak};
use std::time::Duration;

use running_process::NativeProcess;

use crate::sync::{Deadline, Mutex, MutexGuard};

const REGISTRY_LOCK_BUDGET: Duration = Duration::from_millis(100);
const REGISTRY_HOLD_LIMIT: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(super) struct WorkerRegistry {
    workers: Mutex<HashMap<String, Weak<WorkerRegistration>>>,
}

/// The reaper owns this token as long as it is observing the process.
pub(super) struct WorkerRegistration {
    pub(super) process: NativeProcess,
}

impl WorkerRegistry {
    pub(super) fn register(
        &self,
        session_id: String,
        process: NativeProcess,
    ) -> io::Result<Arc<WorkerRegistration>> {
        let mut workers = self.lock_live()?;
        if workers.contains_key(&session_id) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "session already has a worker",
            ));
        }
        let worker = Arc::new(WorkerRegistration { process });
        workers.insert(session_id, Arc::downgrade(&worker));
        Ok(worker)
    }

    pub(super) fn get(&self, session_id: &str) -> io::Result<Option<Arc<WorkerRegistration>>> {
        Ok(self.lock_live()?.get(session_id).and_then(Weak::upgrade))
    }

    pub(super) fn len(&self) -> io::Result<usize> {
        Ok(self.lock_live()?.len())
    }

    fn lock_live(&self) -> io::Result<MutexGuard<'_, HashMap<String, Weak<WorkerRegistration>>>> {
        let mut workers = self
            .workers
            .lock_for(Deadline::after(REGISTRY_LOCK_BUDGET), REGISTRY_HOLD_LIMIT)
            .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))?;
        workers.retain(|_, worker| worker.strong_count() != 0);
        Ok(workers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use running_process::{CommandSpec, ProcessConfig, StderrMode, StdinMode};

    #[test]
    fn reaper_can_retire_a_worker_while_the_registry_is_locked() {
        let registry = WorkerRegistry::default();
        let process = NativeProcess::new(ProcessConfig {
            command: CommandSpec::Argv(vec!["unused".to_string()]),
            cwd: None,
            env: None,
            capture: false,
            stderr_mode: StderrMode::Stdout,
            creationflags: None,
            create_process_group: false,
            stdin_mode: StdinMode::Null,
            nice: None,
            address_space_limit_bytes: None,
        });
        let worker = registry.register("session".into(), process).unwrap();
        let guard = registry.lock_live().unwrap();
        drop(worker);
        assert_eq!(registry.len().unwrap_err().kind(), io::ErrorKind::TimedOut);
        drop(guard);
        assert_eq!(registry.len().unwrap(), 0);
        assert!(registry.get("session").unwrap().is_none());
    }
}
