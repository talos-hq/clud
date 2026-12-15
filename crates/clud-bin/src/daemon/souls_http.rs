//! Bearer-authenticated daemon HTTP soul cache routes:
//! - `GET /v1/souls/resolve?cwd=<path>`
//! - `GET /v1/souls/content/<key>/<relpath>`
//! - `POST /v1/souls/refresh` (single-flight, non-blocking off `run_dashboard_loop`)
//!
//! Security: `/v1/souls/refresh` ONLY refreshes keys already persisted in
//! `~/.clud/souls.json` (plus opt-in GitHub `<org>/.github` when
//! `auto_discover_github_org == true`) — never arbitrary caller-supplied URLs.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use serde::Deserialize;
use tiny_http::{Header, Method, Request, Response};

use crate::soul::{cache, config, remote_org, SoulBinding, SoulKind};

use crate::sync::{wait_until, Condvar, Deadline, Mutex, WaitError};

use super::http::http_response::{read_body, respond_json};
use super::http::HandlerSlot;

const MAX_CONCURRENT_WAITERS: usize = 4;
const SINGLE_FLIGHT_WAIT_TIMEOUT: Duration = Duration::from_secs(20);

// Slot bookkeeping touches only the refresh keys; the refresh runs outside it.
const REFRESH_STATE_BUDGET: Duration = Duration::from_secs(1);
static REFRESH_WAITERS: AtomicUsize = AtomicUsize::new(0);

type ActiveRefreshes = Mutex<HashMap<String, Weak<()>>>;

fn in_flight() -> &'static (ActiveRefreshes, Condvar) {
    static STATE: OnceLock<(ActiveRefreshes, Condvar)> = OnceLock::new();
    STATE.get_or_init(|| (Mutex::default(), Condvar::new()))
}

struct InFlightGuard {
    key: String,
    lease: Option<Arc<()>>,
}

impl InFlightGuard {
    fn try_acquire(key: String) -> Result<Option<Self>, WaitError> {
        let (lock, _) = in_flight();
        let mut active =
            lock.lock_for(Deadline::after(REFRESH_STATE_BUDGET), REFRESH_STATE_BUDGET)?;
        if active
            .get(&key)
            .is_some_and(|lease| lease.strong_count() != 0)
        {
            return Ok(None);
        }
        Ok(Some(Self::register(&mut active, key)))
    }

    fn acquire_blocking(key: String, timeout: Duration) -> Result<Self, WaitError> {
        let (lock, cv) = in_flight();
        let deadline = Deadline::after(timeout);
        let mut active = lock.lock_for(deadline, REFRESH_STATE_BUDGET)?;
        while active
            .get(&key)
            .is_some_and(|lease| lease.strong_count() != 0)
        {
            active = wait_until(cv, active, deadline)?;
        }
        Ok(Self::register(&mut active, key))
    }

    fn register(active: &mut HashMap<String, Weak<()>>, key: String) -> Self {
        let lease = Arc::new(());
        active.insert(key.clone(), Arc::downgrade(&lease));
        Self {
            key,
            lease: Some(lease),
        }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let (lock, cv) = in_flight();
        drop(self.lease.take());
        match lock.lock_for(Deadline::after(REFRESH_STATE_BUDGET), REFRESH_STATE_BUDGET) {
            Ok(mut active) => {
                if active
                    .get(&self.key)
                    .is_some_and(|lease| lease.strong_count() == 0)
                {
                    active.remove(&self.key);
                }
            }
            Err(error) => eprintln!("[clud] removing soul refresh slot: {error}"),
        }
        cv.notify_all();
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RefreshDto {
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    org: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    force: bool,
}

/// Route `/v1/souls/*`; returns `Some(request)` when the path is not ours.
pub(super) fn handle(request: Request, method: &Method, path: &str, url: &str) -> Option<Request> {
    if path == "/v1/souls/resolve" {
        handle_resolve(request, method, url);
        return None;
    }
    if let Some(tail) = path.strip_prefix("/v1/souls/content/") {
        handle_content(request, method, tail);
        return None;
    }
    if path == "/v1/souls/refresh" {
        handle_refresh(request, method, url);
        return None;
    }
    Some(request)
}

fn error(request: Request, status: u16, code: &str, message: &str) {
    let body = serde_json::json!({ "code": code, "message": message });
    respond_json(request, status, body.to_string().as_bytes());
}

fn query_value<'a>(url: &'a str, name: &str) -> Option<&'a str> {
    url.split_once('?')?.1.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (key == name).then_some(value)
    })
}

