use super::*;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::Duration;

/// Records every upstream request; answers 304 to a matching
/// `If-None-Match`, else `status` with an ETag'd body.
struct FakeUpstream {
    calls: Arc<AtomicUsize>,
    conditional: Arc<Mutex<Vec<Option<String>>>>,
    status: u16,
    gate: Option<Mutex<mpsc::Receiver<()>>>,
}

impl Upstream for FakeUpstream {
    fn fetch(&self, request: &UpstreamRequest<'_>) -> Result<Response, String> {
        if let Some(gate) = &self.gate {
            let _ = gate
                .lock()
                .unwrap()
                .recv_timeout(crate::test_env::scaled(Duration::from_secs(10)));
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.conditional
            .lock()
            .unwrap()
            .push(request.if_none_match.map(str::to_string));
        let headers = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("Etag".to_string(), "\"v1\"".to_string()),
            ("X-Ratelimit-Remaining".to_string(), "4321".to_string()),
        ];
        if request.if_none_match == Some("\"v1\"") {
            return Ok(Response {
                status: 304,
                headers,
                body: Arc::new(Vec::new()),
            });
        }
        Ok(Response {
            status: self.status,
            headers,
            body: Arc::new(format!("{{\"endpoint\":\"{}\"}}", request.endpoint).into_bytes()),
        })
    }
}

struct World {
    _dir: kernal_api::platform::fs::TemporaryDirectory,
    broker: Arc<GhBroker>,
    calls: Arc<AtomicUsize>,
    conditional: Arc<Mutex<Vec<Option<String>>>>,
    now: Arc<AtomicU64>,
}

fn world_with(status: u16, gate: Option<mpsc::Receiver<()>>) -> World {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let conditional = Arc::new(Mutex::new(Vec::new()));
    let now = Arc::new(AtomicU64::new(1_000_000));
    let clock_now = Arc::clone(&now);
    let broker = GhBroker::new(
        dir.path().join(crate::gh_broker::STORE_FILE),
        Box::new(FakeUpstream {
            calls: Arc::clone(&calls),
            conditional: Arc::clone(&conditional),
            status,
            gate: gate.map(Mutex::new),
        }),
        Box::new(move || clock_now.load(Ordering::SeqCst)),
    );
    World {
        _dir: dir,
        broker: Arc::new(broker),
        calls,
        conditional,
        now,
    }
}

fn world() -> World {
    world_with(200, None)
}

const GH: &str = "/usr/bin/gh";

fn read<'a>(endpoint: &'a str, env: &'a [(String, String)]) -> BrokerRead<'a> {
    BrokerRead {
        gh: Path::new(GH),
        endpoint,
        hostname: None,
        env,
        session_id: Some("s1"),
        fresh: false,
        interactive: false,
        quiet: false,
    }
}

fn outcomes(world: &World) -> Vec<String> {
    world
        .broker
        .ledger()
        .unwrap()
        .into_iter()
        .map(|e| e.outcome.as_str().to_string())
        .collect()
}

#[test]
fn a_second_read_within_the_ttl_makes_no_upstream_request() {
    let w = world();
    let first = w.broker.read(&read("repos/o/r", &[])).unwrap();
    w.now.fetch_add(DEFAULT_TTL_MS - 1, Ordering::SeqCst);
    let second = w.broker.read(&read("/repos/o/r", &[])).unwrap();
    assert_eq!(w.calls.load(Ordering::SeqCst), 1);
    assert_eq!(first, second);
    assert_eq!(outcomes(&w), ["full", "cache"]);
    let ledger = w.broker.ledger().unwrap();
    assert_eq!(ledger[0].rate_remaining, Some(4321));
    assert_eq!(ledger[0].session_id.as_deref(), Some("s1"));
    assert_eq!(ledger[0].key, "/repos/o/r");
    assert_eq!(
        (ledger[0].upstream_requests, ledger[1].upstream_requests),
        (1, 0)
    );
}

#[test]
fn after_the_ttl_a_304_revalidation_serves_the_cached_body() {
    let w = world();
    let first = w
        .broker
        .read(&read("repos/o/r/actions/runs/7", &[]))
        .unwrap();
    w.now.fetch_add(RUNS_TTL_MS, Ordering::SeqCst);
    let second = w
        .broker
        .read(&read("repos/o/r/actions/runs/7", &[]))
        .unwrap();
    assert_eq!(first.body, second.body);
    assert_eq!(second.status, 200);
    assert_eq!(
        *w.conditional.lock().unwrap(),
        [None, Some("\"v1\"".to_string())]
    );
    // The revalidation restarted the TTL.
    w.now.fetch_add(RUNS_TTL_MS - 1, Ordering::SeqCst);
    w.broker
        .read(&read("repos/o/r/actions/runs/7", &[]))
        .unwrap();
    assert_eq!(w.calls.load(Ordering::SeqCst), 2);
    assert_eq!(outcomes(&w), ["full", "304", "cache"]);
}

