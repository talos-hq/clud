//! The lazy front of the `cua` MCP server (DD-247).
//!
//! When the driver is not installed yet, `clud computer-use mcp` does not
//! download it at start. It answers `initialize`, `ping`, `tools/list` and
//! `resources/list` itself from a bundled snapshot of the pinned driver's
//! answers ([`SNAPSHOT_JSON`]), so the harness registers every `mcp__cua__*`
//! tool instantly and a session that never touches the desktop downloads
//! nothing.
//!
//! The first request that needs the real driver (normally the first
//! `tools/call`) provisions it through [`super::provision::ensure_reporting`]
//! (stall detection only, no total deadline, DD-246), forwarding download
//! progress as `notifications/progress` when the request carried a
//! `progressToken`. It then starts the driver, replays the client's
//! `initialize` to it, forwards the triggering request, tells the client the
//! tool list may have changed, and from then on proxies JSON-RPC both ways.
//! A failed install answers that request with a tool error (or a JSON-RPC
//! error for a non-tool request) and the next request retries.
//!
//! Regenerate the snapshot with `clud computer-use mcp-snapshot` (hidden) on a
//! machine with the pinned driver installed; `snapshot_matches_the_pin` fails
//! when the pin moves without it.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use running_process::ReadStatus;

use crate::sync::{self, Deadline, Mutex};

use serde_json::{json, Value};

use crate::install_stall::Sink;

/// The pinned driver's own answers, captured by `clud computer-use mcp-snapshot`.
pub const SNAPSHOT_JSON: &str = include_str!("../../assets/computer-use/mcp-snapshot.json");

/// The id clud uses when it replays `initialize` to a freshly started driver.
const REPLAY_ID: &str = "clud-lazy-initialize";
pub(super) const DRIVER_POLL: Duration = Duration::from_millis(250);
const DRIVER_REPLY_BUDGET: Duration = Duration::from_secs(30);
const CLIENT_OUTPUT_LOCK_BUDGET: Duration = Duration::from_secs(2);
const CLIENT_OUTPUT_HOLD_BUDGET: Duration = Duration::from_secs(2);
const PUMP_SHUTDOWN_BUDGET: Duration = Duration::from_secs(5);

/// Shared, line-oriented JSON-RPC output (the MCP stdout channel).
pub type Out = Arc<Mutex<Box<dyn Write + Send>>>;

/// Writes one framed line to the driver's stdin.
pub type SendFn = Box<dyn FnMut(&[u8]) -> io::Result<()> + Send>;
/// Starts the installed driver at the given path.
pub type SpawnFn = Box<dyn FnMut(&Path) -> Result<DriverLink, String>>;
/// Installs the driver, reporting progress lines, and returns its path.
pub type ProvisionFn = Box<dyn FnMut(Option<Sink>) -> Result<PathBuf, String>>;

/// The driver's captured MCP answers.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub driver_version: String,
    pub initialize: Value,
    pub tools: Value,
    pub resources: Value,
}

impl Snapshot {
    /// The snapshot compiled into this binary.
    pub fn bundled() -> Result<Self, String> {
        Self::parse(SNAPSHOT_JSON)
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let doc: Value =
            serde_json::from_str(text).map_err(|error| format!("cua MCP snapshot: {error}"))?;
        let field = |name: &str| {
            doc.get(name)
                .filter(|value| value.is_object())
                .cloned()
                .ok_or_else(|| format!("cua MCP snapshot has no `{name}` object"))
        };
        Ok(Self {
            driver_version: doc["driver_version"]
                .as_str()
                .ok_or("cua MCP snapshot has no driver_version")?
                .to_string(),
            initialize: field("initialize")?,
            tools: field("tools/list")?,
            resources: field("resources/list")?,
        })
    }

    /// The snapshot document, as `clud computer-use mcp-snapshot` prints it.
    pub fn to_document(&self) -> Value {
        json!({
            "driver_version": self.driver_version,
            "initialize": self.initialize,
            "tools/list": self.tools,
            "resources/list": self.resources,
        })
    }

    /// clud's `initialize` answer: the driver's, plus `tools.listChanged` so
    /// the client refetches the real list once the driver runs.
    fn initialize_result(&self) -> Value {
        let mut result = self.initialize.clone();
        result["capabilities"]["tools"]["listChanged"] = Value::Bool(true);
        result
    }
}

/// A started driver. `recv` reads the next line without its newline and
/// distinguishes an empty wait from EOF. `on_exit` runs when the pump stops.
pub struct DriverLink {
    pub send: SendFn,
    pub recv: Box<dyn FnMut(Duration) -> ReadStatus<Vec<u8>> + Send>,
    pub finish: Box<dyn FnOnce() -> i32 + Send>,
    pub on_exit: Box<dyn FnOnce() + Send>,
}

