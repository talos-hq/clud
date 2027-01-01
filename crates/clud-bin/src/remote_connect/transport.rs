//! Same-origin HTTP and WebSocket transport; bearer tokens never enter diagnostics.
use super::connect::Mode;
use super::http_stream;
use super::proxy_config;
use super::tls;
use super::{dns, e2e, peer_cache::PeerCache};
use serde::Deserialize;
use serde_json::Value;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};

use crate::sync::{Deadline, DeadlineTcpStream, Mutex};
use std::time::{Duration, Instant};
use tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};
use tungstenite::{Message, WebSocket};
use url::Url;

type Raw = WebSocket<tls::Stream>;

/// Hosts whose server always offers end-to-end encryption: a connection to
/// one that does not is refused, never downgraded to plaintext.
const ENCRYPTED_HOSTS: &[&str] = &["clud.bot"];
/// Requires encryption from any host (self-hosted servers, tests).
const REQUIRE_E2E: &str = "CLUD_REMOTE_REQUIRE_E2E";
/// How long creating the session and its first connection keep retrying a
/// network failure: one dropped packet on a poor link must not end the
/// command before it starts.
pub(super) const STARTUP_WINDOW: Duration = Duration::from_secs(60);
/// Shortens [`STARTUP_WINDOW`] (never lengthens it), for tests.
const STARTUP_WINDOW_ENV: &str = "CLUD_REMOTE_STARTUP_WINDOW_SECS";
/// Optional override for selecting the client transport (`auto`, `ws`, `http`).
const TRANSPORT_ENV: &str = "CLUD_REMOTE_TRANSPORT";
/// Explicit User-Agent sent on both HTTP session requests and WebSocket upgrades (#3380).
pub(super) const USER_AGENT: &str = concat!("clud/", env!("CARGO_PKG_VERSION"));

static WARNED_NATIVE_CERTS: AtomicBool = AtomicBool::new(false);

enum Wire {
    WebSocket(Box<Raw>),
    HttpChunked(Box<http_stream::HttpStreamWire>),
}

impl Wire {
    fn read_blocking(
        &mut self,
        timeout: Duration,
        control: Option<&DialControl>,
    ) -> tungstenite::Result<Message> {
        match self {
            Self::WebSocket(ws) => ws.read(),
            Self::HttpChunked(http) => http.read_blocking(timeout, control),
        }
    }

    fn read(&mut self) -> tungstenite::Result<Message> {
        match self {
            Self::WebSocket(ws) => ws.read(),
            Self::HttpChunked(http) => http.read(),
        }
    }

    fn send(&mut self, message: Message) -> tungstenite::Result<bool> {
        match self {
            Self::WebSocket(ws) => queued(ws.send(message)),
            Self::HttpChunked(http) => {
                http.send(message)?;
                Ok(!http.backed_up())
            }
        }
    }

    fn flush(&mut self) -> tungstenite::Result<bool> {
        match self {
            Self::WebSocket(ws) => queued(ws.flush()),
            Self::HttpChunked(http) => http.flush(),
        }
    }

    fn finish_handshake(
        &mut self,
        timeout: Duration,
        control: Option<&DialControl>,
    ) -> Result<(), ConnectError> {
        match self {
            Self::WebSocket(ws) => ws.get_mut().finish_handshake().map_err(|_| {
                ConnectError::Unreachable("cannot make the remote socket non-blocking".into())
            }),
            Self::HttpChunked(http) => http.flush_blocking(timeout, control).map_err(|_| {
                ConnectError::Unreachable("HTTPS chunked streaming handshake failed".into())
            }),
        }
    }

    fn close(&mut self, frame: Option<CloseFrame>) -> tungstenite::Result<()> {
        match self {
            Self::WebSocket(ws) => queued(ws.close(frame)).map(|_| ()),
            Self::HttpChunked(http) => http.close(frame),
        }
    }

    fn backed_up(&self, ws_backlog: bool) -> bool {
        match self {
            Self::WebSocket(_) => ws_backlog,
            Self::HttpChunked(http) => http.backed_up(),
        }
    }
}

/// The session socket. With end-to-end encryption every text and binary
/// message is sealed on send and opened on read, so callers see plaintext
/// messages either way.
///
/// After the handshake the socket is non-blocking. A send the network cannot
/// take yet stays queued in order (`backed_up`) and [`Socket::pump`] writes it
/// out later; a slow or briefly stalled link is waited out on this socket
/// rather than abandoned, because a reconnect loses whatever the old one had in
/// flight. Only silence ends a connection (the heartbeat, `resume.rs`). A
/// blocking send with a timeout is not an option: a write that times out on
/// Windows leaves the socket in an undefined state, and a TLS stream with a
/// torn record cannot continue.
pub(super) struct Socket {
    wire: Wire,
    channel: Option<e2e::Channel>,
    /// The first message of a server that did not offer encryption.
    early: Option<Message>,
    /// A record failed authentication; nothing more is read or sent.
    failed: bool,
    /// Sent messages are queued that the network has not taken yet.
    backlog: bool,
}

/// `Ok(false)` for a write the network could not take yet (it stays queued).
fn queued(result: tungstenite::Result<()>) -> tungstenite::Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(tungstenite::Error::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

impl Socket {
    #[cfg(test)]
    pub(super) fn loopback_pair() -> (Self, tungstenite::WebSocket<TcpStream>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_thread = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            tungstenite::accept(stream).unwrap()
        });
        let stream = TcpStream::connect(addr).unwrap();
        let deadline = crate::sync::Deadline::after(Duration::from_secs(5));
        let deadline_stream =
            crate::sync::DeadlineTcpStream::from_stream(stream, deadline, deadline);
        let (ws, _) = tungstenite::client(
            format!("ws://{addr}/ws/client"),
            tls::Stream::Plain(deadline_stream),
        )
        .unwrap();
        let server = server_thread.join().unwrap();
        (Self::plain(Wire::WebSocket(Box::new(ws)), None), server)
    }

    fn plain(wire: Wire, early: Option<Message>) -> Self {
        Self {
            wire,
            channel: None,
            early,
            failed: false,
            backlog: false,
        }
    }

    /// Messages are waiting for the network; callers hold back bulk output
    /// until it drains, so the queue (and the delay of a heartbeat behind it)
    /// stays short.
    pub(super) fn backed_up(&self) -> bool {
        self.wire.backed_up(self.backlog)
    }

    /// Write out what is queued, as far as the network takes it now.
    pub(super) fn pump(&mut self) -> tungstenite::Result<()> {
        if self.backlog && !self.failed {
            self.backlog = !self.wire.flush()?;
        }
        Ok(())
    }

    pub(super) fn encrypted(&self) -> bool {
        self.channel.is_some()
    }

    pub(super) fn send(&mut self, message: Message) -> tungstenite::Result<()> {
        if self.failed {
            return Err(tungstenite::Error::AlreadyClosed);
        }
        let message = match (&mut self.channel, message) {
            (Some(channel), Message::Text(text)) => sealed(channel, e2e::TEXT, text.as_bytes())?,
            (Some(channel), Message::Binary(bytes)) => sealed(channel, e2e::BINARY, &bytes)?,
            (_, message) => message,
        };
        // tungstenite queues the frame before it writes: a write the network
        // cannot take yet keeps it, in order, for the next pump.
        self.backlog = !self.wire.send(message)?;
        Ok(())
    }

    /// The next message, opened. A record that fails authentication (altered,
    /// replayed, reordered, truncated, or plaintext where a record belongs)
    /// closes the socket with 4400 and reads as that close.
    pub(super) fn read(&mut self) -> tungstenite::Result<Message> {
        if let Some(message) = self.early.take() {
            return Ok(message);
        }
        if self.failed {
            return Err(tungstenite::Error::AlreadyClosed);
        }
        let message = self.wire.read()?;
        let Some(channel) = &mut self.channel else {
            return Ok(message);
        };
        let opened = match &message {
            Message::Binary(record) => channel.open(record),
            Message::Text(_) | Message::Frame(_) => Err(()),
            Message::Ping(_) | Message::Pong(_) | Message::Close(_) => return Ok(message),
        };
        match opened {
            Ok((e2e::TEXT, payload)) => match String::from_utf8(payload) {
                Ok(text) => Ok(Message::Text(text.into())),
                Err(_) => Ok(self.fail()),
            },
            Ok((_, payload)) => Ok(Message::Binary(payload.into())),
            Err(()) => Ok(self.fail()),
        }
    }

    fn fail(&mut self) -> Message {
        self.failed = true;
        // Wipe the keys now; nothing more is accepted on this socket.
        self.channel = None;
        let frame = CloseFrame {
            code: CloseCode::from(e2e::FAILED_CLOSE),
            reason: "e2e".into(),
        };
        let _ = self.wire.close(Some(frame.clone()));
        let _ = self.wire.flush();
        Message::Close(Some(frame))
    }

    pub(super) fn close(&mut self, frame: Option<CloseFrame>) -> tungstenite::Result<()> {
        self.wire.close(frame)
    }

    /// Close with `frame` and give a slow link up to `wait` to carry it (and
    /// what is queued before it), so the server ends the session at once
    /// instead of holding it for a reconnect that will not come.
    pub(super) fn close_within(&mut self, frame: CloseFrame, wait: Duration) {
        let deadline = Instant::now() + wait;
        if self.close(Some(frame)).is_err() {
            return;
        }
        while Instant::now() < deadline {
            match self.wire.flush() {
                Ok(false) => std::thread::sleep(Duration::from_millis(10)),
                Ok(true) | Err(_) => return,
            }
        }
    }
}

/// How long a session loop sleeps when a pass found nothing to do. The socket
/// is non-blocking, so this is the loop's only wait: short right after
/// activity (a keystroke's echo is not held back), doubling to a ceiling that
/// keeps an idle session cheap.
pub(super) struct Idle {
    wait: Duration,
}

impl Idle {
    pub(super) const FIRST: Duration = Duration::from_millis(1);
    pub(super) const CEILING: Duration = Duration::from_millis(20);

    pub(super) fn new() -> Self {
        Self { wait: Self::FIRST }
    }

    /// Something happened: the next idle pass waits the shortest time again.
    pub(super) fn active(&mut self) {
        self.wait = Self::FIRST;
    }

    /// The wait for this idle pass; the next one waits twice as long.
    pub(super) fn next(&mut self) -> Duration {
        let wait = self.wait;
        self.wait = (self.wait * 2).min(Self::CEILING);
        wait
    }

    /// Sleep for an idle pass, or reset after an active one.
    pub(super) fn after(&mut self, active: bool) {
        if active {
            self.active();
        } else {
            std::thread::sleep(self.next());
        }
    }
}

fn sealed(channel: &mut e2e::Channel, kind: u8, payload: &[u8]) -> tungstenite::Result<Message> {
    channel
        .seal(kind, payload)
        .map(|record| Message::Binary(record.into()))
        .map_err(|error| tungstenite::Error::Io(std::io::Error::other(error)))
}

crate::wire_enum::wire_enum! {
    /// The session mode a server echoes. The server deploys on its own
    /// schedule, so a mode this build does not know must still decode.
    pub(super) enum SessionMode {
        Full = "full",
        Proxy = "proxy",
    }
}

