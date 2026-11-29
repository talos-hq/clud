//! Blocking HTTP client over kernal-api's `http` facade (`http-client-rustls`).
//!
//! The surface mirrors the subset of `ureq` 2 that clud's call sites used, so
//! porting a site is a path change, and keeps ureq's semantics:
//!
//! - 4xx/5xx responses come back as [`Error::Status`] carrying the response;
//!   1xx-3xx are `Ok`.
//! - Five redirects are followed unless the builder sets [`AgentBuilder::redirects`].
//! - [`AgentBuilder::timeout`] is the overall deadline (connect, redirects and
//!   the whole body); `timeout_connect` and `timeout_read` bound their phases.
//!   With none set the exchange is effectively unbounded, as with ureq.
//! - [`Response::into_string`] stops at 10 MiB; `into_reader` is unbounded.
//!
//! - Redirects are followed here (the facade is set to zero), so
//!   [`Response::get_url`] is the final URL. A cross-origin hop drops
//!   `Authorization` and `Cookie`; POST becomes GET for 301-303.
//!
//! Differences the facade imposes: only GET, HEAD and POST exist, a `Host`
//! header is accepted only on `http://` URLs, proxies are never used, and
//! HTTPS-to-HTTP redirects are refused. The TLS roots are the bundled Mozilla
//! set plus whatever [`AgentBuilder::platform_roots`] and
//! [`AgentBuilder::add_root_certificate_der`] add. [`AgentBuilder::cancel_token`]
//! aborts every pending connect and read of the agent's requests.
//!
//! Errors are classified with the facade's typed `ErrorKind::of`, never by
//! parsing messages.
//!
//! Requests are driven by one lazily built, process-wide kernel runtime with a
//! single worker. Calls must not come from inside an async runtime.

use std::fmt;
use std::io::{self, Read};
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use kernal_api::async_engine::{Runtime, RuntimeBuilder};
pub use kernal_api::http::CancelToken;
use kernal_api::http::{
    BlockingClient, BlockingResponse, Client, ErrorKind as FacadeKind, Limits, Method,
    Request as RawRequest,
};

/// The longest deadline the facade accepts; stands in for "no timeout".
const UNBOUNDED: Duration = Duration::from_secs(365 * 24 * 60 * 60);
const DEFAULT_REDIRECTS: u8 = 5;
const INTO_STRING_LIMIT: u64 = 10 * 1024 * 1024;
const MAX_REQUEST_BYTES: usize = 64 * 1024 * 1024;

fn runtime() -> Result<&'static Runtime, Error> {
    static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            RuntimeBuilder::multi_thread()
                .worker_threads(1)
                .enable_all()
                .thread_name("clud-http")
                .build()
                .map_err(|error| format!("HTTP runtime unavailable: {error}"))
        })
        .as_ref()
        .map_err(|message| Error::Transport(Transport::new(ErrorKind::Io, "", message.clone())))
}

/// Builds an [`Agent`].
#[derive(Clone)]
pub struct AgentBuilder {
    redirects: u8,
    timeout: Option<Duration>,
    connect: Option<Duration>,
    read: Option<Duration>,
    platform_roots: bool,
    roots_der: Vec<Arc<[u8]>>,
    pinned: Vec<(String, IpAddr)>,
    cancel: Option<CancelToken>,
    plaintext_loopback: bool,
}

impl fmt::Debug for AgentBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentBuilder")
            .field("redirects", &self.redirects)
            .field("timeout", &self.timeout)
            .field("connect", &self.connect)
            .field("read", &self.read)
            .field("platform_roots", &self.platform_roots)
            .field("added_roots", &self.roots_der.len())
            .field("pinned", &self.pinned)
            .field("cancellable", &self.cancel.is_some())
            .finish()
    }
}

impl Default for AgentBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentBuilder {
    pub fn new() -> Self {
        Self {
            redirects: DEFAULT_REDIRECTS,
            timeout: None,
            connect: None,
            read: None,
            platform_roots: false,
            roots_der: Vec::new(),
            pinned: Vec::new(),
            cancel: None,
            plaintext_loopback: false,
        }
    }

    /// Also trust the operating system's certificate store (networks behind
    /// TLS inspection), in addition to the bundled roots.
    pub fn platform_roots(mut self, enabled: bool) -> Self {
        self.platform_roots = enabled;
        self
    }

