//! A loud signal when the daemon leaks file descriptors (#3206).
//!
//! A long-lived daemon that holds thousands of fds (CLOSE-WAIT sockets,
//! pinned `/proc/<pid>/stat` handles) goes quiet before it fails: every route
//! stops answering and nothing says why. This thread counts its own fds each
//! minute and logs to stderr and the daemon event log when the count crosses a
//! threshold, again each time it doubles.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// First count that is worth a warning. A healthy daemon holds a few hundred.
pub(super) const WARN_FDS: usize = 2048;
const INTERVAL: Duration = Duration::from_secs(60);

/// Warns at [`WARN_FDS`] and again at each doubling, never every tick.
#[derive(Default)]
pub(super) struct Escalation {
    next_warn: usize,
}

impl Escalation {
    /// True when `count` deserves a log line now.
    pub(super) fn should_warn(&mut self, count: usize) -> bool {
        if self.next_warn == 0 {
            self.next_warn = WARN_FDS;
        }
        if count < self.next_warn {
            return false;
        }
        while self.next_warn <= count {
            self.next_warn *= 2;
        }
        true
    }
}

pub(super) fn spawn(state_dir: std::path::PathBuf, shutdown: Arc<AtomicBool>) {
    let _ = thread::Builder::new()
        .name("clud-fd-watch".to_string())
        .spawn(move || {
            let mut escalation = Escalation::default();
            while !shutdown.load(Ordering::SeqCst) {
                if let Some(count) = crate::platform::host::open_fd_count() {
                    if escalation.should_warn(count) {
                        eprintln!(
                            "[clud] WARNING: daemon holds {count} open fds; request handlers or \
                             handles are leaking and the API may stop answering (#3206)"
                        );
                        super::daemon_events::log_event(
                            &state_dir,
                            "fd_count_high",
                            [("fds", serde_json::json!(count))],
                        );
                    }
                }
                let mut slept = Duration::ZERO;
                while slept < INTERVAL && !shutdown.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(500));
                    slept += Duration::from_millis(500);
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warns_at_the_threshold_then_only_at_each_doubling() {
        let mut escalation = Escalation::default();
        assert!(!escalation.should_warn(100));
        assert!(escalation.should_warn(WARN_FDS));
        assert!(!escalation.should_warn(WARN_FDS + 500));
        assert!(escalation.should_warn(WARN_FDS * 2));
        assert!(!escalation.should_warn(WARN_FDS * 2));
        assert!(escalation.should_warn(WARN_FDS * 8));
        assert!(!escalation.should_warn(WARN_FDS * 8));
    }

    #[test]
    fn counts_this_processs_fds_where_supported() {
        if crate::platform::host::LINUX {
            assert!(crate::platform::host::open_fd_count().unwrap() >= 3);
        }
    }
}