#[derive(Clone, Deserialize)]
pub(super) struct Session {
    #[serde(default)]
    pub session_id: Option<String>,
    pub keyword: String,
    ws_url: String,
    pub client_token: String,
    #[serde(default = "default_proxy_model")]
    pub proxy_model: String,
    /// Echoed by a server that understands session modes.
    #[serde(default)]
    pub mode: Option<SessionMode>,
    /// The end-to-end encryption version the server says it offers.
    #[serde(default)]
    pub e2e: Option<u64>,
    /// Refuse a socket that is not end-to-end encrypted: the host always
    /// offers it, the server said it does, or an earlier socket was.
    #[serde(skip)]
    pub e2e_required: bool,
    /// The machine's name and directory were withheld from the creation
    /// request, to be sent inside the encrypted socket instead.
    #[serde(skip)]
    pub withheld: Option<Value>,
    /// A usable TLS peer learned by this session and shared with its reconnect worker.
    #[serde(skip)]
    last_peer: Arc<Mutex<Option<SocketAddr>>>,
    #[serde(skip)]
    pub(super) resolver: Arc<dns::Resolver>,
    /// Set once a configured HTTP proxy proved unreachable and direct succeeded.
    #[serde(skip)]
    proxy_bypassed: Arc<AtomicBool>,
    /// Set once WebSocket failed and HTTPS chunked streaming succeeded.
    #[serde(skip)]
    http_fallback: Arc<AtomicBool>,
    /// Consecutive non-HTTP WebSocket reachability failures; a single transient
    /// TCP drop retries WebSocket once before switching to HTTPS chunked streaming.
    #[serde(skip)]
    ws_unreachable_streak: Arc<AtomicUsize>,
}

impl Session {
    pub(super) fn ws_url(&self) -> &str {
        &self.ws_url
    }
}

fn default_proxy_model() -> String {
    "openrouter/auto".into()
}

pub(super) fn base_url(host: &str) -> Result<Url, String> {
    let text = if host.contains("://") {
        host.to_owned()
    } else {
        format!("https://{host}")
    };
    let base = Url::parse(&text).map_err(|_| "invalid remote host")?;
    let local = matches!(base.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if !(base.scheme() == "https" || base.scheme() == "http" && local)
        || !base.username().is_empty()
        || base.password().is_some()
        || base.path() != "/"
        || base.query().is_some()
        || base.fragment().is_some()
        || base.host_str().is_none()
    {
        return Err("remote host must be an HTTPS origin (HTTP is allowed on loopback)".into());
    }
    Ok(base)
}

fn tls_config() -> Result<Arc<ureq::rustls::ClientConfig>, String> {
    tls_config_with(
        || {
            let loaded = rustls_native_certs::load_native_certs();
            (loaded.certs, loaded.errors.len())
        },
        || {
            if !WARNED_NATIVE_CERTS.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "remote: warning: OS certificate store unavailable; \
                     falling back to bundled root certificates."
                );
            }
        },
    )
}

fn tls_config_with<I>(
    load_native: impl FnOnce() -> (I, usize),
    on_fallback: impl FnOnce(),
) -> Result<Arc<ureq::rustls::ClientConfig>, String>
where
    I: IntoIterator<Item = ureq::rustls::pki_types::CertificateDer<'static>>,
{
    // Preserve bundled public roots while allowing an operator-installed CA.
    // Guard the OS cert loader against panics (rustls-native-certs' Windows
    // backend unwraps per-certificate store queries) so a malformed local cert
    // cannot crash clud-remote before connecting (#3380).
    let mut roots = ureq::rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(load_native)) {
        Ok((certs, error_count)) => {
            let (added, _) = roots.add_parsable_certificates(certs);
            if added == 0 && error_count > 0 {
                on_fallback();
            }
        }
        Err(_) => on_fallback(),
    }
    let config = ureq::rustls::ClientConfig::builder_with_provider(
        ureq::rustls::crypto::ring::default_provider().into(),
    )
    .with_protocol_versions(&[&ureq::rustls::version::TLS12, &ureq::rustls::version::TLS13])
    .map_err(|_| "remote TLS protocol configuration failed")?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Whether `base` must be end-to-end encrypted before any server says so.
pub(super) fn expects_e2e(base: &Url, require: Option<&str>) -> bool {
    require == Some("1")
        || base
            .host_str()
            .is_some_and(|host| ENCRYPTED_HOSTS.contains(&host))
}

/// What the edge must not read: the computer's name, the user's home folder
/// name and the working directory. The operator tells machines apart by the
/// first two (#2899).
fn private_description() -> Value {
    let env = |key: &str| std::env::var(key).ok();
    serde_json::json!({
        "host": computer_name(
            sysinfo::System::host_name(),
            &[env("HOSTNAME"), env("COMPUTERNAME")],
        ),
        "user": home_folder_name(crate::home::user_home().as_deref()),
        "cwd": std::env::current_dir().ok().map(|p| p.display().to_string()),
    })
}

/// The OS's name for this computer. `HOSTNAME` is only a fallback: bash sets
/// it without exporting it, so a child process rarely sees it.
fn computer_name(from_os: Option<String>, from_env: &[Option<String>]) -> String {
    std::iter::once(from_os)
        .chain(from_env.iter().cloned())
        .flatten()
        .map(|name| name.trim().to_owned())
        .find(|name| !name.is_empty())
        .unwrap_or_default()
}

/// The last part of the user's home directory (`niteris` for `/home/niteris`).
fn home_folder_name(home: Option<&std::path::Path>) -> Option<String> {
    home?
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
}

/// Why one startup attempt failed.
#[derive(Debug)]
enum Failure {
    /// The network or an overloaded server: worth another attempt.
    Retry(String),
    /// Another attempt would fail the same way.
    Fatal(String),
}

fn startup_window(value: Option<&str>) -> Duration {
    value
        .and_then(|text| text.trim().parse::<u64>().ok())
        .map_or(STARTUP_WINDOW, |secs| {
            Duration::from_secs(secs).clamp(Duration::from_secs(1), STARTUP_WINDOW)
        })
}

/// Run `attempt` until it succeeds, fails for good, or the startup window
/// would pass before the next try. Waits use the reconnect backoff; the first
/// retry is announced once on stderr.
fn retrying<T>(host: &str, mut attempt: impl FnMut() -> Result<T, Failure>) -> Result<T, String> {
    let deadline =
        Instant::now() + startup_window(std::env::var(STARTUP_WINDOW_ENV).ok().as_deref());
    let mut backoff = super::resume::Backoff::default();
    let mut told = false;
    loop {
        let reason = match attempt() {
            Ok(value) => return Ok(value),
            Err(Failure::Fatal(reason)) => return Err(reason),
            Err(Failure::Retry(reason)) => reason,
        };
        let wait = backoff.next();
        if Instant::now() + wait >= deadline {
            return Err(reason);
        }
        if !std::mem::replace(&mut told, true) {
            eprintln!("remote: cannot reach {host} yet; retrying (Ctrl+C to stop)");
        }
        std::thread::sleep(wait);
    }
}

fn push_bounded(out: &mut String, token: &str, max_bytes: usize) -> bool {
    let sep = usize::from(!out.is_empty());
    if out.len() + sep + token.len() <= max_bytes {
        if sep == 1 {
            out.push(' ');
        }
        out.push_str(token);
        return true;
    }
    let remaining = max_bytes.saturating_sub(out.len() + sep);
    if remaining > 0 {
        if sep == 1 {
            out.push(' ');
        }
        let end = token
            .char_indices()
            .take_while(|(idx, ch)| idx + ch.len_utf8() <= remaining)
            .last()
            .map_or(0, |(idx, ch)| idx + ch.len_utf8());
        out.push_str(&token[..end]);
    }
    false
}

/// Strip query strings, credentials, and URL tails from a low-level error so
/// bearer tokens and proxy passwords never enter diagnostics (#3380).
pub(super) fn sanitize_diagnostic(raw: &str) -> String {
    let first_line = raw.lines().next().unwrap_or(raw).trim();
    let mut cleaned = String::with_capacity(first_line.len().min(160));
    let mut redact_next = false;
    for word in first_line.split_whitespace() {
        let lower = word.to_ascii_lowercase();
        let is_auth_prefix = matches!(
            lower.as_str(),
            "basic" | "bearer" | "authorization:" | "proxy-authorization:"
        );
        let token = if is_auth_prefix {
            redact_next = true;
            word
        } else if redact_next
            || lower.contains("token=")
            || word.contains('?')
            || word.contains("://")
            || word.contains('@')
        {
            redact_next = false;
            "<redacted>"
        } else {
            word
        };
        if !push_bounded(&mut cleaned, token, 160) {
            break;
        }
    }
    cleaned
}

pub(super) fn describe_ureq_transport(transport: &ureq::Transport) -> String {
    let kind = format!("{:?}", transport.kind());
    match transport.message() {
        Some(message) if !message.trim().is_empty() => {
            format!("{kind}: {}", sanitize_diagnostic(message))
        }
        _ => kind,
    }
}

/// Whether a failed session creation is worth another attempt: the request
/// never got an answer, or the server is overloaded or restarting.
fn creation_failure(error: &ureq::Error) -> Failure {
    match error {
        ureq::Error::Status(code, _) => {
            let reason = format!("could not create remote session (HTTP {code})");
            if matches!(code, 408 | 429) || *code >= 500 {
                Failure::Retry(reason)
            } else {
                Failure::Fatal(reason)
            }
        }
        ureq::Error::Transport(transport) => {
            let reason = format!(
                "could not create remote session ({})",
                describe_ureq_transport(transport)
            );
            if matches!(
                transport.kind(),
                ureq::ErrorKind::ProxyUnauthorized | ureq::ErrorKind::InvalidProxyUrl
            ) {
                Failure::Fatal(reason)
            } else {
                Failure::Retry(reason)
            }
        }
    }
}

/// Create the session, retrying network failures within [`STARTUP_WINDOW`].
/// No keyword exists before this succeeds, so a retry creates nothing the
/// user has seen; a request answered after its timeout leaves a session the
/// server expires unused.
pub(super) fn create(base: &Url, mode: Option<Mode>) -> Result<Session, String> {
    let host = base.host_str().unwrap_or("the remote server").to_owned();
    let peer = PeerCache::for_url(base).and_then(|cache| cache.load());
    let resolver = Arc::new(dns::Resolver::default());
    retrying(&host, || {
        create_once(base, mode, Arc::clone(&resolver), peer)
    })
}

fn build_create_body(expected: bool, mode: Option<Mode>, private: &Value) -> Value {
    let mut client = serde_json::json!({
        "os": crate::platform::host::host_os().as_str(),
        "clud_version": env!("CARGO_PKG_VERSION"),
    });
    // Sent as `client_info` inside the encrypted socket when it will be one.
    if !expected {
        for (key, value) in private.as_object().into_iter().flatten() {
            if !value.is_null() {
                client[key] = value.clone();
            }
        }
    }
    let mut body = serde_json::json!({ "client": client });
    if let Some(mode) = mode {
        body["mode"] = mode.wire().into();
    }
    body
}