#[test]
fn concurrent_reads_of_one_key_share_one_upstream_request() {
    let (release, gate) = mpsc::channel();
    let w = world_with(200, Some(gate));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let broker = Arc::clone(&w.broker);
            std::thread::spawn(move || broker.read(&read("repos/o/r/pulls/1", &[])).unwrap())
        })
        .collect();
    std::thread::sleep(Duration::from_millis(500));
    release.send(()).unwrap();
    let bodies: Vec<_> = threads
        .into_iter()
        .map(|t| t.join().unwrap().body)
        .collect();
    assert_eq!(w.calls.load(Ordering::SeqCst), 1);
    assert!(bodies.windows(2).all(|pair| pair[0] == pair[1]));
    let mut seen = outcomes(&w);
    seen.sort();
    assert_eq!(
        seen,
        ["cache"; 7]
            .iter()
            .chain(&["full"])
            .cloned()
            .collect::<Vec<_>>()
    );
}

#[test]
fn invalidation_forces_a_revalidation_inside_the_ttl() {
    let w = world();
    w.broker.read(&read("repos/o/r/issues/3", &[])).unwrap();
    w.now.fetch_add(10, Ordering::SeqCst);
    w.broker.invalidate().unwrap();
    w.now.fetch_add(10, Ordering::SeqCst);
    w.broker.read(&read("repos/o/r/issues/3", &[])).unwrap();
    assert_eq!(w.calls.load(Ordering::SeqCst), 2);
    assert_eq!(outcomes(&w), ["full", "304"]);
}

#[test]
fn fresh_skips_the_ttl_but_still_revalidates() {
    let w = world();
    w.broker.read(&read("repos/o/r", &[])).unwrap();
    let mut fresh = read("repos/o/r", &[]);
    fresh.fresh = true;
    w.broker.read(&fresh).unwrap();
    assert_eq!(outcomes(&w), ["full", "304"]);
}

#[test]
fn identities_never_share_a_cached_body() {
    let w = world();
    let alice = [("GH_TOKEN".to_string(), "alice".to_string())];
    let bob = [("GH_TOKEN".to_string(), "bob".to_string())];
    w.broker.read(&read("repos/o/r", &alice)).unwrap();
    w.broker.read(&read("repos/o/r", &bob)).unwrap();
    w.broker.read(&read("repos/o/r", &alice)).unwrap();
    assert_eq!(w.calls.load(Ordering::SeqCst), 2);
    assert_eq!(outcomes(&w), ["full", "full", "cache"]);
}

#[test]
fn upstream_errors_are_not_cached_and_ask_for_passthrough() {
    let w = world_with(404, None);
    assert_eq!(
        w.broker.read(&read("repos/o/missing", &[])),
        Err(ReadError::Passthrough(404))
    );
    assert_eq!(
        w.broker.read(&read("repos/o/missing", &[])),
        Err(ReadError::Passthrough(404))
    );
    assert_eq!(w.calls.load(Ordering::SeqCst), 2);
    assert_eq!(outcomes(&w), ["passthrough", "passthrough"]);
}

#[test]
fn ttl_is_shorter_for_runs_and_jobs() {
    assert_eq!(ttl_ms("repos/o/r/actions/runs"), RUNS_TTL_MS);
    assert_eq!(
        ttl_ms("repos/o/r/actions/runs/1/jobs?per_page=100"),
        RUNS_TTL_MS
    );
    assert_eq!(ttl_ms("/repos/o/r/actions/jobs/9"), RUNS_TTL_MS);
    assert_eq!(ttl_ms("repos/o/r/pulls/1"), DEFAULT_TTL_MS);
    assert_eq!(ttl_ms("repos/o/r/commits/abc/check-runs"), DEFAULT_TTL_MS);
}

#[test]
fn http_handler_refuses_a_gh_target_that_is_not_a_real_executable() {
    let w = world();
    let exe = std::env::current_exe().unwrap();
    for gh in [
        "relative/gh".to_string(),
        exe.to_string_lossy().into_owned(),
    ] {
        let body = serde_json::to_vec(&ReadRequest {
            gh,
            endpoint: "repos/o/r".into(),
            hostname: None,
            env: vec![],
            session_id: None,
            fresh: false,
            interactive: false,
        })
        .unwrap();
        assert_eq!(w.broker.handle_http(&body, &exe, None).0, 400);
    }
    assert_eq!(w.broker.handle_http(b"not json", &exe, None).0, 400);
    if crate::platform::host::UNIX {
        // A real executable that is not named gh is refused too.
        let sh = serde_json::to_vec(&ReadRequest {
            gh: "/bin/sh".into(),
            endpoint: "repos/o/r".into(),
            hostname: None,
            env: vec![],
            session_id: None,
            fresh: false,
            interactive: false,
        })
        .unwrap();
        assert_eq!(w.broker.handle_http(&sh, &exe, None).0, 400);
    }
    assert_eq!(w.calls.load(Ordering::SeqCst), 0);
}

