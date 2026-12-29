use super::*;
use std::io::Write;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

/// Issue #192: a daemon whose `daemon.json` reports the same version
/// as the spawning binary must NOT be restarted. This is the steady-
/// state case for every `ensure_daemon` call after the first launch.
#[test]
fn daemon_version_matches_current_binary() {
    let info = DaemonInfo {
        pid: 1,
        pid_start: 0,
        port: 0,
        dashboard_port: None,
        dashboard_token: None,
        api_token: None,
        version: Some(env!("CARGO_PKG_VERSION").to_string()),
        executable: None,
    };
    assert!(daemon_version_matches(&info));
}

/// A daemon whose `daemon.json` reports a different version is stale
/// (likely a leftover from an in-place upgrade). `ensure_daemon` must
/// see this as a mismatch so the upgrade path replaces it.
#[test]
fn daemon_version_mismatch_when_versions_differ() {
    let info = DaemonInfo {
        pid: 1,
        pid_start: 0,
        port: 0,
        dashboard_port: None,
        dashboard_token: None,
        api_token: None,
        version: Some("0.0.0-not-the-current".to_string()),
        executable: None,
    };
    assert!(!daemon_version_matches(&info));
}

/// `daemon.json` files written by clud <= 2.0.14 omit the `version`
/// field entirely. Treat them as stale so they're swept away on the
/// next launch — those daemons predate the registry-merge dashboard
/// fix (#190) and would keep reporting zero sessions.
#[test]
fn daemon_version_mismatch_when_field_absent() {
    let info = DaemonInfo {
        pid: 1,
        pid_start: 0,
        port: 0,
        dashboard_port: None,
        dashboard_token: None,
        api_token: None,
        version: None,
        executable: None,
    };
    assert!(!daemon_version_matches(&info));
}

fn version_newer_than_current() -> String {
    let major = env!("CARGO_PKG_VERSION")
        .split('.')
        .next()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    format!("{}.0.0", major + 1)
}

#[test]
fn newer_daemon_is_refused_and_rendered_yellow() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let info = DaemonInfo {
        pid: std::process::id(),
        pid_start: crate::process_identity::self_start_time(),
        port,
        dashboard_port: None,
        dashboard_token: None,
        api_token: None,
        version: Some(version_newer_than_current()),
        executable: None,
    };
    super::super::io_helpers::write_json_file(&daemon_info_path(tmp.path()), &info).unwrap();

    let error = ensure_daemon(tmp.path()).expect_err("older clud must refuse a newer daemon");
    assert!(is_incompatible_daemon_error(&error));
    let rendered = incompatible_daemon_error_line(&error);
    assert!(rendered.starts_with("\x1b[33m[clud] error:"));
    assert!(rendered.ends_with("\x1b[0m"));
    assert!(rendered.contains(&format!("pid {}", info.pid)));
    assert!(rendered.contains("start a new session with the newer clud"));
    assert!(!rendered.contains("`clud daemon restart`"));
    assert!(daemon_info_path(tmp.path()).exists());
}

fn distinct_pid(pid: u32) -> u32 {
    if pid == 4242 {
        4243
    } else {
        4242
    }
}

#[test]
fn probe_live_daemon_binary_resolves_recorded_executable_and_versions_fallback() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let recorded_exe = tmp.path().join("recorded-clud");
    fs::write(&recorded_exe, b"bin").unwrap();

    let info = DaemonInfo {
        pid: std::process::id(),
        pid_start: crate::process_identity::self_start_time(),
        port,
        dashboard_port: None,
        dashboard_token: None,
        api_token: None,
        version: Some("2.9.0".to_string()),
        executable: Some(recorded_exe.to_string_lossy().into_owned()),
    };
    super::super::io_helpers::write_json_file(&daemon_info_path(tmp.path()), &info).unwrap();

    let found = probe_live_daemon_binary(tmp.path(), None).expect("live daemon");
    assert_eq!(found.pid, info.pid);
    assert_eq!(found.version.as_deref(), Some("2.9.0"));
    assert_eq!(found.executable.as_deref(), Some(recorded_exe.as_path()));

    // Older daemon.json without `executable` falls back to versions_root.
    let versions_root = tmp.path().join("versions");
    let exe_name = crate::shim_registry::file_name("clud");
    let image = versions_root
        .join("v2.9.0-abcd1234")
        .join("image")
        .join(&exe_name);
    fs::create_dir_all(image.parent().unwrap()).unwrap();
    fs::write(&image, b"pinned").unwrap();
    let legacy = DaemonInfo {
        executable: None,
        ..info
    };
    super::super::io_helpers::write_json_file(&daemon_info_path(tmp.path()), &legacy).unwrap();
    let fallback =
        probe_live_daemon_binary(tmp.path(), Some(&versions_root)).expect("live legacy daemon");
    assert_eq!(fallback.executable.as_deref(), Some(image.as_path()));
}

