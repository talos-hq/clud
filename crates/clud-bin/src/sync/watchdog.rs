//! Holder tickets ported from zccache-core's sync_watchdog. Snapshot overdue
//! sites under the registry lock and report them after releasing it.

use std::collections::HashMap;
use std::panic::Location;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use super::Deadline;

struct Entry {
    site: &'static Location<'static>,
    started: Instant,
    deadline: Deadline,
    reported: bool,
}

fn with_entries<R>(f: impl FnOnce(&mut HashMap<u64, Entry>) -> R) -> R {
    static ENTRIES: OnceLock<Mutex<HashMap<u64, Entry>>> = OnceLock::new();
    let mut entries = ENTRIES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(&mut entries)
}

#[derive(Debug)]
pub(super) struct Ticket(u64);

impl Ticket {
    pub(super) fn holding(site: &'static Location<'static>, budget: Duration) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        start();
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let entry = Entry {
            site,
            started: Instant::now(),
            deadline: Deadline::after(budget),
            reported: false,
        };
        with_entries(|entries| entries.insert(id, entry));
        Self(id)
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        with_entries(|entries| entries.remove(&self.0));
    }
}

fn report_overdue() {
    let overdue = with_entries(|entries| {
        entries
            .values_mut()
            .filter(|entry| !entry.reported && entry.deadline.remaining().is_zero())
            .map(|entry| {
                entry.reported = true;
                (entry.site, entry.started.elapsed())
            })
            .collect::<Vec<_>>()
    });
    for (site, elapsed) in overdue {
        crate::loop_console::diagnostic!(
            "[clud] lock held past its budget at {site} ({elapsed:?})"
        );
    }
}

fn start() {
    static STARTED: OnceLock<()> = OnceLock::new();
    let mut spawn_error = None;
    STARTED.get_or_init(|| {
        if let Err(error) = thread::Builder::new()
            .name("clud-lock-watchdog".into())
            .spawn(|| loop {
                thread::park_timeout(Duration::from_millis(100));
                report_overdue();
            })
        {
            spawn_error = Some(error);
        }
    });
    if let Some(error) = spawn_error {
        crate::loop_console::diagnostic!("[clud] cannot start lock watchdog: {error}");
    }
}
