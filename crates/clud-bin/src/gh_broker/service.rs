//! The daemon half of the read broker (#1743): TTL, single-flight,
//! conditional revalidation, write invalidation and the ledger, plus merged
//! collection reads ([`merged`]) and targeted invalidation
//! ([`super::scope`]).
//!
//! One [`GhBroker`] lives in the daemon's HTTP thread. Each `/gh/read`
//! request runs on its own thread so a slow upstream never blocks the
//! dashboard, and concurrent reads of one key share one upstream request.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::sync::{Deadline, Mutex, WaitError};

use base64::Engine as _;
use kernal_api::hash::Sha256Hasher as Sha256;

use super::budget::{Budget, Window};
use super::collection;
use super::scope;
use super::store::{LedgerEntry, ObjectMeta, Store};
use super::upstream::{Response, Upstream, UpstreamRequest};
use super::{ReadReply, ReadRequest};

mod flights;
mod merged;
mod watch;

pub(crate) use flights::FlightInfo;
use flights::{Flight, Flights, Stage, DEFAULT_FLIGHT_LIMIT};
pub use watch::{WatchReply, WatchRequest, MAX_WATCH_ENDPOINTS, MAX_WATCH_MS};

/// Workflow runs and jobs change quickly while a run is live.
pub const RUNS_TTL_MS: u64 = 30_000;
pub const DEFAULT_TTL_MS: u64 = 60_000;
/// Bodies above this are served but not cached.
const MAX_CACHED_BODY: usize = 2 * 1024 * 1024;

/// An [`Outcome`] as read back from the ledger or a daemon reply, where
/// another clud version may have written one this build does not know.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum ReportedOutcome {
    Known(Outcome),
    Other(String),
}

impl ReportedOutcome {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Known(outcome) => outcome.as_str(),
            Self::Other(other) => other,
        }
    }
}

impl From<Outcome> for ReportedOutcome {
    fn from(outcome: Outcome) -> Self {
        Self::Known(outcome)
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, strum::IntoStaticStr, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Served from the store within its TTL, or by joining another
    /// request's upstream fetch: no upstream request of its own.
    #[strum(serialize = "cache")]
    Cache,
    /// Revalidated with `If-None-Match` / `If-Modified-Since`; `304`.
    #[strum(serialize = "304")]
    #[serde(rename = "304")]
    NotModified,
    /// A merged collection where at least one page was re-sent (`200`);
    /// the ledger records the objects it added or changed and removed.
    #[strum(serialize = "incremental")]
    Incremental,
    #[strum(serialize = "full")]
    Full,
    /// Upstream answered non-2xx; the shim reruns the call on the real
    /// `gh` so its error output is `gh`'s own.
    #[strum(serialize = "passthrough")]
    Passthrough,
    /// Below the rate-limit floor and not interactive: no upstream
    /// request; served a stored copy marked stale, or sent to the real `gh`.
    #[strum(serialize = "deferred")]
    Deferred,
    #[strum(serialize = "error")]
    Error,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    Passthrough(u16),
    /// Below the rate-limit floor with nothing stored to serve: the shim
    /// runs the real `gh`.
    Deferred,
    TimedOut,
    Synchronization(WaitError),
    /// The collection cannot be merged; the caller falls back to `gh`.
    Unmergeable,
    Failed(String),
}

impl ReadError {
    fn outcome(&self) -> Outcome {
        match self {
            ReadError::Passthrough(_) => Outcome::Passthrough,
            ReadError::Deferred => Outcome::Deferred,
            ReadError::TimedOut
            | ReadError::Synchronization(_)
            | ReadError::Unmergeable
            | ReadError::Failed(_) => Outcome::Error,
        }
    }
}

/// One answered read and what it cost, for the ledger.
#[derive(Clone)]
struct Served {
    result: Result<Response, ReadError>,
    outcome: Outcome,
    upstream_requests: u32,
    rate: Option<u64>,
    /// Merged reads: objects added or changed by the upstream fetch.
    changed: Option<u32>,
    /// Merged reads: objects that dropped out (deleted upstream).
    removed: Option<u32>,
    /// Served from the store below the rate-limit floor.
    stale: Option<Stale>,
}

/// A stored copy served instead of a refresh below the rate-limit floor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Stale {
    /// When the copy was fetched (Unix ms).
    pub fetched_at_ms: u64,
    /// The window that deferred the refresh.
    pub remaining: u64,
    pub limit: u64,
    pub reset_s: u64,
}