#[test]
fn daemon_stop_sends_shutdown_to_newer_daemon() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let self_pid = std::process::id();
    let mismatched_pid = distinct_pid(self_pid);
    assert_ne!(mismatched_pid, self_pid);
    let (port, line_rx) = spawn_shutdown_ack_peer_with_pid(mismatched_pid);
    let info = DaemonInfo {
        pid: self_pid,
        pid_start: crate::process_identity::self_start_time(),
        port,
        dashboard_port: None,
        dashboard_token: None,
        api_token: None,
        version: Some(version_newer_than_current()),
        executable: None,
    };
    super::super::io_helpers::write_json_file(&daemon_info_path(tmp.path()), &info).unwrap();

    let error = request_daemon_shutdown(tmp.path())
        .expect_err("a different acknowledged pid must not count as a stopped daemon");
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    let line = line_rx
        .recv_timeout(crate::test_env::scaled(Duration::from_secs(5)))
        .unwrap();
    let (request, _) = super::super::wire_prost::decode_daemon_request_line(&line).unwrap();
    assert!(matches!(request, DaemonRequest::Shutdown { .. }));
    assert!(identity_is_alive(&info.identity()));
    assert!(daemon_info_path(tmp.path()).exists());
}

#[test]
fn distinct_pid_never_matches_the_current_process() {
    assert_ne!(distinct_pid(4242), 4242);
    assert_ne!(distinct_pid(4243), 4243);
    assert_ne!(distinct_pid(std::process::id()), std::process::id());
}

fn write_daemon_info(state_dir: &Path, pid: u32, port: u16) {
    fs::create_dir_all(state_dir).unwrap();
    let info = DaemonInfo {
        pid,
        pid_start: crate::process_identity::start_time_of(pid),
        port,
        dashboard_port: None,
        dashboard_token: None,
        api_token: None,
        version: Some(env!("CARGO_PKG_VERSION").to_string()),
        executable: None,
    };
    super::super::io_helpers::write_json_file(&daemon_info_path(state_dir), &info).unwrap();
}

fn write_unfinished_session(state_dir: &Path, id: &str) {
    fs::create_dir_all(sessions_dir(state_dir)).unwrap();
    let session = SessionSnapshot {
        id: id.to_string(),
        kind: super::super::types::SessionKind::Subprocess,
        backend: Some("codex".to_string()),
        launch_mode: Some(crate::backend::LaunchMode::Subprocess),
        repo_root: None,
        command: vec!["codex".to_string()],
        cwd: None,
        name: None,
        created_at: Some(1),
        detachable: false,
        background: false,
        attachable: false,
        repeat_interval_secs: None,
        repeat_next_run_at: None,
        repeat_running: false,
        daemon_pid: 1,
        worker_pid: u32::MAX,
        worker_port: 0,
        root_pid: None,
        daemon_pid_start: 0,
        worker_pid_start: 0,
        root_pid_start: 0,
        exit_code: None,
        exited_at: None,
        ctrl_c: None,
    };
    super::super::io_helpers::write_json_file(&session_snapshot_path(state_dir, id), &session)
        .unwrap();
}

fn spawn_silent_peer() -> (u16, Arc<AtomicBool>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let saw_request = Arc::new(AtomicBool::new(false));
    let saw_request_thread = Arc::clone(&saw_request);

    thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            if !line.is_empty() {
                saw_request_thread.store(true, Ordering::SeqCst);
            }
        }
    });

    (port, saw_request)
}

#[test]
fn try_register_gc_watch_is_silent_when_daemon_is_unreachable() {
    let state = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let roots = [GcWatchRoot {
        kind: "worktree".to_string(),
        watch_dir: state.path().join("worktrees").to_string_lossy().to_string(),
        repo_root: None,
    }];
    assert!(!try_register_gc_watch(state.path(), &roots));
}

fn spawn_shutdown_ack_peer() -> (u16, mpsc::Receiver<String>) {
    spawn_shutdown_ack_peer_with_pid(4242)
}

