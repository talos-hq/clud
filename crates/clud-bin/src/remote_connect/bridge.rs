//! Loopback endpoint that carries the agent's model requests over the session
//! socket (server channel 2) instead of separate HTTPS requests.
//!
//! The hosting edge in front of clud.bot runs a request firewall over HTTPS
//! bodies. An agent's prompt carries shell commands and tool output, which it
//! answers with an HTML `403 Blocked` page; Claude reports that as "Please run
//! /login". WebSocket frames are not inspected, so this route cannot be
//! dropped by it. Frame layout: `0x02 | request id (u32 BE) | kind | payload`.
use crate::codex_bridge::{self as http, ABANDON};
use crate::sync::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub(super) const CHANNEL: u8 = 2;
const HEADER: usize = 6;
/// Both peers cap a WebSocket message at 128 KiB.
const CHUNK: usize = 64 * 1024;
/// The server answers anything larger with 413; refuse it before upload.
const MAX_BODY: usize = 2 * 1024 * 1024;
const MAX_HEADERS: usize = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Silence allowed between response frames, as for a direct connection.
const REPLY_TIMEOUT: Duration = Duration::from_secs(300);
const PREFIX: &str = "/api/proxy/v1/";
/// Frames waiting for the socket loop; a full queue holds request uploads back.
const QUEUE: usize = 64;

const REQUEST_HEAD: u8 = 0;
const REQUEST_BODY: u8 = 1;
const REQUEST_END: u8 = 2;
const REQUEST_CANCEL: u8 = 3;
const RESPONSE_HEAD: u8 = 0;
const RESPONSE_BODY: u8 = 1;
const RESPONSE_END: u8 = 2;

/// Send the frames the agent's requests have queued, without waiting.
/// `true` when a frame was sent. Stops while the socket is backed up, so
/// model traffic waits at the link's pace instead of queueing without bound.
pub(super) fn flush(
    bridge: Option<&Bridge>,
    socket: &mut super::transport::Socket,
) -> Result<bool, String> {
    let Some(bridge) = bridge else {
        return Ok(false);
    };
    let mut sent = false;
    for _ in 0..QUEUE {
        if socket.backed_up() {
            break;
        }
        let Some(frame) = bridge.next_frame() else {
            break;
        };
        socket
            .send(tungstenite::Message::Binary(frame.into()))
            .map_err(|_| "remote connection lost")?;
        sent = true;
    }
    Ok(sent)
}

/// Start the endpoint when `event` is a `hello` that offers it, and point the
/// agent's model requests at it.
pub(super) fn offer(
    event: &Value,
    proxy: &mut super::proxy::SessionProxy,
) -> Result<Option<Bridge>, String> {
    if !offered(event) {
        return Ok(None);
    }
    let bridge = Bridge::start(proxy.bearer())?;
    proxy.set_bridge(&bridge.origin())?;
    Ok(Some(bridge))
}

/// True when the server's `hello` offers model requests on this socket.
pub(super) fn offered(event: &Value) -> bool {
    event["type"] == "hello" && event["proxy_channel"].as_u64() == Some(u64::from(CHANNEL))
}

fn frame(id: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(HEADER + payload.len());
    frame.push(CHANNEL);
    frame.extend_from_slice(&id.to_be_bytes());
    frame.push(kind);
    frame.extend_from_slice(payload);
    frame
}

enum Reply {
    Head(u16, String),
    Body(Vec<u8>),
    End,
}

type Routes = Arc<Mutex<HashMap<u32, mpsc::Sender<Reply>>>>;

struct Shared {
    token: Zeroizing<String>,
    frames: mpsc::SyncSender<(u64, Vec<u8>)>,
    routes: Routes,
    next: AtomicU32,
    epoch: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
}

impl Shared {
    fn cancel(&self, epoch: u64, id: u32) {
        self.forget(id);
        if self.epoch.load(Ordering::Acquire) == epoch {
            let _ = self
                .frames
                .try_send((epoch, frame(id, REQUEST_CANCEL, &[])));
        }
    }

