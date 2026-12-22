//! "Request Desktop Control": the client's half of the operator's request to
//! use this computer's mouse and keyboard.
//!
//! It is a step up from the shell grant, shaped like Request sudo
//! (`sudo.rs`): the operator asks (`desktop_request`), the user answers a
//! local `[y/N]`, and the server only ever hears a closed set of states
//! (`desktop_state`). While active, each `desktop_action` is checked against
//! an allowlist, mapped to one `cua-driver` tool aimed at the primary desktop,
//! and answered with `desktop_result` (plus `desktop_snapshot` chunks for a
//! screenshot). No video: a screenshot is one still image the operator asks
//! for, to aim clicks. See
//! `docs/architecture/remote-assistance.md#desktop-control`.

use super::console::Console;
use base64::Engine;
use serde_json::{json, Map, Value};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long one approval lasts; the operator must ask again after it.
pub(super) const CAP: Duration = Duration::from_secs(60 * 60);
/// Longest `type` action, in characters.
const MAX_TEXT_CHARS: usize = 1000;
/// Coordinates are pixels of the last screenshot; anything past this is not.
const MAX_COORD: f64 = 20_000.0;
/// Actions sent to the driver and not yet answered.
const MAX_IN_FLIGHT: usize = 16;
/// Base64 characters per `desktop_snapshot` frame (the server caps text
/// frames at 128 KiB).
const SNAPSHOT_CHUNK: usize = 64 * 1024;
const SNAPSHOT_DEFAULT_DIM: u64 = 1280;
const SNAPSHOT_MIN_DIM: u64 = 320;
const SNAPSHOT_MAX_DIM: u64 = 1920;
const JPEG_QUALITY: u8 = 70;
const MODIFIERS: [&str; 4] = ["ctrl", "shift", "alt", "super"];
const NAMED_KEYS: [&str; 19] = [
    "enter",
    "return",
    "tab",
    "escape",
    "space",
    "backspace",
    "delete",
    "insert",
    "home",
    "end",
    "pageup",
    "pagedown",
    "up",
    "down",
    "left",
    "right",
    "capslock",
    "menu",
    "printscreen",
];

/// Why control is unavailable. A closed set: no driver text leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reason {
    /// Shell control is not granted.
    NotGranted,
    /// No interactive desktop here (headless, Session 0, unsupported OS).
    NoDesktop,
    /// The input driver could not be installed or started.
    DriverFailed,
}

impl Reason {
    fn name(self) -> &'static str {
        match self {
            Self::NotGranted => "not_granted",
            Self::NoDesktop => "no_desktop",
            Self::DriverFailed => "driver_failed",
        }
    }
}

/// The states the server may hear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Wire {
    Prompting,
    /// Unix time the cap ends it.
    Active(u64),
    Denied,
    Unavailable(Reason),
    Dropped,
    Expired,
}

impl Wire {
    fn name(self) -> &'static str {
        match self {
            Self::Prompting => "prompting",
            Self::Active(_) => "active",
            Self::Denied => "denied",
            Self::Unavailable(_) => "unavailable",
            Self::Dropped => "dropped",
            Self::Expired => "expired",
        }
    }
}

/// `{"type":"desktop_state", "request_id"?, "state", "until"?, "reason"?}`.
pub(super) fn state_event(request_id: Option<&str>, state: Wire) -> Value {
    let mut event = json!({"type":"desktop_state", "state":state.name()});
    if let Some(id) = request_id {
        event["request_id"] = json!(id);
    }
    match state {
        Wire::Active(until) => event["until"] = json!(until),
        Wire::Unavailable(reason) => event["reason"] = json!(reason.name()),
        _ => {}
    }
    event
}

/// Whether to advertise `desktop`: the input driver publishes a build for
/// this host and there is a display to drive.
pub(super) fn advertised() -> bool {
    crate::computer_use::desktop_available()
}

/// The question, exactly as the user sees it.
pub(super) fn consent_lines(operator: &str) -> [String; 3] {
    [
        format!(
            "{operator} is asking to control your mouse and keyboard for up to 1 hour, \
             and to see still screenshots of your screen to aim clicks."
        ),
        "Press Ctrl+C in this window at any time to end the session and take back control."
            .to_owned(),
        crate::yes_no::question(
            &format!("Allow mouse and keyboard control for {operator}?"),
            crate::yes_no::Default::No,
        ),
    ]
}

