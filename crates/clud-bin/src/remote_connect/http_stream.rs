//! HTTPS chunked streaming fallback (SSE downlink + HTTP POST uplink) when
//! WebSocket upgrades are blocked by firewalls, WAFs, or proxies.
//!
//! Implements the exact non-blocking message contract expected by
//! `transport::Socket`, preserving mandatory E2E encryption (`e2e=1`) and strict
//! per-direction ChaCha20-Poly1305 counter ordering.

use super::proxy_config;
use super::transport::{
    describe_ureq_transport, dial_addresses, dns_wait, last_peer, sanitize_diagnostic,
    ConnectError, DialControl, Session, USER_AGENT,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read};
use std::net::ToSocketAddrs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};
use tungstenite::Message;
use url::Url;

const MAX_SSE_EVENT_BYTES: usize = 256 * 1024;
const MAX_OPEN_PREAMBLE_STEPS: usize = 32;
const MAX_STREAM_ID_LEN: usize = 128;
const INBOUND_CHANNEL_CAPACITY: usize = 256;
const MAX_BATCH_FRAMES: usize = 32;
const MAX_BATCH_BYTES: usize = 192 * 1024;
const BACKPRESSURE_THRESHOLD: usize = 16;
const STREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const STREAM_READ_TIMEOUT: Duration = Duration::from_secs(40);
const SEND_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SEND_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_POST_RESPONSE_DRAIN: u64 = 4096;

enum OutboundFrame {
    Text(String),
    Binary(String),
    Close(u16),
}

impl OutboundFrame {
    fn to_json(&self) -> Value {
        match self {
            Self::Text(b64) => json!({ "k": "t", "d": b64 }),
            Self::Binary(b64) => json!({ "k": "b", "d": b64 }),
            Self::Close(code) => json!({ "k": "c", "code": code }),
        }
    }

    fn approx_bytes(&self) -> usize {
        match self {
            Self::Text(b64) | Self::Binary(b64) => b64.len() + 24,
            Self::Close(_) => 24,
        }
    }

    fn is_close(&self) -> bool {
        matches!(self, Self::Close(_))
    }
}

struct WriterContext {
    agent: ureq::Agent,
    send_url: String,
    auth_header: String,
    stream_id: String,
    rx: mpsc::Receiver<OutboundFrame>,
    pending: Arc<AtomicUsize>,
    writer_failed: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
}

pub(super) struct HttpStreamWire {
    rx: mpsc::Receiver<Result<Message, io::Error>>,
    tx: mpsc::Sender<OutboundFrame>,
    pending: Arc<AtomicUsize>,
    writer_failed: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    close_sent: bool,
}

impl Drop for HttpStreamWire {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
    }
}

/// Derive same-origin HTTPS chunked streaming URLs from the validated `ws_url`.
pub(super) fn stream_endpoints(session: &Session) -> Result<(Url, Url), ConnectError> {
    let ws = Url::parse(session.ws_url())
        .map_err(|_| ConnectError::Unreachable("invalid remote WebSocket URL".into()))?;
    let scheme = match ws.scheme() {
        "wss" => "https",
        "ws" => "http",
        _ => {
            return Err(ConnectError::Unreachable(
                "invalid remote URL scheme".into(),
            ))
        }
    };
    let mut base = ws.clone();
    base.set_scheme(scheme)
        .map_err(|()| ConnectError::Unreachable("invalid remote URL scheme".into()))?;
    base.set_query(None);
    base.set_fragment(None);
    base.set_path("/api/remote/stream");
    let mut stream_url = base.clone();
    stream_url
        .query_pairs_mut()
        .append_pair("resume", "1")
        .append_pair("e2e", &super::e2e::VERSION.to_string());
    let mut send_url = base;
    send_url.set_path("/api/remote/send");
    Ok((stream_url, send_url))
}

