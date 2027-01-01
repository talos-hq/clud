use super::*;
use crate::gc::delete_audit::{StateDirGuard, AUDIT_LOG_FILE};
use crate::gc::InsertInput;
use std::time::{Duration, SystemTime};

/// A quarantine entry that cannot be removed: its parent is read-only, which
/// the deleter's owner-writable pass does not touch.
struct Stuck {
    tmp: kernal_api::platform::fs::TemporaryDirectory,
    entry: std::path::PathBuf,
}

impl Stuck {
    fn new() -> Self {
        let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let entry = tmp.path().join("trash").join("entry");
        std::fs::create_dir_all(&entry).unwrap();
        crate::platform::gc_test_fs::set_mode(tmp.path().join("trash"), 0o555).unwrap();
        Self { tmp, entry }
    }

    fn registry(&self) -> Registry {
        let registry = Registry::open_at(&self.tmp.path().join("data.redb")).unwrap();
        registry
            .insert_if_new(&InsertInput {
                kind: "trash".into(),
                path: self.entry.to_string_lossy().into_owned(),
                repo_root: None,
                branch: None,
                agent_id: None,
                now_unix: 0,
            })
            .unwrap();
        registry
    }
}

impl Drop for Stuck {
    fn drop(&mut self) {
        let _ = crate::platform::gc_test_fs::set_mode(self.tmp.path().join("trash"), 0o755);
    }
}

#[test]
fn a_permission_failure_is_not_retried_on_the_next_pass() {
    if !crate::platform::host::UNIX {
        return;
    }
    let stuck = Stuck::new();
    let state = stuck.tmp.path().join("state");
    let _guard = StateDirGuard::set(&state);
    let registry = stuck.registry();
    let now = SystemTime::now();

    assert_eq!(reap_trash_entries_at(&registry, now).unwrap(), (0, 1));
    assert_eq!(reap_trash_entries_at(&registry, now).unwrap(), (0, 0));
    let audit = std::fs::read_to_string(state.join(AUDIT_LOG_FILE)).unwrap();
    assert_eq!(audit.lines().count(), 1, "{audit}");
    // The wait ends: a later pass tries again.
    let later = now + Duration::from_secs(25 * 60 * 60);
    assert_eq!(reap_trash_entries_at(&registry, later).unwrap(), (0, 1));
}

#[test]
fn the_automatic_purge_skips_a_refused_tree() {
    if !crate::platform::host::UNIX {
        return;
    }
    let stuck = Stuck::new();
    let _guard = StateDirGuard::set(&stuck.tmp.path().join("state"));
    let registry = stuck.registry();
    let rows = registry.list(Some("trash")).unwrap();
    assert!(remove_entry_filesystem(&rows[0], "test").is_err());
    let (purgeable, skipped) =
        super::super::partition_purgeable(rows, Vec::new(), &mut Default::default());
    assert_eq!((purgeable.len(), skipped), (0, 1));
}