/// A tool call with the desktop target, or the closed code for a bad action.
pub(super) struct ToolCall {
    pub tool: &'static str,
    pub args: Value,
    pub snapshot: bool,
}

fn desktop_args(fields: Value) -> Value {
    let mut args = fields;
    args["target"] = json!({"kind":"desktop", "display_id":"primary"});
    args
}

fn coord(action: &Value, name: &str) -> Result<f64, &'static str> {
    action[name]
        .as_f64()
        .filter(|value| value.is_finite() && (0.0..=MAX_COORD).contains(value))
        .ok_or("invalid")
}

fn optional_point(action: &Value, args: &mut Map<String, Value>) -> Result<(), &'static str> {
    if action.get("x").is_none() && action.get("y").is_none() {
        return Ok(());
    }
    args.insert("x".into(), json!(coord(action, "x")?));
    args.insert("y".into(), json!(coord(action, "y")?));
    Ok(())
}

fn valid_key(key: &str) -> bool {
    let lowered = key.to_ascii_lowercase();
    NAMED_KEYS.contains(&lowered.as_str())
        || MODIFIERS.contains(&lowered.as_str())
        || lowered
            .strip_prefix('f')
            .and_then(|n| n.parse::<u8>().ok())
            .is_some_and(|n| (1..=12).contains(&n))
        || (key.len() == 1 && key.bytes().all(|b| b.is_ascii_graphic()))
}

fn modifiers(action: &Value) -> Result<Vec<String>, &'static str> {
    let Some(list) = action.get("modifiers") else {
        return Ok(Vec::new());
    };
    let list = list.as_array().ok_or("invalid")?;
    list.iter()
        .map(|m| {
            m.as_str()
                .map(str::to_ascii_lowercase)
                .filter(|m| MODIFIERS.contains(&m.as_str()))
                .ok_or("invalid")
        })
        .collect()
}

fn click(action: &Value) -> Result<ToolCall, &'static str> {
    let button = action["button"].as_str().unwrap_or("left");
    if !["left", "right", "middle"].contains(&button) {
        return Err("invalid");
    }
    let count = action["count"].as_u64().unwrap_or(1);
    if !(1..=3).contains(&count) {
        return Err("invalid");
    }
    let mut fields = json!({
        "x": coord(action, "x")?, "y": coord(action, "y")?,
        "button": button, "count": count,
    });
    let held = modifiers(action)?;
    if !held.is_empty() {
        fields["modifier"] = json!(held);
    }
    Ok(ToolCall {
        tool: "click",
        args: desktop_args(fields),
        snapshot: false,
    })
}

fn key(action: &Value) -> Result<ToolCall, &'static str> {
    let key = action["key"]
        .as_str()
        .filter(|k| valid_key(k))
        .ok_or("invalid")?;
    Ok(ToolCall {
        tool: "press_key",
        args: desktop_args(json!({"key": key, "modifiers": modifiers(action)?})),
        snapshot: false,
    })
}

fn hotkey(action: &Value) -> Result<ToolCall, &'static str> {
    let keys = action["keys"].as_array().ok_or("invalid")?;
    if keys.is_empty() || keys.len() > 5 {
        return Err("invalid");
    }
    let keys = keys
        .iter()
        .map(|k| k.as_str().filter(|k| valid_key(k)).ok_or("invalid"))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ToolCall {
        tool: "hotkey",
        args: desktop_args(json!({"keys": keys})),
        snapshot: false,
    })
}

fn type_text(action: &Value) -> Result<ToolCall, &'static str> {
    let text = action["text"].as_str().ok_or("invalid")?;
    let chars = text.chars().count();
    let clean = text
        .chars()
        .all(|c| !c.is_control() || c == '\n' || c == '\t');
    if chars == 0 || chars > MAX_TEXT_CHARS || !clean {
        return Err("invalid");
    }
    Ok(ToolCall {
        tool: "type_text",
        args: desktop_args(json!({"text": text})),
        snapshot: false,
    })
}

fn scroll(action: &Value) -> Result<ToolCall, &'static str> {
    let direction = action["direction"]
        .as_str()
        .filter(|d| ["up", "down", "left", "right"].contains(d))
        .ok_or("invalid")?;
    let amount = action["amount"].as_u64().unwrap_or(3);
    if !(1..=20).contains(&amount) {
        return Err("invalid");
    }
    let mut fields = Map::new();
    fields.insert("direction".into(), json!(direction));
    fields.insert("amount".into(), json!(amount));
    optional_point(action, &mut fields)?;
    Ok(ToolCall {
        tool: "scroll",
        args: desktop_args(Value::Object(fields)),
        snapshot: false,
    })
}