impl Served {
    fn joined(mut self) -> Self {
        if self.result.is_ok() && self.stale.is_none() {
            self.outcome = Outcome::Cache;
        }
        self.upstream_requests = 0;
        self.rate = None;
        self.changed = None;
        self.removed = None;
        self
    }

    fn new(
        result: Result<Response, ReadError>,
        outcome: Outcome,
        upstream_requests: u32,
        rate: Option<u64>,
    ) -> Self {
        Self {
            result,
            outcome,
            upstream_requests,
            rate,
            changed: None,
            removed: None,
            stale: None,
        }
    }

    fn cache(response: Response) -> Self {
        Self::new(Ok(response), Outcome::Cache, 0, None)
    }

    fn failed(error: ReadError, upstream_requests: u32, rate: Option<u64>) -> Self {
        let outcome = error.outcome();
        Self::new(Err(error), outcome, upstream_requests, rate)
    }

    /// A stored copy served below the rate-limit floor.
    fn deferred(response: Response, fetched_at_ms: u64, window: Window) -> Self {
        let mut served = Self::new(Ok(response), Outcome::Deferred, 0, None);
        served.stale = Some(Stale {
            fetched_at_ms,
            remaining: window.remaining,
            limit: window.limit,
            reset_s: window.reset_s,
        });
        served
    }
}

/// One validated read, as the service sees it.
pub struct BrokerRead<'a> {
    pub gh: &'a Path,
    pub endpoint: &'a str,
    pub hostname: Option<&'a str>,
    pub env: &'a [(String, String)],
    pub session_id: Option<&'a str>,
    pub fresh: bool,
    /// The calling shim had a terminal on stdin: a person is waiting, so the
    /// rate-limit floor never defers this read.
    pub interactive: bool,
    /// Leave cache hits out of the ledger (a subscription re-reads its keys
    /// every few seconds; only reads that reach upstream are worth a row).
    pub quiet: bool,
}