/// #3206: a leader whose fetch never returns must not hold joiners forever.
/// The request deadline is independent of the watchdog's leader deadline.
#[test]
fn a_joiner_can_give_up_before_the_watchdog_deadline() {
    let (release, gate) = mpsc::channel();
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let broker = Arc::new(
        GhBroker::new(
            dir.path().join(crate::gh_broker::STORE_FILE),
            Box::new(FakeUpstream {
                calls: Arc::new(AtomicUsize::new(0)),
                conditional: Arc::new(Mutex::new(Vec::new())),
                status: 200,
                gate: Some(Mutex::new(gate)),
            }),
            Box::new(|| 1_000_000),
        )
        .with_flight_wait(Duration::from_millis(300)),
    );
    let leader = {
        let broker = Arc::clone(&broker);
        std::thread::spawn(move || broker.read(&read("repos/o/r/pulls/9", &[])))
    };
    std::thread::sleep(Duration::from_millis(200));
    let started = std::time::Instant::now();
    let joined = broker.read(&read("repos/o/r/pulls/9", &[]));
    assert_eq!(joined, Err(ReadError::TimedOut));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(broker.flight_snapshot().len(), 1);
    release.send(()).unwrap();
    let _ = leader.join();
}

const JOBS: &str =
    "repos/obsproject/obs-studio/actions/runs/123/attempts/1/jobs?per_page=30&page=2";
const COLLECTION: &str = "repos/o/r/issues/123/comments";
const WATCHDOG_LIMIT: Duration = Duration::from_millis(900);

struct StalledPage {
    endpoint: &'static str,
    entered: mpsc::Sender<()>,
    gate: Mutex<Option<mpsc::Receiver<()>>>,
    native_wait: bool,
}

impl Upstream for StalledPage {
    fn fetch(&self, request: &UpstreamRequest<'_>) -> Result<Response, String> {
        self.fetch_tracked(request, &|_| true)
    }

    fn fetch_tracked(
        &self,
        request: &UpstreamRequest<'_>,
        progress: &dyn Fn(super::super::upstream::ProcessStage) -> bool,
    ) -> Result<Response, String> {
        if request.endpoint == self.endpoint {
            let gate = self.gate.lock().unwrap().take();
            if let Some(gate) = gate {
                let block = || {
                    self.entered.send(()).unwrap();
                    let _ = gate.recv_timeout(Duration::from_secs(5));
                };
                if self.native_wait {
                    super::super::upstream::wait_for_exit(
                        progress,
                        |_| {
                            block();
                            Ok(0)
                        },
                        || 0,
                    )?;
                } else {
                    block();
                }
            }
        }
        let body = if request.endpoint == format!("{COLLECTION}?per_page=100") {
            serde_json::to_vec(
                &(1..=100)
                    .map(|id| {
                        serde_json::json!({
                            "id": id,
                            "created_at": "2026-01-01T00:00:00Z",
                            "updated_at": "2026-01-01T00:00:00Z"
                        })
                    })
                    .collect::<Vec<_>>(),
            )
            .unwrap()
        } else {
            b"[]".to_vec()
        };
        Ok(Response {
            status: 200,
            headers: Vec::new(),
            body: Arc::new(body),
        })
    }
}

struct Watchdog {
    _dir: kernal_api::platform::fs::TemporaryDirectory,
    gh: PathBuf,
    broker: Arc<GhBroker>,
    release: mpsc::Sender<()>,
    blocked: mpsc::Receiver<()>,
}

fn watchdog(endpoint: &'static str, native_wait: bool) -> Watchdog {
    let (release, gate) = mpsc::channel();
    let (entered, blocked) = mpsc::channel();
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let gh = dir.path().join(if crate::platform::host::WINDOWS {
        "gh.exe"
    } else {
        "gh"
    });
    std::fs::write(&gh, b"fake upstream target").unwrap();
    crate::platform::shim_fs::set_mode(&gh, 0o755).unwrap();
    let broker = Arc::new(GhBroker::with_flight_limit(
        dir.path().join(crate::gh_broker::STORE_FILE),
        Box::new(StalledPage {
            endpoint,
            entered,
            gate: Mutex::new(Some(gate)),
            native_wait,
        }),
        Box::new(|| 1_000_000),
        WATCHDOG_LIMIT,
    ));
    // Move the one-time database initialization out of the test deadline.
    broker.store().unwrap();
    Watchdog {
        _dir: dir,
        gh,
        broker,
        release,
        blocked,
    }
}