    fn forget(&self, id: u32) {
        if let Ok(mut routes) = self.routes.lock_bounded() {
            routes.remove(&id);
        }
    }
}

pub(super) struct Bridge {
    addr: SocketAddr,
    frames: mpsc::Receiver<(u64, Vec<u8>)>,
    routes: Routes,
    epoch: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
}

impl Bridge {
    /// Listen on loopback. Only a caller holding the session bearer is served.
    pub(super) fn start(token: &str) -> Result<Self, String> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .map_err(|_| "cannot open the local model endpoint")?;
        let addr = listener
            .local_addr()
            .map_err(|_| "cannot open the local model endpoint")?;
        let (tx, frames) = mpsc::sync_channel(QUEUE);
        let routes = Routes::default();
        let epoch = Arc::new(AtomicU64::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Shared {
            token: Zeroizing::new(token.to_owned()),
            frames: tx,
            routes: Arc::clone(&routes),
            next: AtomicU32::new(1),
            epoch: Arc::clone(&epoch),
            shutdown: Arc::clone(&shutdown),
        });
        std::thread::spawn(move || accept(&listener, &shared));
        Ok(Self {
            addr,
            frames,
            routes,
            epoch,
            shutdown,
        })
    }

    /// The base the agent's `ANTHROPIC_BASE_URL` is built from.
    pub(super) fn origin(&self) -> String {
        format!("http://{}/", self.addr)
    }

    /// The next frame the socket loop should send, if any. Discards frames
    /// tagged with a pre-reset epoch so orphaned frames never reach a resumed
    /// WebSocket (#3148).
    pub(super) fn next_frame(&self) -> Option<Vec<u8>> {
        let current = self.epoch.load(Ordering::Acquire);
        while let Ok((frame_epoch, bytes)) = self.frames.try_recv() {
            if frame_epoch == current {
                return Some(bytes);
            }
        }
        None
    }

    /// The socket was lost: the server-side half of every request in flight
    /// went with it. Advance the epoch, clear routes, and drain queued frames
    /// under the routes lock so no new-epoch request can be drained or emit
    /// orphaned frames onto the resumed WebSocket (#3148).
    pub(super) fn reset(&self) {
        if let Ok(mut routes) = self.routes.lock_bounded() {
            self.epoch.fetch_add(1, Ordering::AcqRel);
            routes.clear();
            while self.frames.try_recv().is_ok() {}
        } else {
            self.epoch.fetch_add(1, Ordering::AcqRel);
            while self.frames.try_recv().is_ok() {}
        }
    }

    /// Route one server frame to the request waiting for it.
    pub(super) fn deliver(&self, frame: &[u8]) -> Result<(), String> {
        if frame.len() < HEADER || frame[0] != CHANNEL {
            return Err("invalid remote model frame".into());
        }
        let id = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]);
        let payload = &frame[HEADER..];
        let reply = match frame[5] {
            RESPONSE_HEAD => {
                let head: Value =
                    serde_json::from_slice(payload).map_err(|_| "invalid remote model frame")?;
                let status = head["status"]
                    .as_u64()
                    .and_then(|s| u16::try_from(s).ok())
                    .filter(|s| (100..600).contains(s))
                    .ok_or("invalid remote model frame")?;
                let content_type = head["content_type"]
                    .as_str()
                    .filter(|t| !t.contains(['\r', '\n']))
                    .unwrap_or("application/json");
                Reply::Head(status, content_type.to_owned())
            }
            RESPONSE_BODY => Reply::Body(payload.to_vec()),
            RESPONSE_END => Reply::End,
            _ => return Err("invalid remote model frame".into()),
        };
        let mut routes = self
            .routes
            .lock_bounded()
            .map_err(|_| "remote model bridge failed")?;
        let end = matches!(reply, Reply::End);
        // A request the agent abandoned has no route; its late frames are dropped.
        if let Some(route) = routes.get(&id) {
            if route.send(reply).is_err() || end {
                routes.remove(&id);
            }
        }
        Ok(())
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        // Dropping the routes and advancing the epoch under the lock answers
        // waiting requests and unblocks any upload waiting on a full queue.
        if let Ok(mut routes) = self.routes.lock_bounded() {
            self.epoch.fetch_add(1, Ordering::AcqRel);
            routes.clear();
            while self.frames.try_recv().is_ok() {}
        } else {
            self.epoch.fetch_add(1, Ordering::AcqRel);
            while self.frames.try_recv().is_ok() {}
        }
        // Wake the accept loop so it sees the shutdown flag.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
    }
}