fn build_http_agent(
    origin: &Url,
    session: &Session,
    config: Arc<ureq::rustls::ClientConfig>,
    proxy: Option<&proxy_config::HttpProxy>,
    connect_timeout: Duration,
    read_timeout: Duration,
    overall_timeout: Option<Duration>,
) -> Result<ureq::Agent, ConnectError> {
    let host = origin
        .host_str()
        .ok_or_else(|| ConnectError::Unreachable("missing remote host".into()))?
        .to_owned();
    let port = origin
        .port_or_known_default()
        .ok_or_else(|| ConnectError::Unreachable("missing remote port".into()))?;
    let netloc = format!("{host}:{port}");
    let peer = last_peer(session);
    let resolver = Arc::clone(&session.resolver);
    let mut builder = ureq::AgentBuilder::new()
        .user_agent(USER_AGENT)
        .tls_config(config)
        .resolver(move |lookup: &str| {
            if lookup != netloc {
                return lookup.to_socket_addrs().map(Iterator::collect);
            }
            let addresses =
                resolver.with_fallback(host.trim_matches(['[', ']']), port, dns_wait(peer), peer);
            dial_addresses(addresses, peer).map_err(|error| io::Error::other(String::from(error)))
        })
        .redirects(0)
        .timeout_connect(connect_timeout)
        .timeout_read(read_timeout);
    if let Some(total) = overall_timeout {
        builder = builder.timeout(total);
    }
    if let Some(proxy) = proxy {
        let parsed = ureq::Proxy::new(&proxy.ureq_url).map_err(|_| {
            ConnectError::Fatal(format!(
                "invalid HTTP proxy configuration ({})",
                proxy.display_endpoint()
            ))
        })?;
        builder = builder.proxy(parsed);
    }
    Ok(builder.build())
}

pub(super) fn classify_stream_open_error(error: ureq::Error) -> ConnectError {
    match error {
        ureq::Error::Status(407, _) => {
            ConnectError::Fatal("proxy requires authentication (HTTP 407)".into())
        }
        ureq::Error::Status(code @ (401 | 403), _) => ConnectError::Refused(code),
        ureq::Error::Status(code, _) => ConnectError::HttpStatus(code),
        ureq::Error::Transport(transport) => {
            let reason = format!(
                "HTTPS chunked streaming failed ({})",
                describe_ureq_transport(&transport)
            );
            if matches!(
                transport.kind(),
                ureq::ErrorKind::ProxyUnauthorized | ureq::ErrorKind::InvalidProxyUrl
            ) {
                ConnectError::Fatal(reason)
            } else {
                ConnectError::Unreachable(reason)
            }
        }
    }
}

/// One complete line without its ending, or `None` at EOF.
fn read_line_bounded<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            // EOF without a newline: the line was cut, so there is no line.
            return Ok(None);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if buf.len() + pos > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "SSE event exceeded size limit",
                ));
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            break;
        }
        if buf.len() + available.len() > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "SSE event exceeded size limit",
            ));
        }
        let len = available.len();
        buf.extend_from_slice(available);
        reader.consume(len);
    }
    if buf.ends_with(b"\r") {
        buf.pop();
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8 in SSE stream"))
}

/// What the next step of an SSE stream produced.
enum SseStep {
    /// A blank line ended an event that carried data.
    Event { name: String, data: String },
    /// A heartbeat, or an event without data. Callers can check for shutdown.
    Idle,
    /// The stream ended. Anything after the last blank line is discarded.
    Eof,
}

/// Read one SSE event. Only the blank line that ends it releases it, so a
/// connection cut mid-event never yields a fragment (`c:1012` read as `c:101`).
fn read_sse_step<R: BufRead>(reader: &mut R) -> io::Result<SseStep> {
    let mut name = String::new();
    let mut data: Option<String> = None;
    let mut size = 0;
    loop {
        // Ending the line costs a byte, so endless short lines hit the cap too.
        let Some(line) = read_line_bounded(reader, MAX_SSE_EVENT_BYTES - size)? else {
            return Ok(SseStep::Eof);
        };
        if line.is_empty() {
            return Ok(data.map_or(SseStep::Idle, |data| SseStep::Event { name, data }));
        }
        if size == 0 && line.starts_with(':') {
            return Ok(SseStep::Idle);
        }
        size = (size + line.len() + 1).min(MAX_SSE_EVENT_BYTES);
        let (field, value) = line.split_once(':').unwrap_or((&line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => value.clone_into(&mut name),
            "data" => match &mut data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => data = Some(value.to_owned()),
            },
            _ => {}
        }
    }
}

fn valid_stream_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_STREAM_ID_LEN && id.bytes().all(|b| b.is_ascii_graphic())
}