    /// Trust one more DER-encoded root certificate.
    pub fn add_root_certificate_der(mut self, der: &[u8]) -> Self {
        self.roots_der.push(Arc::from(der));
        self
    }

    /// Connect to `address` for `host` instead of resolving it; the `Host`
    /// header, TLS name and certificate check still come from the URL. Ignored
    /// for IP-literal hosts.
    pub fn resolve(mut self, host: &str, address: IpAddr) -> Self {
        let host = host.trim_matches(['[', ']']);
        if host.parse::<IpAddr>().is_err() {
            self.pinned.push((host.to_owned(), address));
        }
        self
    }

    /// Abort every pending connect, response wait and body read once `token`
    /// is cancelled; later requests fail before connecting.
    pub fn cancel_token(mut self, token: CancelToken) -> Self {
        self.cancel = Some(token);
        self
    }

    /// Debug-only test seam: send `https://` requests to a loopback host as
    /// plaintext `http://`, so integration fixtures need no private key.
    #[cfg(debug_assertions)]
    pub(crate) fn plaintext_loopback(mut self, enabled: bool) -> Self {
        self.plaintext_loopback = enabled;
        self
    }

    /// Overall deadline for the exchange, including the response body.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn timeout_connect(mut self, timeout: Duration) -> Self {
        self.connect = Some(timeout);
        self
    }

    /// Longest wait for any single network read.
    pub fn timeout_read(mut self, timeout: Duration) -> Self {
        self.read = Some(timeout);
        self
    }

    /// Redirect hops to follow (at most 32). Zero returns 3xx responses as is.
    pub fn redirects(mut self, redirects: u8) -> Self {
        self.redirects = redirects.min(32);
        self
    }

    pub fn build(self) -> Agent {
        Agent {
            config: Arc::new(self),
        }
    }
}

/// Shared request policy. Cheap to clone.
#[derive(Clone, Debug)]
pub struct Agent {
    config: Arc<AgentBuilder>,
}

impl Agent {
    pub fn get(&self, url: &str) -> Request {
        self.request(Method::Get, url)
    }

    pub fn head(&self, url: &str) -> Request {
        self.request(Method::Head, url)
    }

    pub fn post(&self, url: &str) -> Request {
        self.request(Method::Post, url)
    }

    fn request(&self, method: Method, url: &str) -> Request {
        let url = if self.config.plaintext_loopback {
            plaintext_loopback_url(url)
        } else {
            url.to_owned()
        };
        Request {
            config: (*self.config).clone(),
            method,
            url,
            headers: Vec::new(),
        }
    }
}

/// `https://<loopback>` rewritten to `http://`; anything else unchanged.
fn plaintext_loopback_url(url: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(url) else {
        return url.to_owned();
    };
    let loopback = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        None => false,
    };
    if parsed.scheme() != "https" || !loopback {
        return url.to_owned();
    }
    let port = parsed.port_or_known_default();
    if parsed.set_scheme("http").is_err() || parsed.set_port(port).is_err() {
        return url.to_owned();
    }
    parsed.to_string()
}

/// GET with the default policy.
pub fn get(url: &str) -> Request {
    AgentBuilder::new().build().get(url)
}

/// POST with the default policy.
pub fn post(url: &str) -> Request {
    AgentBuilder::new().build().post(url)
}

/// One pending request.
#[derive(Clone, Debug)]
pub struct Request {
    config: AgentBuilder,
    method: Method,
    url: String,
    headers: Vec<(String, String)>,
}

impl Request {
    /// Set a header, replacing an earlier value with the same name.
    pub fn set(mut self, name: &str, value: &str) -> Self {
        self.headers
            .retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    /// Append one query pair to the URL.
    pub fn query(mut self, name: &str, value: &str) -> Self {
        if let Ok(mut parsed) = url::Url::parse(&self.url) {
            parsed.query_pairs_mut().append_pair(name, value);
            self.url = parsed.to_string();
        }
        self
    }

    /// Overall deadline for this request only.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.config.timeout = Some(timeout);
        self
    }

    pub fn call(self) -> Result<Response, Error> {
        self.send(&[])
    }

    pub fn send_string(self, body: &str) -> Result<Response, Error> {
        self.send(body.as_bytes())
    }

    pub fn send_bytes(self, body: &[u8]) -> Result<Response, Error> {
        self.send(body)
    }

