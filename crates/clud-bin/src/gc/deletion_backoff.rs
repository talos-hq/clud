//! Back off from trees a deletion pass was refused permission on (DD-262).
//!
//! A `root`-owned file under a trash entry or a checkout cannot be removed by
//! this user, and retrying every tick only repeats the walk and the audit
//! line. Each refusal doubles the wait, from one hour to one day. A manual
//! `clud gc purge` clears the list.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "gc-delete-backoff.json";
const FIRST_DELAY_SECS: u64 = 60 * 60;
const MAX_DELAY_SECS: u64 = 24 * 60 * 60;

/// One tree that could not be removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blocked {
    pub path: PathBuf,
    pub failures: u32,
    pub retry_after_unix: u64,
}

fn unix_secs(now: SystemTime) -> u64 {
    now.duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

/// The list stored in `state_dir`; missing or torn reads empty, which only
/// means an earlier retry. Entries whose path is gone are dropped.
pub fn load(state_dir: &Path) -> Vec<Blocked> {
    let Ok(body) = std::fs::read(state_dir.join(FILE_NAME)) else {
        return Vec::new();
    };
    let mut list: Vec<Blocked> = serde_json::from_slice(&body).unwrap_or_default();
    list.retain(|entry| {
        !std::fs::symlink_metadata(&entry.path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    });
    list
}

fn store(state_dir: &Path, list: &[Blocked]) -> std::io::Result<()> {
    let file = state_dir.join(FILE_NAME);
    if list.is_empty() {
        return match std::fs::remove_file(&file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    }
    std::fs::create_dir_all(state_dir)?;
    let body = serde_json::to_vec_pretty(list).map_err(std::io::Error::other)?;
    let temporary = state_dir.join(format!("{FILE_NAME}.{}.tmp", std::process::id()));
    std::fs::write(&temporary, body)?;
    std::fs::rename(temporary, file)
}

/// Serialize read-modify-write between the purge pool threads.
static WRITER: crate::sync::Mutex<()> = crate::sync::Mutex::new(());

fn update(edit: impl FnOnce(&mut Vec<Blocked>)) {
    let Some(state_dir) = super::delete_audit::state_dir() else {
        return;
    };
    let Ok(_guard) = WRITER.lock_for(
        crate::sync::Deadline::after(Duration::from_secs(1)),
        Duration::from_secs(5),
    ) else {
        return;
    };
    let mut list = load(&state_dir);
    let before = list.clone();
    edit(&mut list);
    if list != before {
        if let Err(error) = store(&state_dir, &list) {
            eprintln!("[gc] could not record undeletable paths: {error}");
        }
    }
}

/// Is `path` still inside its wait?
pub fn is_waiting(path: &Path, now: SystemTime) -> bool {
    super::delete_audit::state_dir().is_some_and(|state_dir| {
        load(&state_dir)
            .iter()
            .any(|entry| entry.path == path && entry.retry_after_unix > unix_secs(now))
    })
}

/// Record the outcome of one removal of `path`: a permission refusal starts
/// or doubles the wait; anything else forgets the path.
pub fn note(path: &Path, outcome: &super::undeletable::Undeletable, now: SystemTime) {
    update(|list| {
        let failures = list
            .iter()
            .find(|entry| entry.path == path)
            .map_or(0, |entry| entry.failures);
        list.retain(|entry| entry.path != path);
        if outcome.denied() > 0 {
            let delay = FIRST_DELAY_SECS
                .saturating_mul(1 << failures.min(10))
                .min(MAX_DELAY_SECS);
            list.push(Blocked {
                path: path.to_path_buf(),
                failures: failures.saturating_add(1),
                retry_after_unix: unix_secs(now).saturating_add(delay),
            });
        }
    });
}

/// What `clud gc list` says about the blocked trees, once each.
pub fn lines(blocked: &[Blocked]) -> Vec<String> {
    if blocked.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "warning: {} tree(s) could not be removed (permission denied); restore ownership and GC retries within a day:",
        blocked.len()
    )];
    for entry in blocked {
        let quoted = entry.path.display().to_string().replace('\'', "'\\''");
        lines.push(format!(
            "  sudo chown -hRP -- \"$(id -u):$(id -g)\" '{quoted}'"
        ));
    }
    lines
}

/// Retry everything: the user asked for a purge.
pub fn clear() {
    update(Vec::clear);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::delete_audit::StateDirGuard;
    use crate::gc::undeletable::Undeletable;

    #[test]
    fn the_wait_doubles_up_to_a_day_and_success_forgets() {
        let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let _guard = StateDirGuard::set(tmp.path());
        let mut refused = Undeletable::default();
        refused.record_with_owner(
            tmp.path(),
            &std::io::ErrorKind::PermissionDenied.into(),
            Some(0),
            Some(1000),
        );
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        for expected in [1, 2, 4, 8, 16, 24, 24] {
            note(tmp.path(), &refused, now);
            let wait = load(tmp.path())[0].retry_after_unix - 1_000_000;
            assert_eq!(wait, expected * 60 * 60);
        }
        assert!(is_waiting(tmp.path(), now));
        let shown = lines(&load(tmp.path()));
        assert_eq!(shown.len(), 2, "{shown:?}");
        assert!(shown[1].starts_with("  sudo chown -hRP -- "), "{shown:?}");
        note(tmp.path(), &Undeletable::default(), now);
        assert!(!is_waiting(tmp.path(), now));
        assert!(load(tmp.path()).is_empty());
    }
}