fn accept(listener: &TcpListener, shared: &Arc<Shared>) {
    for stream in listener.incoming() {
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        if let Ok(stream) = stream {
            let shared = Arc::clone(shared);
            std::thread::spawn(move || serve(stream, &shared));
        }
    }
}

fn authorized(request: &http::ParsedRequest, token: &str) -> bool {
    let bearer = request
        .header("authorization")
        .and_then(|value| value.strip_prefix("Bearer "));
    [bearer, request.header("x-api-key")]
        .into_iter()
        .flatten()
        .any(|candidate| http::constant_time_eq(candidate.as_bytes(), token.as_bytes()))
}

/// The proxied endpoint, or `None` for anything outside `/api/proxy/v1/`.
fn endpoint(path: &str) -> Option<&str> {
    let endpoint = path.strip_prefix(PREFIX)?;
    Some(endpoint.split_once('?').map_or(endpoint, |(path, _)| path)).filter(|e| !e.is_empty())
}

fn has_expect_continue(request: &http::ParsedRequest) -> bool {
    request
        .header_values("expect")
        .any(|value| value.trim().eq_ignore_ascii_case("100-continue"))
}

fn transfer_encoding_chunked(request: &http::ParsedRequest) -> Result<bool, u16> {
    let mut saw_header = false;
    let mut saw_any = false;
    let mut chunked = false;
    for value in request.header_values("transfer-encoding") {
        saw_header = true;
        for token in value.split(',').map(str::trim).filter(|t| !t.is_empty()) {
            saw_any = true;
            if token.eq_ignore_ascii_case("chunked") {
                if chunked {
                    return Err(400);
                }
                chunked = true;
            } else {
                return Err(501);
            }
        }
    }
    if saw_header && !saw_any {
        return Err(400);
    }
    Ok(chunked)
}

/// Bounded HTTP/1.1 chunked body reader (#3149).
struct ChunkReader<'a> {
    stream: &'a mut TcpStream,
    buf: Vec<u8>,
    pos: usize,
    deadline: Instant,
    shutdown: &'a AtomicBool,
}