fn read_open_stream_id<R: BufRead>(
    reader: &mut R,
    header_stream_id: Option<&str>,
) -> Result<String, ConnectError> {
    for _ in 0..MAX_OPEN_PREAMBLE_STEPS {
        let step = read_sse_step(reader).map_err(|err| {
            ConnectError::Unreachable(format!(
                "HTTPS stream handshake failed ({})",
                sanitize_diagnostic(&err.to_string())
            ))
        })?;
        let (name, data) = match step {
            SseStep::Event { name, data } => (name, data),
            SseStep::Idle => continue,
            SseStep::Eof => break,
        };
        if name != "open" {
            return Err(ConnectError::Unreachable(
                "HTTPS stream sent data before open event".into(),
            ));
        }
        let parsed: Value = serde_json::from_str(data.trim())
            .map_err(|_| ConnectError::Unreachable("invalid HTTPS stream open event".into()))?;
        let id = parsed["stream_id"]
            .as_str()
            .or(header_stream_id)
            .unwrap_or("");
        if valid_stream_id(id) {
            return Ok(id.to_owned());
        }
        return Err(ConnectError::Unreachable("invalid HTTPS stream id".into()));
    }
    Err(ConnectError::Unreachable(
        "HTTPS stream closed before open event".into(),
    ))
}

