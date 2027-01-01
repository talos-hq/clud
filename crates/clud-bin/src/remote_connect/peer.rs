//! "Link": the client's half of a sealed channel to another clud session.
//!
//! The operator asks (`peer_request`); this client asks its user, and so does
//! the other one. Once both said yes the server sends `peer_open`, the two
//! clients agree on keys through it, and everything after that is sealed: the
//! server forwards frames it cannot read. A lost connection loses the
//! counters, so the server then opens a new epoch and both sides start over.
//! See `docs/architecture/remote-assistance.md#linking-two-sessions`.

use super::console::Console;
use super::e2e::{self, Channel, Handshake};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::Deserialize;
use serde_json::{json, Value};

/// The server's limit on one frame's base64.
const MAX_FRAME: usize = 64 * 1024;
/// What each side seals first. Opening it proves both hold the same keys.
const READY: &[u8] = b"ready";

/// Progress the server may hear. A closed set: no free text ever leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Connecting,
    Checking,
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Checking => "checking",
        }
    }
}

/// What the server sends about a link.
#[derive(Deserialize)]
#[serde(tag = "type")]
pub(super) enum Event {
    #[serde(rename = "peer_request")]
    Request {
        link_id: String,
        by: Option<String>,
        #[serde(default)]
        peer: Other,
    },
    #[serde(rename = "peer_open")]
    Open {
        link_id: String,
        epoch: u64,
        role: Role,
    },
    #[serde(rename = "peer_frame")]
    Frame {
        link_id: String,
        epoch: u64,
        #[serde(default)]
        data: String,
    },
    #[serde(rename = "peer_close")]
    Close {
        link_id: String,
        #[serde(default)]
        reason: String,
    },
}

/// The computer at the other end, as the server describes it.
#[derive(Default, Deserialize)]
pub(super) struct Other {
    host: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Role {
    A,
    B,
}

/// The server's record of a link, in its answer to a reconnect.
#[derive(Default, Deserialize)]
struct Record {
    link_id: Option<String>,
    #[serde(default)]
    accepted: bool,
}

impl Event {
    /// `None` for an event of another flow.
    pub fn parse(event: &Value) -> Option<Self> {
        Self::deserialize(event).ok()
    }

