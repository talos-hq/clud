//! Client for lokr's dialog protocol, `lokr request --session` version 1
//! (talos-hq/clud#3121 section 5.3; forge-ci/lokr `docs/protocol.md`).
//!
//! One lokr window stays open for a whole authentication, so a wrong
//! password is retried in the same window (F7), and the secret crosses only
//! the private socketpair lokr inherits as fd 3, never a file (F8).
//!
//! Framing: a kind byte (`J` JSON, `S` secret), a big-endian `u32` payload
//! length, then the payload, at most 64 KiB. lokr sends exactly one `S`
//! frame directly after each `submit`; clud never sends one.

use std::io::{self, Read, Write};
use std::time::Duration;

use serde::Serialize;
use zeroize::{Zeroize, Zeroizing};

use super::{Failure, Secret};
use crate::platform::lokr_session as host;

pub(crate) const KIND_JSON: u8 = b'J';
pub(crate) const KIND_SECRET: u8 = b'S';
pub(crate) const MAX_PAYLOAD: usize = 65_536;
/// The protocol version this client speaks.
pub(crate) const PROTOCOL: u64 = 1;
/// How long a verdict's window may stay up waiting for the user's Close.
const CLOSE_WAIT: Duration = Duration::from_secs(60);
/// Slack past lokr's own deadline before clud stops waiting on a silent lokr.
const DEADLINE_SLACK: Duration = Duration::from_secs(15);

/// One decoded frame.
pub(crate) enum Frame {
    Json(serde_json::Value),
    Secret(Secret),
}

/// Write one frame.
pub(crate) fn write_frame(writer: &mut impl Write, kind: u8, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame too large",
        ));
    }
    let len = u32::try_from(payload.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let mut header = [0u8; 5];
    header[0] = kind;
    header[1..].copy_from_slice(&len.to_be_bytes());
    writer.write_all(&header)?;
    writer.write_all(payload)?;
    writer.flush()
}

/// Read one frame. An unknown kind, an oversized frame, malformed JSON or a
/// non-UTF-8 secret is `InvalidData`: the caller treats the channel as closed.
pub(crate) fn read_frame(reader: &mut impl Read) -> io::Result<Frame> {
    let mut header = [0u8; 5];
    reader.read_exact(&mut header)?;
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > MAX_PAYLOAD || !matches!(header[0], KIND_JSON | KIND_SECRET) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad frame header",
        ));
    }
    let mut payload = Zeroizing::new(vec![0u8; len]);
    reader.read_exact(&mut payload)?;
    if header[0] == KIND_SECRET {
        return match String::from_utf8(std::mem::take(&mut *payload)) {
            Ok(text) => Ok(Frame::Secret(Zeroizing::new(text))),
            Err(error) => {
                error.into_bytes().zeroize();
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "secret is not UTF-8",
                ))
            }
        };
    }
    let value: serde_json::Value = serde_json::from_slice(&payload)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "malformed JSON frame"))?;
    if !value.get("type").is_some_and(serde_json::Value::is_string) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame has no type",
        ));
    }
    Ok(Frame::Json(value))
}

/// A `status` report (spec 5.2). It carries no key events or lengths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Status {
    Mapped,
    FirstFrame(u64),
    Focused(bool),
    Banner(bool),
    FieldFocused,
    Other,
}

/// A JSON message from lokr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Event {
    Hello { protocol: u64, version: String },
    Status(Status),
    Submit { duration_id: Option<String> },
    Cancelled,
    Timeout,
    Closed,
    Unavailable(String),
    Unknown,
}

pub(crate) fn parse_event(value: &serde_json::Value) -> Event {
    let text = |key: &str| value.get(key).and_then(serde_json::Value::as_str);
    let flag = |key: &str| value.get(key).and_then(serde_json::Value::as_bool);
    match text("type").unwrap_or_default() {
        "hello" => Event::Hello {
            protocol: value
                .get("protocol")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
            version: text("version").unwrap_or_default().to_owned(),
        },
        "status" => Event::Status(match text("event").unwrap_or_default() {
            "mapped" => Status::Mapped,
            "first_frame_ms" => Status::FirstFrame(
                value
                    .get("ms")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
            ),
            "focused" => flag("focused").map_or(Status::Other, Status::Focused),
            "banner" => flag("shown").map_or(Status::Other, Status::Banner),
            "field_focused" => Status::FieldFocused,
            _ => Status::Other,
        }),
        "submit" => Event::Submit {
            duration_id: text("duration_id").map(str::to_owned),
        },
        "cancelled" => Event::Cancelled,
        "timeout" => Event::Timeout,
        "closed" => Event::Closed,
        "unavailable" => Event::Unavailable(text("reason").unwrap_or_default().to_owned()),
        _ => Event::Unknown,
    }
}