fn decode_sse_data(body: &str) -> io::Result<Option<Message>> {
    if let Some(b64) = body.strip_prefix("t:") {
        let bytes = STANDARD
            .decode(b64)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid SSE text frame"))?;
        let text = String::from_utf8(bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8 text frame"))?;
        return Ok(Some(Message::Text(text.into())));
    }
    if let Some(b64) = body.strip_prefix("b:") {
        let bytes = STANDARD
            .decode(b64)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid SSE binary frame"))?;
        return Ok(Some(Message::Binary(bytes.into())));
    }
    if let Some(rest) = body.strip_prefix("c:") {
        let code_str = rest.split(':').next().unwrap_or("1000");
        let code: u16 = code_str.parse().unwrap_or(1000);
        return Ok(Some(Message::Close(Some(CloseFrame {
            code: CloseCode::from(code),
            reason: "".into(),
        }))));
    }
    Ok(None)
}

fn send_inbound_bounded(
    tx: &mpsc::SyncSender<Result<Message, io::Error>>,
    mut item: Result<Message, io::Error>,
    closed: &AtomicBool,
) -> bool {
    loop {
        match tx.try_send(item) {
            Ok(()) => return true,
            Err(mpsc::TrySendError::Disconnected(_)) => return false,
            Err(mpsc::TrySendError::Full(returned)) => {
                if closed.load(Ordering::Acquire) {
                    return false;
                }
                item = returned;
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

fn run_reader<R: Read + Send>(
    mut reader: BufReader<R>,
    inbound_tx: mpsc::SyncSender<Result<Message, io::Error>>,
    closed: Arc<AtomicBool>,
) {
    loop {
        if closed.load(Ordering::Acquire) {
            return;
        }
        let data = match read_sse_step(&mut reader) {
            Ok(SseStep::Event { data, .. }) => data,
            Ok(SseStep::Idle) => continue,
            Ok(SseStep::Eof) => {
                if !closed.load(Ordering::Acquire) {
                    let _ = send_inbound_bounded(
                        &inbound_tx,
                        Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "HTTPS stream closed",
                        )),
                        &closed,
                    );
                }
                return;
            }
            Err(err) => {
                if !closed.load(Ordering::Acquire) {
                    let _ = send_inbound_bounded(&inbound_tx, Err(err), &closed);
                }
                return;
            }
        };
        match decode_sse_data(data.trim()) {
            Ok(Some(msg)) => {
                let is_close = matches!(msg, Message::Close(_));
                if !send_inbound_bounded(&inbound_tx, Ok(msg), &closed) || is_close {
                    return;
                }
            }
            Ok(None) => continue,
            Err(err) => {
                let _ = send_inbound_bounded(&inbound_tx, Err(err), &closed);
                return;
            }
        }
    }
}

fn post_batch(ctx: &WriterContext, batch: &[OutboundFrame]) -> bool {
    let frames: Vec<Value> = batch.iter().map(OutboundFrame::to_json).collect();
    let payload = json!({ "stream_id": ctx.stream_id, "frames": frames }).to_string();
    match ctx
        .agent
        .post(&ctx.send_url)
        .set("Authorization", &ctx.auth_header)
        .set("X-Stream-Id", &ctx.stream_id)
        .set("Content-Type", "application/json")
        .send_string(&payload)
    {
        Ok(resp) => {
            // Drain the response body so ureq returns the socket to its keep-alive pool.
            let _ = io::copy(
                &mut resp.into_reader().take(MAX_POST_RESPONSE_DRAIN),
                &mut io::sink(),
            );
            true
        }
        Err(_) => false,
    }
}

fn run_writer(ctx: WriterContext) {
    loop {
        let first = match crate::sync::recv(
            &ctx.rx,
            crate::sync::Deadline::after(Duration::from_millis(50)),
        ) {
            Ok(frame) => frame,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if ctx.closed.load(Ordering::Acquire) {
                    return;
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        let mut batch = Vec::with_capacity(MAX_BATCH_FRAMES);
        let mut approx_bytes = first.approx_bytes();
        let mut saw_close = first.is_close();
        batch.push(first);
        while !saw_close && batch.len() < MAX_BATCH_FRAMES && approx_bytes < MAX_BATCH_BYTES {
            match ctx.rx.try_recv() {
                Ok(next) => {
                    approx_bytes += next.approx_bytes();
                    saw_close = next.is_close();
                    batch.push(next);
                }
                Err(_) => break,
            }
        }
        let ok = post_batch(&ctx, &batch);
        if !ok && !saw_close {
            // Publish failure BEFORE decrementing pending so flush() never sees
            // pending == 0 && !writer_failed on a failed handshake POST.
            ctx.writer_failed.store(true, Ordering::Release);
            ctx.pending.fetch_sub(batch.len(), Ordering::Release);
            return;
        }
        if saw_close {
            // Clear pending completely so any follow-up close_within() returns immediately.
            ctx.pending.store(0, Ordering::Release);
            return;
        }
        ctx.pending.fetch_sub(batch.len(), Ordering::Release);
    }
}

impl HttpStreamWire {
    pub(super) fn connect(
        session: &Session,
        config: Arc<ureq::rustls::ClientConfig>,
        proxy: Option<&proxy_config::HttpProxy>,
        control: Option<&DialControl>,
    ) -> Result<Self, ConnectError> {
        if control.is_some_and(DialControl::stopped) {
            return Err(ConnectError::Unreachable("reconnect cancelled".into()));
        }
        let (stream_url, send_url) = stream_endpoints(session)?;
        let remaining = control.map(|c| c.deadline.saturating_duration_since(Instant::now()));
        let connect_timeout = remaining.map_or(STREAM_CONNECT_TIMEOUT, |rem| {
            STREAM_CONNECT_TIMEOUT
                .min(rem)
                .max(Duration::from_millis(200))
        });
        let read_timeout = remaining.map_or(STREAM_READ_TIMEOUT, |rem| {
            STREAM_READ_TIMEOUT.min(rem).max(Duration::from_millis(200))
        });
        let stream_agent = build_http_agent(
            &stream_url,
            session,
            Arc::clone(&config),
            proxy,
            connect_timeout,
            read_timeout,
            None,
        )?;
        let send_agent = build_http_agent(
            &send_url,
            session,
            config,
            proxy,
            SEND_CONNECT_TIMEOUT.min(connect_timeout),
            SEND_REQUEST_TIMEOUT,
            Some(SEND_REQUEST_TIMEOUT),
        )?;
        let response = stream_agent
            .get(stream_url.as_str())
            .set("Accept", "text/event-stream")
            .set("Authorization", &format!("Bearer {}", session.client_token))
            .call()
            .map_err(classify_stream_open_error)?;
        let content_type = response
            .header("Content-Type")
            .unwrap_or("")
            .to_ascii_lowercase();
        if !content_type.starts_with("text/event-stream") {
            return Err(ConnectError::Unreachable(
                "unexpected Content-Type from HTTPS streaming endpoint".into(),
            ));
        }
        let header_stream_id = response.header("X-Stream-Id").map(str::to_owned);
        let mut reader = BufReader::new(response.into_reader());
        let stream_id = read_open_stream_id(&mut reader, header_stream_id.as_deref())?;

        let (inbound_tx, inbound_rx) = mpsc::sync_channel(INBOUND_CHANNEL_CAPACITY);
        let (outbound_tx, outbound_rx) = mpsc::channel();
        let pending = Arc::new(AtomicUsize::new(0));
        let writer_failed = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));

        let reader_closed = Arc::clone(&closed);
        std::thread::Builder::new()
            .name("clud-remote-sse-rx".into())
            .spawn(move || run_reader(reader, inbound_tx, reader_closed))
            .map_err(|_| ConnectError::Unreachable("failed to start HTTPS stream reader".into()))?;

        let writer_ctx = WriterContext {
            agent: send_agent,
            send_url: send_url.to_string(),
            auth_header: format!("Bearer {}", session.client_token),
            stream_id,
            rx: outbound_rx,
            pending: Arc::clone(&pending),
            writer_failed: Arc::clone(&writer_failed),
            closed: Arc::clone(&closed),
        };
        if std::thread::Builder::new()
            .name("clud-remote-sse-tx".into())
            .spawn(move || run_writer(writer_ctx))
            .is_err()
        {
            closed.store(true, Ordering::Release);
            return Err(ConnectError::Unreachable(
                "failed to start HTTPS stream writer".into(),
            ));
        }

        Ok(Self {
            rx: inbound_rx,
            tx: outbound_tx,
            pending,
            writer_failed,
            closed,
            close_sent: false,
        })
    }

    pub(super) fn read_blocking(
        &mut self,
        timeout: Duration,
        control: Option<&DialControl>,
    ) -> tungstenite::Result<Message> {
        let mut deadline = Instant::now() + timeout;
        if let Some(c) = control {
            deadline = deadline.min(c.deadline);
        }
        loop {
            if control.is_some_and(DialControl::stopped) {
                return Err(tungstenite::Error::Io(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "reconnect cancelled",
                )));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(tungstenite::Error::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "HTTPS stream timed out",
                )));
            }
            let step = remaining.min(Duration::from_millis(100));
            match crate::sync::recv(&self.rx, crate::sync::Deadline::after(step)) {
                Ok(Ok(msg)) => return Ok(msg),
                Ok(Err(err)) => return Err(tungstenite::Error::Io(err)),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(tungstenite::Error::ConnectionClosed);
                }
            }
        }
    }

    pub(super) fn read(&mut self) -> tungstenite::Result<Message> {
        match self.rx.try_recv() {
            Ok(Ok(msg)) => Ok(msg),
            Ok(Err(err)) => Err(tungstenite::Error::Io(err)),
            Err(mpsc::TryRecvError::Empty) => {
                if self.writer_failed.load(Ordering::Acquire) {
                    return Err(tungstenite::Error::Io(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "HTTPS stream uplink failed",
                    )));
                }
                Err(tungstenite::Error::Io(io::ErrorKind::WouldBlock.into()))
            }
            Err(mpsc::TryRecvError::Disconnected) => Err(tungstenite::Error::ConnectionClosed),
        }
    }

    pub(super) fn send(&mut self, message: Message) -> tungstenite::Result<()> {
        if self.writer_failed.load(Ordering::Acquire) {
            return Err(tungstenite::Error::Io(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "HTTPS stream uplink failed",
            )));
        }
        let frame = match message {
            Message::Text(text) => OutboundFrame::Text(STANDARD.encode(text.as_bytes())),
            Message::Binary(bytes) => OutboundFrame::Binary(STANDARD.encode(&bytes)),
            Message::Close(frame) => {
                if self.close_sent {
                    return Ok(());
                }
                self.close_sent = true;
                let code = frame.map_or(1000, |f| u16::from(f.code));
                OutboundFrame::Close(code)
            }
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => return Ok(()),
        };
        self.pending.fetch_add(1, Ordering::Release);
        if self.tx.send(frame).is_err() {
            self.pending.fetch_sub(1, Ordering::Release);
            return Err(tungstenite::Error::ConnectionClosed);
        }
        Ok(())
    }

    pub(super) fn backed_up(&self) -> bool {
        self.pending.load(Ordering::Acquire) >= BACKPRESSURE_THRESHOLD
    }

    pub(super) fn flush(&mut self) -> tungstenite::Result<bool> {
        // Read pending BEFORE writer_failed (paired with Release stores in run_writer)
        // so pending == 0 never masks a failed POST.
        let empty = self.pending.load(Ordering::Acquire) == 0;
        if self.writer_failed.load(Ordering::Acquire) {
            return Err(tungstenite::Error::Io(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "HTTPS stream uplink failed",
            )));
        }
        Ok(empty)
    }

    pub(super) fn flush_blocking(
        &mut self,
        timeout: Duration,
        control: Option<&DialControl>,
    ) -> tungstenite::Result<()> {
        let mut deadline = Instant::now() + timeout;
        if let Some(c) = control {
            deadline = deadline.min(c.deadline);
        }
        while Instant::now() < deadline {
            if control.is_some_and(DialControl::stopped) {
                return Err(tungstenite::Error::Io(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "reconnect cancelled",
                )));
            }
            if self.flush()? {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Err(tungstenite::Error::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "HTTPS stream flush timed out",
        )))
    }

    pub(super) fn close(&mut self, frame: Option<CloseFrame>) -> tungstenite::Result<()> {
        let code = frame.map_or(1000, |f| u16::from(f.code));
        let _ = self.send(Message::Close(Some(CloseFrame {
            code: CloseCode::from(code),
            reason: "".into(),
        })));
        Ok(())
    }
}

#[cfg(test)]
#[path = "http_stream_tests.rs"]
mod tests;