impl<'a> ChunkReader<'a> {
    fn fill(&mut self) -> Result<(), u16> {
        if self.pos > 0 && self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos >= 4096 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        loop {
            if self.shutdown.load(Ordering::Acquire) {
                return Err(ABANDON);
            }
            let remaining = self
                .deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .ok_or(408_u16)?;
            self.stream
                .set_read_timeout(Some(remaining.min(Duration::from_millis(50))))
                .map_err(|_| 400_u16)?;
            let mut tmp = [0_u8; 4096];
            match self.stream.read(&mut tmp) {
                Ok(0) => return Err(400),
                Ok(n) => {
                    self.buf.extend_from_slice(&tmp[..n]);
                    return Ok(());
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(_) => return Err(400),
            }
        }
    }

    fn read_crlf_line(&mut self, max_len: usize, overflow_status: u16) -> Result<Vec<u8>, u16> {
        loop {
            let slice = &self.buf[self.pos..];
            if let Some(rel) = slice.windows(2).position(|w| w == b"\r\n") {
                if rel > max_len {
                    return Err(overflow_status);
                }
                let line = slice[..rel].to_vec();
                self.pos += rel + 2;
                return Ok(line);
            }
            if slice.len() > max_len + 1 {
                return Err(overflow_status);
            }
            self.fill()?;
        }
    }

    fn read_exact_into(&mut self, out: &mut Vec<u8>, mut needed: usize) -> Result<(), u16> {
        while needed > 0 {
            if self.pos == self.buf.len() {
                self.fill()?;
            }
            let take = needed.min(self.buf.len() - self.pos);
            out.extend_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            needed -= take;
        }
        Ok(())
    }

    fn expect_crlf(&mut self) -> Result<(), u16> {
        let mut crlf = Vec::with_capacity(2);
        self.read_exact_into(&mut crlf, 2)?;
        if crlf == b"\r\n" {
            Ok(())
        } else {
            Err(400)
        }
    }
}

fn read_chunked_body(
    stream: &mut TcpStream,
    prefix: Vec<u8>,
    max_body: usize,
    deadline: Instant,
    shutdown: &AtomicBool,
) -> Result<Vec<u8>, u16> {
    let mut reader = ChunkReader {
        stream,
        buf: prefix,
        pos: 0,
        deadline,
        shutdown,
    };
    let mut body = Vec::new();
    loop {
        let line = reader.read_crlf_line(MAX_HEADERS, 400)?;
        let line_str = std::str::from_utf8(&line).map_err(|_| 400_u16)?;
        let size_hex = line_str.split(';').next().unwrap_or("").trim();
        if size_hex.is_empty() || !size_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(400);
        }
        let size = usize::from_str_radix(size_hex, 16).map_err(|_| 400_u16)?;
        if size == 0 {
            let mut trailer_bytes = 0_usize;
            loop {
                let trailer = reader.read_crlf_line(MAX_HEADERS, 431)?;
                if trailer.is_empty() {
                    return Ok(body);
                }
                trailer_bytes = trailer_bytes.saturating_add(trailer.len() + 2);
                if trailer_bytes > MAX_HEADERS {
                    return Err(431);
                }
            }
        }
        if body.len().checked_add(size).is_none_or(|n| n > max_body) {
            return Err(413);
        }
        reader.read_exact_into(&mut body, size)?;
        reader.expect_crlf()?;
    }
}

/// Read and check one request. `Err` carries the status already chosen for it.
fn admit(stream: &mut TcpStream, shared: &Shared) -> Result<(String, Value, Vec<u8>), u16> {
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let mut request = http::read_headers(stream, MAX_HEADERS, deadline, &shared.shutdown)?;
    if !authorized(&request, &shared.token) {
        return Err(401);
    }
    let endpoint = endpoint(&request.path).ok_or(404_u16)?.to_owned();
    let chunked = transfer_encoding_chunked(&request)?;
    if !chunked && request.content_length > MAX_BODY {
        return Err(413);
    }
    if has_expect_continue(&request) {
        stream
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .and_then(|()| stream.flush())
            .map_err(|_| ABANDON)?;
    }
    let prefix = std::mem::take(&mut request.body_prefix);
    let body = if chunked {
        read_chunked_body(stream, prefix, MAX_BODY, deadline, &shared.shutdown)?
    } else {
        http::read_body(
            stream,
            prefix,
            request.content_length,
            deadline,
            &shared.shutdown,
        )?
    };
    let head = json!({
        "method": request.method,
        "endpoint": endpoint,
        "anthropic_version": request.header("anthropic-version"),
        "anthropic_beta": request.header("anthropic-beta"),
    });
    Ok((endpoint, head, body))
}