impl BrokerRead<'_> {
    fn can_join(&self, outcome: Outcome) -> bool {
        match outcome {
            Outcome::Cache => !self.fresh,
            Outcome::Deferred => !self.interactive,
            _ => true,
        }
    }

    /// The caller's identity alone (forwarded env and `gh` path), hashed:
    /// the rate-limit window it spends from.
    fn identity(&self) -> String {
        self.key_for("")
    }

    fn label(&self) -> String {
        format!(
            "{}/{}",
            self.hostname.unwrap_or(""),
            self.endpoint.trim_start_matches('/')
        )
    }

    fn diagnostic_label(&self) -> String {
        let (path, query) = self.endpoint.split_once('?').unwrap_or((self.endpoint, ""));
        let path: String = path.trim_start_matches('/').chars().take(256).collect();
        let pagination = query
            .split('&')
            .filter(|part| {
                part.split_once('=').is_some_and(|(key, value)| {
                    matches!(key, "page" | "per_page") && value.parse::<u64>().is_ok()
                })
            })
            .take(2)
            .collect::<Vec<_>>()
            .join("&");
        let mut label = format!("{}/{path}", self.hostname.unwrap_or(""));
        if !pagination.is_empty() {
            label.push('?');
            label.push_str(&pagination);
        }
        label
    }

    /// The store key: endpoint and host, plus a hash of the caller's
    /// identity (forwarded env and `gh` path), so two tokens never share a
    /// cached body. Secrets are hashed, never stored.
    fn key(&self) -> String {
        self.key_for(&self.label())
    }

    /// The store key of `label` under this read's identity.
    fn key_for(&self, label: &str) -> String {
        let mut identity: Vec<&(String, String)> = self.env.iter().collect();
        identity.sort();
        let mut hasher = Sha256::new();
        for (k, v) in identity {
            hasher.update(k.as_bytes());
            hasher.update([0]);
            hasher.update(v.as_bytes());
            hasher.update([0]);
        }
        hasher.update(self.gh.to_string_lossy().as_bytes());
        hasher.update([0]);
        hasher.update(label.as_bytes());
        let digest = hasher.finalize();
        digest
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

/// TTL for an endpoint: runs and jobs 30 s, everything else 60 s.
pub fn ttl_ms(endpoint: &str) -> u64 {
    let path = endpoint.split('?').next().unwrap_or(endpoint);
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let live = segments
        .windows(2)
        .any(|w| w[0] == "actions" && matches!(w[1], "runs" | "jobs"));
    if live {
        RUNS_TTL_MS
    } else {
        DEFAULT_TTL_MS
    }
}

pub type Clock = Box<dyn Fn() -> u64 + Send + Sync>;

pub struct GhBroker {
    store_path: PathBuf,
    store: Mutex<Option<Arc<Store>>>,
    upstream: Box<dyn Upstream>,
    clock: Clock,
    flights: Flights,
    budget: Budget,
    reserve_pct: SettingsReserve,
    /// How a blocked subscription waits (ms); tests advance a fake clock.
    sleep: Sleep,
    /// How long a read joining another read's fetch waits for it (#3206).
    flight_wait: Duration,
}

/// Longer than the upstream `gh` deadline (30 s), so a healthy leader always
/// lands first; only a hung leader makes a waiter give up.
const FLIGHT_WAIT: Duration = Duration::from_secs(40);

pub type Sleep = Box<dyn Fn(u64) + Send + Sync>;

/// The rate-limit reserve in percent, read when a refresh is due.
pub type ReservePct = Box<dyn Fn() -> u64 + Send + Sync>;
type SettingsReserve = Box<dyn Fn() -> Result<u64, WaitError> + Send + Sync>;

// Flight state only publishes an Arc-backed response or updates the key map.
// Lazy store opening can run WAL/schema initialization before publishing the store.
const STORE_OPEN_BUDGET: Duration = Duration::from_secs(5);
// The reserve cache only copies a timestamp and percentage under its lock.
const RESERVE_CACHE_BUDGET: Duration = Duration::from_secs(1);

/// The daemon's reserve: `CLUD_GH_BROKER_RESERVE_PCT`, else the setting
/// `git.gh_read_broker_reserve_pct`, else 10%. The setting is re-read at
/// most once a minute.
fn reserve_from_settings() -> SettingsReserve {
    let cache: Mutex<Option<(u64, u64)>> = Mutex::new(None);
    Box::new(move || {
        let now = unix_ms();
        let cached =
            *cache.lock_for(Deadline::after(RESERVE_CACHE_BUDGET), RESERVE_CACHE_BUDGET)?;
        if let Some((at, pct)) = cached {
            if now.saturating_sub(at) < 60_000 {
                return Ok(pct);
            }
        }
        let env = std::env::var("CLUD_GH_BROKER_RESERVE_PCT").ok();
        let setting = crate::clud_settings::load_gh_read_broker_reserve_pct()
            .ok()
            .flatten();
        let pct = super::budget::reserve_pct_from(env.as_deref(), setting);
        *cache.lock_for(Deadline::after(RESERVE_CACHE_BUDGET), RESERVE_CACHE_BUDGET)? =
            Some((now, pct));
        Ok(pct)
    })
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl GhBroker {
    /// The daemon's broker: store opened lazily on the first read, real
    /// `gh` upstream, wall clock.
    pub fn for_state_dir(state_dir: &Path) -> Self {
        let mut broker = Self::new(
            state_dir.join(super::STORE_FILE),
            Box::new(super::upstream::GhCli),
            Box::new(unix_ms),
        );
        broker.reserve_pct = reserve_from_settings();
        broker
    }

    pub fn new(store_path: PathBuf, upstream: Box<dyn Upstream>, clock: Clock) -> Self {
        Self::with_flight_limit(store_path, upstream, clock, DEFAULT_FLIGHT_LIMIT)
    }

    pub(crate) fn with_flight_limit(
        store_path: PathBuf,
        upstream: Box<dyn Upstream>,
        clock: Clock,
        limit: Duration,
    ) -> Self {
        Self {
            store_path,
            store: Mutex::new(None),
            upstream,
            clock,
            flights: Flights::new(limit),
            budget: Budget::default(),
            reserve_pct: Box::new(|| Ok(super::budget::DEFAULT_RESERVE_PCT)),
            sleep: Box::new(|ms| std::thread::sleep(std::time::Duration::from_millis(ms))),
            flight_wait: FLIGHT_WAIT,
        }
    }

    /// Replace how long a joiner waits for the leader's fetch.
    pub fn with_flight_wait(mut self, flight_wait: Duration) -> Self {
        self.flight_wait = flight_wait;
        self
    }

    pub(crate) fn flight_snapshot(&self) -> Vec<FlightInfo> {
        self.flights.snapshot()
    }

    /// Replace how a blocked subscription waits.
    pub fn with_sleep(mut self, sleep: Sleep) -> Self {
        self.sleep = sleep;
        self
    }

    /// Replace how the rate-limit reserve is read.
    pub fn with_reserve(mut self, reserve_pct: ReservePct) -> Self {
        self.reserve_pct = Box::new(move || Ok(reserve_pct()));
        self
    }

    /// One upstream request for `read`'s identity; its rate-limit headers
    /// feed the floor.
    fn fetch_upstream(
        &self,
        read: &BrokerRead<'_>,
        request: &UpstreamRequest<'_>,
        flight: &Flight,
        stage: Stage,
    ) -> Result<Response, ReadError> {
        flight.stage(stage)?;
        let response = self.upstream.fetch_tracked(request, &|process| {
            flight.stage(stage.with_process(process)).is_ok()
        });
        flight.stage(Stage::Budget)?;
        let response = response.map_err(ReadError::Failed)?;
        self.budget
            .observe(&read.identity(), &response)
            .map_err(ReadError::Synchronization)?;
        Ok(response)
    }

    /// The window that defers `read`'s refresh, if it is below the floor
    /// and nobody is waiting at a terminal.
    fn deferral(&self, read: &BrokerRead<'_>) -> Result<Option<Window>, ReadError> {
        if read.interactive {
            return Ok(None);
        }
        let reserve = (self.reserve_pct)().map_err(ReadError::Synchronization)?;
        self.budget
            .deferred(&read.identity(), reserve, (self.clock)())
            .map_err(ReadError::Synchronization)
    }

    fn store(&self) -> Result<Arc<Store>, ReadError> {
        let mut slot = self
            .store
            .lock_for(Deadline::after(STORE_OPEN_BUDGET), STORE_OPEN_BUDGET)
            .map_err(ReadError::Synchronization)?;
        if let Some(store) = slot.as_ref() {
            return Ok(Arc::clone(store));
        }
        let store = Arc::new(Store::open(&self.store_path).map_err(ReadError::Failed)?);
        *slot = Some(Arc::clone(&store));
        Ok(store)
    }

    pub fn ledger(&self) -> Result<Vec<LedgerEntry>, String> {
        self.store()
            .map_err(|e| format!("{e:?}"))
            .and_then(|s| s.ledger())
    }

    /// Mark every cached read stale. In-flight
    /// fetches are detached, so a read issued after the write never joins
    /// a fetch that began before it.
    pub fn invalidate(&self) -> Result<(), String> {
        let store = self.store().map_err(|e| format!("{e:?}"))?;
        store.invalidate((self.clock)())?;
        self.detach_flights();
        Ok(())
    }

    /// Mark stale only the reads that carry one of `tags`
    /// ([`scope::key_tags`]).
    pub fn invalidate_tags(&self, tags: &[String]) -> Result<(), String> {
        let store = self.store().map_err(|e| format!("{e:?}"))?;
        store.invalidate_tags(tags, (self.clock)())?;
        self.detach_flights();
        Ok(())
    }

    fn detach_flights(&self) {
        self.flights.detach();
    }

    /// The cached body for `key` if no write since its fetch could have
    /// changed it, and it is within its TTL (unless `fresh`).
    fn fresh_hit(&self, store: &Store, key: &str, endpoint: &str, fresh: bool) -> Option<Response> {
        let (meta, body) = store.get(key).ok()??;
        let stale_after = store
            .stale_after(&scope::key_tags(endpoint))
            .unwrap_or(u64::MAX);
        if meta.fetched_at_ms <= stale_after {
            return None;
        }
        let now = (self.clock)();
        let within_ttl = !fresh && now.saturating_sub(meta.fetched_at_ms) < ttl_ms(endpoint);
        within_ttl.then(|| Response {
            status: meta.status,
            headers: meta.headers,
            body: Arc::new(body),
        })
    }

    pub fn read(&self, read: &BrokerRead<'_>) -> Result<Response, ReadError> {
        self.read_marked(read).0
    }

    /// [`Self::read`], plus the stale mark of a copy served below the
    /// rate-limit floor.
    pub fn read_marked(
        &self,
        read: &BrokerRead<'_>,
    ) -> (Result<Response, ReadError>, Option<Stale>) {
        let served = self.read_inner(read);
        // A timed-out joiner must bypass the same writer the leader could
        // be stalled on. The response needs no store write access to fall back.
        let skip = matches!(served.result, Err(ReadError::TimedOut))
            || (read.quiet && served.outcome == Outcome::Cache);
        if !skip {
            self.record_read(read, &served);
        }
        (served.result, served.stale)
    }

    fn record_read(&self, read: &BrokerRead<'_>, served: &Served) {
        if let Ok(store) = self.store() {
            let _ = store.append_ledger(&LedgerEntry {
                ts_ms: (self.clock)(),
                session_id: read.session_id.map(str::to_string),
                key: read.label(),
                outcome: served.outcome.into(),
                upstream_requests: served.upstream_requests,
                rate_remaining: served.rate,
                changed: served.changed,
                removed: served.removed,
            });
        }
    }

    fn read_inner(&self, read: &BrokerRead<'_>) -> Served {
        let mut spent = 0;
        if let Some(plan) = collection::plan(read.endpoint) {
            match self.read_collection(read, &plan) {
                merged::Merged::Served(served) => return served,
                merged::Merged::Fallback(requests) => spent = requests,
            }
        }
        let mut served = self.read_object(read);
        served.upstream_requests += spent;
        served
    }

    /// The phase-1 path: one object keyed by its exact URL.
    fn read_object(&self, read: &BrokerRead<'_>) -> Served {
        let key = read.key();
        let flight = loop {
            match self.flights.join(&key, || read.diagnostic_label()) {
                Ok(flight) => break flight,
                Err(joiner) => {
                    let served = joiner.wait(self.flight_wait);
                    if read.can_join(served.outcome) {
                        return served.joined();
                    }
                }
            }
        };
        let landing = Landing::new(self, &flight);
        let served = match self.store() {
            Ok(store) => self.fetch(&store, &key, read, &flight),
            Err(error) => Served::failed(error, 0, None),
        };
        landing.finish(served)
    }

    /// The leader checks the store and budget before refreshing an object.
    fn fetch(&self, store: &Store, key: &str, read: &BrokerRead<'_>, flight: &Flight) -> Served {
        if let Err(error) = flight.stage(Stage::StoreGet) {
            return Served::failed(error, 0, None);
        }
        if let Some(hit) = self.fresh_hit(store, key, read.endpoint, read.fresh) {
            return Served::cache(hit);
        }
        if let Err(error) = flight.stage(Stage::Budget) {
            return Served::failed(error, 0, None);
        }
        let deferral = match self.deferral(read) {
            Ok(deferral) => deferral,
            Err(error) => return Served::failed(error, 0, None),
        };
        if let Some(window) = deferral {
            // Below the floor: the stored copy, marked stale, or the real
            // `gh`. Never a fetch, never an invented body.
            if let Err(error) = flight.stage(Stage::StoreGet) {
                return Served::failed(error, 0, None);
            }
            return match store.get(key).ok().flatten() {
                Some((meta, body)) => Served::deferred(
                    Response {
                        status: meta.status,
                        headers: meta.headers,
                        body: Arc::new(body),
                    },
                    meta.fetched_at_ms,
                    window,
                ),
                None => Served::failed(ReadError::Deferred, 0, None),
            };
        }
        if let Err(error) = flight.stage(Stage::StoreGet) {
            return Served::failed(error, 0, None);
        }
        let cached = store.get(key).ok().flatten();
        let started = (self.clock)();
        let request = UpstreamRequest {
            gh: read.gh,
            endpoint: read.endpoint,
            hostname: read.hostname,
            env: read.env,
            if_none_match: cached.as_ref().and_then(|(m, _)| m.etag.as_deref()),
            if_modified_since: cached
                .as_ref()
                .filter(|(m, _)| m.etag.is_none())
                .and_then(|(m, _)| m.last_modified.as_deref()),
        };
        let response = match self.fetch_upstream(
            read,
            &request,
            flight,
            Stage::FetchUpstream { process: None },
        ) {
            Ok(response) => response,
            Err(error) => return Served::failed(error, 1, None),
        };
        let rate = response
            .header("x-ratelimit-remaining")
            .and_then(|v| v.parse().ok());
        if response.status == 304 {
            let Some((mut meta, body)) = cached else {
                return Served::failed(ReadError::Passthrough(304), 1, rate);
            };
            meta.fetched_at_ms = started;
            if let Some(etag) = response.header("etag") {
                meta.etag = Some(etag.to_string());
            }
            if let Err(error) = flight.stage(Stage::StorePut) {
                return Served::failed(error, 1, rate);
            }
            let _ = store.put_if(key, &meta, None, || flight.stage(Stage::StorePut).is_ok());
            let served = Response {
                status: meta.status,
                headers: meta.headers,
                body: Arc::new(body),
            };
            return Served::new(Ok(served), Outcome::NotModified, 1, rate);
        }
        if !(200..300).contains(&response.status) {
            return Served::failed(ReadError::Passthrough(response.status), 1, rate);
        }
        if response.status == 200 && response.body.len() <= MAX_CACHED_BODY {
            let meta = ObjectMeta {
                label: read.label(),
                status: response.status,
                headers: response.headers.clone(),
                etag: response.header("etag").map(str::to_string),
                last_modified: response.header("last-modified").map(str::to_string),
                fetched_at_ms: started,
            };
            if let Err(error) = flight.stage(Stage::StorePut) {
                return Served::failed(error, 1, rate);
            }
            let _ = store.put_if(key, &meta, Some(&response.body), || {
                flight.stage(Stage::StorePut).is_ok()
            });
        }
        Served::new(Ok(response), Outcome::Full, 1, rate)
    }

    /// The daemon's `/gh/read` handler body: JSON in, `(status, JSON)` out.
    /// 200 carries a [`ReadReply`]. The shim falls back to the real `gh`
    /// on errors, including 504 for a flight timeout.
    pub fn handle_http(&self, body: &[u8], self_exe: &Path, home: Option<&Path>) -> (u16, Vec<u8>) {
        let request: ReadRequest = match serde_json::from_slice(body) {
            Ok(request) => request,
            Err(error) => return (400, error_json(&format!("invalid request: {error}"))),
        };
        let gh = PathBuf::from(&request.gh);
        let endpoints = [request.endpoint.as_str()];
        let caller = Caller {
            gh: &gh,
            hostname: request.hostname.as_deref(),
            env: &request.env,
        };
        if let Err(message) = caller.validate(&endpoints, self_exe, home) {
            return (400, error_json(message));
        }
        let read = BrokerRead {
            gh: &gh,
            endpoint: &request.endpoint,
            hostname: request.hostname.as_deref(),
            env: &request.env,
            session_id: request.session_id.as_deref(),
            fresh: request.fresh,
            interactive: request.interactive,
            quiet: false,
        };
        match self.read_marked(&read) {
            (Ok(response), stale) => {
                let reply = ReadReply {
                    status: response.status,
                    headers: response.headers,
                    body_b64: base64::engine::general_purpose::STANDARD.encode(&*response.body),
                    outcome: super::ReplyOutcome::Ok,
                    stale: stale.map(|stale| super::StaleNote {
                        age_ms: (self.clock)().saturating_sub(stale.fetched_at_ms),
                        remaining: stale.remaining,
                        limit: stale.limit,
                        reset_s: stale.reset_s,
                    }),
                };
                match serde_json::to_vec(&reply) {
                    Ok(bytes) => (200, bytes),
                    Err(error) => (502, error_json(&error.to_string())),
                }
            }
            (Err(ReadError::Passthrough(status)), _) => {
                (409, error_json(&format!("upstream status {status}")))
            }
            (Err(ReadError::Deferred), _) => (
                409,
                error_json("deferred below the rate-limit floor; nothing stored"),
            ),
            (Err(ReadError::TimedOut), _) => (504, error_json("gh broker flight timed out")),
            (Err(ReadError::Synchronization(error)), _) => (503, error_json(&error.to_string())),
            (Err(ReadError::Unmergeable), _) => (502, error_json("collection cannot be merged")),
            (Err(ReadError::Failed(error)), _) => (502, error_json(&error)),
        }
    }
}

/// Who a route request reads as: the `gh` it runs and the identity it
/// forwards.
struct Caller<'a> {
    gh: &'a Path,
    hostname: Option<&'a str>,
    env: &'a [(String, String)],
}

impl Caller<'_> {
    /// The checks every route applies before running anything: the target
    /// is a real `gh`, the host and env keys are the forwarded ones, and
    /// each endpoint is a brokerable REST read. The shim already classified
    /// the read; the daemon re-checks so a route can only ever run
    /// `gh api -i <REST path>`.
    fn validate(
        &self,
        endpoints: &[&str],
        self_exe: &Path,
        home: Option<&Path>,
    ) -> Result<(), &'static str> {
        let dirs = crate::shim_registry::shim_dirs(self_exe, None, home);
        let named_gh = crate::shim_registry::invoked_name(self.gh.as_os_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("gh"));
        if !named_gh || !crate::shim_registry::valid_target(self.gh, self_exe, &dirs) {
            return Err("gh target is not a real gh executable");
        }
        let hostname_ok = self
            .hostname
            .is_none_or(|h| super::classify::valid_hostname(h).is_some());
        let env_ok = self
            .env
            .iter()
            .all(|(key, _)| super::FORWARDED_ENV.contains(&key.as_str()));
        let endpoints_ok = endpoints
            .iter()
            .all(|endpoint| super::classify::brokerable_endpoint(endpoint));
        if !endpoints_ok || !hostname_ok || !env_ok {
            return Err("not a brokerable gh api read");
        }
        Ok(())
    }
}

