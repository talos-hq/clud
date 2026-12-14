//! Holder tracking. The watchdog never acquires a product lock.

use std::collections::BTreeMap;
use std::panic::Location;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, Once};
use std::thread;
use std::time::Duration;

use super::Deadline;

static NEXT: AtomicU64 = AtomicU64::new(0);
static HOLDERS: Mutex<BTreeMap<u64, Holder>> = Mutex::new(BTreeMap::new());
static START: Once = Once::new();

struct Holder {
    deadline: Deadline,
    site: &'static Location<'static>,
}

fn holders<R>(operation: impl FnOnce(&mut BTreeMap<u64, Holder>) -> R) -> R {
    operation(&mut HOLDERS.lock().unwrap_or_else(|err| err.into_inner()))
}

pub(super) struct Ticket(u64);

impl Ticket {
    pub(super) fn new(deadline: Deadline, site: &'static Location<'static>) -> Self {
        START.call_once(|| {
            let _ = thread::Builder::new()
                .name("clud-lock-watchdog".into())
                .spawn(monitor);
        });
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        holders(|entries| entries.insert(id, Holder { deadline, site }));
        Self(id)
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        holders(|entries| entries.remove(&self.0));
    }
}

fn monitor() {
    loop {
        thread::sleep(Duration::from_millis(250));
        let expired = holders(|entries| {
            let mut expired = Vec::new();
            entries.retain(|_, holder| {
                if holder.deadline.remaining().is_zero() {
                    expired.push(holder.site);
                    false
                } else {
                    true
                }
            });
            expired
        });
        for site in expired {
            eprintln!(
                "[clud] lock acquired at {site} is still held past its deadline"
            );
        }
    }
}
