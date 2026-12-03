//! Fast, bounded zero-config GitHub org `.github/SOUL.md` auto-discovery.
//!
//! Stage 1 probes `{raw_base}/{org}/.github/HEAD/SOUL.md` with tight timeouts:
//! - 404 writes a 6-hour negative cache without spawning `git`.
//! - Transient errors (timeout, network error, 5xx, 429) return `None` without
//!   poisoning the negative cache.
//! - 200 validates non-HTML UTF-8 markdown (`<= MAX_SOUL_FILE_BYTES`), then
//!   attempts a short-budget shallow `git clone` (Stage 2) so org `soul.json`
//!   and `skills/` load on launch #1, falling back immediately to the raw bytes.

use std::io::Read;
use std::path::Path;
use std::time::Duration;

use crate::http_client::{AgentBuilder, Error as HttpError};

use super::cache::{
    self, commit_raw_soul_bytes, fetch_git_soul_with_timeout, looks_like_html_body,
    MaterializedSoul, MAX_SOUL_FILE_BYTES,
};
use super::config::{self, SoulBinding, SoulKind};

const RAW_CONNECT_TIMEOUT: Duration = Duration::from_millis(800);
const RAW_TOTAL_TIMEOUT: Duration = Duration::from_millis(1500);
const GIT_UPGRADE_TIMEOUT: Duration = Duration::from_secs(4);

enum RawProbe {
    Found {
        bytes: Vec<u8>,
        etag: Option<String>,
    },
    NotFound,
    Transient,
}

/// Probe and cache `https://github.com/<org>/.github` on cold launch.
pub fn probe_and_cache_github_org(home: &Path, org: &str) -> Option<MaterializedSoul> {
    let raw_url = config::github_raw_soul_url(org).ok()?;
    let git_source = config::github_git_fetch_source(org).ok()?;
    probe_and_cache_github_org_from(home, org, &raw_url, git_source.as_deref())
}

/// Deterministic seam for unit tests using loopback HTTP servers.
pub fn probe_and_cache_github_org_from(
    home: &Path,
    org: &str,
    raw_url: &str,
    git_source: Option<&str>,
) -> Option<MaterializedSoul> {
    let canonical_src = config::github_org_default_source(org).ok()?;
    if !cache::needs_auto_org_probe(home, &canonical_src) {
        return None;
    }

    let (bytes, etag) = match fetch_raw_soul(raw_url) {
        RawProbe::Found { bytes, etag } => (bytes, etag),
        RawProbe::NotFound => {
            cache::record_negative_cache(home, &canonical_src);
            return None;
        }
        RawProbe::Transient => return None,
    };

    let canonical_binding = SoulBinding {
        source: canonical_src,
        kind: SoulKind::Git,
        git_ref: None,
        updated_at: 0,
    };

    if let Some(clone_url) = git_source {
        if let Ok(mat) =
            fetch_git_soul_with_timeout(home, &canonical_binding, clone_url, GIT_UPGRADE_TIMEOUT)
        {
            return Some(mat);
        }
    }

    commit_raw_soul_bytes(home, &canonical_binding, &bytes, etag).ok()
}