fn snapshot(action: &Value) -> ToolCall {
    let dim = action["max_dimension"]
        .as_u64()
        .unwrap_or(SNAPSHOT_DEFAULT_DIM)
        .clamp(SNAPSHOT_MIN_DIM, SNAPSHOT_MAX_DIM);
    ToolCall {
        tool: "get_desktop_state",
        args: json!({"max_image_dimension": dim}),
        snapshot: true,
    }
}

/// Map one operator action to its tool call. Anything not on the list, or
/// out of range, is `Err("invalid")`; the server never names a tool.
pub(super) fn tool_call(action: &Value) -> Result<ToolCall, &'static str> {
    match action["kind"].as_str() {
        Some("click") => click(action),
        Some("key") => key(action),
        Some("hotkey") => hotkey(action),
        Some("type") => type_text(action),
        Some("scroll") => scroll(action),
        Some("snapshot") => Ok(snapshot(action)),
        _ => Err("invalid"),
    }
}

fn result_event(action_id: &str, code: Option<&str>) -> Value {
    let mut event = json!({"type":"desktop_result", "action_id":action_id, "ok":code.is_none()});
    if let Some(code) = code {
        event["code"] = json!(code);
    }
    event
}

/// The driver's PNG, re-encoded as JPEG: `(jpeg, width, height)`.
fn jpeg_from(result: &Value) -> Option<(Vec<u8>, u32, u32)> {
    let data = result["content"]
        .as_array()?
        .iter()
        .find(|block| block["type"] == "image")?["data"]
        .as_str()?;
    let png = base64::engine::general_purpose::STANDARD
        .decode(data)
        .ok()?;
    let image = image::load_from_memory(&png).ok()?.to_rgb8();
    let (width, height) = image.dimensions();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, JPEG_QUALITY)
        .encode_image(&image)
        .ok()?;
    Some((jpeg, width, height))
}