    /// POST `application/x-www-form-urlencoded` pairs.
    pub fn send_form(self, pairs: &[(&str, &str)]) -> Result<Response, Error> {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(pairs)
            .finish();
        self.default_header("Content-Type", "application/x-www-form-urlencoded")
            .send(body.as_bytes())
    }

    /// POST a JSON body.
    pub fn send_json(self, value: impl serde::Serialize) -> Result<Response, Error> {
        let body = serde_json::to_vec(&value).map_err(|error| {
            Error::Transport(Transport::new(ErrorKind::Io, &self.url, error.to_string()))
        })?;
        self.default_header("Content-Type", "application/json")
            .send(&body)
    }

    fn default_header(self, name: &str, value: &str) -> Self {
        if self
            .headers
            .iter()
            .any(|(existing, _)| existing.eq_ignore_ascii_case(name))
        {
            self
        } else {
            self.set(name, value)
        }
    }

    /// Facade limits for one hop, given what is left of the overall deadline.
    fn limits(&self, remaining: Duration) -> Limits {
        let phase = |value: Option<Duration>| value.unwrap_or(remaining).min(remaining);
        Limits {
            max_redirects: 0,
            max_request_bytes: MAX_REQUEST_BYTES,
            max_body_bytes: u64::MAX,
            max_header_count: 1024,
            connect_timeout: phase(self.config.connect),
            read_timeout: phase(self.config.read),
            total_timeout: remaining,
            ..Limits::default()
        }
    }

    fn send(self, body: &[u8]) -> Result<Response, Error> {
        let started = Instant::now();
        let total = self.config.timeout.unwrap_or(UNBOUNDED);
        let mut hop = Hop::new(&self);
        loop {
            let remaining = total
                .checked_sub(started.elapsed())
                .filter(|left| !left.is_zero())
                .ok_or_else(|| hop.error(io::ErrorKind::TimedOut, "HTTP deadline elapsed"))?;
            let inner = hop.execute(self.limits(remaining), body)?;
            let status = inner.status();
            let location = inner
                .header("location")
                .filter(|_| matches!(status, 301..=303 | 307 | 308) && self.config.redirects > 0)
                .map(|location| String::from_utf8_lossy(location).into_owned());
            let Some(location) = location else {
                let response = Response {
                    url: hop.url,
                    inner: Box::new(inner),
                };
                return if status >= 400 {
                    Err(Error::Status(status, response))
                } else {
                    Ok(response)
                };
            };
            if hop.count == self.config.redirects {
                // ureq returns a 3xx as is only when redirects are disabled.
                return Err(hop.error(io::ErrorKind::Other, "too many redirects"));
            }
            drop(inner);
            hop.follow(status, &location)
                .map_err(|message| hop.error(io::ErrorKind::InvalidData, message))?;
        }
    }
}

/// Request state that changes as redirects are followed.
struct Hop {
    config: AgentBuilder,
    url: String,
    method: Method,
    headers: Vec<(String, String)>,
    count: u8,
}

impl Hop {
    fn new(request: &Request) -> Self {
        let mut headers = request.headers.clone();
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
        {
            headers.push((
                "User-Agent".to_owned(),
                concat!("clud/", env!("CARGO_PKG_VERSION")).to_owned(),
            ));
        }
        Self {
            config: request.config.clone(),
            url: request.url.clone(),
            method: request.method,
            headers,
            count: 0,
        }
    }

    fn error(&self, kind: io::ErrorKind, message: &'static str) -> Error {
        Error::Transport(Transport::from_io(&self.url, io::Error::new(kind, message)))
    }

