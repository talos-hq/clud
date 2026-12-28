use super::*;
use std::sync::mpsc;

#[test]
fn condvar_wait_times_out() {
    let lock = Mutex::new(());
    let cv = Condvar::new();
    let budget = Duration::from_secs(1);
    let guard = lock.lock_for(Deadline::after(budget), budget).unwrap();
    assert!(matches!(
        wait_until(&cv, guard, Deadline::after(Duration::ZERO)),
        Err(WaitError::TimedOut)
    ));
}

#[test]
fn recv_reports_timeout_and_disconnect() {
    let (sender, receiver) = mpsc::channel::<()>();
    assert_eq!(
        recv(&receiver, Deadline::after(Duration::ZERO)),
        Err(RecvTimeoutError::Timeout)
    );
    drop(sender);
    assert_eq!(
        recv(&receiver, Deadline::after(Duration::ZERO)),
        Err(RecvTimeoutError::Disconnected)
    );
}

#[test]
fn join_retains_the_worker_on_timeout() {
    let (release, hold) = mpsc::channel();
    let worker = thread::spawn(move || hold.recv().unwrap());
    let Err(JoinError::TimedOut(worker)) = join(worker, Deadline::after(Duration::ZERO)) else {
        panic!("worker had not been released");
    };
    release.send(42).unwrap();
    assert_eq!(
        join(worker, Deadline::after(Duration::from_secs(1))).unwrap(),
        42
    );
}

#[test]
fn rwlock_uses_the_caller_deadline() {
    let lock = RwLock::new(3);
    let budget = Duration::from_secs(1);
    let read = lock.read_for(Deadline::after(budget), budget).unwrap();
    assert!(matches!(
        lock.write_for(Deadline::after(Duration::ZERO), budget),
        Err(WaitError::TimedOut)
    ));
    drop(read);
    *lock.write_for(Deadline::after(budget), budget).unwrap() += 1;
    assert_eq!(*lock.read_for(Deadline::after(budget), budget).unwrap(), 4);
}

/// The Codex bridge reads its loopback capture after half-closing its own
/// write side; once the server end closes too, Darwin rejects the per-read
/// `SO_RCVTIMEO` with `EINVAL`. The buffered bytes and the EOF must still
/// come through (#3213 follow-up).
#[test]
fn deadline_stream_reads_to_eof_after_both_sides_close() {
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, Shutdown, TcpListener};

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let budget = Duration::from_secs(10);
    let mut reader =
        DeadlineTcpStream::connect(&listener.local_addr().unwrap(), Deadline::after(budget))
            .unwrap();
    let (mut writer, _) = listener.accept().unwrap();
    reader.shutdown(Shutdown::Write).unwrap();
    writer.write_all(b"answer").unwrap();
    drop(writer);

    let mut received = Vec::new();
    reader.read_to_end(&mut received).unwrap();
    assert_eq!(received, b"answer");
}

struct EnvRestore {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl EnvRestore {
    fn set(key: &'static str, value: Option<&std::ffi::OsStr>) -> Self {
        let previous = std::env::var_os(key);
        match value {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        Self { key, previous }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        match &self.previous {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}

#[test]
fn watchdog_detects_overdue_hold_and_stays_silent_on_stderr_by_default() {
    let _file_lock = crate::verbose_log::file_log_test_lock();
    let _deferred_lock = crate::loop_console::deferred_test_lock();
    let _env = EnvRestore::set(watchdog::VERBOSE_WATCHDOG_ENV, None);
    crate::verbose_log::clear_log_file_for_test();
    let _guard = crate::loop_console::StderrGuard::acquire();
    let _ = crate::loop_console::take_deferred_for_test();

    let lock = Mutex::new(());
    let before = watchdog::overdue_report_count();
    let _held = lock
        .lock_for(Deadline::after(Duration::from_secs(1)), Duration::ZERO)
        .unwrap();
    watchdog::report_overdue();
    drop(_held);

    assert!(
        watchdog::overdue_report_count() > before,
        "watchdog must still record overdue lock-hold detections"
    );
    let deferred = crate::loop_console::take_deferred_for_test();
    assert!(
        !deferred
            .iter()
            .any(|line| line.contains("lock held past its budget")),
        "default sessions must not emit lock-budget warnings to stderr/deferred output: {deferred:?}"
    );
}

#[test]
fn watchdog_routes_overdue_warning_to_verbose_log_and_defers_under_tui_when_opted_in() {
    let _file_lock = crate::verbose_log::file_log_test_lock();
    let _deferred_lock = crate::loop_console::deferred_test_lock();
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().expect("tempdir");
    let _log_dir_env = EnvRestore::set("CLUD_VERBOSE_LOG_DIR", Some(tmp.path().as_os_str()));
    let _watchdog_env = EnvRestore::set(watchdog::VERBOSE_WATCHDOG_ENV, None);
    let _guard = crate::loop_console::StderrGuard::acquire();
    let _ = crate::loop_console::take_deferred_for_test();

    // 1. With verbose file logging active and env opt-in unset: writes to the
    //    verbose log file and keeps stderr/deferred diagnostics clean.
    let log_path = crate::verbose_log::enable_file_logging().expect("enable verbose log");
    watchdog::emit_overdue(Location::caller(), Duration::from_millis(52));
    crate::verbose_log::clear_log_file_for_test();

    let deferred = crate::loop_console::take_deferred_for_test();
    assert!(
        !deferred
            .iter()
            .any(|line| line.contains("lock held past its budget")),
        "verbose-file watchdog report must not pollute deferred TUI stderr: {deferred:?}"
    );
    let logged = std::fs::read_to_string(&log_path).expect("read verbose log");
    assert!(
        logged.contains("[clud] lock held past its budget at ") && logged.contains("52ms"),
        "expected overdue warning in verbose log, got: {logged:?}"
    );

    // 2. With explicit CLUD_VERBOSE_LOCK_WATCHDOG=1 while a TUI owns stderr:
    //    routes through loop_console::eprint_diagnostic (buffered under
    //    StderrGuard) rather than writing raw bytes onto the live prompt.
    let _opt_in = EnvRestore::set(
        watchdog::VERBOSE_WATCHDOG_ENV,
        Some(std::ffi::OsStr::new("1")),
    );
    watchdog::emit_overdue(Location::caller(), Duration::from_millis(75));
    let deferred = crate::loop_console::take_deferred_for_test();
    assert!(
        deferred
            .iter()
            .any(|line| line.contains("[clud] lock held past its budget at ")
                && line.contains("75ms")),
        "opted-in watchdog report during owned TUI must defer via StderrGuard: {deferred:?}"
    );
}