    /// Who asks for the link, as sent.
    pub fn by(&self) -> Option<&str> {
        match self {
            Self::Request { by, .. } => by.as_deref(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Request {
    link_id: String,
    /// The other computer, sanitized for this terminal.
    host: String,
    operator: String,
}

enum Phase {
    Idle,
    /// Asked while another question was open; shown when that one is done.
    Waiting(Request),
    Confirm(Request),
    /// The user answered; the other user or the server has not yet.
    Answered(Request, bool),
    Open(Request, Epoch),
}

/// One key exchange and the channel it made.
struct Epoch {
    number: u64,
    keys: Keys,
}

enum Keys {
    /// Waiting for the other side's key; `true` if this side is role `a`.
    Exchanging(Handshake, bool),
    /// Waiting for the other side's sealed [`READY`].
    Confirming(Channel),
    /// Nothing is sent over the link yet, so any further frame ends it.
    Sealed,
    Failed,
}

pub(super) struct Peer {
    phase: Phase,
    /// Whether this flow holds `Console::hold(true)`.
    holding: bool,
}

/// The question, exactly as the user sees it.
pub(super) fn consent_lines(operator: &str, host: &str) -> [String; 3] {
    [
        format!("{operator} is asking to link this computer with {host}."),
        format!("The agent on {host} could then send work to the agent here, which may run commands on this computer."),
        crate::yes_no::question(
            &format!("Link this computer with {host}?"),
            crate::yes_no::Default::No,
        ),
    ]
}

fn response(request: &Request, allow: bool) -> Value {
    json!({"type":"peer_response", "link_id":request.link_id, "allow":allow})
}

fn close(link_id: &str, reason: &str) -> Value {
    json!({"type":"peer_close", "link_id":link_id, "reason":reason})
}

impl Peer {
    pub fn new() -> Self {
        Self {
            phase: Phase::Idle,
            holding: false,
        }
    }

    fn request(&self) -> Option<&Request> {
        match &self.phase {
            Phase::Idle => None,
            Phase::Waiting(request)
            | Phase::Confirm(request)
            | Phase::Answered(request, _)
            | Phase::Open(request, _) => Some(request),
        }
    }

    fn is_link(&self, link_id: &str) -> bool {
        self.request()
            .is_some_and(|request| request.link_id == link_id)
    }

    /// Whether the next typed line belongs to this flow.
    pub fn wants_line(&self) -> bool {
        matches!(self.phase, Phase::Confirm(_))
    }

    /// Act on a server event; the result is what to send back. `operator` is
    /// who asks, already sanitized.
    pub fn handle(
        &mut self,
        event: Event,
        granted: bool,
        operator: &str,
        console: &Console,
    ) -> Vec<Value> {
        match event {
            Event::Request { link_id, peer, .. } => {
                self.on_request(link_id, peer.host.as_deref(), granted, operator)
            }
            Event::Open {
                link_id,
                epoch,
                role,
            } if self.is_link(&link_id) => self.on_open(epoch, role, console),
            Event::Frame {
                link_id,
                epoch,
                data,
            } if self.is_link(&link_id) => self.on_frame(epoch, &data, console),
            Event::Close { link_id, reason } if self.is_link(&link_id) => {
                self.end(&reason, console);
                Vec::new()
            }
            // About a link this client no longer has.
            _ => Vec::new(),
        }
    }

    fn on_request(
        &mut self,
        link_id: String,
        host: Option<&str>,
        granted: bool,
        operator: &str,
    ) -> Vec<Value> {
        let request = Request {
            link_id,
            host: host
                .and_then(super::sanitize_operator_name)
                .unwrap_or_else(|| "another computer".to_owned()),
            operator: operator.to_owned(),
        };
        if !granted || self.request().is_some() {
            return vec![response(&request, false)];
        }
        self.phase = Phase::Waiting(request);
        Vec::new()
    }

    /// Show a waiting question once no other one is open.
    pub fn poll(&mut self, free: bool, console: &Console) {
        if !free || !matches!(self.phase, Phase::Waiting(_)) {
            return;
        }
        if let Phase::Waiting(request) = std::mem::replace(&mut self.phase, Phase::Idle) {
            console.hold(true);
            self.holding = true;
            // Typed before the question was there, so not an answer to it (#3039).
            crate::platform::console_echo::flush_stdin();
            let [first, second, question] = consent_lines(&request.operator, &request.host);
            console.line(first);
            console.line(second);
            console.prompt(question);
            self.phase = Phase::Confirm(request);
        }
    }

    /// A line the user typed while this flow wanted one.
    pub fn on_line(&mut self, line: &str, console: &Console) -> Option<Value> {
        let Phase::Confirm(request) = std::mem::replace(&mut self.phase, Phase::Idle) else {
            return None;
        };
        let allow = crate::yes_no::answer(line, crate::yes_no::Default::No);
        console.answered(true);
        console.line(if allow {
            format!("Waiting for {} to accept the link.", request.host)
        } else {
            "Link declined.".to_owned()
        });
        self.release(console);
        let reply = response(&request, allow);
        self.phase = Phase::Answered(request, allow);
        Some(reply)
    }

    fn on_open(&mut self, number: u64, role: Role, console: &Console) -> Vec<Value> {
        // Only this user's own yes opens a link, whatever the server says.
        let request = match &self.phase {
            Phase::Answered(request, true) => request.clone(),
            Phase::Open(request, epoch) if number > epoch.number => request.clone(),
            _ => return Vec::new(),
        };
        let Ok(handshake) = Handshake::new() else {
            return self.fail(console);
        };
        let replies = vec![
            status(&request.link_id, Stage::Connecting),
            frame(&request.link_id, number, &handshake.peer_key()),
        ];
        let keys = Keys::Exchanging(handshake, role == Role::A);
        self.phase = Phase::Open(request, Epoch { number, keys });
        replies
    }

    fn on_frame(&mut self, number: u64, data: &str, console: &Console) -> Vec<Value> {
        let Phase::Open(request, epoch) = &mut self.phase else {
            return Vec::new();
        };
        // A frame of an older exchange was in flight when a new one began.
        if number != epoch.number {
            return Vec::new();
        }
        let bytes = Some(data)
            .filter(|data| data.len() <= MAX_FRAME)
            .and_then(|data| STANDARD.decode(data).ok());
        let context = format!("clud peer link v1|{}|{}", request.link_id, epoch.number);
        let keys = std::mem::replace(&mut epoch.keys, Keys::Failed);
        let Some((keys, reply)) = bytes.and_then(|bytes| advance(keys, &context, &bytes)) else {
            return self.fail(console);
        };
        let sealed = matches!(keys, Keys::Sealed);
        epoch.keys = keys;
        let mut replies = Vec::new();
        replies.extend(reply.map(|bytes| frame(&request.link_id, epoch.number, &bytes)));
        if sealed {
            replies.push(status(&request.link_id, Stage::Checking));
            console.line(format!("Linked with {}.", request.host));
        }
        replies
    }

    /// The channel cannot be trusted any more: end the link on both sides.
    fn fail(&mut self, console: &Console) -> Vec<Value> {
        let reply = self
            .request()
            .map(|request| close(&request.link_id, "channel_failed"));
        self.end("channel_failed", console);
        reply.into_iter().collect()
    }

    /// The link is over; say why, once.
    fn end(&mut self, reason: &str, console: &Console) {
        if matches!(self.phase, Phase::Confirm(_)) {
            console.answered(false);
        }
        self.release(console);
        let phase = std::mem::replace(&mut self.phase, Phase::Idle);
        let (Phase::Confirm(request) | Phase::Answered(request, true) | Phase::Open(request, _)) =
            phase
        else {
            return;
        };
        let host = request.host;
        console.line(match reason {
            "refused" => format!("{host} did not accept the link."),
            "operator" => format!("{} ended the link with {host}.", request.operator),
            "channel_failed" => {
                format!("The link with {host} failed its encryption check and was ended.")
            }
            _ => format!("The link with {host} has ended."),
        });
    }

    fn release(&mut self, console: &Console) {
        if std::mem::take(&mut self.holding) {
            console.hold(false);
        }
    }

    /// Control was revoked or the session ended. The server ends the link too.
    pub fn shutdown(&mut self, console: &Console) {
        self.end("", console);
    }

    /// Reconcile with the server's record after a reconnect. An open link
    /// needs nothing: the server starts a new epoch.
    pub fn on_resume(&mut self, record: &Value, console: &Console) -> Option<Value> {
        let record = Record::deserialize(record).unwrap_or_default();
        let theirs = record.link_id.as_deref();
        if self.request().is_some() && !theirs.is_some_and(|link_id| self.is_link(link_id)) {
            self.end("", console);
        }
        match &self.phase {
            // The question never arrived, or belongs to a link that is gone.
            Phase::Idle => theirs.map(|link_id| close(link_id, "revoked")),
            Phase::Answered(request, allow) if !record.accepted => Some(response(request, *allow)),
            _ => None,
        }
    }
}

/// One step of an exchange: the next state and what to send. `None` if the
/// frame is not exactly what the other side would have sent next.
fn advance(keys: Keys, context: &str, bytes: &[u8]) -> Option<(Keys, Option<Vec<u8>>)> {
    match keys {
        Keys::Exchanging(handshake, first) => {
            let mut channel = handshake.finish_peer(context, first, bytes)?;
            let ready = channel.seal(e2e::BINARY, READY).ok()?;
            Some((Keys::Confirming(channel), Some(ready)))
        }
        Keys::Confirming(mut channel) => {
            let (kind, inner) = channel.open(bytes).ok()?;
            (kind == e2e::BINARY && inner == READY).then_some((Keys::Sealed, None))
        }
        Keys::Sealed | Keys::Failed => None,
    }
}

fn status(link_id: &str, stage: Stage) -> Value {
    json!({"type":"peer_status", "link_id":link_id, "stage":stage.name()})
}

fn frame(link_id: &str, epoch: u64, bytes: &[u8]) -> Value {
    json!({"type":"peer_frame", "link_id":link_id, "epoch":epoch, "data":STANDARD.encode(bytes)})
}

#[cfg(test)]
#[path = "peer_tests.rs"]
mod tests;