fn is_proxy_unreachable_ureq(error: &ureq::Error) -> bool {
    matches!(
        error,
        ureq::Error::Transport(transport)
            if !matches!(
                transport.kind(),
                ureq::ErrorKind::ProxyUnauthorized | ureq::ErrorKind::InvalidProxyUrl
            )
    )
}

fn post_session_request(
    base: &Url,
    body: &str,
    resolver: Arc<dns::Resolver>,
    peer: Option<SocketAddr>,
    proxy: Option<&proxy_config::HttpProxy>,
) -> Result<ureq::Response, Failure> {
    let config = tls_config().map_err(Failure::Fatal)?;
    relay_agent_with_proxy(base, peer, config, proxy, move |host, port, wait| {
        resolver.with_fallback(host, port, wait, peer)
    })
    .map_err(Failure::Fatal)?
    .post(base.join("api/remote/sessions").unwrap().as_str())
    .set("Content-Type", "application/json")
    .send_string(body)
    .map_err(|error| creation_failure(&error))
}

fn post_session_with_proxy_fallback(
    base: &Url,
    body: &str,
    resolver: &Arc<dns::Resolver>,
    peer: Option<SocketAddr>,
    proxy: Option<&proxy_config::HttpProxy>,
    on_proxy_fallback: impl FnOnce(&str, &str),
) -> Result<(ureq::Response, bool), Failure> {
    let Some(proxy) = proxy else {
        let resp = post_session_request(base, body, Arc::clone(resolver), peer, None)?;
        return Ok((resp, false));
    };
    let config = tls_config().map_err(Failure::Fatal)?;
    let res_clone = Arc::clone(resolver);
    let agent = relay_agent_with_proxy(base, peer, config, Some(proxy), move |host, port, wait| {
        res_clone.with_fallback(host, port, wait, peer)
    })
    .map_err(Failure::Fatal)?;
    match agent
        .post(base.join("api/remote/sessions").unwrap().as_str())
        .set("Content-Type", "application/json")
        .send_string(body)
    {
        Ok(resp) => Ok((resp, false)),
        Err(err) if is_proxy_unreachable_ureq(&err) => {
            let reason = match &err {
                ureq::Error::Transport(t) => describe_ureq_transport(t),
                ureq::Error::Status(code, _) => format!("HTTP {code}"),
            };
            match post_session_request(base, body, Arc::clone(resolver), peer, None) {
                Ok(resp) => {
                    on_proxy_fallback(&proxy.display_endpoint(), &reason);
                    Ok((resp, true))
                }
                Err(fatal @ Failure::Fatal(_)) => Err(fatal),
                Err(Failure::Retry(direct_reason)) => {
                    let direct_detail = direct_reason
                        .strip_prefix("could not create remote session (")
                        .and_then(|s| s.strip_suffix(')'))
                        .unwrap_or(&direct_reason);
                    Err(Failure::Retry(format!(
                        "could not create remote session (proxy {}: {reason}; direct fallback: {direct_detail})",
                        proxy.display_endpoint()
                    )))
                }
            }
        }
        Err(err) => Err(creation_failure(&err)),
    }
}

