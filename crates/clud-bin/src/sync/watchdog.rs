//! Holder tickets ported from zccache-core's sync_watchdog. Snapshot overdue
//! sites under the registry lock and report them after releasing it.
//!
//! Overdue lock-budget warnings are developer/diagnostic telemetry: they write
//! to the per-launch verbose log file when `--verbose` file logging is active,
//! and only emit to stderr (always via [`crate::loop_console::eprint_diagnostic`]
//! so they never corrupt a live raw-mode PTY/TUI prompt) when
//! [`VERBOSE_WATCHDOG_ENV`] is truthy.

use std::collections::HashMap;
use std::panic::Location;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use super::Deadline;

/// Opt-in environment variable that forwards lock-watchdog warnings to
/// [`crate::loop_console::eprint_diagnostic`] in addition to the verbose log
/// file. Default is silent on stderr so user terminals and interactive TUI
/// prompts are never spammed with internal lock-budget diagnostics.
pub(crate) const VERBOSE_WATCHDOG_ENV: &str = "CLUD_VERBOSE_LOCK_WATCHDOG";

static OVERDUE_REPORTS: AtomicU64 = AtomicU64::new(0);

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

fn verbose_stderr_enabled() -> bool {
    let Some(value) = std::env::var_os(VERBOSE_WATCHDOG_ENV) else {
        return false;
    };
    let s = value.to_string_lossy();
    !s.is_empty() && s != "0" && !s.eq_ignore_ascii_case("false")
}

fn emit_diagnostic(line: &str) {
    let wrote_file = crate::verbose_log::log_to_file_only(line);
    if verbose_stderr_enabled() && !(wrote_file && crate::loop_console::stderr_is_owned()) {
        crate::loop_console::eprint_diagnostic(line);
    }
}

pub(super) fn emit_overdue(site: &'static Location<'static>, elapsed: Duration) {
    emit_diagnostic(&format!(
        "[clud] lock held past its budget at {site} ({elapsed:?})"
    ));
}

#[cfg(test)]
pub(super) fn overdue_report_count() -> u64 {
    OVERDUE_REPORTS.load(Ordering::Relaxed)
}

pub(super) fn report_overdue() {
    let overdue = with_entries(|entries| {
        let items = entries
            .values_mut()
            .filter(|entry| !entry.reported && entry.deadline.remaining().is_zero())
            .map(|entry| {
                entry.reported = true;
                (entry.site, entry.started.elapsed())
            })
            .collect::<Vec<_>>();
        if !items.is_empty() {
            OVERDUE_REPORTS.fetch_add(items.len() as u64, Ordering::Relaxed);
        }
        items
    });
    for (site, elapsed) in overdue {
        emit_overdue(site, elapsed);
    }
}

fn start() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        if let Err(error) = thread::Builder::new()
            .name("clud-lock-watchdog".into())
            .spawn(|| loop {
                thread::park_timeout(Duration::from_millis(100));
                report_overdue();
            })
        {
            emit_diagnostic(&format!("[clud] cannot start lock watchdog: {error}"));
        }
    });
}