fn spawn_shutdown_ack_peer_with_pid(ack_pid: u32) -> (u16, mpsc::Receiver<String>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (line_tx, line_rx) = mpsc::channel();

    thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let _ = line_tx.send(line.clone());
            let (_, format) = super::super::wire_prost::decode_daemon_request_line(&line).unwrap();
            let response = DaemonResponse::ShutdownAck { pid: ack_pid };
            let bytes =
                super::super::wire_prost::encode_daemon_response_line(&response, format).unwrap();
            stream.write_all(&bytes).unwrap();
            stream.flush().unwrap();
        }
    });

    (port, line_rx)
}

#[test]
fn send_daemon_request_translates_silent_peer_to_unexpected_eof() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let (port, saw_request) = spawn_silent_peer();
    write_daemon_info(tmp.path(), std::process::id(), port);

    let err = send_daemon_request(
        tmp.path(),
        &DaemonRequest::Shutdown {
            client_version: None,
            expected_daemon: None,
        },
    )
    .expect_err("silent peer must not produce a daemon response");
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    assert!(
        !err.to_string().contains("EOF while parsing a value"),
        "must not surface the raw serde_json EOF message: {err}"
    );

    for _ in 0..200 {
        if saw_request.load(Ordering::SeqCst) {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        saw_request.load(Ordering::SeqCst),
        "stub peer should have observed the request before closing"
    );
}

#[test]
fn ensure_daemon_fast_path_skips_stale_state_cleanup() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let (port, _saw_request) = spawn_silent_peer();
    write_daemon_info(tmp.path(), std::process::id(), port);
    write_unfinished_session(tmp.path(), "stale-session");

    ensure_daemon(tmp.path()).expect("reachable daemon should satisfy fast path");

    let session: SessionSnapshot =
        read_json_file(&session_snapshot_path(tmp.path(), "stale-session")).unwrap();
    assert_eq!(
        session.exit_code, None,
        "steady-state ensure_daemon must not scan and mutate session files"
    );
}

#[test]
fn send_daemon_request_defaults_to_prost_wire() {
    let _guard = EnvGuard::unset(super::super::wire_prost::ENV_DAEMON_WIRE);
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let (port, line_rx) = spawn_shutdown_ack_peer();
    write_daemon_info(tmp.path(), std::process::id(), port);

    let response = send_daemon_request(
        tmp.path(),
        &DaemonRequest::Shutdown {
            client_version: None,
            expected_daemon: None,
        },
    )
    .unwrap();
    assert!(matches!(
        response,
        DaemonResponse::ShutdownAck { pid: 4242 }
    ));
    let line = line_rx
        .recv_timeout(crate::test_env::scaled(Duration::from_secs(5)))
        .unwrap();
    assert!(line.starts_with("CLUD-FRAME/1 434c5544 "));
}

#[test]
fn send_daemon_request_uses_legacy_json_wire_when_requested() {
    let _guard = EnvGuard::set(super::super::wire_prost::ENV_DAEMON_WIRE, "json");
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let (port, line_rx) = spawn_shutdown_ack_peer();
    write_daemon_info(tmp.path(), std::process::id(), port);

    let response = send_daemon_request(
        tmp.path(),
        &DaemonRequest::Shutdown {
            client_version: None,
            expected_daemon: None,
        },
    )
    .unwrap();
    assert!(matches!(
        response,
        DaemonResponse::ShutdownAck { pid: 4242 }
    ));
    let line = line_rx
        .recv_timeout(crate::test_env::scaled(Duration::from_secs(5)))
        .unwrap();
    assert!(line.starts_with(r#"{"op":"shutdown"}"#));
}

#[test]
fn is_old_daemon_signature_recognizes_connection_drop_variants() {
    assert!(is_old_daemon_signature(&io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "x"
    )));
    assert!(is_old_daemon_signature(&io::Error::new(
        io::ErrorKind::ConnectionReset,
        "x"
    )));
    assert!(is_old_daemon_signature(&io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "x"
    )));
    assert!(!is_old_daemon_signature(&io::Error::new(
        io::ErrorKind::NotFound,
        "x"
    )));
    assert!(!is_old_daemon_signature(&io::Error::new(
        io::ErrorKind::TimedOut,
        "x"
    )));
}

#[test]
fn request_daemon_shutdown_treats_dead_pid_as_not_found() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    write_daemon_info(tmp.path(), u32::MAX, 9);

    let err = request_daemon_shutdown(tmp.path())
        .expect_err("dead daemon pid should be treated as absent");
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(
        !daemon_info_path(tmp.path()).exists(),
        "stale daemon.json should be removed"
    );
}