/// One option of the duration picker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct DurationOption {
    pub id: String,
    pub label: String,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why_disabled: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The `open` message. Only `kind` is required by lokr.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Open {
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub footer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requester: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub durations: Option<Vec<DurationOption>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_secs: Option<u64>,
}

/// A message from clud to lokr.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Reply {
    Open(Open),
    Verifying,
    Rejected {
        attempt: u32,
        attempts_left: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    Accepted,
    Downgraded {
        reason: String,
    },
    Failed {
        reason: String,
    },
}

/// The user's answer to one round.
pub(crate) struct Submitted {
    pub duration_id: Option<String>,
    pub secret: Secret,
}

/// One conversation with a lokr window over any byte stream. `alert` runs
/// at most once, the first time lokr reports the window is not focused.
pub(crate) struct Session<S> {
    stream: S,
    alert: Option<Box<dyn FnOnce()>>,
}

impl<S: Read + Write> Session<S> {
    /// Read `hello`, check the protocol, then send `open`. A lokr that does
    /// not speak protocol 1 is `Unavailable`.
    pub(crate) fn begin(
        mut stream: S,
        open: Open,
        alert: Option<Box<dyn FnOnce()>>,
    ) -> Result<Self, Failure> {
        let speaks_v1 = match read_frame(&mut stream) {
            Ok(Frame::Json(value)) => matches!(
                parse_event(&value),
                Event::Hello { protocol, ref version }
                    if protocol == PROTOCOL && supports_kind(version, open.kind)
            ),
            _ => false,
        };
        if !speaks_v1 {
            return Err(Failure::Unavailable);
        }
        let mut session = Self { stream, alert };
        session.send(&Reply::Open(open))?;
        Ok(session)
    }

    pub(crate) fn send(&mut self, reply: &Reply) -> Result<(), Failure> {
        let payload = serde_json::to_vec(reply).map_err(|_| Failure::Sink)?;
        write_frame(&mut self.stream, KIND_JSON, &payload).map_err(|_| Failure::Sink)
    }

    fn status(&mut self, status: &Status) {
        if matches!(status, Status::Focused(false) | Status::Banner(true)) {
            if let Some(alert) = self.alert.take() {
                alert();
            }
        }
    }

    /// Wait for the user's next answer, handling status reports on the way.
    pub(crate) fn answer(&mut self) -> Result<Submitted, Failure> {
        loop {
            let value = match read_frame(&mut self.stream) {
                Ok(Frame::Json(value)) => value,
                Ok(Frame::Secret(_)) => return Err(Failure::Sink),
                Err(error) if is_timeout(&error) => return Err(Failure::TimedOut),
                Err(_) => return Err(Failure::Sink),
            };
            match parse_event(&value) {
                Event::Status(status) => self.status(&status),
                Event::Submit { duration_id } => {
                    return match read_frame(&mut self.stream) {
                        Ok(Frame::Secret(secret)) => Ok(Submitted {
                            duration_id,
                            secret,
                        }),
                        _ => Err(Failure::Sink),
                    };
                }
                Event::Cancelled => return Err(Failure::Cancelled),
                Event::Timeout => return Err(Failure::TimedOut),
                Event::Unavailable(_) => return Err(Failure::Unavailable),
                Event::Closed => return Err(Failure::Sink),
                Event::Hello { .. } | Event::Unknown => {}
            }
        }
    }

    /// Wait until lokr reports `closed` or ends the channel, so a verdict the
    /// user must acknowledge stays on screen.
    pub(crate) fn wait_closed(&mut self) {
        while let Ok(frame) = read_frame(&mut self.stream) {
            if let Frame::Json(value) = frame {
                match parse_event(&value) {
                    Event::Status(status) => self.status(&status),
                    Event::Closed | Event::Cancelled | Event::Timeout => return,
                    _ => {}
                }
            }
        }
    }

    pub(crate) fn stream(&self) -> &S {
        &self.stream
    }
}

/// The first lokr that draws a `kind`: `consent` (no password field, for
/// Windows UAC) arrived in 0.1.4; an older lokr rejects it and exits.
pub(crate) const CONSENT_SINCE: (u64, u64, u64) = (0, 1, 4);

