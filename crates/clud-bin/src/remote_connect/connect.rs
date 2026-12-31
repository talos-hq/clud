//! `clud connect`: the user chooses what the operator's server may do here.
//!
//! Full control is the consent-gated shell of `clud remote connect`. Proxy opens
//! no shell at all: it asks the operator to approve inference for this session,
//! then runs the user's own agent through that session's bearer.
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tungstenite::Message;

use crate::selector::{self, Key, Note, Row, Selector, Step, View};
use crate::subprocess::ManagedSubprocess;

use super::{bridge, proxy, resume, transport, SessionError};

const MODEL_RESERVED: &str = "clud connect: --model is reserved for future use and is disabled; \
                              the server chooses the proxied model";
const CHOICES: [(Mode, &str); 2] = [
    (Mode::FullControl, "Allow Full Control"),
    (Mode::Proxy, "Use Proxy"),
];
const HARNESS_CHOICES: [(ProxyHarness, &str); 2] = [
    (ProxyHarness::Claude, "Claude Code"),
    (ProxyHarness::OpenCode, "OpenCode"),
];
const PROMPT: &str = "Make your selection: ";
const HARNESS_PROMPT: &str = "Select agent harness: ";
const APPROVED: &str = "Proxy approved. Starting your agent; it will ask before running tools.";