/// How the front installs and starts the driver (injected for tests).
pub struct Hooks {
    pub provision: ProvisionFn,
    pub spawn: SpawnFn,
}

pub fn emit(out: &Out, message: &Value) -> io::Result<()> {
    let mut line = serde_json::to_vec(message).map_err(io::Error::other)?;
    line.push(b'\n');
    emit_raw(out, &line)
}

fn emit_raw(out: &Out, line: &[u8]) -> io::Result<()> {
    let mut out = out
        .lock_for(
            Deadline::after(CLIENT_OUTPUT_LOCK_BUDGET),
            CLIENT_OUTPUT_HOLD_BUDGET,
        )
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))?;
    out.write_all(line)?;
    out.flush()
}

fn reply(out: &Out, id: &Value, result: Value) {
    let _ = emit(
        out,
        &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
    );
}

fn reply_error(out: &Out, id: &Value, code: i64, message: &str) {
    let _ = emit(
        out,
        &json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }),
    );
}

/// The next non-empty input line without its line ending; `None` at EOF.
fn read_line(input: &mut impl BufRead) -> Option<Vec<u8>> {
    loop {
        let mut line = Vec::new();
        if input.read_until(b'\n', &mut line).ok()? == 0 {
            return None;
        }
        while matches!(line.last(), Some(b'\n' | b'\r')) {
            line.pop();
        }
        if !line.is_empty() {
            return Some(line);
        }
    }
}

enum Step {
    Answered,
    NeedsDriver(Value),
}

struct Front<'a> {
    out: Out,
    snapshot: &'a Snapshot,
    init_params: Option<Value>,
}

impl Front<'_> {
    fn handle(&mut self, line: &[u8]) -> Step {
        let Ok(message) = serde_json::from_slice::<Value>(line) else {
            reply_error(&self.out, &Value::Null, -32700, "parse error");
            return Step::Answered;
        };
        let (Some(method), Some(id)) = (message["method"].as_str(), message.get("id")) else {
            // Notifications and stray responses need no answer before the
            // driver runs; `notifications/initialized` is replayed later.
            return Step::Answered;
        };
        let result = match method {
            "initialize" => {
                self.init_params = message.get("params").cloned();
                self.snapshot.initialize_result()
            }
            "ping" => json!({}),
            "tools/list" => self.snapshot.tools.clone(),
            "resources/list" => self.snapshot.resources.clone(),
            _ => return Step::NeedsDriver(message),
        };
        reply(&self.out, id, result);
        Step::Answered
    }

    fn replay_params(&self) -> Value {
        self.init_params.clone().unwrap_or_else(|| {
            json!({
                "protocolVersion": self.snapshot.initialize["protocolVersion"],
                "capabilities": {},
                "clientInfo": { "name": "clud", "version": env!("CARGO_PKG_VERSION") },
            })
        })
    }

    /// Provision, start and initialize the driver, then forward `request`.
    /// On failure the request is answered with the reason.
    fn upgrade(&self, hooks: &mut Hooks, request: &Value, raw: &[u8]) -> Option<DriverLink> {
        let attempt = (|| {
            let path = (hooks.provision)(progress_sink(&self.out, request))
                .map_err(|error| format!("could not install the cua driver: {error}"))?;
            let mut link = (hooks.spawn)(&path)
                .map_err(|error| format!("could not start the cua driver: {error}"))?;
            let initialized = replay_initialize(&mut link, &self.out, self.replay_params())
                .and_then(|()| send_line(&mut link, raw));
            if let Err(error) = initialized {
                drop(link.send);
                let _ = (link.finish)();
                return Err(error);
            }
            Ok::<_, String>(link)
        })();
        match attempt {
            Ok(link) => {
                let _ = emit(
                    &self.out,
                    &json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" }),
                );
                Some(link)
            }
            Err(error) => {
                eprintln!("[clud] computer use: {error}");
                answer_failure(&self.out, request, &error);
                None
            }
        }
    }
}

fn send_line(link: &mut DriverLink, line: &[u8]) -> Result<(), String> {
    let mut framed = line.to_vec();
    framed.push(b'\n');
    (link.send)(&framed).map_err(|error| format!("write to the cua driver: {error}"))
}

pub(super) fn send_value(link: &mut DriverLink, message: &Value) -> Result<(), String> {
    send_line(
        link,
        &serde_json::to_vec(message).map_err(|e| e.to_string())?,
    )
}