#[test]
fn shutdown_connect_error_cleans_a_daemon_that_exited_after_the_precheck() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    write_daemon_info(tmp.path(), u32::MAX, 9);

    let err = shutdown_connect_error(
        tmp.path(),
        &ProcessIdentity::new(u32::MAX, 1),
        io::Error::new(io::ErrorKind::ConnectionRefused, "daemon exited"),
    )
    .expect_err("a dead daemon's refused connection is an absent daemon");

    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(
        !daemon_info_path(tmp.path()).exists(),
        "the post-precheck race must not leave stale daemon.json behind"
    );
}

struct EnvGuard {
    key: &'static str,
    prior: Option<String>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl EnvGuard {
    fn lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn set(key: &'static str, value: &str) -> Self {
        let lock = Self::lock();
        let prior = std::env::var(key).ok();
        std::env::set_var(key, value);
        Self {
            key,
            prior,
            _lock: lock,
        }
    }

    fn unset(key: &'static str) -> Self {
        let lock = Self::lock();
        let prior = std::env::var(key).ok();
        std::env::remove_var(key);
        Self {
            key,
            prior,
            _lock: lock,
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match self.prior.take() {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}

/// #1730: a daemon that takes 6 s to publish itself (a first exec under
/// Gatekeeper on a slow macOS runner) is still accepted; the old 5 s bound
/// failed the launch. A daemon that never comes is still given up on.
#[test]
fn a_slow_daemon_startup_is_waited_out_but_not_forever() {
    use std::cell::Cell;
    use std::time::Duration;

    let clock = Cell::new(Duration::ZERO);
    let ready_at = Duration::from_secs(6);
    let result = super::await_daemon_startup(
        || clock.get() >= ready_at,
        || clock.get(),
        |step| clock.set(clock.get() + step),
    );
    assert!(result.is_ok(), "{result:?}");

    let clock = Cell::new(Duration::ZERO);
    let result = super::await_daemon_startup(
        || false,
        || clock.get(),
        |step| clock.set(clock.get() + step),
    );
    let error = result.expect_err("a daemon that never starts times out");
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(clock.get() > super::DAEMON_STARTUP_WAIT);
}

/// #1841: `/proc/<pid>/exe` of a daemon whose binary a reinstall removed.
#[test]
fn a_deleted_executable_link_is_recognised() {
    assert!(exe_link_is_deleted(
        "/tmp/pip-uninstall-h8ypd14_/clud (deleted)"
    ));
    assert!(!exe_link_is_deleted("/home/me/.venv/bin/clud"));
    assert!(!exe_link_is_deleted("/home/me/deleted/clud"));
    assert!(!exe_link_is_deleted("/home/me/clud (deleted) copy"));
}

/// #1841: a same-version daemon running a deleted binary is replaced; a live
/// one is kept, and the rule never overrides a version decision.
#[test]
fn a_matching_daemon_with_a_deleted_executable_is_replaced() {
    use DaemonVersionDisposition::{Match, RefuseNewerOrUnknown, ReplaceOlder};
    assert_eq!(with_deleted_executable(Match, true), ReplaceOlder);
    assert_eq!(with_deleted_executable(Match, false), Match);
    assert_eq!(
        with_deleted_executable(RefuseNewerOrUnknown, true),
        RefuseNewerOrUnknown
    );
    assert_eq!(with_deleted_executable(ReplaceOlder, false), ReplaceOlder);
}

/// The running test binary is on disk, so its own daemon-style check is false.
#[test]
fn the_current_process_executable_is_not_deleted() {
    if crate::platform::host::LINUX {
        assert!(!daemon_executable_deleted(std::process::id()));
    }
}

/// A peer that reads the request and then never answers or closes.
fn spawn_hung_peer() -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = Arc::clone(&connections);
    thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            seen.fetch_add(1, Ordering::SeqCst);
            held.push(stream);
        }
    });
    (port, connections)
}

#[test]
fn a_stalled_admission_times_out_once_instead_of_waiting_forever() {
    // #2000: `Create` used to wait on the daemon with no deadline at all.
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let (port, connections) = spawn_hung_peer();
    write_daemon_info(tmp.path(), std::process::id(), port);
    let started = std::time::Instant::now();
    let err = send_admission_over_tcp(
        tmp.path(),
        &DaemonRequest::Shutdown {
            client_version: None,
            expected_daemon: None,
        },
        Duration::from_millis(300),
    )
    .expect_err("a daemon that never answers must not be waited on forever");
    assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
    assert!(err.to_string().contains("daemon-events.jsonl"), "{err}");
    assert!(started.elapsed() < crate::test_env::scaled(Duration::from_secs(10)));
    assert_eq!(
        connections.load(Ordering::SeqCst),
        1,
        "a timed-out admission must not be re-sent"
    );
}