fn create_once(
    base: &Url,
    mode: Option<Mode>,
    resolver: Arc<dns::Resolver>,
    peer: Option<SocketAddr>,
) -> Result<Session, Failure> {
    let fatal = |reason: &str| Failure::Fatal(reason.into());
    let expected = expects_e2e(base, std::env::var(REQUIRE_E2E).ok().as_deref());
    let private = private_description();
    let body = build_create_body(expected, mode, &private).to_string();
    let proxy = proxy_config::resolve_for_url(base);
    let (response, bypassed_proxy) = post_session_with_proxy_fallback(
        base,
        &body,
        &resolver,
        peer,
        proxy.as_ref(),
        |endpoint, reason| {
            eprintln!(
                "remote: warning: HTTP proxy {endpoint} unreachable ({reason}); \
                 falling back to direct connection."
            );
        },
    )?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(16385)
        .read_to_end(&mut bytes)
        .map_err(|_| Failure::Retry("could not read remote session".into()))?;
    if bytes.len() > 16384 {
        return Err(fatal("oversized remote session response"));
    }
    let mut session: Session =
        serde_json::from_slice(&bytes).map_err(|_| fatal("invalid remote session response"))?;
    session.e2e_required = expected || session.e2e.is_some();
    session.withheld = expected.then_some(private);
    if session.keyword.len() != 11
        || session.keyword.as_bytes()[5] != b'-'
        || !session
            .keyword
            .bytes()
            .enumerate()
            .all(|(i, b)| i == 5 || b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789".contains(&b))
    {
        return Err(fatal("invalid remote keyword"));
    }
    validate_socket_url(base, &session.ws_url).map_err(Failure::Fatal)?;
    let ws = Url::parse(&session.ws_url).map_err(|_| fatal("invalid remote WebSocket URL"))?;
    if ws
        .query_pairs()
        .find(|(k, _)| k == "token")
        .map(|(_, v)| v.into_owned())
        .as_deref()
        != Some(session.client_token.as_str())
    {
        return Err(fatal("remote session bearer does not match its socket"));
    }
    session.resolver = resolver;
    session.last_peer = Arc::new(Mutex::new(peer));
    session.proxy_bypassed = Arc::new(AtomicBool::new(bypassed_proxy));
    session.http_fallback = Arc::new(AtomicBool::new(false));
    session.ws_unreachable_streak = Arc::new(AtomicUsize::new(0));
    Ok(session)
}

fn validate_socket_url(base: &Url, text: &str) -> Result<(), String> {
    let ws = Url::parse(text).map_err(|_| "invalid remote WebSocket URL")?;
    let scheme = if base.scheme() == "https" {
        "wss"
    } else {
        "ws"
    };
    if ws.scheme() != scheme
        || ws.host_str() != base.host_str()
        || ws.port_or_known_default() != base.port_or_known_default()
        || !ws.username().is_empty()
        || ws.password().is_some()
        || ws.path() != "/ws/client"
    {
        return Err("remote WebSocket must use the session server's origin".into());
    }
    Ok(())
}

/// Why a WebSocket connection was not made.
#[derive(Debug)]
pub(super) enum ConnectError {
    /// The server answered the handshake with a non-retryable HTTP error: the
    /// token is no longer accepted (the session ended) or the request was refused.
    Refused(u16),
    /// The server answered with a retryable HTTP status (e.g. 5xx, 408, 429).
    HttpStatus(u16),
    /// The server could not be reached or the handshake did not complete.
    Unreachable(String),
    /// The socket would not be end-to-end encrypted as required, or the key
    /// exchange failed. Final: retrying cannot make it safe.
    Insecure(String),
    /// Non-retryable client/proxy configuration error (e.g. HTTP 407 proxy auth).
    Fatal(String),
}

impl From<&ConnectError> for String {
    fn from(error: &ConnectError) -> Self {
        match error {
            ConnectError::Refused(status) | ConnectError::HttpStatus(status) => {
                format!("could not connect remote session (HTTP {status})")
            }
            ConnectError::Unreachable(reason)
            | ConnectError::Insecure(reason)
            | ConnectError::Fatal(reason) => reason.clone(),
        }
    }
}

impl From<ConnectError> for String {
    fn from(error: ConnectError) -> Self {
        Self::from(&error)
    }
}

/// The session's socket URL, declaring resume support (`resume=1`): a server
/// that understands it keeps the session through a lost socket, and lets a
/// newer connection with this token replace an older one. `e2e=1` asks for an
/// encrypted socket. Servers ignore what they do not understand.
fn socket_url(session: &Session) -> String {
    format!("{}&resume=1&e2e={}", session.ws_url, e2e::VERSION)
}

/// Connect the session's socket. After it, `session` requires encryption on
/// every later socket if this one was encrypted; a plaintext socket the user
/// was not warned about yet is announced on stderr.
pub(super) fn connect(session: &mut Session) -> Result<Socket, String> {
    let host = Url::parse(&session.ws_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| "the remote server".into());
    // The same token every time; an unreachable server is retried, a refusal
    // or an unsafe socket is not.
    let mut socket = retrying(&host, || match connect_socket(session) {
        Ok(socket) => Ok(socket),
        Err(ConnectError::Unreachable(reason)) => Err(Failure::Retry(reason)),
        Err(error @ ConnectError::HttpStatus(_)) => Err(Failure::Retry(String::from(error))),
        Err(error) => Err(Failure::Fatal(String::from(error))),
    })?;
    if socket.encrypted() {
        session.e2e_required = true;
        if let Some(private) = session.withheld.take() {
            let info = serde_json::json!({"type":"client_info", "client":private});
            socket
                .send(Message::Text(info.to_string().into()))
                .map_err(|_| "remote connection lost")?;
        }
    } else {
        eprintln!(
            "remote: this server does not offer end-to-end encryption; \
             anything between you and it that terminates TLS can read this session."
        );
    }
    Ok(socket)
}

/// Run the key exchange if the server offers it (its first message), or keep
/// the first message of a server that does not, unless `session` requires it.
fn secure(
    mut wire: Wire,
    session: &Session,
    control: Option<&DialControl>,
) -> Result<Socket, ConnectError> {
    let insecure = |reason: &str| ConnectError::Insecure(reason.into());
    let first = wire
        .read_blocking(Duration::from_secs(15), control)
        .map_err(|_| ConnectError::Unreachable("remote server did not greet".into()))?;
    let event: Value = match &first {
        Message::Text(text) => serde_json::from_str(text).unwrap_or(Value::Null),
        _ => Value::Null,
    };
    let Some(offer) = e2e::parse_offer(&event).map_err(|error| insecure(&error))? else {
        if session.e2e_required {
            // Deliberate (1000): the server ends this session; it was not resumable.
            let _ = wire.close(Some(CloseFrame {
                code: CloseCode::Normal,
                reason: "".into(),
            }));
            let _ = wire.flush();
            return Err(insecure(e2e::DOWNGRADE));
        }
        wire.finish_handshake(Duration::from_secs(15), control)?;
        return Ok(Socket::plain(wire, Some(first)));
    };
    let session_id = session
        .session_id
        .as_deref()
        .ok_or_else(|| insecure("clud.bot offered encryption without a session id"))?;
    let handshake = e2e::Handshake::new().map_err(|error| insecure(&error))?;
    wire.send(Message::Text(handshake.accept().to_string().into()))
        .map_err(|_| ConnectError::Unreachable("remote connection lost".into()))?;
    wire.finish_handshake(Duration::from_secs(15), control)?;
    let channel = handshake
        .finish(session_id, &offer)
        .map_err(|error| insecure(&error))?;
    Ok(Socket {
        wire,
        channel: Some(channel),
        early: None,
        failed: false,
        backlog: false,
    })
}

pub(super) fn dial_addresses(
    resolved: std::io::Result<Vec<SocketAddr>>,
    last_peer: Option<SocketAddr>,
) -> Result<Vec<SocketAddr>, ConnectError> {
    const MAX_ADDRESSES: usize = 4;
    let mut addresses = Vec::new();
    let resolved = resolved.unwrap_or_default();
    if let Some(first) = resolved.first().copied() {
        let (mut preferred, mut alternate): (Vec<_>, Vec<_>) = resolved
            .into_iter()
            .partition(|address| address.is_ipv6() == first.is_ipv6());
        preferred.reverse();
        alternate.reverse();
        while addresses.len() < MAX_ADDRESSES && (!preferred.is_empty() || !alternate.is_empty()) {
            for family in [&mut preferred, &mut alternate] {
                if addresses.len() == MAX_ADDRESSES {
                    break;
                }
                while let Some(address) = family.pop() {
                    if !addresses.contains(&address) {
                        addresses.push(address);
                        break;
                    }
                }
            }
        }
    }
    if let Some(peer) = last_peer.filter(|peer| !addresses.contains(peer)) {
        if addresses.len() == MAX_ADDRESSES {
            addresses.pop();
        }
        addresses.push(peer);
    }
    if addresses.is_empty() {
        return Err(ConnectError::Unreachable(
            "cannot resolve remote host".into(),
        ));
    }
    Ok(addresses)
}

const PEER_LOCK_BUDGET: Duration = Duration::from_millis(25);
const PEER_HOLD_BUDGET: Duration = Duration::from_millis(100);

pub(super) fn last_peer(session: &Session) -> Option<SocketAddr> {
    session
        .last_peer
        .lock_for(Deadline::after(PEER_LOCK_BUDGET), PEER_HOLD_BUDGET)
        .ok()
        .and_then(|peer| *peer)
}

pub(super) fn dns_wait(peer: Option<SocketAddr>) -> Duration {
    if peer.is_some() {
        Duration::from_millis(500)
    } else {
        Duration::from_secs(5)
    }
}

pub(super) struct DialControl {
    pub deadline: Instant,
    pub cancelled: Arc<AtomicBool>,
}

impl DialControl {
    pub(super) fn stopped(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed) || Instant::now() >= self.deadline
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransportMode {
    Auto,
    WebSocketOnly,
    HttpChunkedOnly,
}

fn transport_mode(value: Option<&str>) -> TransportMode {
    match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("ws" | "websocket") => TransportMode::WebSocketOnly,
        Some("http" | "sse" | "chunked") => TransportMode::HttpChunkedOnly,
        _ => TransportMode::Auto,
    }
}

/// Whether a failed WebSocket connection should trigger an HTTPS chunked
/// streaming fallback attempt now. Explicit HTTP upgrade refusals (400/403/
/// 405/426/451 or 5xx gateway errors) fall back immediately; a single transient
/// TCP drop retries WebSocket once first so a flaky link does not downgrade on
/// one lost packet.
fn should_try_http_fallback(session: &Session, error: &ConnectError) -> bool {
    match error {
        ConnectError::Refused(code) => matches!(code, 400 | 403 | 405 | 426 | 451),
        ConnectError::HttpStatus(code) if (500..600).contains(code) => true,
        ConnectError::HttpStatus(_) | ConnectError::Unreachable(_) => {
            session
                .ws_unreachable_streak
                .fetch_add(1, Ordering::Relaxed)
                + 1
                >= 2
        }
        ConnectError::Insecure(_) | ConnectError::Fatal(_) => false,
    }
}

pub(super) fn connect_socket(session: &Session) -> Result<Socket, ConnectError> {
    dial(session, None)
}

pub(super) fn reconnect_socket(
    session: &Session,
    control: &DialControl,
) -> Result<Socket, ConnectError> {
    dial(session, Some(control))
}

fn connect_http_stream_with_proxy(
    session: &Session,
    proxy: Option<&proxy_config::HttpProxy>,
    control: Option<&DialControl>,
) -> Result<Socket, ConnectError> {
    let config = tls_config().map_err(ConnectError::Unreachable)?;
    let wire = http_stream::HttpStreamWire::connect(session, config, proxy, control)?;
    secure(Wire::HttpChunked(Box::new(wire)), session, control)
}

fn dial_ws_with_proxy(
    session: &Session,
    proxy: Option<&proxy_config::HttpProxy>,
    control: Option<&DialControl>,
) -> Result<Socket, ConnectError> {
    let peer = last_peer(session);
    // Never resolve proxy hostnames through `session.resolver`: it caches a
    // single unkeyed `previous` address list for the direct relay host.
    let proxy_resolver = proxy.is_some().then(dns::Resolver::default);
    connect_socket_with_proxy(
        session,
        |host, port, wait| match &proxy_resolver {
            Some(resolver) => resolver.with_fallback(host, port, wait, None),
            None => session.resolver.with_fallback(host, port, wait, peer),
        },
        tls_config,
        proxy,
        control,
    )
}

fn dial_with_transport_fallback(
    session: &Session,
    mode: TransportMode,
    proxy: Option<&proxy_config::HttpProxy>,
    control: Option<&DialControl>,
    on_http_fallback: impl FnOnce(&str),
) -> Result<Socket, ConnectError> {
    match mode {
        TransportMode::WebSocketOnly => dial_ws_with_proxy(session, proxy, control),
        TransportMode::HttpChunkedOnly => {
            if !session.http_fallback.swap(true, Ordering::Relaxed) {
                eprintln!("remote: warning: using HTTPS chunked streaming ({TRANSPORT_ENV}=http).");
            }
            connect_http_stream_with_proxy(session, proxy, control)
        }
        TransportMode::Auto => {
            if session.http_fallback.load(Ordering::Relaxed) {
                return match connect_http_stream_with_proxy(session, proxy, control) {
                    Ok(socket) => Ok(socket),
                    Err(
                        terminal @ (ConnectError::Refused(_)
                        | ConnectError::Insecure(_)
                        | ConnectError::Fatal(_)),
                    ) => Err(terminal),
                    Err(http_err) => match dial_ws_with_proxy(session, proxy, control) {
                        Ok(socket) => Ok(socket),
                        Err(
                            terminal @ (ConnectError::Refused(_)
                            | ConnectError::Insecure(_)
                            | ConnectError::Fatal(_)),
                        ) => Err(terminal),
                        Err(ConnectError::Unreachable(_) | ConnectError::HttpStatus(_)) => {
                            Err(http_err)
                        }
                    },
                };
            }
            match dial_ws_with_proxy(session, proxy, control) {
                Ok(socket) => {
                    session.ws_unreachable_streak.store(0, Ordering::Relaxed);
                    Ok(socket)
                }
                Err(ws_err) if should_try_http_fallback(session, &ws_err) => {
                    let ws_reason = sanitize_diagnostic(&String::from(&ws_err));
                    match connect_http_stream_with_proxy(session, proxy, control) {
                        Ok(socket) => {
                            if !session.http_fallback.swap(true, Ordering::Relaxed) {
                                on_http_fallback(&ws_reason);
                            }
                            Ok(socket)
                        }
                        Err(
                            http_err @ (ConnectError::Refused(_)
                            | ConnectError::Insecure(_)
                            | ConnectError::Fatal(_)),
                        ) => Err(http_err),
                        Err(ConnectError::Unreachable(_) | ConnectError::HttpStatus(_)) => {
                            Err(ws_err)
                        }
                    }
                }
                Err(ws_err) => Err(ws_err),
            }
        }
    }
}

fn dial(session: &Session, control: Option<&DialControl>) -> Result<Socket, ConnectError> {
    let mode = transport_mode(std::env::var(TRANSPORT_ENV).ok().as_deref());
    let proxy = if session.proxy_bypassed.load(Ordering::Relaxed) {
        None
    } else {
        Url::parse(&session.ws_url)
            .ok()
            .and_then(|url| proxy_config::resolve_for_url(&url))
    };
    let warn_http = |reason: &str| {
        eprintln!(
            "remote: warning: WebSocket connection failed ({reason}); \
             falling back to HTTPS chunked streaming."
        );
    };
    let Some(proxy) = proxy else {
        return dial_with_transport_fallback(session, mode, None, control, warn_http);
    };
    match dial_with_transport_fallback(session, mode, Some(&proxy), control, warn_http) {
        Ok(socket) => Ok(socket),
        Err(proxy_err @ (ConnectError::Unreachable(_) | ConnectError::HttpStatus(_))) => {
            let proxy_reason = String::from(&proxy_err);
            match dial_with_transport_fallback(session, mode, None, control, warn_http) {
                Ok(socket) => {
                    if !session.proxy_bypassed.swap(true, Ordering::Relaxed) {
                        let detail = sanitize_diagnostic(&proxy_reason);
                        eprintln!(
                            "remote: warning: HTTP proxy {} unreachable ({detail}); \
                             falling back to direct connection.",
                            proxy.display_endpoint()
                        );
                    }
                    Ok(socket)
                }
                Err(
                    direct @ (ConnectError::Insecure(_)
                    | ConnectError::Refused(_)
                    | ConnectError::Fatal(_)),
                ) => Err(direct),
                Err(ConnectError::Unreachable(_) | ConnectError::HttpStatus(_)) => Err(proxy_err),
            }
        }
        Err(other) => Err(other),
    }
}

#[cfg(test)]
pub(super) fn connect_socket_with(
    session: &Session,
    resolve: impl FnOnce(&str, u16, Duration) -> io::Result<Vec<SocketAddr>>,
    tls_config: impl FnOnce() -> Result<Arc<ureq::rustls::ClientConfig>, String>,
    control: Option<&DialControl>,
) -> Result<Socket, ConnectError> {
    connect_socket_with_proxy(session, resolve, tls_config, None, control)
}

fn resolve_dial_candidates(
    host: &str,
    port: u16,
    peer: Option<SocketAddr>,
    proxy: Option<&proxy_config::HttpProxy>,
    resolve: impl FnOnce(&str, u16, Duration) -> io::Result<Vec<SocketAddr>>,
    control: Option<&DialControl>,
) -> Result<Vec<SocketAddr>, ConnectError> {
    let (dial_host, dial_port, fallback_peer) = match proxy {
        Some(proxy) => (proxy.host.as_str(), proxy.port, None),
        None => (host, port, peer),
    };
    let mut wait = dns_wait(fallback_peer);
    if let Some(control) = control {
        wait = wait.min(control.deadline.saturating_duration_since(Instant::now()));
    }
    let resolved = resolve(dial_host, dial_port, wait);
    dial_addresses(resolved, fallback_peer)
}

fn remember_verified_peer(url: &Url, address: SocketAddr, session: &Session) {
    if url.scheme() != "wss" {
        return;
    }
    if let Ok(mut peer) = session
        .last_peer
        .lock_for(Deadline::after(PEER_LOCK_BUDGET), PEER_HOLD_BUDGET)
    {
        *peer = Some(address);
    }
    if let Some(cache) = PeerCache::for_url(url) {
        cache.remember(address);
    }
}

pub(super) fn connect_socket_with_proxy(
    session: &Session,
    resolve: impl FnOnce(&str, u16, Duration) -> io::Result<Vec<SocketAddr>>,
    tls_config: impl FnOnce() -> Result<Arc<ureq::rustls::ClientConfig>, String>,
    proxy: Option<&proxy_config::HttpProxy>,
    control: Option<&DialControl>,
) -> Result<Socket, ConnectError> {
    let ws_url = socket_url(session);
    let unreachable = |reason: &str| ConnectError::Unreachable(reason.into());
    let check_running = || {
        if control.is_some_and(DialControl::stopped) {
            return Err(unreachable("remote reconnect ended"));
        }
        Ok(())
    };
    check_running()?;
    let url = Url::parse(&ws_url).map_err(|_| unreachable("invalid remote WebSocket URL"))?;
    let host = url
        .host_str()
        .ok_or_else(|| unreachable("missing remote host"))?
        .trim_matches(['[', ']']);
    let port = url
        .port_or_known_default()
        .ok_or_else(|| unreachable("missing remote port"))?;
    let candidates =
        resolve_dial_candidates(host, port, last_peer(session), proxy, resolve, control)?;
    check_running()?;
    let config = if url.scheme() == "wss" {
        Some(tls_config().map_err(ConnectError::Unreachable)?)
    } else {
        None
    };
    let mut deadline = Instant::now() + Duration::from_secs(15);
    if let Some(control) = control {
        deadline = deadline.min(control.deadline);
    }
    let upgrade_timeout = if candidates.len() > 1 {
        Duration::from_secs(5)
    } else {
        Duration::from_secs(15)
    };
    let streams = race_candidates(candidates, host, port, config, proxy.cloned(), deadline);
    let mut reason = "cannot reach remote host".into();
    loop {
        check_running()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let wait = if control.is_some() {
            remaining.min(Duration::from_millis(100))
        } else {
            remaining
        };
        let outcome = match streams.ready.recv_timeout(wait) {
            Ok(outcome) => outcome,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let (address, mut stream) = match outcome {
            Ok(candidate) => candidate,
            Err((fatal, error)) => {
                if fatal {
                    return Err(ConnectError::Fatal(error));
                }
                reason = error;
                continue;
            }
        };
        check_running()?;
        stream.set_deadline(deadline.min(Instant::now() + upgrade_timeout));
        match upgrade(&ws_url, stream, session, control) {
            Ok(socket) => {
                check_running()?;
                if proxy.is_none() {
                    remember_verified_peer(&url, address, session);
                }
                return Ok(socket);
            }
            Err(ConnectError::Unreachable(error)) => reason = error,
            Err(error) => return Err(error),
        }
    }
    Err(ConnectError::Unreachable(reason))
}

struct CandidateRace {
    ready: mpsc::Receiver<Result<(SocketAddr, tls::Stream), (bool, String)>>,
    finished: Arc<AtomicBool>,
}

impl Drop for CandidateRace {
    fn drop(&mut self) {
        self.finished.store(true, Ordering::Relaxed);
    }
}

/// Candidates may complete TCP, proxy CONNECT, and TLS in parallel. Only the
/// caller can present the bearer token and replace the relay's current socket.
fn race_candidates(
    addresses: Vec<SocketAddr>,
    host: &str,
    port: u16,
    config: Option<Arc<ureq::rustls::ClientConfig>>,
    proxy: Option<proxy_config::HttpProxy>,
    deadline: Instant,
) -> CandidateRace {
    let (ready, streams) = mpsc::channel();
    let finished = Arc::new(AtomicBool::new(false));
    for (position, address) in addresses.into_iter().enumerate() {
        let ready = ready.clone();
        let host = host.to_owned();
        let config = config.clone();
        let proxy = proxy.clone();
        let finished = Arc::clone(&finished);
        std::thread::spawn(move || {
            // A short head start preserves the system resolver's preference.
            std::thread::sleep(Duration::from_millis(250 * position as u64));
            if finished.load(Ordering::Relaxed) {
                return;
            }
            match preconnect(address, &host, port, config, proxy.as_ref(), deadline) {
                Ok(stream) => {
                    let _ = ready.send(Ok((address, stream)));
                }
                Err(error) => {
                    let fatal = error.kind() == io::ErrorKind::PermissionDenied;
                    let detail = sanitize_diagnostic(&error.to_string());
                    let _ =
                        ready.send(Err((fatal, format!("cannot reach remote host ({detail})"))));
                }
            }
        });
    }
    CandidateRace {
        ready: streams,
        finished,
    }
}

fn preconnect(
    address: SocketAddr,
    host: &str,
    port: u16,
    config: Option<Arc<ureq::rustls::ClientConfig>>,
    proxy: Option<&proxy_config::HttpProxy>,
    deadline: Instant,
) -> io::Result<tls::Stream> {
    let timeout = deadline.saturating_duration_since(Instant::now());
    if timeout.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    let budget = Deadline::at(deadline);
    let mut tcp = DeadlineTcpStream::from_stream(
        TcpStream::connect_timeout(&address, timeout)?,
        budget,
        budget,
    );
    if let Some(proxy) = proxy {
        proxy_config::tunnel_connect(&mut tcp, host, port, proxy, USER_AGENT)?;
    }
    if let Some(config) = config {
        let mut stream = tls::TlsStream::new(config, host, tcp)?;
        stream.flush()?;
        Ok(tls::Stream::Tls(Box::new(stream)))
    } else {
        Ok(tls::Stream::Plain(tcp))
    }
}

fn build_ws_request(ws_url: &str) -> Result<tungstenite::handshake::client::Request, ConnectError> {
    use tungstenite::client::IntoClientRequest;
    use tungstenite::http::header::{HeaderValue, USER_AGENT as UA_HEADER};

    let mut request = ws_url
        .into_client_request()
        .map_err(|_| ConnectError::Unreachable("invalid remote WebSocket URL".into()))?;
    if let Ok(value) = HeaderValue::from_str(USER_AGENT) {
        request.headers_mut().insert(UA_HEADER, value);
    }
    Ok(request)
}

fn classify_handshake_error(
    error: tungstenite::HandshakeError<tungstenite::ClientHandshake<tls::Stream>>,
) -> ConnectError {
    match error {
        tungstenite::HandshakeError::Failure(tungstenite::Error::Http(response)) => {
            let status = response.status().as_u16();
            if !response.status().is_server_error() && !matches!(status, 408 | 429) {
                ConnectError::Refused(status)
            } else {
                ConnectError::HttpStatus(status)
            }
        }
        tungstenite::HandshakeError::Failure(tungstenite::Error::Io(io_err)) => {
            ConnectError::Unreachable(format!(
                "could not connect remote session ({})",
                sanitize_diagnostic(&io_err.to_string())
            ))
        }
        tungstenite::HandshakeError::Failure(other) => ConnectError::Unreachable(format!(
            "could not connect remote session ({})",
            sanitize_diagnostic(&other.to_string())
        )),
        tungstenite::HandshakeError::Interrupted(_) => ConnectError::Unreachable(
            "could not connect remote session (handshake interrupted)".into(),
        ),
    }
}

fn upgrade(
    ws_url: &str,
    stream: tls::Stream,
    session: &Session,
    control: Option<&DialControl>,
) -> Result<Socket, ConnectError> {
    let config = tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(128 * 1024))
        .max_frame_size(Some(128 * 1024));
    let request = build_ws_request(ws_url)?;
    // One upgrade at a time. Redirects are never followed.
    let (socket, _) = tungstenite::client::client_with_config(request, stream, Some(config))
        .map_err(classify_handshake_error)?;
    secure(Wire::WebSocket(Box::new(socket)), session, control)
}

fn relay_agent(
    base: &Url,
    resolver: Arc<dns::Resolver>,
    peer: Option<SocketAddr>,
    bypass_proxy: bool,
) -> Result<ureq::Agent, String> {
    let proxy = (!bypass_proxy)
        .then(|| proxy_config::resolve_for_url(base))
        .flatten();
    relay_agent_with_proxy(
        base,
        peer,
        tls_config()?,
        proxy.as_ref(),
        move |host, port, wait| resolver.with_fallback(host, port, wait, peer),
    )
}

#[cfg(test)]
pub(super) fn relay_agent_with(
    base: &Url,
    peer: Option<SocketAddr>,
    config: Arc<ureq::rustls::ClientConfig>,
    resolve: impl Fn(&str, u16, Duration) -> io::Result<Vec<SocketAddr>> + Send + Sync + 'static,
) -> Result<ureq::Agent, String> {
    relay_agent_with_proxy(base, peer, config, None, resolve)
}

pub(super) fn relay_agent_with_proxy(
    base: &Url,
    peer: Option<SocketAddr>,
    config: Arc<ureq::rustls::ClientConfig>,
    proxy: Option<&proxy_config::HttpProxy>,
    resolve: impl Fn(&str, u16, Duration) -> io::Result<Vec<SocketAddr>> + Send + Sync + 'static,
) -> Result<ureq::Agent, String> {
    let host = base.host_str().ok_or("missing remote host")?.to_owned();
    let port = base.port_or_known_default().ok_or("missing remote port")?;
    let netloc = format!("{host}:{port}");
    let mut builder = ureq::AgentBuilder::new()
        .user_agent(USER_AGENT)
        .tls_config(config)
        .resolver(move |lookup: &str| {
            if lookup != netloc {
                // A configured HTTP proxy has a separate DNS name and must
                // never use the remembered relay address.
                return lookup.to_socket_addrs().map(Iterator::collect);
            }
            let addresses = resolve(host.trim_matches(['[', ']']), port, dns_wait(peer));
            dial_addresses(addresses, peer).map_err(|error| io::Error::other(String::from(error)))
        })
        .redirects(0)
        .timeout(Duration::from_secs(15));
    if let Some(proxy) = proxy {
        let parsed = ureq::Proxy::new(&proxy.ureq_url).map_err(|_| {
            format!(
                "invalid HTTP proxy configuration ({})",
                proxy.display_endpoint()
            )
        })?;
        builder = builder.proxy(parsed);
    }
    Ok(builder.build())
}

pub(super) fn terminal_status(base: &Url, session: &Session) -> Option<String> {
    let bypassed = session.proxy_bypassed.load(Ordering::Relaxed);
    let has_proxy = !bypassed && proxy_config::resolve_for_url(base).is_some();
    let url = base.join("api/remote/status").ok()?;
    let call_status = |bypass: bool| -> Option<Result<ureq::Response, ureq::Error>> {
        let agent = relay_agent(
            base,
            Arc::clone(&session.resolver),
            last_peer(session),
            bypass,
        )
        .ok()?;
        Some(
            agent
                .get(url.as_str())
                .query("keyword", &session.keyword)
                .call(),
        )
    };
    let response = match call_status(bypassed)? {
        Ok(response) => response,
        Err(ureq::Error::Status(404, _)) => return Some("expired".to_owned()),
        Err(err) if has_proxy && is_proxy_unreachable_ureq(&err) => match call_status(true)? {
            Ok(response) => response,
            Err(ureq::Error::Status(404, _)) => return Some("expired".to_owned()),
            Err(_) => return None,
        },
        Err(_) => return None,
    };
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(4097)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > 4096 {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    value["state"].as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_mode_keeps_unknown_text() {
        crate::wire_enum::assert_wire_round_trip(SessionMode::known());
    }

    #[test]
    fn requires_secure_same_origin_transport() {
        let base = base_url("clud.bot").unwrap();
        assert_eq!(base.as_str(), "https://clud.bot/");
        assert!(base_url("http://clud.bot").is_err());
        assert!(base_url("https://user:password@clud.bot").is_err());
        assert!(base_url("http://127.0.0.1:8080").is_ok());
        assert!(validate_socket_url(&base, "wss://other.example/ws/client?token=secret").is_err());
        assert!(validate_socket_url(&base, "ws://clud.bot/ws/client?token=secret").is_err());
        assert!(validate_socket_url(&base, "wss://clud.bot/ws/client?token=secret").is_ok());
    }

    #[test]
    fn clud_bot_always_requires_encryption_and_others_may_opt_in() {
        let bot = base_url("clud.bot").unwrap();
        assert!(expects_e2e(&bot, None));
        assert!(expects_e2e(
            &base_url("https://clud.bot").unwrap(),
            Some("0")
        ));
        let other = base_url("https://example.com").unwrap();
        assert!(!expects_e2e(&other, None));
        assert!(!expects_e2e(&other, Some("0")));
        assert!(expects_e2e(&other, Some("1")));
        // A look-alike host is not clud.bot.
        assert!(!expects_e2e(
            &base_url("https://clud.bot.example").unwrap(),
            None
        ));
    }

    #[test]
    fn the_startup_window_is_a_minute_and_can_only_be_shortened() {
        assert_eq!(startup_window(None), STARTUP_WINDOW);
        assert_eq!(startup_window(Some("5")), Duration::from_secs(5));
        assert_eq!(startup_window(Some("0")), Duration::from_secs(1));
        assert_eq!(startup_window(Some("3600")), STARTUP_WINDOW);
        assert_eq!(startup_window(Some("later")), STARTUP_WINDOW);
    }

    #[test]
    fn only_a_network_failure_or_an_overloaded_server_is_retried() {
        let status = |code| {
            let response = ureq::Response::new(code, "status", "").unwrap();
            ureq::Error::Status(code, response)
        };
        for code in [408, 429, 500, 502, 503] {
            assert!(
                matches!(creation_failure(&status(code)), Failure::Retry(_)),
                "{code}"
            );
        }
        for code in [400, 401, 403, 404, 422] {
            assert!(
                matches!(creation_failure(&status(code)), Failure::Fatal(_)),
                "{code}"
            );
        }
    }

    #[test]
    fn retrying_stops_at_success_a_fatal_failure_or_the_window() {
        let mut calls = 0;
        let value = retrying("h", || {
            calls += 1;
            if calls < 3 {
                Err(Failure::Retry("down".into()))
            } else {
                Ok(7)
            }
        });
        assert_eq!((value, calls), (Ok(7), 3));
        let mut calls = 0;
        let fatal: Result<(), _> = retrying("h", || {
            calls += 1;
            Err(Failure::Fatal("refused".into()))
        });
        assert_eq!((fatal, calls), (Err("refused".into()), 1));
    }

    #[test]
    fn an_idle_loop_backs_off_to_its_ceiling_and_wakes_fast_after_activity() {
        let mut idle = Idle::new();
        assert_eq!(idle.next(), Idle::FIRST);
        assert_eq!(idle.next(), Idle::FIRST * 2);
        for _ in 0..10 {
            assert!(idle.next() <= Idle::CEILING);
        }
        assert_eq!(idle.next(), Idle::CEILING);
        idle.active();
        assert_eq!(idle.next(), Idle::FIRST);
    }

    #[test]
    fn a_write_the_network_cannot_take_yet_is_queued_not_failed() {
        let blocked = std::io::Error::from(std::io::ErrorKind::WouldBlock);
        assert!(!queued(Err(tungstenite::Error::Io(blocked))).unwrap());
        assert!(queued(Ok(())).unwrap());
        let reset = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        assert!(queued(Err(tungstenite::Error::Io(reset))).is_err());
        // A timeout is not a would-block: only a non-blocking socket is retried.
        let timed_out = std::io::Error::from(std::io::ErrorKind::TimedOut);
        assert!(queued(Err(tungstenite::Error::Io(timed_out))).is_err());
    }

    #[test]
    fn cancellation_during_dns_prevents_an_upgrade() {
        let url = Url::parse("wss://example.test/ws/client?token=test").unwrap();
        let session: Session = serde_json::from_value(serde_json::json!({
            "keyword": "ABCDE-FGH23",
            "ws_url": url.as_str(),
            "client_token": "test",
        }))
        .unwrap();
        let control = DialControl {
            deadline: Instant::now() + Duration::from_secs(5),
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let result = connect_socket_with(
            &session,
            |_, _, _| {
                control.cancelled.store(true, Ordering::Relaxed);
                Ok(vec!["192.0.2.42:443".parse().unwrap()])
            },
            || panic!("a cancelled dial must not start TLS"),
            Some(&control),
        );
        assert!(matches!(result, Err(ConnectError::Unreachable(_))));
    }

    #[test]
    fn an_expired_resume_window_prevents_dns_and_dial() {
        let session: Session = serde_json::from_value(serde_json::json!({
            "keyword": "ABCDE-FGH23",
            "ws_url": "wss://example.test/ws/client?token=test",
            "client_token": "test",
        }))
        .unwrap();
        let control = DialControl {
            deadline: Instant::now(),
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let result = connect_socket_with(
            &session,
            |_, _, _| panic!("an expired dial must not resolve"),
            || panic!("an expired dial must not start TLS"),
            Some(&control),
        );
        assert!(matches!(result, Err(ConnectError::Unreachable(_))));
    }

    #[test]
    fn address_selection_interleaves_families_before_applying_the_dial_limit() {
        let v6: Vec<SocketAddr> = (1..=4)
            .map(|suffix| format!("[2001:db8::{suffix}]:443").parse().unwrap())
            .collect();
        let v4: Vec<SocketAddr> = (1..=4)
            .map(|suffix| format!("192.0.2.{suffix}:443").parse().unwrap())
            .collect();
        for (preferred, alternate) in [(&v6, &v4), (&v4, &v6)] {
            let resolved = preferred.iter().chain(alternate).copied().collect();
            assert_eq!(
                dial_addresses(Ok(resolved), None).unwrap(),
                [preferred[0], alternate[0], preferred[1], alternate[1]]
            );
        }
    }

    #[test]
    fn reconnect_uses_a_previous_address_when_dns_fails_or_returns_no_records() {
        let previous = "192.0.2.42:443".parse().unwrap();
        let fresh = "[2001:db8::1]:443".parse().unwrap();
        let failure = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert_eq!(
            dial_addresses(Err(failure), Some(previous)).unwrap(),
            [previous]
        );
        assert_eq!(
            dial_addresses(Ok(vec![]), Some(previous)).unwrap(),
            [previous]
        );
        assert_eq!(
            dial_addresses(Ok(vec![fresh, previous]), Some(previous)).unwrap(),
            [fresh, previous]
        );
        assert!(dial_addresses(Ok(vec![]), None).is_err());
    }

    #[test]
    fn the_socket_url_asks_for_resume_and_encryption() {
        let session: Session = serde_json::from_value(serde_json::json!({
            "keyword": "ABCDE-FGH23",
            "ws_url": "wss://clud.bot/ws/client?token=t",
            "client_token": "t",
        }))
        .unwrap();
        assert_eq!(
            socket_url(&session),
            "wss://clud.bot/ws/client?token=t&resume=1&e2e=1"
        );
        // An old server's response: nothing says it offers encryption.
        assert!(!session.e2e_required && session.e2e.is_none());
    }

    #[test]
    fn the_computer_name_prefers_the_os_and_skips_blank_fallbacks() {
        let env = |a: Option<&str>, b: Option<&str>| [a.map(Into::into), b.map(Into::into)];
        assert_eq!(
            computer_name(Some("box".into()), &env(Some("x"), None)),
            "box"
        );
        // bash's unexported HOSTNAME is usually absent; COMPUTERNAME is Windows.
        assert_eq!(computer_name(None, &env(None, Some("WIN-PC"))), "WIN-PC");
        assert_eq!(
            computer_name(Some("  ".into()), &env(Some(""), Some("pc"))),
            "pc"
        );
        assert_eq!(computer_name(None, &env(None, None)), "");
    }

    #[test]
    fn the_user_is_the_home_folder_name() {
        use std::path::Path;
        assert_eq!(
            home_folder_name(Some(Path::new("/home/niteris"))).as_deref(),
            Some("niteris")
        );
        assert_eq!(home_folder_name(Some(Path::new("/"))), None);
        assert_eq!(home_folder_name(None), None);
    }

    #[test]
    fn the_private_description_names_this_computer() {
        let private = private_description();
        assert!(
            !private["host"].as_str().unwrap_or_default().is_empty(),
            "{private}"
        );
        assert!(
            private.get("user").is_some() && private.get("cwd").is_some(),
            "{private}"
        );
    }

    #[test]
    fn issue_3353_create_body_omits_null_private_client_fields() {
        let private = serde_json::json!({
            "host": "minimal-container",
            "user": null,
            "cwd": null,
        });
        let body = build_create_body(false, None, &private);
        let client = body["client"].as_object().unwrap();
        assert_eq!(
            client.get("host").and_then(Value::as_str),
            Some("minimal-container")
        );
        assert!(
            !client.contains_key("user"),
            "null user must be omitted: {body}"
        );
        assert!(
            !client.contains_key("cwd"),
            "null cwd must be omitted: {body}"
        );
    }

    #[test]
    fn issue_3380_tls_config_survives_panicking_windows_cert_loader() {
        let warned_panic = std::cell::Cell::new(0usize);
        let _config = tls_config_with::<Vec<ureq::rustls::pki_types::CertificateDer<'static>>>(
            || panic!("simulated rustls-native-certs windows CertStore unwrap panic"),
            || warned_panic.set(warned_panic.get() + 1),
        )
        .expect("tls_config_with must fall back to bundled webpki roots on OS cert store panic");
        assert_eq!(
            warned_panic.get(),
            1,
            "cert store panic must emit fallback warning"
        );

        let warned_err = std::cell::Cell::new(0usize);
        let _config = tls_config_with(
            || {
                (
                    Vec::<ureq::rustls::pki_types::CertificateDer<'static>>::new(),
                    2,
                )
            },
            || warned_err.set(warned_err.get() + 1),
        )
        .expect("tls_config_with must fall back when native cert store errors with 0 certs");
        assert_eq!(
            warned_err.get(),
            1,
            "0 native certs with errors must emit fallback warning"
        );

        let warned_ok = std::cell::Cell::new(0usize);
        let _config = tls_config_with(
            || {
                (
                    Vec::<ureq::rustls::pki_types::CertificateDer<'static>>::new(),
                    0,
                )
            },
            || warned_ok.set(warned_ok.get() + 1),
        )
        .unwrap();
        assert_eq!(warned_ok.get(), 0, "0 errors must not warn");
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn issue_3380_websocket_upgrade_sends_clud_user_agent_header() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (ua_tx, ua_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept_hdr(
                stream,
                |req: &tungstenite::handshake::server::Request,
                 resp: tungstenite::handshake::server::Response| {
                    let ua = req
                        .headers()
                        .get("user-agent")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    let _ = ua_tx.send(ua);
                    Ok(resp)
                },
            )
            .unwrap();
            ws.send(Message::Text(
                r#"{"type":"hello","state":"pending"}"#.into(),
            ))
            .unwrap();
            let _ = ws.close(None);
        });
        let session: Session = serde_json::from_value(serde_json::json!({
            "keyword": "ABCDE-FGH23",
            "ws_url": format!("ws://{addr}/ws/client?token=secret-token-3380"),
            "client_token": "secret-token-3380",
        }))
        .unwrap();
        let mut socket =
            connect_socket_with_proxy(&session, |_, _, _| Ok(vec![addr]), tls_config, None, None)
                .unwrap();
        let greeting = socket.read().unwrap();
        assert!(matches!(greeting, Message::Text(_)));
        let observed_ua = ua_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(observed_ua.as_deref(), Some(USER_AGENT));
        server.join().unwrap();
    }

    #[test]
    fn issue_3380_websocket_tunnels_through_http_connect_proxy_and_skips_peer_cache() {
        let origin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let origin_thread = std::thread::spawn(move || {
            let (stream, _) = origin.accept().unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            ws.send(Message::Text(
                r#"{"type":"hello","state":"pending"}"#.into(),
            ))
            .unwrap();
            let _ = ws.close(None);
        });

        let proxy_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let (req_tx, req_rx) = mpsc::channel();
        let proxy_thread = std::thread::spawn(move || {
            let (mut client, _) = proxy_listener.accept().unwrap();
            let mut header = Vec::new();
            let mut byte = [0u8; 1];
            while !header.ends_with(b"\r\n\r\n") {
                client.read_exact(&mut byte).unwrap();
                header.push(byte[0]);
            }
            let _ = req_tx.send(String::from_utf8_lossy(&header).into_owned());
            let mut upstream = TcpStream::connect(origin_addr).unwrap();
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .unwrap();
            client.flush().unwrap();
            let mut c_read = client.try_clone().unwrap();
            let mut u_write = upstream.try_clone().unwrap();
            let fwd = std::thread::spawn(move || {
                let _ = io::copy(&mut c_read, &mut u_write);
                let _ = u_write.shutdown(std::net::Shutdown::Write);
            });
            let _ = io::copy(&mut upstream, &mut client);
            let _ = client.shutdown(std::net::Shutdown::Write);
            let _ = fwd.join();
        });

        let proxy =
            proxy_config::parse_http_proxy(&format!("http://alice:proxy-pass-3380@{proxy_addr}"))
                .unwrap();
        let session: Session = serde_json::from_value(serde_json::json!({
            "keyword": "ABCDE-FGH23",
            "ws_url": format!("ws://{origin_addr}/ws/client?token=bearer-secret-3380"),
            "client_token": "bearer-secret-3380",
        }))
        .unwrap();
        let mut socket = connect_socket_with_proxy(
            &session,
            |host, port, _| {
                assert_eq!(host, proxy_addr.ip().to_string());
                assert_eq!(port, proxy_addr.port());
                Ok(vec![proxy_addr])
            },
            tls_config,
            Some(&proxy),
            None,
        )
        .unwrap();
        let greeting = socket.read().unwrap();
        assert!(matches!(greeting, Message::Text(_)));
        assert_eq!(
            last_peer(&session),
            None,
            "proxy address must never be cached as the direct relay peer"
        );
        let connect_req = req_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            connect_req.starts_with(&format!("CONNECT {origin_addr} HTTP/1.1\r\n")),
            "{connect_req}"
        );
        assert!(
            connect_req.contains(&format!("User-Agent: {USER_AGENT}\r\n")),
            "{connect_req}"
        );
        assert!(
            connect_req.contains("Proxy-Authorization: Basic "),
            "{connect_req}"
        );
        drop(socket);
        proxy_thread.join().unwrap();
        origin_thread.join().unwrap();
    }

    #[test]
    fn issue_3380_proxy_407_and_http_errors_surface_redacted_diagnostics() {
        let proxy_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_thread = std::thread::spawn(move || {
            let (mut client, _) = proxy_listener.accept().unwrap();
            let mut header = Vec::new();
            let mut byte = [0u8; 1];
            while !header.ends_with(b"\r\n\r\n") {
                client.read_exact(&mut byte).unwrap();
                header.push(byte[0]);
            }
            let _ = client.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n");
            let _ = client.flush();
        });
        let proxy =
            proxy_config::parse_http_proxy(&format!("http://bob:ultra-secret-pw@{proxy_addr}"))
                .unwrap();
        let session: Session = serde_json::from_value(serde_json::json!({
            "keyword": "ABCDE-FGH23",
            "ws_url": "ws://127.0.0.1:1/ws/client?token=ct_super_secret_token",
            "client_token": "ct_super_secret_token",
        }))
        .unwrap();
        let err = connect_socket_with_proxy(
            &session,
            |_, _, _| Ok(vec![proxy_addr]),
            tls_config,
            Some(&proxy),
            None,
        )
        .err()
        .expect("407 must fail connect");
        assert!(
            matches!(err, ConnectError::Fatal(_)),
            "HTTP 407 must be fatal (no 60s retry stall), got {err:?}"
        );
        let msg = String::from(err);
        assert!(msg.contains("HTTP 407"), "expected HTTP 407 in {msg:?}");
        assert!(
            !msg.contains("ultra-secret-pw") && !msg.contains("ct_super_secret_token"),
            "diagnostic must redact secrets: {msg:?}"
        );
        proxy_thread.join().unwrap();

        let status_429 = ureq::Error::Status(
            429,
            ureq::Response::new(429, "Too Many Requests", "").unwrap(),
        );
        match creation_failure(&status_429) {
            Failure::Retry(reason) => assert!(reason.contains("HTTP 429"), "{reason}"),
            Failure::Fatal(reason) => panic!("expected retry for 429, got fatal {reason}"),
        }
        let redacted = sanitize_diagnostic(
            "connect failed /ws/client?code=secret1 Authorization: Basic dXNlcjpwYXNz Bearer tok999 to wss://clud.bot/ws/client?Token=ct_abc123 via user:pass@proxy",
        );
        assert!(
            !redacted.contains("ct_abc123")
                && !redacted.contains("user:pass")
                && !redacted.contains("secret1")
                && !redacted.contains("dXNlcjpwYXNz")
                && !redacted.contains("tok999"),
            "secrets leaked: {redacted}"
        );
        assert!(
            redacted.len() <= 160,
            "expected <= 160 bytes: {}",
            redacted.len()
        );
    }

    /// Drain a complete HTTP/1.x request (headers through `\r\n\r\n` plus any
    /// `Content-Length` body) before sending a response or closing the socket.
    /// Prevents TCP RST against `ureq`'s two-write `TCP_NODELAY` POSTs when a
    /// mock server closes with unread body bytes still in flight.
    fn read_http_request(stream: &mut std::net::TcpStream) -> String {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 1024];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = stream.read(&mut tmp).expect("read HTTP request headers");
            assert!(n > 0, "EOF before complete HTTP headers: {buf:?}");
            buf.extend_from_slice(&tmp[..n]);
        };
        let header_text = String::from_utf8_lossy(&buf[..header_end]);
        let content_length: usize = header_text
            .lines()
            .skip(1)
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        let total_len = header_end + content_length;
        if buf.len() < total_len {
            let remaining = total_len - buf.len();
            let start = buf.len();
            buf.resize(total_len, 0);
            stream
                .read_exact(&mut buf[start..])
                .unwrap_or_else(|err| panic!("read remaining {remaining} HTTP body bytes: {err}"));
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[test]
    fn issue_3380_relay_agent_with_proxy_sends_user_agent_through_http_proxy() {
        let proxy_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let (req_tx, req_rx) = mpsc::channel();
        let proxy_thread = std::thread::spawn(move || {
            let (mut client, _) = proxy_listener.accept().unwrap();
            let raw = read_http_request(&mut client);
            let _ = req_tx.send(raw);
            let _ = client
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
            let _ = client.flush();
            let _ = client.shutdown(std::net::Shutdown::Write);
        });
        let base = Url::parse("http://127.0.0.1:1/").unwrap();
        let proxy = proxy_config::parse_http_proxy(&format!("http://{proxy_addr}")).unwrap();
        let agent = relay_agent_with_proxy(
            &base,
            None,
            tls_config().unwrap(),
            Some(&proxy),
            |_, _, _| panic!("proxied HTTP request must dial proxy, not direct target"),
        )
        .unwrap();
        let resp = agent
            .get(base.join("api/remote/status").unwrap().as_str())
            .call()
            .unwrap();
        assert_eq!(resp.status(), 200);
        let raw_req = req_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            raw_req.contains(&format!("User-Agent: {USER_AGENT}\r\n")),
            "expected clud User-Agent in proxied HTTP request: {raw_req}"
        );
        proxy_thread.join().unwrap();
    }

    #[test]
    fn dead_proxy_falls_back_to_direct_on_session_create_with_redacted_warning() {
        // Bind `origin` before dropping `closed_proxy` so the OS cannot
        // reassign `dead_proxy_addr` to `origin`.
        let closed_proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_proxy_addr = closed_proxy.local_addr().unwrap();
        let origin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_addr = origin.local_addr().unwrap();
        drop(closed_proxy);

        let origin_thread = std::thread::spawn(move || {
            let (mut client, _) = origin.accept().unwrap();
            let _ = read_http_request(&mut client);
            let _ = client.write_all(
                b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            );
            let _ = client.flush();
            let _ = client.shutdown(std::net::Shutdown::Write);
        });

        let base = Url::parse(&format!("http://{origin_addr}/")).unwrap();
        let proxy = proxy_config::parse_http_proxy(&format!(
            "http://alice:super-secret-pw@{dead_proxy_addr}"
        ))
        .unwrap();
        let resolver = Arc::new(dns::Resolver::default());
        let mut warned: Option<(String, String)> = None;
        let (resp, bypassed) = post_session_with_proxy_fallback(
            &base,
            "{}",
            &resolver,
            None,
            Some(&proxy),
            |endpoint, reason| {
                warned = Some((endpoint.to_owned(), reason.to_owned()));
            },
        )
        .expect("unreachable proxy must fall back to direct session create");
        assert_eq!(resp.status(), 201);
        assert!(bypassed);
        let (endpoint, reason) = warned.expect("proxy fallback must emit warning");
        assert_eq!(endpoint, dead_proxy_addr.to_string());
        assert!(
            !endpoint.contains("super-secret-pw") && !reason.contains("super-secret-pw"),
            "warning must redact proxy credentials: {endpoint} / {reason}"
        );
        origin_thread.join().unwrap();
    }

    #[test]
    fn dead_proxy_and_failing_direct_fallback_surfaces_direct_error() {
        let closed_proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_proxy_addr = closed_proxy.local_addr().unwrap();
        let origin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin_addr = origin.local_addr().unwrap();
        drop(closed_proxy);

        let origin_thread = std::thread::spawn(move || {
            let (mut client, _) = origin.accept().unwrap();
            let _ = read_http_request(&mut client);
            let _ = client.write_all(
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            let _ = client.flush();
            let _ = client.shutdown(std::net::Shutdown::Write);
        });

        let base = Url::parse(&format!("http://{origin_addr}/")).unwrap();
        let proxy = proxy_config::parse_http_proxy(&format!(
            "http://alice:super-secret-pw@{dead_proxy_addr}"
        ))
        .unwrap();
        let resolver = Arc::new(dns::Resolver::default());
        let err =
            post_session_with_proxy_fallback(&base, "{}", &resolver, None, Some(&proxy), |_, _| {
                panic!("must not emit fallback-succeeded warning when direct also fails")
            })
            .expect_err("both dead proxy and 503 direct origin must fail");
        match err {
            Failure::Retry(msg) => {
                assert!(
                    msg.contains("HTTP 503"),
                    "error must surface direct-fallback HTTP 503 instead of masking it: {msg}"
                );
                assert!(
                    msg.contains(&dead_proxy_addr.to_string()),
                    "error must retain proxy context: {msg}"
                );
                assert!(
                    !msg.contains("super-secret-pw"),
                    "error must redact proxy credentials: {msg}"
                );
            }
            other => panic!("expected Failure::Retry with direct-fallback details, got {other:?}"),
        }
        origin_thread.join().unwrap();
    }

    fn spawn_ws_blocked_sse_server(
        listener: std::net::TcpListener,
        uplink_tx: mpsc::Sender<String>,
    ) -> std::thread::JoinHandle<()> {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        std::thread::spawn(move || {
            let (mut ws_conn, _) = listener.accept().unwrap();
            let ws_req = read_http_request(&mut ws_conn);
            assert!(ws_req.starts_with("GET /ws/client"));
            ws_conn
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            let _ = ws_conn.flush();
            let _ = ws_conn.shutdown(std::net::Shutdown::Write);
            drop(ws_conn);

            let (mut sse_conn, _) = listener.accept().unwrap();
            let sse_req = read_http_request(&mut sse_conn);
            assert!(sse_req.starts_with("GET /api/remote/stream?"));
            let hello_b64 = STANDARD.encode(r#"{"type":"hello","state":"pending"}"#);
            let sse_resp = "HTTP/1.1 200 OK\r\n\
                 Content-Type: text/event-stream; charset=utf-8\r\n\
                 Cache-Control: no-cache, no-transform\r\n\
                 X-Accel-Buffering: no\r\n\
                 X-Stream-Id: st_test_123\r\n\
                 Transfer-Encoding: chunked\r\n\r\n";
            sse_conn.write_all(sse_resp.as_bytes()).unwrap();
            let open_chunk = "event: open\ndata: {\"stream_id\":\"st_test_123\"}\n\n";
            let hello_chunk = format!("data: t:{hello_b64}\n\n");
            for chunk in [open_chunk, hello_chunk.as_str()] {
                let framed = format!("{:x}\r\n{}\r\n", chunk.len(), chunk);
                sse_conn.write_all(framed.as_bytes()).unwrap();
            }
            sse_conn.flush().unwrap();

            let (mut send_conn, _) = listener.accept().unwrap();
            let send_req = read_http_request(&mut send_conn);
            let _ = uplink_tx.send(send_req);
            send_conn
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}")
                .unwrap();
            let _ = send_conn.flush();
            let _ = send_conn.shutdown(std::net::Shutdown::Write);
            drop(send_conn);

            let pong_b64 = STANDARD.encode(r#"{"type":"pong"}"#);
            let pong_chunk = format!("data: t:{pong_b64}\n\n");
            let framed = format!("{:x}\r\n{}\r\n", pong_chunk.len(), pong_chunk);
            sse_conn.write_all(framed.as_bytes()).unwrap();
            let close_chunk = "data: c:1000\n\n";
            let framed_close = format!("{:x}\r\n{}\r\n0\r\n\r\n", close_chunk.len(), close_chunk);
            sse_conn.write_all(framed_close.as_bytes()).unwrap();
            sse_conn.flush().unwrap();
        })
    }

    fn read_sse_until_ready(socket: &mut Socket, deadline: Instant) -> Message {
        loop {
            match socket.read() {
                Ok(msg) => return msg,
                Err(tungstenite::Error::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "timed out waiting for SSE frame");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("unexpected SSE read error: {err}"),
            }
        }
    }

    #[test]
    fn ws_blocked_falls_back_to_http_chunked_streaming_with_warning() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (uplink_tx, uplink_rx) = mpsc::channel::<String>();
        let server = spawn_ws_blocked_sse_server(listener, uplink_tx);

        let session: Session = serde_json::from_value(serde_json::json!({
            "keyword": "ABCDE-FGH23",
            "ws_url": format!("ws://{addr}/ws/client?token=ct_secret_fallback_tok"),
            "client_token": "ct_secret_fallback_tok",
        }))
        .unwrap();

        let mut warned: Option<String> = None;
        let mut socket =
            dial_with_transport_fallback(&session, TransportMode::Auto, None, None, |reason| {
                warned = Some(reason.to_owned());
            })
            .expect("HTTP chunked streaming fallback must succeed when WS returns 403");
        let warning_reason = warned.expect("fallback warning must fire");
        assert!(warning_reason.contains("403"), "{warning_reason}");
        assert!(
            !warning_reason.contains("ct_secret_fallback_tok"),
            "warning must never leak bearer token: {warning_reason}"
        );
        assert!(session.http_fallback.load(Ordering::Relaxed));

        assert_eq!(
            socket.read().unwrap(),
            Message::Text(r#"{"type":"hello","state":"pending"}"#.into())
        );

        socket
            .send(Message::Text(r#"{"type":"ping"}"#.into()))
            .unwrap();
        let raw_post = uplink_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(raw_post.starts_with("POST /api/remote/send "), "{raw_post}");
        assert!(raw_post.contains("X-Stream-Id: st_test_123"), "{raw_post}");

        let deadline = Instant::now() + Duration::from_secs(5);
        assert_eq!(
            read_sse_until_ready(&mut socket, deadline),
            Message::Text(r#"{"type":"pong"}"#.into())
        );
        let close_msg = read_sse_until_ready(&mut socket, deadline);
        assert!(matches!(close_msg, Message::Close(Some(ref f)) if u16::from(f.code) == 1000));
        drop(socket);
        server.join().unwrap();
    }

    #[test]
    fn http_stream_407_is_fatal_and_never_bypasses_proxy() {
        let status_407 = ureq::Error::Status(
            407,
            ureq::Response::new(407, "Proxy Authentication Required", "").unwrap(),
        );
        assert!(matches!(
            http_stream::classify_stream_open_error(status_407),
            ConnectError::Fatal(_)
        ));
        let status_401 =
            ureq::Error::Status(401, ureq::Response::new(401, "Unauthorized", "").unwrap());
        assert!(matches!(
            http_stream::classify_stream_open_error(status_401),
            ConnectError::Refused(401)
        ));

        // First transient TCP drop retries WebSocket once before falling back to HTTPS;
        // second consecutive drop triggers HTTPS chunked streaming fallback.
        let session: Session = serde_json::from_value(serde_json::json!({
            "keyword": "ABCDE-FGH23",
            "ws_url": "ws://127.0.0.1:1/ws/client?token=ct_tok",
            "client_token": "ct_tok",
        }))
        .unwrap();
        let tcp_drop = ConnectError::Unreachable("connection reset".into());
        assert!(!should_try_http_fallback(&session, &tcp_drop));
        assert!(should_try_http_fallback(&session, &tcp_drop));
        let gateway_502 = ConnectError::HttpStatus(502);
        assert!(should_try_http_fallback(&session, &gateway_502));
        // Unstructured prose mentioning HTTP 502 must not accidentally match as
        // a structured server-error status on the first transient drop.
        let fresh_session: Session = serde_json::from_value(serde_json::json!({
            "keyword": "ABCDE-FGH23",
            "ws_url": "ws://127.0.0.1:1/ws/client?token=ct_tok",
            "client_token": "ct_tok",
        }))
        .unwrap();
        assert!(!should_try_http_fallback(
            &fresh_session,
            &ConnectError::Unreachable("unrelated text mentioning (HTTP 502)".into())
        ));
        assert!(should_try_http_fallback(
            &session,
            &ConnectError::Refused(403)
        ));
        assert!(!should_try_http_fallback(
            &session,
            &ConnectError::Fatal("HTTP 407".into())
        ));
    }

    #[test]
    fn http_chunked_fallback_still_enforces_e2e_downgrade_refusal() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            // Reject WS with 502.
            let (mut ws_conn, _) = listener.accept().unwrap();
            let _ = ws_conn.read(&mut buf);
            let _ = ws_conn.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n");
            drop(ws_conn);
            // Serve plaintext hello (no e2e_offer) on /api/remote/stream.
            let (mut sse_conn, _) = listener.accept().unwrap();
            let _ = sse_conn.read(&mut buf);
            let hello_b64 = STANDARD.encode(r#"{"type":"hello","state":"pending"}"#);
            let body = format!(
                "event: open\ndata: {{\"stream_id\":\"st_plain\"}}\n\ndata: t:{hello_b64}\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sse_conn.write_all(resp.as_bytes());
            let _ = sse_conn.flush();
        });

        let mut session: Session = serde_json::from_value(serde_json::json!({
            "session_id": "s_e2e_test",
            "keyword": "ABCDE-FGH23",
            "ws_url": format!("ws://{addr}/ws/client?token=ct_tok"),
            "client_token": "ct_tok",
        }))
        .unwrap();
        session.e2e_required = true;

        let err = dial_with_transport_fallback(&session, TransportMode::Auto, None, None, |_| {})
            .err()
            .expect("plaintext HTTP stream must be refused when e2e_required=true");
        assert!(
            matches!(err, ConnectError::Insecure(_)),
            "expected ConnectError::Insecure on E2E downgrade, got {err:?}"
        );
        server.join().unwrap();
    }

    #[test]
    fn both_ws_and_http_stream_403_fails_fast_as_refused() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            for _ in 0..2 {
                let (mut conn, _) = listener.accept().unwrap();
                let _ = conn.read(&mut buf);
                let _ = conn.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
                let _ = conn.flush();
            }
        });
        let session: Session = serde_json::from_value(serde_json::json!({
            "keyword": "ABCDE-FGH23",
            "ws_url": format!("ws://{addr}/ws/client?token=ct_expired"),
            "client_token": "ct_expired",
        }))
        .unwrap();
        let err = dial_with_transport_fallback(&session, TransportMode::Auto, None, None, |_| {
            panic!("must not emit fallback warning when HTTP stream is also 403");
        })
        .err()
        .expect("double 403 must fail");
        assert!(
            matches!(err, ConnectError::Refused(403)),
            "expected Refused(403), got {err:?}"
        );
        server.join().unwrap();
    }
}