fn serve(mut stream: TcpStream, shared: &Shared) {
    let (_, head, body) = match admit(&mut stream, shared) {
        Ok(admitted) => admitted,
        Err(ABANDON) => return,
        Err(status) => {
            let _ = http::write_error(&mut stream, status);
            return;
        }
    };
    let (id, epoch, rx) = {
        let Ok(mut routes) = shared.routes.lock_bounded() else {
            return;
        };
        if shared.shutdown.load(Ordering::Acquire) {
            let _ = http::write_error(&mut stream, 502);
            return;
        }
        let id = shared.next.fetch_add(1, Ordering::Relaxed);
        let epoch = shared.epoch.load(Ordering::Acquire);
        let (tx, rx) = mpsc::channel();
        routes.insert(id, tx);
        (id, epoch, rx)
    };
    if upload(shared, epoch, id, &head, &body).is_err() {
        shared.cancel(epoch, id);
        let _ = http::write_error(&mut stream, 502);
        return;
    }
    relay(&mut stream, &rx, shared, epoch, id);
    shared.forget(id);
}

fn upload(shared: &Shared, epoch: u64, id: u32, head: &Value, body: &[u8]) -> Result<(), String> {
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let send = |kind, payload: &[u8]| -> Result<(), String> {
        let mut item = (epoch, frame(id, kind, payload));
        loop {
            if shared.shutdown.load(Ordering::Acquire)
                || shared.epoch.load(Ordering::Acquire) != epoch
            {
                return Err("remote session reset".to_owned());
            }
            match shared.frames.try_send(item) {
                Ok(()) => return Ok(()),
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err("remote session closed".to_owned());
                }
                Err(mpsc::TrySendError::Full(returned)) => {
                    if Instant::now() >= deadline {
                        return Err("remote upload timed out".to_owned());
                    }
                    item = returned;
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        }
    };
    send(REQUEST_HEAD, head.to_string().as_bytes())?;
    for chunk in body.chunks(CHUNK) {
        send(REQUEST_BODY, chunk)?;
    }
    send(REQUEST_END, &[])
}

/// Write the server's answer as it arrives: status and type, then a chunked
/// body flushed per frame so streamed tokens are not held back.
fn relay(
    stream: &mut TcpStream,
    replies: &mpsc::Receiver<Reply>,
    shared: &Shared,
    epoch: u64,
    id: u32,
) {
    let mut started = false;
    loop {
        let written = match replies.recv_timeout(REPLY_TIMEOUT) {
            Ok(Reply::Head(status, content_type)) if !started => {
                started = true;
                write_head(stream, status, &content_type)
            }
            Ok(Reply::Body(chunk)) if started => write_chunk(stream, &chunk),
            Ok(Reply::End) if started => {
                let _ = stream.write_all(b"0\r\n\r\n").and_then(|()| stream.flush());
                let _ = stream.shutdown(Shutdown::Both);
                return;
            }
            // An out-of-order frame, a timeout or a lost session.
            other => {
                if !matches!(other, Err(mpsc::RecvTimeoutError::Disconnected)) {
                    shared.cancel(epoch, id);
                }
                if !started {
                    let _ = http::write_error(stream, 502);
                }
                return;
            }
        };
        if written.is_err() {
            // The agent hung up; stop the upstream call it no longer wants.
            shared.cancel(epoch, id);
            return;
        }
    }
}

fn write_head(stream: &mut TcpStream, status: u16, content_type: &str) -> io::Result<()> {
    let reason = if (200..300).contains(&status) {
        "OK"
    } else {
        "Error"
    };
    stream.set_write_timeout(Some(REPLY_TIMEOUT))?;
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
    )?;
    stream.flush()
}

/// One chunked-encoding chunk. An empty one would end the body, so it is skipped.
fn write_chunk(stream: &mut TcpStream, chunk: &[u8]) -> io::Result<()> {
    if chunk.is_empty() {
        return Ok(());
    }
    write!(stream, "{:x}\r\n", chunk.len())?;
    stream.write_all(chunk)?;
    stream.write_all(b"\r\n")?;
    stream.flush()
}

#[cfg(test)]
#[path = "bridge_tests.rs"]
mod tests;