impl Watchdog {
    fn start_leader(
        &self,
        endpoint: &'static str,
    ) -> std::thread::JoinHandle<Result<Response, ReadError>> {
        let broker = Arc::clone(&self.broker);
        let gh = self.gh.clone();
        std::thread::spawn(move || {
            broker.read(&BrokerRead {
                gh: &gh,
                ..read(endpoint, &[])
            })
        })
    }
}

#[test]
fn paginated_job_joiners_are_released_when_the_leader_stalls() {
    let w = watchdog(JOBS, true);
    let leader = w.start_leader(JOBS);
    w.blocked.recv_timeout(Duration::from_secs(3)).unwrap();
    let flights = w.broker.flight_snapshot();
    assert_eq!(flights.len(), 1);
    assert!(flights[0].endpoint.ends_with(JOBS));
    assert!(matches!(
        flights[0].stage,
        Stage::FetchUpstream {
            process: Some(super::super::upstream::ProcessStage::Wait)
        }
    ));
    assert_joiners_time_out(&w, JOBS);
    assert!(
        w.broker
            .read(&BrokerRead {
                gh: &w.gh,
                ..read(JOBS, &[])
            })
            .is_ok(),
        "the evicted key can be led again"
    );
    w.release.send(()).unwrap();
    assert_eq!(leader.join().unwrap(), Err(ReadError::TimedOut));
}

fn assert_joiners_time_out(w: &Watchdog, endpoint: &str) {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    const JOINERS: usize = 3;
    let server = crate::daemon::spawn_test_gh_read_server(Arc::clone(&w.broker));
    let addr = server.addr();
    let body = serde_json::to_string(&ReadRequest {
        gh: w.gh.to_string_lossy().into_owned(),
        endpoint: endpoint.into(),
        hostname: None,
        env: Vec::new(),
        session_id: None,
        fresh: false,
        interactive: false,
    })
    .unwrap();
    let mut clients = Vec::new();
    for _ in 0..JOINERS {
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        write!(client, "POST /gh/read HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        clients.push(client);
    }
    for mut client in clients {
        let mut response = String::new();
        // This reaches EOF only once the daemon has closed the client socket.
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 504 "), "{response}");
    }
    drop(server);
    assert!(w.broker.flight_snapshot().is_empty());
}

#[test]
fn a_collection_page_stall_releases_joiners() {
    let w = watchdog("repos/o/r/issues/123/comments?per_page=100&page=2", false);
    let leader = w.start_leader(COLLECTION);
    w.blocked.recv_timeout(Duration::from_secs(3)).unwrap();
    assert!(matches!(
        w.broker.flight_snapshot()[0].stage,
        Stage::CollectionPage {
            page: 2,
            verifying: false,
            ..
        }
    ));
    assert_joiners_time_out(&w, COLLECTION);
    w.release.send(()).unwrap();
    assert_eq!(leader.join().unwrap(), Err(ReadError::TimedOut));
}

#[test]
fn a_blocked_store_put_releases_joiners_without_waiting_for_the_writer() {
    let w = watchdog(JOBS, false);
    let store = w.broker.store().unwrap();
    let writer = store.hold_writer();
    let leader = w.start_leader(JOBS);
    w.blocked.recv_timeout(Duration::from_secs(3)).unwrap();
    w.release.send(()).unwrap();
    assert_joiners_time_out(&w, JOBS);
    assert!(!leader.is_finished(), "the store writer is still held");
    drop(writer);
    assert_eq!(leader.join().unwrap(), Err(ReadError::TimedOut));
    let request = BrokerRead {
        gh: &w.gh,
        ..read(JOBS, &[])
    };
    assert!(store.get(&request.key()).unwrap().is_none());
}

/// The ledger is read by whichever clud version is installed, so an outcome it
/// does not know must survive a read and rewrite.
#[test]
fn reported_outcomes_round_trip_known_and_unknown_text() {
    for outcome in [
        Outcome::Cache,
        Outcome::NotModified,
        Outcome::Incremental,
        Outcome::Full,
        Outcome::Passthrough,
        Outcome::Deferred,
        Outcome::Error,
    ] {
        let wire = serde_json::to_string(outcome.as_str()).unwrap();
        let decoded: ReportedOutcome = serde_json::from_str(&wire).unwrap();
        assert_eq!(decoded, ReportedOutcome::Known(outcome), "{wire}");
        assert_eq!(serde_json::to_string(&decoded).unwrap(), wire);
    }
    let newer: ReportedOutcome = serde_json::from_str("\"from-a-newer-clud\"").unwrap();
    assert_eq!(newer, ReportedOutcome::Other("from-a-newer-clud".into()));
    assert_eq!(
        serde_json::to_string(&newer).unwrap(),
        "\"from-a-newer-clud\""
    );
}