/// Shim -> daemon `/gh/invalidate` body. No (or invalid) `tags` means
/// every read, the phase-1 behavior an older shim still asks for.
#[derive(serde::Deserialize)]
struct InvalidateRequest {
    #[serde(default)]
    tags: Option<Vec<String>>,
}

impl GhBroker {
    /// The daemon's `/gh/invalidate` handler body.
    pub fn handle_invalidate(&self, body: &[u8]) -> (u16, Vec<u8>) {
        let tags = serde_json::from_slice::<InvalidateRequest>(body)
            .ok()
            .and_then(|request| request.tags)
            .filter(|tags| {
                !tags.is_empty()
                    && tags.len() <= scope::MAX_TAGS
                    && tags.iter().all(|tag| scope::valid_tag(tag))
            });
        let result = match tags {
            Some(tags) => self.invalidate_tags(&tags),
            None => self.invalidate(),
        };
        match result {
            Ok(()) => (200, b"{}".to_vec()),
            Err(error) => (500, error_json(&error)),
        }
    }
}

impl GhBroker {
    /// The daemon's `/gh/ledger` handler body: the newest
    /// [`super::LEDGER_ROWS`] rows, oldest first.
    pub fn handle_ledger(&self) -> (u16, Vec<u8>) {
        let rows = self
            .store()
            .map_err(|e| format!("{e:?}"))
            .and_then(|store| store.ledger_tail(super::LEDGER_ROWS));
        match rows.and_then(|rows| serde_json::to_vec(&rows).map_err(|e| e.to_string())) {
            Ok(bytes) => (200, bytes),
            Err(error) => (500, error_json(&error)),
        }
    }
}

fn error_json(message: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({ "error": message })).unwrap_or_default()
}

/// Lands the leader's flight exactly once, even if the fetch panics: waiters
/// are released and the key is free for the next read.
struct Landing<'a> {
    broker: &'a GhBroker,
    flight: Option<&'a Arc<Flight>>,
}

impl<'a> Landing<'a> {
    fn new(broker: &'a GhBroker, flight: &'a Arc<Flight>) -> Self {
        Self {
            broker,
            flight: Some(flight),
        }
    }

    fn finish(mut self, served: Served) -> Served {
        self.broker
            .flights
            .complete(self.flight.take().unwrap(), served)
    }
}

impl Drop for Landing<'_> {
    fn drop(&mut self) {
        if let Some(flight) = self.flight {
            self.broker.flights.complete(
                flight,
                Served::failed(ReadError::Failed("broker fetch aborted".into()), 0, None),
            );
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod phase2_tests;