#[test]
fn a_dripping_tcp_response_cannot_extend_the_round_trip_budget() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    write_daemon_info(
        tmp.path(),
        std::process::id(),
        listener.local_addr().unwrap().port(),
    );
    let peer = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(crate::test_env::scaled(Duration::from_secs(1))))
            .unwrap();
        stream
            .set_write_timeout(Some(crate::test_env::scaled(Duration::from_secs(1))))
            .unwrap();
        let mut stream = BufReader::new(stream);
        let mut request = String::new();
        stream.read_line(&mut request).unwrap();
        let mut stream = stream.into_inner();
        // Each byte arrives promptly, but no response line is completed.
        for _ in 0..100 {
            if stream.write_all(b"x").is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    });

    let error = send_daemon_request_over_tcp(
        tmp.path(),
        &DaemonRequest::Metrics,
        Duration::from_millis(150),
        None,
    )
    .expect_err("an incomplete response must expire even while bytes arrive");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
    // Cleanup only: the peer drips for ~1 s (100 x 10 ms sleeps), which
    // overshoots 2 s on a loaded runner. The client budget above is the
    // assertion under test.
    crate::sync::join(
        peer,
        Deadline::after(crate::test_env::scaled(Duration::from_secs(10))),
    )
    .unwrap();
}

#[test]
fn the_create_budget_covers_both_worker_phases() {
    let budget = super::super::server::create_session_budget();
    assert!(budget >= Duration::from_secs(30), "{budget:?}");
}

#[test]
fn an_image_that_cannot_start_falls_back_to_the_install() {
    use std::cell::RefCell;
    use std::path::PathBuf;
    let (image, install) = (Path::new("/pinned/clud"), Path::new("/install/clud"));
    let tried = RefCell::new(Vec::<PathBuf>::new());
    spawn_preferring_image(Some(image), install, &|program| {
        tried.borrow_mut().push(program.to_path_buf());
        if program == image {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(*tried.borrow(), [image, install]);

    // The image works: the install is not started as well.
    tried.borrow_mut().clear();
    spawn_preferring_image(Some(image), install, &|program| {
        tried.borrow_mut().push(program.to_path_buf());
        Ok(())
    })
    .unwrap();
    assert_eq!(*tried.borrow(), [image]);

    // Both fail: the install's error is the launch's.
    let error = spawn_preferring_image(Some(image), install, &|_| {
        Err(io::Error::from(io::ErrorKind::PermissionDenied))
    })
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}

#[test]
fn daemon_test_mode_skips_version_dir_pinning_while_production_pins() {
    let tmp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let home = tmp.path().join("home");
    let exe = tmp
        .path()
        .join("bin")
        .join(crate::shim_registry::file_name("clud"));
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::write(&exe, b"fake clud binary").unwrap();

    // Test mode launches current_exe() directly with zero version-dir copy.
    assert_eq!(resolve_daemon_spawn_image(&exe, true, Some(&home)), None);
    assert!(
        !home.join(crate::version_dir::ROOT_SUBDIR).exists(),
        "CLUD_DAEMON_TEST_MODE=1 must not populate ~/.clud/state/versions"
    );

    // Production mode retains full DD-204 pinning.
    let pinned = resolve_daemon_spawn_image(&exe, false, Some(&home))
        .expect("production mode must pin the clud executable");
    assert!(pinned.starts_with(home.join(crate::version_dir::ROOT_SUBDIR)));
    assert_eq!(fs::read(&pinned).unwrap(), b"fake clud binary");
}

#[test]
fn await_daemon_startup_uses_adaptive_poll_schedule() {
    use std::cell::RefCell;

    let sleeps = RefCell::new(Vec::new());
    let result = super::await_daemon_startup(
        || sleeps.borrow().len() >= 6,
        || Duration::ZERO,
        |step| sleeps.borrow_mut().push(step),
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        *sleeps.borrow(),
        vec![
            Duration::from_millis(2),
            Duration::from_millis(5),
            Duration::from_millis(10),
            Duration::from_millis(25),
            Duration::from_millis(25),
            Duration::from_millis(25),
        ]
    );
}