/// What the server is sent for one answered action. A refusal's text stays
/// here; only the code `refused` leaves. Runs on the worker thread.
pub(super) fn result_events(
    action_id: &str,
    snapshot: bool,
    result: Result<Value, String>,
) -> Vec<Value> {
    let Ok(result) = result else {
        return vec![result_event(action_id, Some("refused"))];
    };
    if !snapshot {
        return vec![result_event(action_id, None)];
    }
    let Some((jpeg, width, height)) = jpeg_from(&result) else {
        return vec![result_event(action_id, Some("refused"))];
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(jpeg);
    let chunks: Vec<&str> = encoded
        .as_bytes()
        .chunks(SNAPSHOT_CHUNK)
        .map(|chunk| std::str::from_utf8(chunk).unwrap_or_default())
        .collect();
    let last = chunks.len().saturating_sub(1);
    let mut events: Vec<Value> = chunks
        .into_iter()
        .enumerate()
        .map(|(seq, data)| {
            json!({
                "type":"desktop_snapshot", "action_id":action_id, "seq":seq, "last":seq == last,
                "mime":"image/jpeg", "width":width, "height":height, "data":data,
            })
        })
        .collect();
    events.push(result_event(action_id, None));
    events
}

/// Calls one tool on the started driver.
pub(super) type Caller = Box<dyn FnMut(&str, &Value) -> Result<Value, String> + Send>;
/// Installs (if needed) and starts the driver. Blocking.
pub(super) type Starter = Box<dyn FnOnce() -> Result<Caller, String> + Send>;

fn driver_starter() -> Starter {
    Box::new(|| {
        let mut client = crate::computer_use::driver_client::DriverClient::start()?;
        Ok(Box::new(move |tool: &str, args: &Value| client.call(tool, args)) as Caller)
    })
}

struct Job {
    action_id: String,
    call: ToolCall,
}

enum Done {
    Started(Result<(), String>),
    Answered(Vec<Value>),
}

/// The driver on its own thread, so a slow install or action never stalls
/// the session loop. Dropping it ends the thread, and with it the driver.
struct Worker {
    jobs: mpsc::Sender<Job>,
    done: mpsc::Receiver<Done>,
}

impl Worker {
    fn spawn(start: Starter) -> Self {
        let (jobs, job_rx) = mpsc::channel::<Job>();
        let (done_tx, done) = mpsc::channel();
        std::thread::spawn(move || {
            let mut caller = match start() {
                Ok(caller) => {
                    let _ = done_tx.send(Done::Started(Ok(())));
                    caller
                }
                Err(error) => {
                    let _ = done_tx.send(Done::Started(Err(error)));
                    return;
                }
            };
            loop {
                // Idle until the session sends a job; a bounded receive keeps
                // the wait observable and ends when the session drops (#3213).
                let job = match crate::sync::recv(
                    &job_rx,
                    crate::sync::Deadline::after(Duration::from_secs(2)),
                ) {
                    Ok(job) => job,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                let result = caller(job.call.tool, &job.call.args);
                let events = result_events(&job.action_id, job.call.snapshot, result);
                if done_tx.send(Done::Answered(events)).is_err() {
                    break;
                }
            }
        });
        Self { jobs, done }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Confirm,
    /// The user said yes; the driver is being installed or started.
    Starting,
    Active {
        until: u64,
        ends: Instant,
    },
}

pub(super) struct Desktop {
    phase: Phase,
    request: Option<String>,
    operator: String,
    worker: Option<Worker>,
    in_flight: usize,
    starter: Box<dyn Fn() -> Starter + Send>,
    available: bool,
    /// Whether this flow currently holds `Console::hold(true)`.
    holding: bool,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

impl Desktop {
    pub fn new() -> Self {
        Self::with(Box::new(driver_starter), advertised())
    }

    pub(super) fn with(starter: Box<dyn Fn() -> Starter + Send>, available: bool) -> Self {
        Self {
            phase: Phase::Idle,
            request: None,
            operator: super::DEFAULT_OPERATOR.to_owned(),
            worker: None,
            in_flight: 0,
            starter,
            available,
            holding: false,
        }
    }

    /// Where this flow stands, for a server that may have missed it.
    pub fn report(&self) -> Option<Value> {
        let state = match self.phase {
            Phase::Idle => return None,
            Phase::Confirm | Phase::Starting => Wire::Prompting,
            Phase::Active { until, .. } => Wire::Active(until),
        };
        Some(self.event(state))
    }

    pub fn wants_line(&self) -> bool {
        self.phase == Phase::Confirm
    }

    /// Whether this flow currently holds the interactive prompt / console hold.
    pub fn is_prompting(&self) -> bool {
        matches!(self.phase, Phase::Confirm | Phase::Starting)
    }

    pub fn is_active(&self) -> bool {
        matches!(self.phase, Phase::Active { .. })
    }

    /// The operator clicked Request Desktop Control. `granted` is shell
    /// control granted; desktop control is only ever a step up from it.
    pub fn on_request(
        &mut self,
        request_id: Option<&str>,
        granted: bool,
        operator: &str,
        console: &Console,
    ) -> Option<Value> {
        match self.phase {
            Phase::Idle => {}
            Phase::Active { until, .. } => {
                return Some(state_event(request_id, Wire::Active(until)))
            }
            // One question at a time; a repeated click changes nothing.
            _ => return None,
        }
        if !granted {
            return Some(state_event(
                request_id,
                Wire::Unavailable(Reason::NotGranted),
            ));
        }
        if !self.available {
            return Some(state_event(
                request_id,
                Wire::Unavailable(Reason::NoDesktop),
            ));
        }
        operator.clone_into(&mut self.operator);
        self.request = request_id.map(str::to_owned);
        crate::platform::console_echo::flush_stdin();
        self.holding = true;
        console.hold(true);
        let [first, second, question] = consent_lines(&self.operator);
        console.line(first);
        console.line(second);
        console.prompt(question);
        self.phase = Phase::Confirm;
        Some(self.event(Wire::Prompting))
    }

    /// The user's answer to the question.
    pub fn on_line(&mut self, line: &str, console: &Console) -> Option<Value> {
        if self.phase != Phase::Confirm {
            return None;
        }
        console.answered(true);
        if !crate::yes_no::answer(line, crate::yes_no::Default::No) {
            return Some(self.finish(
                Wire::Denied,
                "Mouse and keyboard control declined.",
                console,
            ));
        }
        console.line("[clud] Starting mouse and keyboard control...");
        self.worker = Some(Worker::spawn((self.starter)()));
        self.phase = Phase::Starting;
        None
    }

    /// The operator clicked Drop Desktop Control or withdrew the request.
    pub fn on_drop(&mut self, console: &Console) -> Option<Value> {
        if self.phase == Phase::Idle {
            return None;
        }
        if self.wants_line() {
            console.answered(false);
        }
        let message = format!("Mouse and keyboard control for {} is off.", self.operator);
        Some(self.finish(Wire::Dropped, &message, console))
    }

    /// One `desktop_action`; the events to send now (a refusal), if any.
    /// Accepted actions are answered later through [`Desktop::poll`].
    pub fn on_action(&mut self, event: &Value) -> Option<Value> {
        let action_id = event["action_id"].as_str()?;
        if !self.is_active() {
            return Some(result_event(action_id, Some("not_active")));
        }
        if self.in_flight >= MAX_IN_FLIGHT {
            return Some(result_event(action_id, Some("busy")));
        }
        let call = match tool_call(&event["action"]) {
            Ok(call) => call,
            Err(code) => return Some(result_event(action_id, Some(code))),
        };
        let job = Job {
            action_id: action_id.to_owned(),
            call,
        };
        let sent = self
            .worker
            .as_ref()
            .is_some_and(|w| w.jobs.send(job).is_ok());
        if !sent {
            return Some(result_event(action_id, Some("refused")));
        }
        self.in_flight += 1;
        None
    }

    /// Expiry and the driver's answers. Call once per session loop.
    pub fn poll(&mut self, console: &Console) -> Vec<Value> {
        if let Phase::Active { ends, .. } = self.phase {
            if Instant::now() >= ends {
                let message = format!(
                    "Mouse and keyboard control for {} ended after 1 hour; \
                     it must be approved again.",
                    self.operator
                );
                return vec![self.finish(Wire::Expired, &message, console)];
            }
        }
        let mut events = Vec::new();
        while let Some(done) = self.worker.as_ref().and_then(|w| w.done.try_recv().ok()) {
            match done {
                Done::Started(Ok(())) => events.push(self.activate(console)),
                Done::Started(Err(error)) => {
                    let message =
                        format!("[clud] Mouse and keyboard control is unavailable: {error}");
                    events.push(self.finish(
                        Wire::Unavailable(Reason::DriverFailed),
                        &message,
                        console,
                    ));
                    break;
                }
                Done::Answered(answered) => {
                    self.in_flight = self.in_flight.saturating_sub(1);
                    events.extend(answered);
                }
            }
        }
        events
    }

    fn activate(&mut self, console: &Console) -> Value {
        let until = unix_now() + CAP.as_secs();
        self.phase = Phase::Active {
            until,
            ends: Instant::now() + CAP,
        };
        if std::mem::take(&mut self.holding) {
            console.hold(false);
        }
        console.line(format!(
            "{} now controls your mouse and keyboard for up to 1 hour. \
             Press Ctrl+C to end the session and take back control.",
            self.operator
        ));
        self.event(Wire::Active(until))
    }

    fn event(&self, state: Wire) -> Value {
        state_event(self.request.as_deref(), state)
    }

    fn finish(&mut self, state: Wire, message: &str, console: &Console) -> Value {
        self.worker = None;
        self.in_flight = 0;
        if std::mem::take(&mut self.holding) {
            console.hold(false);
        }
        console.line(message);
        self.phase = Phase::Idle;
        let event = self.event(state);
        self.request = None;
        event
    }

    /// Revoke, disconnect, Ctrl+C: stop the driver now.
    pub fn shutdown(&mut self, console: &Console) {
        let asked = self.wants_line();
        let was_on = self.phase != Phase::Idle;
        self.worker = None;
        self.in_flight = 0;
        self.phase = Phase::Idle;
        self.request = None;
        if std::mem::take(&mut self.holding) {
            console.hold(false);
        }
        if asked {
            console.answered(false);
            console.line("Mouse and keyboard control request cancelled.");
        } else if was_on {
            console.line(format!(
                "Mouse and keyboard control for {} is off.",
                self.operator
            ));
        }
    }

    #[cfg(test)]
    pub(super) fn force_expiry(&mut self) {
        if let Phase::Active { until, .. } = self.phase {
            self.phase = Phase::Active {
                until,
                ends: Instant::now(),
            };
        }
    }
}

#[cfg(test)]
#[path = "desktop_tests.rs"]
mod tests;