fn percent_decode(raw: &str, plus_as_space: bool) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                match std::str::from_utf8(&bytes[i + 1..i + 3])
                    .ok()
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                {
                    Some(byte) => {
                        out.push(byte);
                        i += 3;
                        continue;
                    }
                    None => out.push(b'%'),
                }
            }
            b'+' if plus_as_space => out.push(b' '),
            byte => out.push(byte),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn handle_resolve(request: Request, method: &Method, url: &str) {
    if !matches!(method, Method::Get) {
        error(request, 405, "method_not_allowed", "use GET");
        return;
    }
    let Some(home) = crate::home::user_home() else {
        error(request, 500, "no_home", "user home directory unavailable");
        return;
    };
    let cwd = query_value(url, "cwd")
        .map(|raw| percent_decode(raw, true))
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
        });

    let cfg = config::load_config(&home).unwrap_or_default();
    let bundle = crate::soul::resolve_with_config(&home, &cwd, &cfg);
    let detected_org = remote_org::detect_repo_org(&cwd).map(|o| o.org);

    // Kick off non-blocking SWR background refresh when stale.
    if bundle.as_ref().is_some_and(|b| b.has_stale_layer()) {
        let targets = refresh_targets_for_cwd(&home, &cfg, &cwd);
        for (binding, auto_org) in targets {
            spawn_single_flight_refresh(home.clone(), binding, false, auto_org);
        }
    }

    let souls: Vec<serde_json::Value> = bundle
        .as_ref()
        .map(|b| {
            b.layers
                .iter()
                .map(|layer| {
                    let key = &layer.soul.key;
                    let content_url = format!("/v1/souls/content/{key}/{}", layer.soul.soul_relpath);
                    let skills: Vec<serde_json::Value> = layer
                        .soul
                        .skills
                        .iter()
                        .map(|s| {
                            serde_json::json!({
                                "slug": s.slug,
                                "name": s.name,
                                "description": s.description,
                                "path": crate::path_norm::strip_verbatim(&s.dir.join("SKILL.md")).to_string_lossy(),
                                "content_url": format!("/v1/souls/content/{key}/{}", s.skill_relpath),
                            })
                        })
                        .collect();
                    serde_json::json!({
                        "scope": layer.org.as_deref().map_or("default".to_string(), |o| format!("org:{o}")),
                        "org": layer.org,
                        "key": key,
                        "name": layer.soul.name,
                        "source": layer.soul.source,
                        "kind": layer.soul.kind,
                        "soul_path": crate::path_norm::strip_verbatim(&layer.soul.soul_path).to_string_lossy(),
                        "content_url": content_url,
                        "fetched_at_unix": layer.soul.fetched_at_unix,
                        "stale": layer.soul.stale,
                        "skills": skills,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let payload = serde_json::json!({
        "cwd": crate::path_norm::strip_verbatim(&cwd).to_string_lossy(),
        "detected_org": detected_org,
        "souls": souls,
        "directive": bundle.as_ref().map(crate::soul::ActiveSoulBundle::directive),
    });
    respond_json(request, 200, payload.to_string().as_bytes());
}

fn handle_content(request: Request, method: &Method, tail: &str) {
    if !matches!(method, Method::Get) {
        error(request, 405, "method_not_allowed", "use GET");
        return;
    }
    let Some((raw_key, raw_rel)) = tail.split_once('/') else {
        error(
            request,
            400,
            "invalid_request",
            "expected /v1/souls/content/<key>/<relpath>",
        );
        return;
    };
    let Some(home) = crate::home::user_home() else {
        error(request, 500, "no_home", "user home directory unavailable");
        return;
    };
    // Single percent-decode on path segment (keeping literal `+` per RFC 3986).
    let decoded_rel = percent_decode(raw_rel, false);
    match cache::read_cached_content(&home, raw_key, &decoded_rel) {
        Ok(bytes) => {
            let mut response = Response::from_data(bytes).with_status_code(200);
            if let Ok(h) =
                Header::from_bytes(&b"Content-Type"[..], &b"text/markdown; charset=utf-8"[..])
            {
                response.add_header(h);
            }
            if let Ok(h) = Header::from_bytes(&b"X-Content-Type-Options"[..], &b"nosniff"[..]) {
                response.add_header(h);
            }
            let _ = request.respond(response);
        }
        Err(
            reason @ ("invalid cache key" | "invalid relative path" | "path escapes cache root"),
        ) => {
            error(request, 400, "invalid_request", reason);
        }
        Err(reason) => error(request, 404, "not_found", reason),
    }
}

fn handle_refresh(mut request: Request, method: &Method, url: &str) {
    if !matches!(method, Method::Post) {
        error(request, 405, "method_not_allowed", "use POST");
        return;
    }
    let Some(home) = crate::home::user_home() else {
        error(request, 500, "no_home", "user home directory unavailable");
        return;
    };
    let dto = match parse_refresh_body(&mut request) {
        Ok(dto) => dto,
        Err(reason) => {
            error(request, 400, "invalid_request", &reason);
            return;
        }
    };
    let cfg = config::load_config(&home).unwrap_or_default();
    let targets = resolve_refresh_targets(&home, &cfg, &dto);
    if targets.is_empty() {
        error(
            request,
            404,
            "not_found",
            "no configured soul matches refresh request",
        );
        return;
    }
    let wait = matches!(
        query_value(url, "wait")
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("1" | "true" | "yes")
    );
    if !wait {
        let mut scheduled = Vec::new();
        for (binding, auto_org) in targets {
            let key = config::source_key(&binding.source);
            let started = spawn_single_flight_refresh(home.clone(), binding, dto.force, auto_org);
            scheduled.push(serde_json::json!({ "key": key, "started": started }));
        }
        let body = serde_json::json!({ "status": "accepted", "scheduled": scheduled });
        respond_json(request, 202, body.to_string().as_bytes());
        return;
    }

    // Move blocking `?wait=true` work off `run_dashboard_loop`'s single thread.
    let Some(waiter_slot) = HandlerSlot::try_acquire(&REFRESH_WAITERS, MAX_CONCURRENT_WAITERS)
    else {
        error(
            request,
            429,
            "too_many_requests",
            "too many concurrent soul refreshes",
        );
        return;
    };
    let force = dto.force;
    let _ = std::thread::Builder::new()
        .name("clud-soul-refresh-wait".to_string())
        .spawn(move || {
            let _slot = waiter_slot;
            let results = run_refresh_wait_batch(&home, targets, force);
            let body = serde_json::json!({ "status": "ok", "results": results });
            respond_json(request, 200, body.to_string().as_bytes());
        });
}

fn parse_refresh_body(request: &mut Request) -> Result<RefreshDto, String> {
    let bytes = read_body(request).map_err(|err| format!("failed to read request body: {err}"))?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(RefreshDto::default());
    }
    serde_json::from_slice::<RefreshDto>(&bytes)
        .map_err(|err| format!("invalid refresh payload: {err}"))
}

fn run_refresh_wait_batch(
    home: &Path,
    targets: Vec<(SoulBinding, bool)>,
    force: bool,
) -> Vec<serde_json::Value> {
    let mut results = Vec::new();
    for (binding, auto_org) in targets {
        let key = config::source_key(&binding.source);
        let Ok(_flight) = InFlightGuard::acquire_blocking(key.clone(), SINGLE_FLIGHT_WAIT_TIMEOUT)
        else {
            results.push(serde_json::json!({
                "key": key,
                "ok": false,
                "error": "timed out waiting for in-flight refresh",
            }));
            continue;
        };
        match run_refresh_once(home, &binding, force, auto_org) {
            Ok(path) => {
                results.push(serde_json::json!({ "key": key, "ok": true, "soul_path": path }));
            }
            Err(err) => {
                results.push(serde_json::json!({ "key": key, "ok": false, "error": err }));
            }
        }
    }
    results
}

fn resolve_refresh_targets(
    home: &Path,
    cfg: &config::SoulsConfig,
    dto: &RefreshDto,
) -> Vec<(SoulBinding, bool)> {
    if let Some(key) = &dto.key {
        let mut found = Vec::new();
        if let Some(def) = &cfg.default {
            if config::source_key(&def.source) == *key {
                found.push((def.clone(), false));
            }
        }
        for binding in cfg.orgs.values() {
            if config::source_key(&binding.source) == *key {
                found.push((binding.clone(), false));
            }
        }
        return found;
    }
    if let Some(raw_org) = &dto.org {
        if let Ok(org) = remote_org::validate_org_slug(raw_org) {
            if let Some(binding) = cfg.orgs.get(&org) {
                return vec![(binding.clone(), false)];
            }
            if config::auto_org_effective(cfg) {
                if let Ok(src) = config::github_org_default_source(&org) {
                    return vec![(
                        SoulBinding {
                            source: src,
                            kind: SoulKind::Git,
                            git_ref: None,
                            updated_at: 0,
                        },
                        true,
                    )];
                }
            }
        }
        return Vec::new();
    }
    if let Some(raw_cwd) = &dto.cwd {
        return refresh_targets_for_cwd(home, cfg, Path::new(raw_cwd));
    }
    let mut all = Vec::new();
    if let Some(def) = &cfg.default {
        all.push((def.clone(), false));
    }
    for binding in cfg.orgs.values() {
        all.push((binding.clone(), false));
    }
    all
}

fn refresh_targets_for_cwd(
    home: &Path,
    cfg: &config::SoulsConfig,
    cwd: &Path,
) -> Vec<(SoulBinding, bool)> {
    let mut targets = Vec::new();
    if let Some(def) = &cfg.default {
        if matches!(def.kind, SoulKind::Git | SoulKind::HttpFile) {
            targets.push((def.clone(), false));
        }
    }
    if let Some(repo_org) = remote_org::detect_repo_org(cwd) {
        if let Some(binding) = cfg.orgs.get(&repo_org.org) {
            if matches!(binding.kind, SoulKind::Git | SoulKind::HttpFile) {
                targets.push((binding.clone(), false));
            }
        } else if config::auto_org_effective(cfg) && repo_org.is_github() {
            if let Ok(src) = config::github_org_default_source(&repo_org.org) {
                if !cache::is_negatively_cached(home, &src) {
                    targets.push((
                        SoulBinding {
                            source: src,
                            kind: SoulKind::Git,
                            git_ref: None,
                            updated_at: 0,
                        },
                        true,
                    ));
                }
            }
        }
    }
    targets
}

fn spawn_single_flight_refresh(
    home: std::path::PathBuf,
    binding: SoulBinding,
    force: bool,
    auto_org: bool,
) -> bool {
    let key = config::source_key(&binding.source);
    let flight_guard = match InFlightGuard::try_acquire(key) {
        Ok(Some(guard)) => guard,
        Ok(None) => return false,
        Err(error) => {
            eprintln!("[clud] taking soul refresh slot: {error}");
            return false;
        }
    };
    std::thread::Builder::new()
        .name("clud-soul-bg-refresh".to_string())
        .spawn(move || {
            let _guard = flight_guard;
            let _ = run_refresh_once(&home, &binding, force, auto_org);
        })
        .is_ok()
}

fn run_refresh_once(
    home: &Path,
    binding: &SoulBinding,
    force: bool,
    auto_org: bool,
) -> Result<String, String> {
    match cache::fetch_and_cache(home, binding, force) {
        Ok(mat) => Ok(crate::path_norm::strip_verbatim(&mat.soul_path)
            .to_string_lossy()
            .into_owned()),
        Err(err) => {
            if auto_org {
                cache::record_negative_cache(home, &binding.source);
            }
            Err(err)
        }
    }
}