fn fetch_raw_soul(raw_url: &str) -> RawProbe {
    let agent = AgentBuilder::new()
        .timeout_connect(RAW_CONNECT_TIMEOUT)
        .timeout(RAW_TOTAL_TIMEOUT)
        .redirects(3)
        .build();
    let response = match agent.get(raw_url).call() {
        Ok(resp) if resp.status() == 200 => resp,
        Ok(resp) if resp.status() == 404 => return RawProbe::NotFound,
        Ok(_) => return RawProbe::Transient,
        Err(HttpError::Status(404, _)) => return RawProbe::NotFound,
        Err(_) => return RawProbe::Transient,
    };
    let content_type = response
        .header("content-type")
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.contains("text/html") {
        return RawProbe::NotFound;
    }
    let etag = response.header("etag").map(str::to_string);
    let mut bytes = Vec::new();
    if response
        .into_reader()
        .take(MAX_SOUL_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return RawProbe::Transient;
    }
    if bytes.is_empty() || (bytes.len() as u64) > MAX_SOUL_FILE_BYTES {
        return RawProbe::NotFound;
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return RawProbe::NotFound;
    };
    if looks_like_html_body(text) {
        return RawProbe::NotFound;
    }
    RawProbe::Found { bytes, etag }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tiny_http::{Header, Response, Server};

    fn spawn_server<F>(handler: F) -> (String, Arc<AtomicUsize>, std::thread::JoinHandle<()>)
    where
        F: Fn(&str) -> (u16, &'static str, Vec<u8>) + Send + 'static,
    {
        let server = Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let handle = std::thread::spawn(move || {
            while let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(500)) {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let (status, ct, body) = handler(req.url());
                let mut resp = Response::from_data(body).with_status_code(status);
                if let Ok(h) = Header::from_bytes(&b"Content-Type"[..], ct.as_bytes()) {
                    resp.add_header(h);
                }
                let _ = req.respond(resp);
            }
        });
        (format!("http://127.0.0.1:{port}"), hits, handle)
    }

    #[test]
    fn probe_fetches_and_caches_soul_on_200() {
        let tmp = TemporaryDirectory::new().unwrap();
        let (base, hits, handle) = spawn_server(|path| {
            if path == "/talos-hq/.github/HEAD/SOUL.md" {
                (
                    200,
                    "text/markdown; charset=utf-8",
                    b"# Talos Org Soul\nSpawn advisor subagent.\n".to_vec(),
                )
            } else {
                (404, "text/plain", b"not found".to_vec())
            }
        });
        let raw_url = format!("{base}/talos-hq/.github/HEAD/SOUL.md");
        let mat = probe_and_cache_github_org_from(tmp.path(), "talos-hq", &raw_url, None)
            .expect("200 should cache soul");
        assert_eq!(mat.source, "https://github.com/talos-hq/.github");
        let content = std::fs::read_to_string(&mat.soul_path).unwrap();
        assert!(content.contains("Spawn advisor subagent."));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Second probe sees valid cache and makes zero HTTP calls.
        assert!(probe_and_cache_github_org_from(tmp.path(), "talos-hq", &raw_url, None).is_none());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        drop(handle);
    }

    #[test]
    fn probe_404_writes_negative_cache_and_skips_second_request() {
        let tmp = TemporaryDirectory::new().unwrap();
        let (base, hits, handle) =
            spawn_server(|_| (404, "text/plain; charset=utf-8", b"Not Found".to_vec()));
        let raw_url = format!("{base}/missing-org/.github/HEAD/SOUL.md");
        assert!(
            probe_and_cache_github_org_from(tmp.path(), "missing-org", &raw_url, None).is_none()
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(cache::is_negatively_cached(
            tmp.path(),
            "https://github.com/missing-org/.github"
        ));

        // Second call suppressed by negative cache.
        assert!(
            probe_and_cache_github_org_from(tmp.path(), "missing-org", &raw_url, None).is_none()
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        drop(handle);
    }

    #[test]
    fn probe_rejects_html_and_5xx_does_not_negative_cache() {
        let tmp = TemporaryDirectory::new().unwrap();
        let (base, _hits, handle) = spawn_server(|path| {
            if path.contains("html-org") {
                (
                    200,
                    "text/plain",
                    b"<!doctype html><html><body>nope</body></html>".to_vec(),
                )
            } else {
                (503, "text/plain", b"service unavailable".to_vec())
            }
        });
        let html_url = format!("{base}/html-org/.github/HEAD/SOUL.md");
        assert!(probe_and_cache_github_org_from(tmp.path(), "html-org", &html_url, None).is_none());
        assert!(cache::is_negatively_cached(
            tmp.path(),
            "https://github.com/html-org/.github"
        ));

        let err_url = format!("{base}/flaky-org/.github/HEAD/SOUL.md");
        assert!(probe_and_cache_github_org_from(tmp.path(), "flaky-org", &err_url, None).is_none());
        assert!(
            !cache::is_negatively_cached(tmp.path(), "https://github.com/flaky-org/.github"),
            "transient 5xx must not poison negative cache"
        );
        drop(handle);
    }
}
