//! What a long-running `accept()` loop does with an error.
//!
//! An error such as `EMFILE` clears once descriptors are free again, so a loop
//! must not end on it: retry with a bounded delay, say so once per run of
//! failures, and let the caller know when the run has lasted too long.

use std::time::{Duration, Instant};

const FIRST_DELAY: Duration = Duration::from_millis(10);
const MAX_DELAY: Duration = Duration::from_secs(1);
const GIVE_UP_AFTER: Duration = Duration::from_secs(60);

/// One listener's current run of failed `accept()` calls.
#[derive(Default)]
pub(crate) struct AcceptFailures {
    since: Option<Instant>,
    delay: Duration,
}

/// What to do after one failure.
pub(crate) struct Failure {
    /// How long to wait before the next attempt.
    pub(crate) delay: Duration,
    /// This is the first failure of a run: the one to log.
    pub(crate) first: bool,
    /// The run has lasted 60 seconds: the listener counts as lost.
    pub(crate) expired: bool,
}

impl AcceptFailures {
    /// `accept()` worked again (a connection, or nothing waiting).
    pub(crate) fn succeeded(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn failed(&mut self, now: Instant) -> Failure {
        let first = self.since.is_none();
        let since = *self.since.get_or_insert(now);
        self.delay = if first {
            FIRST_DELAY
        } else {
            (self.delay * 2).min(MAX_DELAY)
        };
        Failure {
            delay: self.delay,
            first,
            expired: now.duration_since(since) >= GIVE_UP_AFTER,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_of_failures_backs_off_expires_and_resets() {
        let start = Instant::now();
        let mut failures = AcceptFailures::default();
        let first = failures.failed(start);
        assert!(first.first && !first.expired);
        assert_eq!(first.delay, FIRST_DELAY);
        for _ in 0..10 {
            failures.failed(start);
        }
        let last = failures.failed(start + GIVE_UP_AFTER);
        assert!(!last.first && last.expired);
        assert_eq!(last.delay, MAX_DELAY);
        failures.succeeded();
        assert!(failures.failed(start + GIVE_UP_AFTER).first);
    }
}

/// Test support: rerun one test alone under a low open-file limit.
#[cfg(test)]
pub(crate) mod low_fd {
    use std::fs::File;
    use std::time::Duration;

    use crate::env::EnvKey;
    use crate::platform::host;
    use crate::subprocess::ManagedSubprocess;

    /// `true` inside the limited child. In the parent, run that child, assert
    /// it passed, and return `false`. Windows has no such limit: skipped.
    pub(crate) fn in_low_fd_child(module: &str, test: &str) -> bool {
        if EnvKey::CludLowFdTestChild.is_set() {
            return true;
        }
        if host::WINDOWS {
            return false;
        }
        let (_, module) = module.split_once("::").expect("crate prefix");
        let executable = std::env::current_exe().expect("test binary");
        let argv = [
            "sh",
            "-c",
            "ulimit -n 96 && exec \"$0\" \"$@\"",
            &executable.to_string_lossy(),
            &format!("{module}::{test}"),
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ]
        .map(str::to_string)
        .to_vec();
        let mut env = crate::env::snapshot_vars().collect::<Vec<_>>();
        env.push((EnvKey::CludLowFdTestChild.name().to_string(), "1".to_string()));
        let child = ManagedSubprocess::start(argv, None, env, true, None).expect("limited child");
        let mut output = Vec::new();
        loop {
            match child.read_stdout(Some(Duration::from_secs(60))) {
                running_process::ReadStatus::Line(line) => {
                    output.extend(line);
                    output.push(b'\n');
                }
                running_process::ReadStatus::Timeout => {
                    let _ = child.kill();
                    break;
                }
                running_process::ReadStatus::Eof => break,
            }
        }
        let code = child.wait(Some(Duration::from_secs(10)));
        let output = String::from_utf8_lossy(&output);
        assert!(
            code == Ok(0) && output.contains("1 passed"),
            "{code:?}\n{output}"
        );
        false
    }

    /// Holds descriptors until dropped, leaving exactly one free.
    pub(crate) struct Exhausted(#[allow(dead_code)] Vec<File>);

    impl Exhausted {
        pub(crate) fn all_but_one() -> Self {
            let mut held = Vec::new();
            let full = loop {
                match File::open("/dev/null") {
                    Ok(file) => held.push(file),
                    Err(error) => break error,
                }
                assert!(held.len() < 4096, "the limit is not low");
            };
            assert!(
                kernal_api::resources_signals_fd_exhaustion(&full),
                "{full}"
            );
            held.pop();
            Self(held)
        }
    }
}