fn proxy_approved_notice(operator: Option<&str>) -> String {
    match operator.and_then(super::sanitize_operator_name) {
        Some(name) => format!(
            "{name} approved proxy inference. Starting your agent; it will ask before running tools."
        ),
        None => APPROVED.to_owned(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    FullControl,
    Proxy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyHarness {
    Claude,
    OpenCode,
}

impl Mode {
    pub(super) fn wire(self) -> &'static str {
        match self {
            Self::FullControl => "full",
            Self::Proxy => "proxy",
        }
    }
}

struct Prompt {
    current: usize,
}

fn marker(index: usize, current: usize) -> String {
    let dot = if index == current { '*' } else { ' ' };
    format!("{}. ({dot})", index + 1)
}

impl Selector for Prompt {
    type Outcome = Mode;

    fn view(&self, _elapsed: Duration) -> View {
        View {
            title: String::new(),
            hints: Vec::new(),
            gap: false,
            rows: CHOICES
                .iter()
                .enumerate()
                .map(|(index, (_, label))| Row {
                    current: index == self.current,
                    marker: marker(index, self.current),
                    label: (*label).to_string(),
                    note: Note::None,
                })
                .collect(),
            footer: vec![PROMPT.into()],
            ..View::default()
        }
    }

    fn on_key(&mut self, key: Key) -> Step<Mode> {
        match key {
            Key::Up | Key::Down => {
                self.current = 1 - self.current;
                Step::Redraw
            }
            Key::Enter | Key::Space => Step::Done(CHOICES[self.current].0),
            Key::Char(digit) => parse_choice(&digit.to_string()).map_or(Step::Stay, Step::Done),
            Key::Escape => Step::Stay,
        }
    }
}

/// The typed form of a selection. Empty takes the marked default.
fn parse_choice(text: &str) -> Option<Mode> {
    match text.trim() {
        "" | "1" => Some(Mode::FullControl),
        "2" => Some(Mode::Proxy),
        _ => None,
    }
}

fn read_typed_choice(input: &mut impl BufRead, out: &mut impl Write) -> Result<Mode, String> {
    // Piped input only: no raw mode here, so this is one plain block of text.
    let mut menu = String::new();
    for (index, (_, label)) in CHOICES.iter().enumerate() {
        menu.push_str(&format!("{} {label}\n", marker(index, 0)));
    }
    menu.push('\n');
    menu.push_str(PROMPT);
    let _ = out.write_all(menu.as_bytes());
    let _ = out.flush();
    let mut line = String::new();
    match input.read_line(&mut line) {
        Ok(0) | Err(_) => Err("no selection was made".into()),
        Ok(_) => parse_choice(&line).ok_or_else(|| "selection must be 1 or 2".into()),
    }
}

struct HarnessPrompt {
    current: usize,
}

impl Selector for HarnessPrompt {
    type Outcome = ProxyHarness;

    fn view(&self, _elapsed: Duration) -> View {
        View {
            title: String::new(),
            hints: Vec::new(),
            gap: false,
            rows: HARNESS_CHOICES
                .iter()
                .enumerate()
                .map(|(index, (_, label))| Row {
                    current: index == self.current,
                    marker: marker(index, self.current),
                    label: (*label).to_string(),
                    note: Note::None,
                })
                .collect(),
            footer: vec![HARNESS_PROMPT.into()],
            ..View::default()
        }
    }

    fn on_key(&mut self, key: Key) -> Step<ProxyHarness> {
        match key {
            Key::Up | Key::Down => {
                self.current = 1 - self.current;
                Step::Redraw
            }
            Key::Enter | Key::Space => Step::Done(HARNESS_CHOICES[self.current].0),
            Key::Char(digit) => {
                parse_harness_choice(&digit.to_string()).map_or(Step::Stay, Step::Done)
            }
            Key::Escape => Step::Stay,
        }
    }
}

fn parse_harness_choice(text: &str) -> Option<ProxyHarness> {
    match text.trim().to_ascii_lowercase().as_str() {
        "" | "1" | "claude" => Some(ProxyHarness::Claude),
        "2" | "opencode" => Some(ProxyHarness::OpenCode),
        _ => None,
    }
}

fn read_typed_harness(
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<ProxyHarness, String> {
    let mut menu = String::new();
    for (index, (_, label)) in HARNESS_CHOICES.iter().enumerate() {
        menu.push_str(&format!("{} {label}\n", marker(index, 0)));
    }
    menu.push('\n');
    menu.push_str(HARNESS_PROMPT);
    let _ = out.write_all(menu.as_bytes());
    let _ = out.flush();
    let mut line = String::new();
    match input.read_line(&mut line) {
        Ok(0) | Err(_) => Err("no harness selection was made".into()),
        Ok(_) => parse_harness_choice(&line).ok_or_else(|| "selection must be 1 or 2".into()),
    }
}

fn choose_harness() -> Result<ProxyHarness, String> {
    if let Ok(raw) = std::env::var(proxy::HARNESS_ENV) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return match proxy::parse_remote_harness(trimmed)? {
                crate::backend::HarnessSelection::OpenCode => Ok(ProxyHarness::OpenCode),
                _ => Ok(ProxyHarness::Claude),
            };
        }
    }
    let mut out = std::io::stdout();
    if std::io::stdin().is_terminal() && out.is_terminal() {
        return selector::run(&mut out, &mut HarnessPrompt { current: 0 })
            .map_err(|_| "no harness selection was made".to_string());
    }
    read_typed_harness(&mut std::io::stdin().lock(), &mut out)
}

fn choose() -> Result<Mode, String> {
    let mut out = std::io::stdout();
    if std::io::stdin().is_terminal() && out.is_terminal() {
        return selector::run(&mut out, &mut Prompt { current: 0 })
            .map_err(|_| "no selection was made".to_string());
    }
    read_typed_choice(&mut std::io::stdin().lock(), &mut out)
}

pub fn run(host: &str, model: Option<&str>) -> i32 {
    if model.is_some() {
        eprintln!("{MODEL_RESERVED}");
        return 2;
    }
    let outcome = choose().and_then(|mode| match mode {
        Mode::FullControl => super::run_session(host, Some(mode), None),
        Mode::Proxy => run_proxy_session(host),
    });
    outcome.unwrap_or_else(|error| {
        eprintln!("connect: {error}");
        1
    })
}

/// What one server event means while a proxy session runs.
#[derive(Debug, PartialEq, Eq)]
enum ProxyEvent {
    Approved,
    Ended(&'static str),
    Notice(&'static str),
    KeyRequest,
    Other,
}

fn classify(event: &Value) -> ProxyEvent {
    let kind = event["type"].as_str().unwrap_or("");
    let state = event["state"].as_str().unwrap_or("");
    match kind {
        "hello" | "state" if matches!(state, "accepted" | "connected") => ProxyEvent::Approved,
        "hello" | "state" if state == "expired" => {
            ProxyEvent::Ended("This keyword expired. Run `clud connect` again.")
        }
        "hello" | "state" => super::SessionEnd::from_wire(state)
            .map_or(ProxyEvent::Other, |end| ProxyEvent::Ended(end.message())),
        "denied" => ProxyEvent::Ended("The operator denied this proxy request."),
        "disconnect" => ProxyEvent::Ended(super::SessionEnd::Ended.message()),
        "proxy_ended" => ProxyEvent::Notice("The operator ended the proxy."),
        "key_request" => ProxyEvent::KeyRequest,
        _ => ProxyEvent::Other,
    }
}

/// The agent runs with no credential but the session bearer. `--safe` is not
/// optional: every reply comes through the operator's server, so a tool call
/// must stop at the user's own permission prompt or this would be a shell.
fn start_agent(
    proxy: &proxy::SessionProxy,
    config: &Path,
    harness: ProxyHarness,
) -> Result<ManagedSubprocess, String> {
    proxy::SessionProxy::seed_agent_config(config)
        .map_err(|_| "cannot prepare remote agent configuration")?;
    let exe = super::startup_alias::resolve_clud_executable()?;
    ManagedSubprocess::start(
        agent_argv(exe.to_string_lossy().into_owned(), harness),
        None,
        proxy.environment(std::env::vars().collect(), config),
        false,
        None,
    )
    .map_err(|error| format!("cannot start your agent: {error}"))
}

fn agent_argv(exe: String, harness: ProxyHarness) -> Vec<String> {
    match harness {
        ProxyHarness::Claude => vec![exe, "--claude".into(), "--safe".into()],
        ProxyHarness::OpenCode => {
            vec![exe, "--harness".into(), "opencode".into(), "--safe".into()]
        }
    }
}

struct ProxySession {
    socket: transport::Socket,
    proxy: proxy::SessionProxy,
    harness: ProxyHarness,
    config: kernal_api::platform::fs::TemporaryDirectory,
    agent: Option<ManagedSubprocess>,
    base: url::Url,
    session: transport::Session,
    /// The server keeps this session through a lost socket (`hello.resume`).
    resumes: bool,
    /// True after connect/reconnect until the server's `hello` arrives, so
    /// channel-2 bridge frames are never flushed pre-handshake (#3148).
    awaiting_hello: bool,
    /// Set while the socket is lost and being re-established.
    reconnect: Option<resume::Reconnector>,
    heard: Instant,
    bridge: Option<bridge::Bridge>,
    /// The socket is non-blocking; an idle pass sleeps (`transport::Idle`).
    idle: transport::Idle,
    /// Sanitized friendly name of the assigned operator, when supplied.
    operator_name: Option<String>,
}

impl ProxySession {
    fn send(&mut self, event: Value) -> Result<(), SessionError> {
        super::send(&mut self.socket, event)
    }

    /// Returns the exit code once the session is over before an agent started.
    fn handle(&mut self, event: &Value) -> Result<Option<i32>, SessionError> {
        if let Some(name) = event["operator"]
            .as_str()
            .and_then(super::sanitize_operator_name)
        {
            self.operator_name = Some(name);
        }
        // The agent has not started yet: `hello` is the first event.
        if self.agent.is_none() && self.bridge.is_none() {
            self.bridge = bridge::offer(event, &mut self.proxy)?;
        }
        match classify(event) {
            ProxyEvent::Approved if self.agent.is_none() => {
                println!("{}", proxy_approved_notice(self.operator_name.as_deref()));
                self.agent = Some(start_agent(&self.proxy, self.config.path(), self.harness)?);
            }
            // The agent owns the terminal now; it reports refused requests itself.
            ProxyEvent::Notice(_) | ProxyEvent::Ended(_) if self.agent.is_some() => {}
            ProxyEvent::Notice(text) => println!("{text}"),
            ProxyEvent::Ended(text) => {
                println!("{text}");
                return Ok(Some(0));
            }
            ProxyEvent::KeyRequest => {
                let request_id = event["request_id"].clone();
                let reply = json!({"type":"key_supplied", "request_id":request_id, "stored":false});
                self.send(reply)?;
            }
            ProxyEvent::Approved | ProxyEvent::Other => {}
        }
        Ok(None)
    }

    /// Write out what is queued, then read one message, or wait briefly when
    /// there is none. `Some` is the exit code of a session that is over.
    fn pump(&mut self) -> Result<Option<i32>, SessionError> {
        if self.heard.elapsed() >= resume::HEARTBEAT_TIMEOUT {
            return Err(SessionError::ConnectionLost);
        }
        self.socket
            .pump()
            .map_err(|_| SessionError::ConnectionLost)?;
        let message = self.socket.read();
        if message.is_ok() {
            self.heard = Instant::now();
            self.idle.active();
        }
        match message {
            Ok(Message::Text(text)) => {
                let event: Value =
                    serde_json::from_str(&text).map_err(|_| "invalid remote event")?;
                if event["type"] == "hello" {
                    self.resumes = event["resume"].is_object();
                    self.awaiting_hello = false;
                }
                if event["type"] == "server_restart" {
                    return Err(SessionError::ConnectionLost);
                }
                self.handle(&event)
            }
            Ok(Message::Binary(bytes)) if bytes.first() == Some(&bridge::CHANNEL) => {
                if let Some(bridge) = &self.bridge {
                    bridge.deliver(&bytes)?;
                }
                Ok(None)
            }
            Ok(Message::Close(frame)) => match resume::close_meaning(frame.as_ref()) {
                resume::Close::Lost => Err(SessionError::ConnectionLost),
                resume::Close::Final(message) => Err(message.into()),
            },
            Err(tungstenite::Error::Io(error))
                if error.kind() == std::io::ErrorKind::WouldBlock =>
            {
                std::thread::sleep(self.idle.next());
                Ok(None)
            }
            Err(_) => Err(SessionError::ConnectionLost),
            _ => Ok(None),
        }
    }

    /// The socket is gone. A resumable session reconnects in the background
    /// (model requests on the socket bridge fail with 502 meanwhile and the
    /// agent retries them; the HTTPS route keeps working); otherwise
    /// the old contract: wait for the agent, or end.
    fn lost(&mut self, error: SessionError) -> Result<Option<i32>, SessionError> {
        if !self.resumes || error != SessionError::ConnectionLost {
            // No socket will come back: fail the agent's model requests now
            // (connection refused) instead of after the bridge's reply timeout.
            self.bridge = None;
            return finish_without_socket(self, error).map(Some);
        }
        if let Some(bridge) = &self.bridge {
            bridge.reset();
        }
        if self.agent.is_none() {
            println!("{}", resume::LOST_NOTICE);
        }
        self.reconnect = Some(resume::Reconnector::new(&self.base, &self.session, false));
        Ok(None)
    }

    /// One step of reconnecting; `Some` is the exit code of a session that is over.
    fn reconnecting(&mut self) -> Result<Option<i32>, SessionError> {
        let Some(reconnector) = self.reconnect.as_mut() else {
            return Ok(None);
        };
        match reconnector.poll() {
            resume::Poll::Waiting => {
                std::thread::sleep(Duration::from_millis(20));
                Ok(None)
            }
            resume::Poll::Connected(socket) => {
                self.reconnect = None;
                self.socket = *socket;
                self.heard = Instant::now();
                self.awaiting_hello = true;
                if self.agent.is_none() {
                    println!("{}", resume::RESUMED_NOTICE);
                }
                match self.send(proxy_caps()) {
                    Ok(()) => Ok(None),
                    Err(error) => self.lost(error),
                }
            }
            resume::Poll::Ended(message) => {
                self.reconnect = None;
                if self.agent.is_none() {
                    println!("{message}");
                    return Ok(Some(0));
                }
                finish_without_socket(self, message.into()).map(Some)
            }
            resume::Poll::GaveUp => {
                self.reconnect = None;
                finish_without_socket(self, resume::GAVE_UP.into()).map(Some)
            }
            resume::Poll::Insecure(message) => {
                self.reconnect = None;
                finish_without_socket(self, message.into()).map(Some)
            }
        }
    }
}

fn proxy_caps() -> Value {
    json!({"type":"caps", "caps":["proxy", "resume"], "client":concat!("clud/", env!("CARGO_PKG_VERSION"))})
}

/// The agent is the user's own work: a lost server only refuses its requests.
fn wait_for_agent(agent: &ManagedSubprocess) -> i32 {
    agent.wait(None).unwrap_or(1)
}

fn run_proxy_session(host: &str) -> Result<i32, String> {
    let base = transport::base_url(host)?;
    let harness = choose_harness()?;
    if harness == ProxyHarness::OpenCode {
        if let Some(err) = crate::claude_js_fallback::opencode_macos_incompatibility(
            crate::platform::host::macos_version(),
        ) {
            return Err(err);
        }
    }
    let mut session = transport::create(&base, Some(Mode::Proxy))?;
    if session.mode != Some(transport::SessionMode::Proxy) {
        return Err("this server cannot ask for proxy consent; nothing was enabled".into());
    }
    let proxy =
        proxy::SessionProxy::new(base.as_str(), &session.client_token, &session.proxy_model)?;
    let config = kernal_api::platform::fs::TemporaryDirectory::in_directory(
        std::env::temp_dir(),
        "clud-remote-auth-",
    )
    .map_err(|_| "cannot isolate remote agent credentials")?;
    let socket = match transport::connect(&mut session) {
        Ok(socket) => socket,
        Err(error) => {
            // The operator may have decided while the handshake was in flight.
            if let Some(message) = transport::terminal_status(&base, &session)
                .as_deref()
                .and_then(super::SessionEnd::from_wire)
                .map(super::SessionEnd::message)
            {
                println!("{message}");
                return Ok(0);
            }
            return Err(error);
        }
    };
    println!(
        "Asking the operator to approve {} through OpenRouter.\n\n  Keyword: {}\n\nRead this keyword to the operator.\n",
        session.proxy_model, session.keyword
    );
    std::io::stdout()
        .flush()
        .map_err(|_| "cannot print remote keyword")?;
    let stop = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&stop);
    crate::ctrl_c_handler::set_handler(move |_| signal.store(true, Ordering::Relaxed))
        .map_err(|_| "cannot install remote cancellation handler")?;
    let mut state = ProxySession {
        socket,
        proxy,
        harness,
        config,
        agent: None,
        base,
        session,
        resumes: false,
        awaiting_hello: true,
        reconnect: None,
        heard: Instant::now(),
        bridge: None,
        idle: transport::Idle::new(),
        operator_name: None,
    };
    state
        .send(proxy_caps())
        .and_then(|()| drive(&mut state, &stop))
        .map_err(|error| error.to_string())
}

fn drive(state: &mut ProxySession, stop: &AtomicBool) -> Result<i32, SessionError> {
    let mut heartbeat = Instant::now();
    loop {
        match &state.agent {
            Some(agent) => {
                if let Ok(Some(code)) = agent.poll() {
                    super::leave(&mut state.socket);
                    return Ok(code);
                }
            }
            // Once an agent runs, Ctrl+C is its keystroke, not a request to leave.
            None if stop.load(Ordering::Relaxed) => {
                super::leave(&mut state.socket);
                return Ok(130);
            }
            None => {}
        }
        if state.reconnect.is_some() {
            if let Some(code) = state.reconnecting()? {
                return Ok(code);
            }
            continue;
        }
        if heartbeat.elapsed() >= resume::HEARTBEAT {
            heartbeat = Instant::now();
            if let Err(error) = state.send(json!({"type":"ping"})) {
                if let Some(code) = state.lost(error)? {
                    return Ok(code);
                }
                continue;
            }
        }
        if !state.awaiting_hello {
            match bridge::flush(state.bridge.as_ref(), &mut state.socket) {
                Ok(true) => state.idle.active(),
                Ok(false) => {}
                Err(error) => {
                    if let Some(code) = state.lost(error)? {
                        return Ok(code);
                    }
                    continue;
                }
            }
        }
        let step = match state.pump() {
            Err(error) => state.lost(error)?,
            outcome => outcome?,
        };
        if let Some(code) = step {
            return Ok(code);
        }
    }
}

fn finish_without_socket(state: &ProxySession, error: SessionError) -> Result<i32, SessionError> {
    match &state.agent {
        Some(agent) => Ok(wait_for_agent(agent)),
        None => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Args, Command};

    fn typed(input: &str) -> (Result<Mode, String>, String) {
        let mut out = Vec::new();
        let result = read_typed_choice(&mut input.as_bytes(), &mut out);
        (result, String::from_utf8(out).unwrap())
    }

    #[test]
    fn the_prompt_is_the_requested_text_with_full_control_marked() {
        let (result, shown) = typed("\n");
        assert_eq!(
            shown,
            "1. (*) Allow Full Control\n2. ( ) Use Proxy\n\nMake your selection: "
        );
        assert_eq!(result, Ok(Mode::FullControl));
    }

    #[test]
    fn typed_selections_choose_and_anything_else_is_refused() {
        assert_eq!(typed("1\n").0, Ok(Mode::FullControl));
        assert_eq!(typed("2\n").0, Ok(Mode::Proxy));
        assert!(typed("3\n").0.is_err());
        assert!(typed("yes\n").0.is_err());
        // Closed stdin is not consent to the default.
        assert!(typed("").0.is_err());
    }

    #[test]
    fn the_selector_moves_the_mark_and_digits_choose_directly() {
        let mut prompt = Prompt { current: 0 };
        let rows = prompt.view(Duration::ZERO).rows;
        assert_eq!(rows[0].marker, "1. (*)");
        assert_eq!(rows[1].marker, "2. ( )");
        assert_eq!(prompt.on_key(Key::Down), Step::Redraw);
        assert_eq!(prompt.view(Duration::ZERO).rows[1].marker, "2. (*)");
        assert_eq!(prompt.on_key(Key::Enter), Step::Done(Mode::Proxy));
        assert_eq!(prompt.on_key(Key::Char('1')), Step::Done(Mode::FullControl));
        assert_eq!(prompt.on_key(Key::Char('9')), Step::Stay);
    }

    #[test]
    fn connect_parses_with_the_default_host_and_reserved_model() {
        let args = Args::try_parse_from(["clud", "connect"]).unwrap();
        assert!(matches!(
            args.command,
            Some(Command::Connect { ref host, model: None }) if host == "clud.bot"
        ));
        let args = Args::try_parse_from(["clud", "connect", "clud.bot", "--model", "x"]).unwrap();
        assert!(matches!(
            args.command,
            Some(Command::Connect { model: Some(ref m), .. }) if m == "x"
        ));
    }

    #[test]
    fn a_model_selection_is_refused_before_any_prompt_or_network() {
        assert_eq!(run("not a host", Some("deepseek")), 2);
    }

    #[test]
    fn only_the_operators_approval_starts_the_agent() {
        let of = |value: Value| classify(&value);
        assert_eq!(
            of(json!({"type":"hello", "state":"pending"})),
            ProxyEvent::Other
        );
        assert_eq!(
            of(json!({"type":"state", "state":"accepted"})),
            ProxyEvent::Approved
        );
        assert_eq!(
            of(json!({"type":"hello", "state":"connected"})),
            ProxyEvent::Approved
        );
        assert!(matches!(of(json!({"type":"denied"})), ProxyEvent::Ended(_)));
        assert!(matches!(
            of(json!({"type":"state", "state":"expired"})),
            ProxyEvent::Ended(_)
        ));
    }

    #[test]
    fn the_proxy_agent_always_keeps_its_permission_prompts() {
        let claude_argv = agent_argv("clud".into(), ProxyHarness::Claude);
        assert!(claude_argv.iter().any(|arg| arg == "--safe"));
        assert!(claude_argv.iter().any(|arg| arg == "--claude"));

        let opencode_argv = agent_argv("clud".into(), ProxyHarness::OpenCode);
        assert!(opencode_argv.iter().any(|arg| arg == "--safe"));
        assert!(opencode_argv
            .windows(2)
            .any(|w| w == ["--harness", "opencode"]));
    }

    #[test]
    fn a_proxy_session_has_no_path_to_a_shell() {
        for kind in ["control_request", "control_granted", "pty_open", "exec"] {
            assert_eq!(classify(&json!({"type":kind})), ProxyEvent::Other, "{kind}");
        }
    }

    #[test]
    fn proxy_approval_names_sanitized_operator_and_falls_back() {
        assert_eq!(
            proxy_approved_notice(Some("Aaron Armstrong")),
            "Aaron Armstrong approved proxy inference. Starting your agent; it will ask before running tools."
        );
        assert_eq!(
            proxy_approved_notice(Some("\x1b[31mAlice\x07 Contractor\x1b[0m")),
            "Alice Contractor approved proxy inference. Starting your agent; it will ask before running tools."
        );
        assert_eq!(proxy_approved_notice(None), APPROVED);
        assert_eq!(proxy_approved_notice(Some("\x1b[2K\r\n   ")), APPROVED);
    }

    #[test]
    fn issue_3529_harness_selector_and_typed_choice_support_claude_and_opencode() {
        let mut out = Vec::new();
        assert_eq!(
            read_typed_harness(&mut "\n".as_bytes(), &mut out),
            Ok(ProxyHarness::Claude)
        );
        let shown = String::from_utf8(out).unwrap();
        assert_eq!(
            shown,
            "1. (*) Claude Code\n2. ( ) OpenCode\n\nSelect agent harness: "
        );
        assert_eq!(
            read_typed_harness(&mut "2\n".as_bytes(), &mut Vec::new()),
            Ok(ProxyHarness::OpenCode)
        );
        assert_eq!(
            read_typed_harness(&mut "opencode\n".as_bytes(), &mut Vec::new()),
            Ok(ProxyHarness::OpenCode)
        );
        assert!(read_typed_harness(&mut "3\n".as_bytes(), &mut Vec::new()).is_err());
        assert!(read_typed_harness(&mut "".as_bytes(), &mut Vec::new()).is_err());

        let mut prompt = HarnessPrompt { current: 0 };
        assert_eq!(prompt.on_key(Key::Down), Step::Redraw);
        assert_eq!(
            prompt.on_key(Key::Enter),
            Step::Done(ProxyHarness::OpenCode)
        );
        assert_eq!(
            prompt.on_key(Key::Char('1')),
            Step::Done(ProxyHarness::Claude)
        );
        assert_eq!(prompt.on_key(Key::Char('9')), Step::Stay);
    }
}