    fn execute(&self, limits: Limits, body: &[u8]) -> Result<BlockingResponse<'static>, Error> {
        let runtime = runtime()?;
        let transport = |error: io::Error| Error::Transport(Transport::from_io(&self.url, error));
        let mut builder = Client::builder(limits).platform_roots(self.config.platform_roots);
        for der in &self.config.roots_der {
            builder = builder.add_root_certificate_der(der);
        }
        for (host, address) in &self.config.pinned {
            builder = builder.resolve(host, *address);
        }
        if let Some(token) = &self.config.cancel {
            builder = builder.cancel_token(token.clone());
        }
        let client = builder
            .build()
            .and_then(|client| BlockingClient::from_client(runtime, client))
            .map_err(transport)?;
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        client
            .execute(RawRequest {
                method: self.method,
                url: &self.url,
                headers: &headers,
                body: if self.method == Method::Post {
                    body
                } else {
                    &[]
                },
            })
            .map_err(transport)
    }

    /// Move to `location`, applying ureq's cross-origin and POST rules.
    fn follow(&mut self, status: u16, location: &str) -> Result<(), &'static str> {
        let previous = url::Url::parse(&self.url).map_err(|_| "invalid HTTP url")?;
        let next = previous
            .join(location)
            .map_err(|_| "invalid HTTP redirect url")?;
        if previous.scheme() == "https" && next.scheme() != "https" {
            return Err("HTTP redirect would downgrade HTTPS");
        }
        if previous.origin() != next.origin() {
            self.drop_headers(&["authorization", "cookie", "host"]);
        }
        if self.method == Method::Post && matches!(status, 301..=303) {
            self.method = Method::Get;
            self.drop_headers(&["content-type", "content-encoding"]);
        }
        self.url = next.to_string();
        self.count += 1;
        Ok(())
    }

    fn drop_headers(&mut self, names: &[&str]) {
        self.headers.retain(|(name, _)| {
            !names
                .iter()
                .any(|dropped| name.eq_ignore_ascii_case(dropped))
        });
    }
}

/// A received response head with its unread body.
pub struct Response {
    url: String,
    // Boxed so `Error::Status` stays small.
    inner: Box<BlockingResponse<'static>>,
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("url", &self.url)
            .field("status", &self.status())
            .finish()
    }
}

impl Response {
    pub fn status(&self) -> u16 {
        self.inner.status()
    }

    /// First value of `name` (case-insensitive) when it is valid UTF-8.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.inner
            .header(name)
            .and_then(|value| std::str::from_utf8(value).ok())
    }

    /// The URL that produced this response, after any redirects.
    pub fn get_url(&self) -> &str {
        &self.url
    }

    /// The body as a stream.
    pub fn into_reader(self) -> Box<dyn Read + Send> {
        self.inner
    }

    /// The body as UTF-8 text, refused past 10 MiB.
    pub fn into_string(self) -> io::Result<String> {
        let mut buffer = Vec::new();
        self.inner
            .take(INTO_STRING_LIMIT + 1)
            .read_to_end(&mut buffer)?;
        if buffer.len() as u64 > INTO_STRING_LIMIT {
            return Err(io::Error::other("response body exceeds 10 MiB"));
        }
        String::from_utf8(buffer).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    /// Decode the body as JSON.
    pub fn into_json<T: serde::de::DeserializeOwned>(self) -> io::Result<T> {
        serde_json::from_reader(self.inner)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }
}

/// Why a request failed.
#[derive(Debug)]
pub enum Error {
    /// The server answered 4xx or 5xx.
    Status(u16, Response),
    /// No usable response arrived.
    Transport(Transport),
}

impl Error {
    /// The transport failure class, or `HTTP` for a status error.
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Status(..) => ErrorKind::Http,
            Self::Transport(transport) => transport.kind(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status(status, response) => {
                write!(f, "{}: status code {status}", response.url)
            }
            Self::Transport(transport) => transport.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

/// Failure classes, named after ureq's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The URL or a header was rejected before sending.
    InvalidUrl,
    /// Name resolution failed; nothing was sent.
    Dns,
    /// The connection could not be established; nothing was sent.
    ConnectionFailed,
    /// The request may have been sent; the exchange broke or timed out.
    Io,
    /// A 4xx/5xx status (see [`Error::Status`]).
    Http,
}

/// Transport failure detail.
#[derive(Debug)]
pub struct Transport {
    kind: ErrorKind,
    url: String,
    message: String,
    timed_out: bool,
    not_sent: bool,
}

impl Transport {
    fn new(kind: ErrorKind, url: &str, message: String) -> Self {
        Self {
            kind,
            url: url.to_owned(),
            message,
            timed_out: false,
            not_sent: false,
        }
    }