/// Sends `initialize` and `notifications/initialized` to the driver and waits
/// for its answer; anything else it says meanwhile goes to the client.
fn replay_initialize(link: &mut DriverLink, out: &Out, params: Value) -> Result<(), String> {
    send_value(
        link,
        &json!({ "jsonrpc": "2.0", "id": REPLAY_ID, "method": "initialize", "params": params }),
    )?;
    let answer = wait_for_reply(link, out, REPLAY_ID)?;
    if let Some(error) = answer.get("error") {
        return Err(format!("the cua driver refused initialize: {error}"));
    }
    send_value(
        link,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
}

fn wait_for_reply(link: &mut DriverLink, out: &Out, id: &str) -> Result<Value, String> {
    let deadline = Deadline::after(DRIVER_REPLY_BUDGET);
    loop {
        let remaining = deadline.remaining();
        if remaining.is_zero() {
            return Err("the cua driver reply timed out".into());
        }
        let line = match (link.recv)(remaining) {
            ReadStatus::Line(line) => line,
            ReadStatus::Eof => return Err("the cua driver exited before it answered".into()),
            ReadStatus::Timeout => return Err("the cua driver reply timed out".into()),
        };
        match serde_json::from_slice::<Value>(&line) {
            Ok(message) if message["id"] == id => return Ok(message),
            _ => {
                let mut framed = line;
                framed.push(b'\n');
                let _ = emit_raw(out, &framed);
            }
        }
    }
}

/// MCP progress for the download, when the request asked for it.
fn progress_sink(out: &Out, request: &Value) -> Option<Sink> {
    let token = request["params"]["_meta"]["progressToken"].clone();
    if token.is_null() {
        return None;
    }
    let out = Arc::clone(out);
    let mut tick = 0_u64;
    Some(Box::new(move |line: &str| {
        tick += 1;
        let _ = emit(
            &out,
            &json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": { "progressToken": token, "progress": tick, "message": line },
            }),
        );
    }))
}

fn answer_failure(out: &Out, request: &Value, error: &str) {
    let id = &request["id"];
    let message = format!(
        "computer use is unavailable: {error}. Retry the call, or run \
         `clud computer-use install` and check `clud computer-use status`."
    );
    if request["method"] == "tools/call" {
        let result = json!({ "content": [{ "type": "text", "text": message }], "isError": true });
        reply(out, id, result);
    } else {
        reply_error(out, id, -32603, &message);
    }
}

/// Serves `input` until EOF: from the snapshot until a request needs the
/// driver, then as a proxy. Returns the exit code.
pub fn serve(mut input: impl BufRead, out: Out, snapshot: &Snapshot, mut hooks: Hooks) -> i32 {
    let mut front = Front {
        out: Arc::clone(&out),
        snapshot,
        init_params: None,
    };
    while let Some(line) = read_line(&mut input) {
        if let Step::NeedsDriver(request) = front.handle(&line) {
            if let Some(link) = front.upgrade(&mut hooks, &request, &line) {
                return proxy(input, link, out);
            }
        }
    }
    0
}

/// Pumps driver stdout to `out` on a thread and client input to the driver
/// here, until either side ends.
pub fn proxy(mut input: impl BufRead, link: DriverLink, out: Out) -> i32 {
    let DriverLink {
        mut send,
        mut recv,
        finish,
        on_exit,
    } = link;
    let pump = std::thread::spawn(move || {
        loop {
            let mut line = match recv(DRIVER_POLL) {
                ReadStatus::Line(line) => line,
                ReadStatus::Timeout => continue,
                ReadStatus::Eof => break,
            };
            line.push(b'\n');
            if emit_raw(&out, &line).is_err() {
                break;
            }
        }
        on_exit();
    });
    while let Some(mut line) = read_line(&mut input) {
        line.push(b'\n');
        if send(&line).is_err() {
            break;
        }
    }
    drop(send);
    let code = finish();
    match sync::join(pump, Deadline::after(PUMP_SHUTDOWN_BUDGET)) {
        Ok(()) => code,
        Err(_) => {
            eprintln!("[clud] computer use: stdout pump did not shut down cleanly");
            if code == 0 {
                1
            } else {
                code
            }
        }
    }
}

pub(super) fn ask(
    link: &mut DriverLink,
    id: &str,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let sink: Out = Arc::new(Mutex::new(Box::new(io::sink())));
    send_value(
        link,
        &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
    )?;
    let answer = wait_for_reply(link, &sink, id)?;
    answer
        .get("result")
        .cloned()
        .ok_or_else(|| format!("the cua driver failed {method}: {answer}"))
}

/// Asks a started driver for its answers (the regeneration path).
pub fn capture_snapshot(link: &mut DriverLink) -> Result<Snapshot, String> {
    let params = json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": { "name": "clud", "version": "0" },
    });
    let initialize = ask(link, "snapshot-initialize", "initialize", params)?;
    send_value(
        link,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )?;
    let tools = ask(link, "snapshot-tools", "tools/list", json!({}))?;
    let resources = ask(link, "snapshot-resources", "resources/list", json!({}))?;
    Ok(Snapshot {
        driver_version: initialize["serverInfo"]["version"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        initialize,
        tools,
        resources,
    })
}

#[cfg(test)]
#[path = "lazy_mcp_tests.rs"]
mod tests;