/// Whether lokr `version` can show `kind`.
pub(crate) fn supports_kind(version: &str, kind: &str) -> bool {
    if kind != "consent" {
        return true;
    }
    let mut parts = version
        .trim()
        .split(['.', '-', '+'])
        .map(|part| part.parse::<u64>().ok());
    let mut next = || parts.next().flatten().unwrap_or(0);
    (next(), next(), next()) >= CONSENT_SINCE
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// lokr's prompt deadline in seconds: the caller's bound, kept below sudo's
/// default `passwd_timeout` of five minutes (spec 5.3).
pub(crate) fn deadline_secs(timeout: Duration) -> u64 {
    timeout.as_secs().clamp(1, 285)
}

/// A session with a real lokr process.
pub(crate) struct Window {
    session: Session<host::Channel>,
    _child: host::Child,
}

impl Window {
    /// Start `lokr request --session` and open the window. `Unavailable`
    /// when this host has no session channel or lokr does not speak it.
    pub(crate) fn open(open: Open, alert: Option<Box<dyn FnOnce()>>) -> Result<Self, Failure> {
        if !host::SUPPORTED {
            return Err(Failure::Unavailable);
        }
        let deadline = open.deadline_secs.map(Duration::from_secs);
        let binary = super::lokr::locate()?.0;
        let argv = vec![
            binary.to_string_lossy().into_owned(),
            "request".to_owned(),
            "--session".to_owned(),
        ];
        let (child, channel) = host::spawn(&argv).map_err(|_| Failure::Unavailable)?;
        // A lokr that never answers must not hold the caller forever.
        let _ = host::set_read_timeout(&channel, deadline.map(|d| d + DEADLINE_SLACK));
        let session = Session::begin(channel, open, alert)?;
        Ok(Self {
            session,
            _child: child,
        })
    }

    pub(crate) fn answer(&mut self) -> Result<Submitted, Failure> {
        self.session.answer()
    }

    pub(crate) fn send(&mut self, reply: &Reply) -> Result<(), Failure> {
        self.session.send(reply)
    }

    /// Send a verdict the window shows until the user closes it.
    pub(crate) fn conclude(&mut self, reply: &Reply) {
        if self.session.send(reply).is_ok() {
            let _ = host::set_read_timeout(self.session.stream(), Some(CLOSE_WAIT));
            self.session.wait_closed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn json_frame(value: &serde_json::Value) -> Vec<u8> {
        let mut out = Vec::new();
        write_frame(&mut out, KIND_JSON, &serde_json::to_vec(value).unwrap()).unwrap();
        out
    }

    fn read_json(reader: &mut impl Read) -> serde_json::Value {
        match read_frame(reader).unwrap() {
            Frame::Json(value) => value,
            Frame::Secret(_) => panic!("clud never sends a secret frame"),
        }
    }

    /// A scripted lokr on the far end of a real socketpair.
    fn fake_lokr(
        script: impl FnOnce(&mut host::Channel) + Send + 'static,
    ) -> Option<(host::Channel, std::thread::JoinHandle<()>)> {
        let (ours, mut theirs) = host::pair().ok()?;
        let handle = std::thread::spawn(move || script(&mut theirs));
        Some((ours, handle))
    }

    fn hello(lokr: &mut host::Channel) {
        lokr.write_all(&json_frame(
            &json!({"type":"hello","protocol":1,"version":"0.1.3"}),
        ))
        .unwrap();
    }

    fn submit(lokr: &mut host::Channel, duration: Option<&str>, secret: &str) {
        lokr.write_all(&json_frame(
            &json!({"type":"submit","duration_id":duration}),
        ))
        .unwrap();
        write_frame(lokr, KIND_SECRET, secret.as_bytes()).unwrap();
    }

    fn elevation() -> Open {
        Open {
            kind: "elevation",
            command: Some("id".into()),
            account: Some("alice".into()),
            deadline_secs: Some(240),
            ..Open::default()
        }
    }

    #[test]
    fn consent_needs_lokr_0_1_4_and_other_kinds_any_v1_lokr() {
        assert!(supports_kind("0.1.3", "elevation"));
        assert!(supports_kind("", "secret"));
        assert!(!supports_kind("0.1.3", "consent"));
        assert!(!supports_kind("garbage", "consent"));
        assert!(supports_kind("0.1.4", "consent"));
        assert!(supports_kind("0.1.10-rc.1", "consent"));
        assert!(supports_kind("1.0.0", "consent"));
    }

    #[test]
    fn an_old_lokr_cannot_host_a_consent_window() {
        let Some((ours, handle)) = fake_lokr(hello) else {
            return;
        };
        let consent = Open {
            kind: "consent",
            ..Open::default()
        };
        assert!(matches!(
            Session::begin(ours, consent, None),
            Err(Failure::Unavailable)
        ));
        crate::sync::join(
            handle,
            crate::sync::Deadline::after(std::time::Duration::from_secs(5)),
        )
        .expect("worker finished before the test deadline")
        .unwrap();
    }

    #[test]
    fn frames_round_trip_and_reject_bad_headers() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, KIND_SECRET, b"hunter2").unwrap();
        assert_eq!(&bytes[..5], &[b'S', 0, 0, 0, 7]);
        match read_frame(&mut &bytes[..]).unwrap() {
            Frame::Secret(secret) => assert_eq!(secret.as_str(), "hunter2"),
            Frame::Json(_) => panic!("expected a secret frame"),
        }
        let unknown = [b'X', 0, 0, 0, 0];
        assert_eq!(
            read_frame(&mut &unknown[..]).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
        let oversized = [b'J', 0, 1, 0, 1];
        assert_eq!(
            read_frame(&mut &oversized[..]).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
        let mut untyped = Vec::new();
        write_frame(&mut untyped, KIND_JSON, b"{\"x\":1}").unwrap();
        assert!(read_frame(&mut &untyped[..]).is_err());
        let mut garbage = Vec::new();
        write_frame(&mut garbage, KIND_JSON, b"not json").unwrap();
        assert!(read_frame(&mut &garbage[..]).is_err());
        assert!(write_frame(&mut Vec::new(), KIND_JSON, &vec![b' '; MAX_PAYLOAD + 1]).is_err());
    }

    #[test]
    fn events_parse_and_unknown_fields_are_ignored() {
        assert_eq!(
            parse_event(&json!({"type":"status","event":"focused","focused":false,"extra":1})),
            Event::Status(Status::Focused(false))
        );
        assert_eq!(
            parse_event(&json!({"type":"status","event":"banner","shown":true})),
            Event::Status(Status::Banner(true))
        );
        assert_eq!(
            parse_event(&json!({"type":"status","event":"first_frame_ms","ms":142})),
            Event::Status(Status::FirstFrame(142))
        );
        assert_eq!(
            parse_event(&json!({"type":"status","event":"new_thing"})),
            Event::Status(Status::Other)
        );
        assert_eq!(
            parse_event(&json!({"type":"submit","duration_id":null})),
            Event::Submit { duration_id: None }
        );
        assert_eq!(parse_event(&json!({"type":"later"})), Event::Unknown);
    }

    #[test]
    fn replies_serialize_to_the_documented_shapes() {
        let rejected = Reply::Rejected {
            attempt: 2,
            attempts_left: 2,
            message: None,
        };
        assert_eq!(
            serde_json::to_value(&rejected).unwrap(),
            json!({"type":"rejected","attempt":2,"attempts_left":2})
        );
        assert_eq!(
            serde_json::to_value(Reply::Accepted).unwrap(),
            json!({"type":"accepted"})
        );
        let open = serde_json::to_value(Reply::Open(elevation())).unwrap();
        assert_eq!(
            open,
            json!({"type":"open","kind":"elevation","command":"id","account":"alice","deadline_secs":240})
        );
    }

    #[test]
    fn wrong_password_is_retried_in_the_same_window() {
        let Some((channel, lokr)) = fake_lokr(|lokr| {
            hello(lokr);
            assert_eq!(read_json(lokr)["type"], "open");
            lokr.write_all(&json_frame(&json!({"type":"status","event":"mapped"})))
                .unwrap();
            submit(lokr, Some("once"), "wrong");
            let rejected = read_json(lokr);
            assert_eq!(rejected["type"], "rejected");
            assert_eq!(rejected["attempt"], 2);
            assert_eq!(rejected["attempts_left"], 2);
            submit(lokr, Some("once"), "right");
            assert_eq!(read_json(lokr)["type"], "accepted");
            lokr.write_all(&json_frame(&json!({"type":"closed"})))
                .unwrap();
        }) else {
            return; // no socketpair on this host
        };
        let mut session = Session::begin(channel, elevation(), None).ok().unwrap();
        let first = session.answer().ok().unwrap();
        assert_eq!(first.secret.as_str(), "wrong");
        assert_eq!(first.duration_id.as_deref(), Some("once"));
        session
            .send(&Reply::Rejected {
                attempt: 2,
                attempts_left: 2,
                message: None,
            })
            .unwrap();
        assert_eq!(session.answer().ok().unwrap().secret.as_str(), "right");
        session.send(&Reply::Accepted).unwrap();
        session.wait_closed();
        crate::sync::join(
            lokr,
            crate::sync::Deadline::after(std::time::Duration::from_secs(5)),
        )
        .expect("worker finished before the test deadline")
        .unwrap();
    }

    #[test]
    fn unfocused_window_alerts_exactly_once() {
        let Some((channel, lokr)) = fake_lokr(|lokr| {
            hello(lokr);
            read_json(lokr);
            for frame in [
                json!({"type":"status","event":"focused","focused":false}),
                json!({"type":"status","event":"banner","shown":true}),
                json!({"type":"status","event":"focused","focused":true}),
                json!({"type":"status","event":"focused","focused":false}),
            ] {
                lokr.write_all(&json_frame(&frame)).unwrap();
            }
            submit(lokr, None, "pw");
        }) else {
            return;
        };
        let count = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = count.clone();
        let mut session = Session::begin(
            channel,
            elevation(),
            Some(Box::new(move || seen.set(seen.get() + 1))),
        )
        .ok()
        .unwrap();
        assert_eq!(session.answer().ok().unwrap().secret.as_str(), "pw");
        assert_eq!(count.get(), 1);
        crate::sync::join(
            lokr,
            crate::sync::Deadline::after(std::time::Duration::from_secs(5)),
        )
        .expect("worker finished before the test deadline")
        .unwrap();
    }

    #[test]
    fn cancel_timeout_unavailable_and_hangup_map_to_failures() {
        for (event, expected) in [
            (json!({"type":"cancelled"}), Failure::Cancelled),
            (json!({"type":"timeout"}), Failure::TimedOut),
            (
                json!({"type":"unavailable","reason":"no display"}),
                Failure::Unavailable,
            ),
        ] {
            let frame = json_frame(&event);
            let Some((channel, lokr)) = fake_lokr(move |lokr| {
                hello(lokr);
                read_json(lokr);
                lokr.write_all(&frame).unwrap();
            }) else {
                return;
            };
            let mut session = Session::begin(channel, elevation(), None).ok().unwrap();
            assert_eq!(session.answer().err(), Some(expected));
            crate::sync::join(
                lokr,
                crate::sync::Deadline::after(std::time::Duration::from_secs(5)),
            )
            .expect("worker finished before the test deadline")
            .unwrap();
        }
        let Some((channel, lokr)) = fake_lokr(|lokr| {
            hello(lokr);
            read_json(lokr);
        }) else {
            return;
        };
        let mut session = Session::begin(channel, elevation(), None).ok().unwrap();
        crate::sync::join(
            lokr,
            crate::sync::Deadline::after(std::time::Duration::from_secs(5)),
        )
        .expect("worker finished before the test deadline")
        .unwrap();
        assert_eq!(session.answer().err(), Some(Failure::Sink));
    }

    #[test]
    fn a_lokr_without_protocol_one_is_unavailable() {
        let Some((channel, lokr)) = fake_lokr(|lokr| {
            lokr.write_all(&json_frame(
                &json!({"type":"hello","protocol":2,"version":"9"}),
            ))
            .unwrap();
        }) else {
            return;
        };
        assert_eq!(
            Session::begin(channel, elevation(), None).err(),
            Some(Failure::Unavailable)
        );
        crate::sync::join(
            lokr,
            crate::sync::Deadline::after(std::time::Duration::from_secs(5)),
        )
        .expect("worker finished before the test deadline")
        .unwrap();
        // An old lokr that exits without a hello.
        let Some((channel, lokr)) = fake_lokr(|_| {}) else {
            return;
        };
        crate::sync::join(
            lokr,
            crate::sync::Deadline::after(std::time::Duration::from_secs(5)),
        )
        .expect("worker finished before the test deadline")
        .unwrap();
        assert_eq!(
            Session::begin(channel, elevation(), None).err(),
            Some(Failure::Unavailable)
        );
    }

    #[test]
    fn a_silent_lokr_times_out_instead_of_hanging() {
        let Some((channel, lokr)) = fake_lokr(|lokr| {
            hello(lokr);
            read_json(lokr);
            std::thread::sleep(Duration::from_millis(400));
        }) else {
            return;
        };
        host::set_read_timeout(&channel, Some(Duration::from_millis(50))).unwrap();
        let mut session = Session::begin(channel, elevation(), None).ok().unwrap();
        assert_eq!(session.answer().err(), Some(Failure::TimedOut));
        crate::sync::join(
            lokr,
            crate::sync::Deadline::after(std::time::Duration::from_secs(5)),
        )
        .expect("worker finished before the test deadline")
        .unwrap();
    }

    #[test]
    fn deadline_stays_below_sudo_passwd_timeout() {
        assert_eq!(deadline_secs(Duration::from_secs(300)), 285);
        assert_eq!(deadline_secs(Duration::from_secs(2)), 2);
        assert_eq!(deadline_secs(Duration::ZERO), 1);
    }
}