    fn from_io(url: &str, error: io::Error) -> Self {
        let facade = FacadeKind::of(&error);
        let kind = match facade {
            Some(FacadeKind::InvalidRequest) => ErrorKind::InvalidUrl,
            Some(FacadeKind::Dns) => ErrorKind::Dns,
            Some(FacadeKind::Connect | FacadeKind::Tls | FacadeKind::ConnectTimeout) => {
                ErrorKind::ConnectionFailed
            }
            _ => ErrorKind::Io,
        };
        Self {
            kind,
            url: url.to_owned(),
            message: error.to_string(),
            timed_out: error.kind() == io::ErrorKind::TimedOut,
            not_sent: facade.is_some_and(FacadeKind::request_not_sent),
        }
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// True only when the facade reports the failure happened before any
    /// request byte was written, so a retry cannot repeat a side effect.
    pub fn request_not_sent(&self) -> bool {
        self.not_sent
    }

    /// Whether a connect, read or overall deadline expired.
    pub fn is_timeout(&self) -> bool {
        self.timed_out
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.url.is_empty() {
            f.write_str(&self.message)
        } else {
            write!(f, "{}: {}", self.url, self.message)
        }
    }
}

impl std::error::Error for Transport {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    fn serve_once(reply: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            stream.write_all(reply.as_bytes()).unwrap();
        });
        format!("http://{address}/path")
    }

    #[test]
    fn success_returns_ok_with_body() {
        let url = serve_once("HTTP/1.1 200 OK\r\ncontent-length: 2\r\nx-a: b\r\n\r\nhi");
        let response = get(&url).timeout(Duration::from_secs(10)).call().unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.header("X-A"), Some("b"));
        assert_eq!(response.into_string().unwrap(), "hi");
    }

    #[test]
    fn client_and_server_errors_are_status_errors() {
        let url = serve_once("HTTP/1.1 404 Not Found\r\ncontent-length: 4\r\n\r\nnope");
        match get(&url).timeout(Duration::from_secs(10)).call() {
            Err(Error::Status(404, response)) => {
                assert_eq!(response.into_string().unwrap(), "nope");
            }
            other => panic!("expected a 404 status error, got {other:?}"),
        }
    }

    #[test]
    fn redirects_zero_returns_the_redirect() {
        let url = serve_once("HTTP/1.1 302 Found\r\nlocation: /next\r\ncontent-length: 0\r\n\r\n");
        let response = AgentBuilder::new()
            .redirects(0)
            .timeout(Duration::from_secs(10))
            .build()
            .get(&url)
            .call()
            .unwrap();
        assert_eq!(response.status(), 302);
        assert_eq!(response.header("location"), Some("/next"));
    }

    #[test]
    fn refused_connection_is_connection_failed() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let error = get(&format!("http://{address}/"))
            .timeout(Duration::from_secs(10))
            .call()
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ConnectionFailed, "{error}");
        match error {
            Error::Transport(transport) => assert!(transport.request_not_sent()),
            Error::Status(..) => unreachable!(),
        }
    }

    #[test]
    fn a_dropped_connection_after_sending_may_have_been_sent() {
        let url = serve_once("");
        let error = post(&url)
            .timeout(Duration::from_secs(10))
            .send_string("x")
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Io, "{error}");
        match error {
            Error::Transport(transport) => assert!(!transport.request_not_sent()),
            Error::Status(..) => unreachable!(),
        }
    }

    #[test]
    fn host_header_reaches_an_http_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let count = stream.read(&mut buffer).unwrap();
            stream
                .write_all(b"HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n")
                .unwrap();
            String::from_utf8_lossy(&buffer[..count]).to_ascii_lowercase()
        });
        get(&format!("http://{address}/"))
            .set("Host", "dashboard.local:1")
            .timeout(Duration::from_secs(10))
            .call()
            .unwrap();
        assert!(server
            .join()
            .unwrap()
            .contains("host: dashboard.local:1\r\n"));
    }

    #[test]
    fn a_cancelled_agent_fails_without_connecting() {
        let token = CancelToken::new();
        token.cancel();
        let error = AgentBuilder::new()
            .cancel_token(token)
            .timeout(Duration::from_secs(10))
            .build()
            .get("http://127.0.0.1:9/")
            .call()
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    }

    #[test]
    fn query_appends_encoded_pairs() {
        let request = get("http://127.0.0.1/p?a=1").query("k", "x y");
        assert_eq!(request.url, "http://127.0.0.1/p?a=1&k=x+y");
    }

    #[test]
    fn plaintext_seam_only_rewrites_loopback_https() {
        assert_eq!(
            plaintext_loopback_url("https://127.0.0.1:8443/v1"),
            "http://127.0.0.1:8443/v1"
        );
        assert_eq!(
            plaintext_loopback_url("https://localhost/v1"),
            "http://localhost:443/v1"
        );
        assert_eq!(
            plaintext_loopback_url("https://example.com/v1"),
            "https://example.com/v1"
        );
    }
}
