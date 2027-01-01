//! Native client for the clud.bot operator protocol.
mod bridge;
pub mod connect;
mod console;
mod desktop;
mod dns;
mod e2e;
mod http_stream;
// The leader half runs only where `platform::remote_shell` is supported; on
// hosts with the stub (Windows) only the client half is reachable.
#[allow(
    dead_code,
    reason = "the session-leader half is unused where platform::remote_shell is a stub"
)]
pub(crate) mod leader;
mod mirror;
mod open_url;
mod paste;
mod peer;
mod peer_cache;
pub mod proxy;
mod proxy_config;
mod resume;
mod size;
mod startup_alias;
mod sudo;
mod terminal;
#[cfg(test)]
mod tests;
mod tls;
mod transport;

use serde_json::{json, Value};
use std::ffi::OsString;
use std::io::{BufRead, IsTerminal, Write};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::{Duration, Instant};
use tungstenite::Message;

/// Reserved for local integration tests: `https://clud.bot` or `http://127.0.0.1:PORT`.
const REMOTE_ALIAS_CONNECT_URL_ENV: &str = "CLUD_CONNECT_URL";

#[derive(Debug, Clone, clap::Subcommand)]
pub enum Action {
    /// Connect, share the keyword, and approve control in this terminal.
    Connect {
        /// Operator server hostname or HTTPS origin.
        #[arg(default_value = "clud.bot")]
        host: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RemoteAliasCommand {
    Help,
    Version,
    Connect(String),
}

fn parse_remote_alias_origin(raw: Option<&str>) -> Result<String, String> {
    let Some(trimmed) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok("clud.bot".into());
    };
    let origin = trimmed.strip_suffix('/').unwrap_or(trimmed);
    if origin.eq_ignore_ascii_case("https://clud.bot") {
        return Ok("clud.bot".into());
    }
    let parsed = transport::base_url(origin)
        .map_err(|_| "CLUD_CONNECT_URL must be https://clud.bot or http://127.0.0.1:PORT")?;
    if parsed.scheme() == "http"
        && parsed.host_str() == Some("127.0.0.1")
        && parsed.port().is_some()
    {
        return Ok(origin.to_owned());
    }
    Err("CLUD_CONNECT_URL must be https://clud.bot or http://127.0.0.1:PORT".into())
}

fn invoked_remote_alias_name(argv: &[OsString]) -> &'static str {
    let stem = argv
        .first()
        .and_then(|arg0| crate::multicall::download_alias_stem(arg0.as_os_str()));
    match stem.as_deref() {
        Some(crate::multicall::ZACH_HELP_ME) => crate::multicall::ZACH_HELP_ME,
        _ => crate::multicall::CLUD_REMOTE,
    }
}

fn resolve_remote_alias(
    program: &str,
    args: &[OsString],
    connect_url: Option<&str>,
) -> Result<RemoteAliasCommand, String> {
    match args {
        [] => Ok(RemoteAliasCommand::Connect(parse_remote_alias_origin(
            connect_url,
        )?)),
        [flag] if flag == "-h" || flag == "--help" => Ok(RemoteAliasCommand::Help),
        [flag] if flag == "-V" || flag == "--version" => Ok(RemoteAliasCommand::Version),
        [unexpected, ..] => Err(format!(
            "unexpected argument '{}'; run {program} --help",
            unexpected.to_string_lossy()
        )),
    }
}

/// Entry point when the signed `clud` executable is invoked via argv[0] as
/// `clud-remote` (or `zach-help-me`), delivered by `https://clud.bot/clud-remote`.
pub fn run_download_alias(argv: &[OsString]) -> i32 {
    let program = invoked_remote_alias_name(argv);
    let args = argv.get(1..).unwrap_or_default();
    let connect_url = std::env::var(REMOTE_ALIAS_CONNECT_URL_ENV).ok();
    match resolve_remote_alias(program, args, connect_url.as_deref()) {
        Ok(RemoteAliasCommand::Help) => {
            println!(
                "usage: {program} [--help | --version]\n\n\
                 Connects to clud.bot so an operator can help in clud.bot/admin.\n\
                 Remote control still requires your explicit 'y' approval in this terminal.\n\
                 Press Ctrl+C at any time to disconnect."
            );
            0
        }
        Ok(RemoteAliasCommand::Version) => {
            println!("clud {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Ok(RemoteAliasCommand::Connect(host)) => {
            // Capture console ownership BEFORE `run_session` spawns `stdin_lines`
            // (which holds `stdin().lock()` for the rest of the process).
            let standalone_console = crate::console_setup::owns_standalone_console();
            // Multicall dispatch runs before `main`'s startup setup, so enable
            // VT output and materialize the `clud` alias immediately on startup
            // (before threads spawn or the network connects).
            crate::console_setup::enable_console_vt_output();
            let startup_alias = startup_alias::StartupCludAlias::for_current_exe();
            if let Some(alias) = startup_alias.as_ref() {
                alias.activate_in_current_process();
            }
            let (code, stdin_rx) =
                run_with_alias_for_download(&Action::Connect { host }, startup_alias);
            pause_before_close_if_needed(code, standalone_console, &mut std::io::stderr(), || {
                wait_for_close_enter(stdin_rx.as_ref());
            });
            code
        }
        Err(error) => {
            let standalone_console = crate::console_setup::owns_standalone_console();
            eprintln!("{program}: {error}");
            pause_before_close_if_needed(2, standalone_console, &mut std::io::stderr(), || {
                wait_for_close_enter(None);
            });
            2
        }
    }
}

/// Keep a double-clicked standalone Windows console window open on failure so
/// the user can read and relay the error instead of watching the window flash
/// shut (#3380). Never pauses on clean exit (0), Ctrl+C (130), or shared/piped
/// consoles, and evaluates `wait_enter` lazily so `stdin().lock()` is never
/// acquired unless a pause is actually required.
fn pause_before_close_if_needed(
    code: i32,
    standalone_console: bool,
    out: &mut impl Write,
    wait_enter: impl FnOnce(),
) {
    if code != 0 && code != 130 && standalone_console {
        let _ = write!(out, "\nPress Enter to close...");
        let _ = out.flush();
        wait_enter();
    }
}

fn wait_for_close_enter(stdin_rx: Option<&mpsc::Receiver<String>>) {
    if let Some(rx) = stdin_rx {
        match crate::sync::recv(rx, crate::sync::Deadline::after(Duration::from_secs(300))) {
            Ok(_)
            | Err(
                std::sync::mpsc::RecvTimeoutError::Timeout
                | std::sync::mpsc::RecvTimeoutError::Disconnected,
            ) => {}
        }
    } else {
        let mut line = String::new();
        let _ = std::io::stdin().lock().read_line(&mut line);
    }
}

pub fn run(action: &Action) -> i32 {
    run_with_alias_for_download(action, None).0
}

fn run_with_alias_for_download(
    action: &Action,
    startup_alias: Option<startup_alias::StartupCludAlias>,
) -> (i32, Option<mpsc::Receiver<String>>) {
    let Action::Connect { host } = action;
    let mut stdin_rx = None;
    match run_session_tracking_stdin(host, None, startup_alias, &mut stdin_rx) {
        Ok(code) => (code, stdin_rx),
        Err(error) => {
            eprintln!("remote: {error}");
            (1, stdin_rx)
        }
    }
}

/// Why a session phase failed: a lost connection is resumed, anything else
/// ends the session with its message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
enum SessionError {
    #[error("remote connection lost")]
    ConnectionLost,
    #[error("{0}")]
    Failed(String),
}

impl From<String> for SessionError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl From<&str> for SessionError {
    fn from(message: &str) -> Self {
        Self::Failed(message.into())
    }
}

fn send(socket: &mut transport::Socket, event: Value) -> Result<(), SessionError> {
    socket
        .send(Message::Text(event.to_string().into()))
        .map_err(|_| SessionError::ConnectionLost)
}

fn stdin_lines() -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::sync_channel(1);
    // Do not join a blocked stdin reader: operator disconnect and Ctrl+C must exit.
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut reader = stdin.lock();
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            }
        }
    });
    rx
}

fn run_session(
    host: &str,
    mode: Option<connect::Mode>,
    startup_alias: Option<startup_alias::StartupCludAlias>,
) -> Result<i32, String> {
    let mut stdin_rx = None;
    run_session_tracking_stdin(host, mode, startup_alias, &mut stdin_rx)
}

fn run_session_tracking_stdin(
    host: &str,
    mode: Option<connect::Mode>,
    startup_alias: Option<startup_alias::StartupCludAlias>,
    stdin_slot: &mut Option<mpsc::Receiver<String>>,
) -> Result<i32, String> {
    let base = transport::base_url(host)?;
    let mut session = transport::create(&base, mode)?;
    println!("Connecting to {}connect#k={}", base, session.keyword);
    std::io::stdout()
        .flush()
        .map_err(|_| "cannot print remote keyword")?;
    let socket = match transport::connect(&mut session) {
        Ok(socket) => socket,
        Err(error) => {
            if let Some(message) = transport::terminal_status(&base, &session)
                .as_deref()
                .and_then(SessionEnd::from_wire)
                .map(SessionEnd::message)
            {
                println!("{message}");
                return Ok(0);
            }
            return Err(error);
        }
    };
    println!(
        "Connected.\n\n  Keyword: {}\n\nRead this keyword to the operator.\n",
        session.keyword
    );
    std::io::stdout()
        .flush()
        .map_err(|_| "cannot print remote keyword")?;
    let stop = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&stop);
    crate::ctrl_c_handler::set_handler(move |_| signal.store(true, Ordering::Relaxed))
        .map_err(|_| "cannot install remote cancellation handler")?;
    let inline = answers_inline();
    let input = stdin_lines();
    let mut state = State::new(console::Console::stdout());
    if let Some(alias) = startup_alias {
        state.terminal.set_startup_alias(alias);
    }
    state.inline = inline;
    state.size = size::SessionSize::watch_stdout();
    state.terminal.enable_leader(sudo::advertised(inline));
    // Configured on `hello`, which says whether model requests ride the socket.
    state.proxy = Some(proxy::SessionProxy::new(
        base.as_str(),
        &session.client_token,
        &session.proxy_model,
    )?);
    let link = Link {
        base,
        session,
        input,
        stop,
    };
    let result = link.run(&mut state, socket);
    // Hand the stdin receiver back so a standalone Windows console pause never
    // deadlocks trying to lock stdin behind `stdin_lines()`.
    *stdin_slot = Some(link.input);
    result.map_err(|error| error.to_string())
}

/// How a connected phase ended.
enum Online {
    Exit(i32),
    /// The connection went away; `restart` when the server announced it.
    Lost {
        restart: bool,
    },
}

/// What a session needs to outlive one connection.
struct Link {
    base: url::Url,
    session: transport::Session,
    input: mpsc::Receiver<String>,
    stop: Arc<AtomicBool>,
}

impl Link {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Alternate connected and reconnecting phases until the session ends.
    fn run(&self, state: &mut State, mut socket: transport::Socket) -> Result<i32, SessionError> {
        loop {
            let outcome = self.online(state, &mut socket);
            let restart = match outcome {
                Ok(Online::Exit(code)) => {
                    leave(&mut socket);
                    return Ok(code);
                }
                Ok(Online::Lost { restart }) => restart,
                Err(error) => {
                    leave(&mut socket);
                    return Err(error);
                }
            };
            // A server without resume support ended the session with the socket.
            if !state.resumes {
                return Err(SessionError::ConnectionLost);
            }
            match self.offline(state, restart)? {
                Ok(next) => socket = next,
                Err(code) => return Ok(code),
            }
        }
    }

    /// One connection: forward output, answer the server, watch the heartbeat.
    /// The socket never blocks: a pass that finds nothing to do sleeps briefly
    /// ([`transport::Idle`]), and a congested link is waited out here, with
    /// the shell paced to it, until the heartbeat says the link is gone.
    fn online(
        &self,
        state: &mut State,
        socket: &mut transport::Socket,
    ) -> Result<Online, SessionError> {
        let lost = Ok(Online::Lost { restart: false });
        let mut ping = Instant::now();
        let mut heard = Instant::now();
        let mut idle = transport::Idle::new();
        while !self.stopped() {
            if socket.pump().is_err() {
                return lost;
            }
            if let Some(size) = state.finish_repaint() {
                if lost_on(send(socket, size))? {
                    return lost;
                }
            }
            let Some(mut active) = self.send_local(state, socket)? else {
                return lost;
            };
            match state.forward(socket)? {
                Some(forwarded) => active |= forwarded,
                None => return lost,
            }
            // #3148: hold channel-2 frames while reconciling a resumed socket
            // until the server's `hello` arrives, mirroring `state.forward`.
            if !state.resuming {
                match bridge::flush(state.bridge.as_ref(), socket) {
                    Ok(flushed) => active |= flushed,
                    Err(SessionError::ConnectionLost) => return lost,
                    Err(error) => return Err(error),
                }
            }
            if ping.elapsed() >= resume::HEARTBEAT {
                ping = Instant::now();
                if lost_on(send(socket, json!({"type":"ping"})))? {
                    return lost;
                }
            }
            // No pong for several pings: a half-open connection TCP has not noticed.
            if heard.elapsed() >= resume::HEARTBEAT_TIMEOUT {
                return lost;
            }
            match socket.read() {
                Ok(message) => {
                    heard = Instant::now();
                    active = true;
                    state.drain_stale_input(&self.input);
                    if let Some(outcome) = state.receive(message, socket)? {
                        return Ok(outcome);
                    }
                }
                Err(tungstenite::Error::Io(error))
                    if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return lost,
            }
            idle.after(active);
        }
        Ok(Online::Exit(130))
    }

    /// Send what the local side produced: a consent answer, sudo's state and a
    /// local resize. `Some(active)`, or `None` when the connection is lost.
    fn send_local(
        &self,
        state: &mut State,
        socket: &mut transport::Socket,
    ) -> Result<Option<bool>, SessionError> {
        let local = state.read_consent(&self.input);
        state.drain_stale_input(&self.input);
        let resized = state.local_resize();
        let mut active = false;
        let desktop = state.desktop.poll(&state.console);
        state.peer.poll(!state.is_asking(), &state.console);
        for event in local
            .into_iter()
            .chain(state.sudo.poll(&state.console))
            .chain(desktop)
            .chain(resized)
        {
            active = true;
            if lost_on(send(socket, event.clone()))? {
                state.hold_event(event);
                return Ok(None);
            }
        }
        Ok(Some(active))
    }

    /// Disconnected: keep the shell alive and reconnect within the window.
    /// `Ok(Ok(socket))` resumed, `Ok(Err(code))` the session is over.
    fn offline(
        &self,
        state: &mut State,
        restart: bool,
    ) -> Result<Result<transport::Socket, i32>, SessionError> {
        state.disconnected();
        let mut reconnector = resume::Reconnector::new(&self.base, &self.session, restart);
        loop {
            if self.stopped() {
                return Ok(Err(130));
            }
            let local = state.read_consent(&self.input);
            state.drain_stale_input(&self.input);
            // The PTY follows the local window now; the server hears on resume.
            let resized = state.local_resize();
            let desktop = state.desktop.poll(&state.console);
            for event in local
                .into_iter()
                .chain(state.sudo.poll(&state.console))
                .chain(desktop)
                .chain(resized)
            {
                state.hold_event(event);
            }
            // The size is announced again on resume.
            let _ = state.finish_repaint();
            let busy = state.hold_output()?;
            match reconnector.poll() {
                resume::Poll::Connected(socket) => return Ok(Ok(*socket)),
                resume::Poll::Ended(message) => {
                    state.revoke();
                    state.console.line(message);
                    return Ok(Err(0));
                }
                resume::Poll::GaveUp => return Err(resume::GAVE_UP.into()),
                resume::Poll::Insecure(message) => {
                    state.revoke();
                    return Err(message.into());
                }
                resume::Poll::Waiting if busy => {}
                resume::Poll::Waiting => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }
}

/// `Ok(true)` when `result` is the lost-connection error; other errors stay errors.
fn lost_on(result: Result<(), SessionError>) -> Result<bool, SessionError> {
    match result {
        Ok(()) => Ok(false),
        Err(SessionError::ConnectionLost) => Ok(true),
        Err(error) => Err(error),
    }
}

/// Close deliberately (1000): the server ends the session now instead of
/// holding it for a reconnect that will not come.
fn leave(socket: &mut transport::Socket) {
    socket.close_within(
        tungstenite::protocol::CloseFrame {
            code: tungstenite::protocol::frame::coding::CloseCode::Normal,
            reason: "".into(),
        },
        LEAVE_WAIT,
    );
}

/// How long a deliberate close may wait for a slow link to carry it.
const LEAVE_WAIT: Duration = Duration::from_secs(2);

/// A PTY shrunk by a row to make the remote program repaint.
struct Repaint {
    due: Instant,
    nudged: (u16, u16),
    before: (u16, u16),
}

/// How long the PTY stays a row shorter to make the remote program repaint
/// after the connection banner is cleared ([`State::start_repaint`]): long
/// enough that a program reading its size on the resize signal sees the
/// change, short enough to go unnoticed.
const REPAINT_HOLD: Duration = Duration::from_millis(200);

/// Whether the answer is typed on the question's own line: the question is
/// drawn on stdout and echoed input comes from stdin, so both must be the
/// terminal. Call it before [`stdin_lines`] starts reading: on Windows,
/// `is_terminal` on a piped stdin queries the pipe's name, which waits behind
/// the reader thread's pending synchronous read, so the client hung until a
/// line arrived and never showed the consent question.
fn answers_inline() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Legacy-server fallback when neither `by` nor `operator` is supplied.
pub(super) const DEFAULT_OPERATOR: &str = "Zach Vorhies";
const MAX_OPERATOR_NAME_CHARS: usize = 64;

fn is_invisible_or_format(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{115F}'
            | '\u{1160}'
            | '\u{17B4}'
            | '\u{17B5}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// Consume an ANSI string sequence (OSC/DCS/SOS/PM/APC) up to BEL (`\x07`),
/// 7-bit ST (`ESC \`), or 8-bit ST (`\u{009C}`).
fn consume_st_terminated(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(ch) = chars.next() {
        if ch == '\x07' || ch == '\u{009C}' {
            break;
        }
        if ch == '\x1b' && chars.peek() == Some(&'\\') {
            chars.next();
            break;
        }
    }
}

/// Sanitize a server-supplied operator display name before rendering in the
/// user's terminal: strip ANSI CSI/OSC/DCS/SOS/PM/APC/ESC sequences, C0/DEL/C1
/// controls, and Unicode invisible/format/Bidi characters; collapse whitespace;
/// and bound length.
pub(super) fn sanitize_operator_name(raw: &str) -> Option<String> {
    let mut stripped = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                // CSI: ESC [ <params/intermediates> <final 0x40..=0x7E>
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                // OSC/DCS/SOS/PM/APC: ESC ] / P / X / ^ / _ ... (BEL or ST)
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    chars.next();
                    consume_st_terminated(&mut chars);
                }
                // Other 2-byte ESC sequence.
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        // 8-bit CSI (0x9B)
        if c == '\u{009B}' {
            for ch in chars.by_ref() {
                if ('@'..='~').contains(&ch) {
                    break;
                }
            }
            continue;
        }
        // 8-bit DCS/SOS/OSC/PM/APC (0x90/0x98/0x9D/0x9E/0x9F) terminated by BEL or ST
        if matches!(
            c,
            '\u{0090}' | '\u{0098}' | '\u{009D}' | '\u{009E}' | '\u{009F}'
        ) {
            consume_st_terminated(&mut chars);
            continue;
        }
        if matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0B' | '\x0C') {
            stripped.push(' ');
            continue;
        }
        if c.is_control() || is_invisible_or_format(c) {
            continue;
        }
        stripped.push(c);
    }
    let collapsed = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    let bounded: String = collapsed.chars().take(MAX_OPERATOR_NAME_CHARS).collect();
    let trimmed = bounded.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

struct State {
    console: console::Console,
    /// Declared before `terminal`: on drop (Ctrl+C, a lost server) sudo is
    /// dropped before the PTY that holds it is killed.
    sudo: sudo::Sudo,
    /// The last `sudo_state` the server did not get, sent when it resumes.
    sudo_held: Option<Value>,
    /// Mouse and keyboard control, a step up from the shell grant.
    desktop: desktop::Desktop,
    /// The last `desktop_state` the server did not get, sent when it resumes.
    desktop_held: Option<Value>,
    /// The sealed link to another session, with its own consent.
    peer: peer::Peer,
    terminal: terminal::Terminal,
    /// Whose terminal sets the PTY's size (`size.rs`).
    size: size::SessionSize,
    /// The agent's model route, configured on the first `hello`.
    proxy: Option<proxy::SessionProxy>,
    /// Model requests on the session socket, when `hello` offers channel 2.
    bridge: Option<bridge::Bridge>,
    /// Sanitized friendly name of the assigned/requesting operator, when sent.
    operator_name: Option<String>,
    connected: bool,
    granted: bool,
    /// The request the user's grant answered; a resumed session keeps control
    /// only if the server still records this same grant.
    grant_id: Option<String>,
    pending: Option<String>,
    approved: Option<String>,
    /// The operator named in the open or approved control request. The grant
    /// notice repeats this name, never a later frame's, so the user is told
    /// control went to exactly whom they said yes to.
    consented_operator: Option<String>,
    /// The user's last answer and its request, until the server settles it:
    /// an answer typed while disconnected is sent when the session resumes.
    answer: Option<(String, bool)>,
    /// Operator input is being dropped; the operator has been told once.
    dropping: bool,
    /// [`answers_inline`], decided before stdin was being read.
    inline: bool,
    /// The server keeps this session through a lost socket (`hello.resume`).
    resumes: bool,
    /// Reconnected; the next `hello` is reconciled against local consent.
    resuming: bool,
    /// Shell output produced while disconnected.
    outage: resume::Outage,
    /// A repaint nudge in progress ([`State::start_repaint`]).
    repaint: Option<Repaint>,
}

impl State {
    fn new(console: console::Console) -> Self {
        Self {
            console,
            sudo: sudo::Sudo::new(),
            sudo_held: None,
            desktop: desktop::Desktop::new(),
            desktop_held: None,
            peer: peer::Peer::new(),
            terminal: terminal::Terminal::default(),
            size: size::SessionSize::default(),
            proxy: None,
            bridge: None,
            operator_name: None,
            connected: false,
            granted: false,
            grant_id: None,
            pending: None,
            approved: None,
            consented_operator: None,
            answer: None,
            dropping: false,
            inline: false,
            resumes: false,
            resuming: false,
            outage: resume::Outage::default(),
            repaint: None,
        }
    }

    /// One notice per run of dropped input frames, none while input flows.
    fn input_notice(&mut self, delivery: terminal::Delivery) -> Option<Value> {
        let dropped = delivery == terminal::Delivery::Dropped;
        let first = dropped && !self.dropping;
        self.dropping = dropped;
        first.then(
            || json!({"type":"pty_error", "pty_id":self.terminal.id(), "code":"input_dropped"}),
        )
    }

    /// The consenting user watches everything the server is sent.
    fn mirror(&self, output: &Message) {
        match output {
            Message::Binary(frame) => self.console.output(&frame[1..]),
            // The only text frame is `pty_exit`: the remote program has ended.
            _ => self.console.settle(),
        }
    }

    /// The user's answer to the open consent question, as the response to
    /// send. It is remembered either way, so one typed while the connection
    /// is down still reaches the server when the session resumes.
    fn read_consent(&mut self, input: &mpsc::Receiver<String>) -> Option<Value> {
        let line = input.try_recv().ok()?;
        if self.sudo.wants_line() {
            return self.sudo.on_line(line, &self.console);
        }
        if self.desktop.wants_line() {
            return self.desktop.on_line(&line, &self.console);
        }
        if self.peer.wants_line() {
            return self.peer.on_line(&line, &self.console);
        }
        let id = self.pending.take()?;
        let allow = crate::yes_no::answer(&line, crate::yes_no::Default::No);
        self.console.answered(self.inline);
        if !allow {
            self.console.line("Remote control declined.");
        }
        self.approved = allow.then(|| id.clone());
        self.answer = Some((id.clone(), allow));
        Some(control_response(&id, allow))
    }

    /// Discard lines typed before any TTY prompt is open (#3039). Never drains
    /// piped stdin (`!self.inline`), where tests may pre-feed answers.
    fn drain_stale_input(&self, input: &mpsc::Receiver<String>) {
        if self.inline
            && !self.sudo.wants_line()
            && !self.desktop.wants_line()
            && !self.peer.wants_line()
            && self.pending.is_none()
        {
            while input.try_recv().is_ok() {}
        }
    }

    fn note_operator(&mut self, raw: Option<&str>) {
        if let Some(name) = raw.and_then(sanitize_operator_name) {
            self.operator_name = Some(name);
        }
    }

    fn consent_operator(&self, explicit: Option<&str>) -> String {
        explicit
            .and_then(sanitize_operator_name)
            .or_else(|| self.operator_name.clone())
            .unwrap_or_else(|| DEFAULT_OPERATOR.to_owned())
    }

    fn format_control_question(&self, explicit: Option<&str>) -> String {
        let operator = self.consent_operator(explicit);
        crate::yes_no::question(
            &format!("Allow Remote Control by {operator}?"),
            crate::yes_no::Default::No,
        )
    }

    fn format_control_granted(&self) -> String {
        let operator = self
            .consented_operator
            .clone()
            .unwrap_or_else(|| self.consent_operator(None));
        format!("Remote control granted to {operator}.")
    }

    fn ask(&mut self, id: &str, by: Option<&str>) {
        self.note_operator(by);
        self.pending = Some(id.to_owned());
        self.answer = None;
        self.consented_operator = Some(self.consent_operator(by));
        let question = self.format_control_question(by);
        if self.inline {
            crate::platform::console_echo::flush_stdin();
            self.console.prompt(question);
        } else {
            self.console.line(question.trim_end());
        }
    }

    fn revoke(&mut self) {
        self.peer.shutdown(&self.console);
        self.desktop.shutdown(&self.console);
        self.sudo.shutdown(&self.console);
        self.sudo_held = None;
        self.desktop_held = None;
        self.granted = false;
        self.grant_id = None;
        self.pending = None;
        self.approved = None;
        self.consented_operator = None;
        self.answer = None;
        self.outage.discard();
        self.terminal.stop();
        self.console.settle();
    }

    /// An event the server could not be sent. A consent answer is already
    /// remembered in `answer`; only the latest sudo state needs keeping.
    fn hold_event(&mut self, event: Value) {
        if event["type"] == "sudo_state" {
            self.sudo_held = Some(event);
        } else if event["type"] == "desktop_state" {
            self.desktop_held = Some(event);
        }
    }

    /// Tell the server where sudo stands: a restarted server has forgotten,
    /// and a state reached while disconnected never reached it.
    fn sync_sudo(
        &mut self,
        record: &Value,
        socket: &mut transport::Socket,
    ) -> Result<(), SessionError> {
        let held = self.sudo_held.take();
        let report = self.sudo.report().or(held).or_else(|| {
            // Nothing is running here, but the server still shows sudo on.
            matches!(record["state"].as_str(), Some("prompting" | "active"))
                .then(|| sudo::state_event(record["request_id"].as_str(), sudo::Wire::Dropped))
        });
        match report {
            Some(event) => send(socket, event),
            None => Ok(()),
        }
    }

    /// Tell the server where desktop control stands after a resume, as
    /// [`State::sync_sudo`] does for sudo.
    fn sync_desktop(
        &mut self,
        record: &Value,
        socket: &mut transport::Socket,
    ) -> Result<(), SessionError> {
        let held = self.desktop_held.take();
        let report = self.desktop.report().or(held).or_else(|| {
            matches!(record["state"].as_str(), Some("prompting" | "active")).then(|| {
                desktop::state_event(record["request_id"].as_str(), desktop::Wire::Dropped)
            })
        });
        match report {
            Some(event) => send(socket, event),
            None => Ok(()),
        }
    }

    /// `desktop_request` / `desktop_drop` / `desktop_action`; `false` for any
    /// other event.
    fn desktop_event(
        &mut self,
        event: &Value,
        socket: &mut transport::Socket,
    ) -> Result<bool, SessionError> {
        let reply = match event["type"].as_str() {
            Some("desktop_request") => {
                if !self.desktop.is_active() && self.is_asking() {
                    None
                } else {
                    let explicit = event["by"].as_str().or_else(|| event["operator"].as_str());
                    self.note_operator(explicit);
                    let operator = self.consent_operator(explicit);
                    self.desktop.on_request(
                        event["request_id"].as_str(),
                        self.connected && self.granted,
                        &operator,
                        &self.console,
                    )
                }
            }
            Some("desktop_drop") => self.desktop.on_drop(&self.console),
            Some("desktop_action") => self.desktop.on_action(event),
            _ => return Ok(false),
        };
        if let Some(reply) = reply {
            send(socket, reply)?;
        }
        Ok(true)
    }

    /// Whether a question is on screen, so that another one has to wait.
    fn is_asking(&self) -> bool {
        self.pending.is_some()
            || self.sudo.is_prompting()
            || self.desktop.is_prompting()
            || self.peer.wants_line()
    }

    /// What to answer to a `peer_*` event; `None` for any other event.
    fn peer_event(&mut self, event: &Value) -> Option<Vec<Value>> {
        let event = peer::Event::parse(event)?;
        let operator = self.consent_operator(event.by());
        let replies = self
            .peer
            .handle(event, self.granted, &operator, &self.console);
        Some(replies)
    }

    /// Open the shell and hand its session leader, if any, to the sudo flow.
    fn open_pty(&mut self, event: &Value) -> Value {
        let failed = json!({"type":"pty_error", "pty_id":event["pty_id"], "code":"spawn_failed"});
        let Ok(opened) = self.terminal.open(event) else {
            return failed;
        };
        if let Some(leader) = self.terminal.take_leader() {
            match sudo::Link::new(leader) {
                Ok(link) => self.sudo.attach(link),
                Err(_) => {
                    self.terminal.stop();
                    return failed;
                }
            }
        }
        opened
    }

    /// `pty_open` / `pty_resize` / `pty_kill`; `false` for any other event.
    /// While the local terminal sets the size ([`size::SessionSize`]), the
    /// operator's size is replaced by it and the actual size is announced.
    fn pty_event(
        &mut self,
        event: &Value,
        socket: &mut transport::Socket,
    ) -> Result<bool, SessionError> {
        match event["type"].as_str() {
            Some("pty_open") if self.granted => {
                let event = self.size.applied(event);
                send(socket, self.open_pty(&event))?;
                self.announce_size(socket)?;
            }
            Some("pty_resize") if self.granted && self.terminal.matches(event) => {
                if self.size.governing().is_some() {
                    self.announce_size(socket)?;
                } else {
                    let _ = self.terminal.resize(event);
                }
            }
            Some("pty_kill") if self.terminal.matches(event) => {
                self.sudo.shutdown(&self.console);
                self.terminal.stop();
                send(
                    socket,
                    json!({"type":"pty_exit", "pty_id":event["pty_id"], "code":null, "signal":null}),
                )?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Tell a server that follows the client's size what the PTY's size is.
    fn announce_size(&self, socket: &mut transport::Socket) -> Result<(), SessionError> {
        match self.size.governing().and(self.terminal.size_event()) {
            Some(event) => send(socket, event),
            None => Ok(()),
        }
    }

    /// Resize the PTY to the local terminal's new size, when that sets the
    /// session's size; the `pty_size` to announce.
    fn local_resize(&mut self) -> Option<Value> {
        let size = self.size.changed()?;
        self.terminal
            .resize_to(size)
            .then(|| self.terminal.size_event())
            .flatten()
    }

    /// `sudo_request` / `sudo_drop`; `false` for any other event.
    fn sudo_event(
        &mut self,
        event: &Value,
        socket: &mut transport::Socket,
    ) -> Result<bool, SessionError> {
        let reply = match event["type"].as_str() {
            Some("sudo_request") => {
                if !self.sudo.is_active() && self.is_asking() {
                    None
                } else {
                    let explicit = event["by"].as_str().or_else(|| event["operator"].as_str());
                    self.note_operator(explicit);
                    let operator = self.consent_operator(explicit);
                    let ready = self.granted && self.terminal.id().is_some();
                    self.sudo.on_request(
                        event["request_id"].as_str(),
                        ready,
                        Some(&operator),
                        &self.console,
                    )
                }
            }
            Some("sudo_drop") => self.sudo.on_drop(&self.console),
            _ => return Ok(false),
        };
        if let Some(reply) = reply {
            send(socket, reply)?;
        }
        Ok(true)
    }

    /// Forward waiting shell output while the network takes it: output
    /// still held from an outage first, then the shell's. While the socket is
    /// backed up the shell is not read, so it waits at the link's pace and the
    /// queue in front of a heartbeat stays short. `Some(active)`, or `None`
    /// when the connection is lost (the frame that failed is held).
    fn forward(&mut self, socket: &mut transport::Socket) -> Result<Option<bool>, SessionError> {
        // Reconnected but not reconciled: nothing of the shell's leaves until
        // the server's `hello` confirms this client still holds the grant.
        if self.resuming {
            return Ok(Some(false));
        }
        let Some(mut active) = self.drain_outage(socket) else {
            return Ok(None);
        };
        if !self.outage.is_empty() {
            return Ok(Some(active));
        }
        for _ in 0..terminal::OUTPUT_DRAIN {
            if socket.backed_up() {
                break;
            }
            let Some(output) = self.terminal.output()? else {
                break;
            };
            active = true;
            self.mirror(&output);
            if socket.send(output.clone()).is_err() {
                self.outage.push(output);
                return Ok(None);
            }
        }
        Ok(Some(active))
    }

    /// Send held output until the network is full; the rest stays held, in
    /// front of anything newer. `Some(sent)`, or `None` when the connection is
    /// lost.
    fn drain_outage(&mut self, socket: &mut transport::Socket) -> Option<bool> {
        let mut sent = false;
        while !socket.backed_up() {
            if let Some(gap) = self.outage.gap() {
                send(socket, gap).ok()?;
                self.outage.gap_sent();
                sent = true;
                continue;
            }
            let Some(frame) = self.outage.front() else {
                break;
            };
            socket.send(frame.clone()).ok()?;
            self.outage.frame_sent();
            sent = true;
        }
        self.outage.clear_drained_pty();
        Some(sent)
    }

    /// One frame from the server; `Some` ends this connection's phase.
    fn receive(
        &mut self,
        message: Message,
        socket: &mut transport::Socket,
    ) -> Result<Option<Online>, SessionError> {
        let lost = Some(Online::Lost { restart: false });
        match message {
            Message::Text(text) => {
                let event: Value =
                    serde_json::from_str(&text).map_err(|_| "invalid remote event")?;
                if event["type"] == "server_restart" {
                    return Ok(Some(Online::Lost { restart: true }));
                }
                match self.event(&event, socket) {
                    Ok(true) => Ok(Some(Online::Exit(0))),
                    Ok(false) => Ok(None),
                    Err(SessionError::ConnectionLost) => Ok(lost),
                    Err(error) => Err(error),
                }
            }
            Message::Binary(bytes) if bytes.first() == Some(&bridge::CHANNEL) => {
                if let Some(bridge) = &self.bridge {
                    bridge.deliver(&bytes)?;
                }
                Ok(None)
            }
            Message::Binary(bytes) if self.granted && bytes.first() == Some(&1) => {
                let delivery = self.terminal.input(&bytes[1..])?;
                let Some(notice) = self.input_notice(delivery) else {
                    return Ok(None);
                };
                Ok(if lost_on(send(socket, notice))? {
                    lost
                } else {
                    None
                })
            }
            Message::Close(frame) => match resume::close_meaning(frame.as_ref()) {
                resume::Close::Lost => Ok(lost),
                resume::Close::Final(message) => {
                    self.revoke();
                    Err(message.into())
                }
            },
            _ => Ok(None),
        }
    }

    /// The connection is gone: say so once, and hold output from here on.
    /// The remote program keeps running and keeps drawing on this terminal,
    /// so its modes stay as they are and the notice is a banner that the
    /// resume clears again (`Console::banner`).
    fn disconnected(&mut self) {
        self.console.banner(resume::LOST_NOTICE);
        self.outage.begin(self.terminal.report());
        if let Some(bridge) = &self.bridge {
            bridge.reset();
        }
        self.resuming = true;
    }

    /// While disconnected: keep reading the shell, so it never blocks on a full
    /// PTY, mirror it locally and hold it (bounded) for the operator.
    /// `true` while output keeps coming, so the caller does not sleep.
    fn hold_output(&mut self) -> Result<bool, SessionError> {
        for _ in 0..terminal::OUTPUT_DRAIN {
            let Some(output) = self.terminal.output()? else {
                return Ok(false);
            };
            self.mirror(&output);
            if self.granted {
                self.outage.push(output);
            }
        }
        Ok(true)
    }

    /// Reconcile with the server's record after a reconnect (`hello.resume`).
    /// Local consent stays authoritative: control continues only if this
    /// client still holds the very grant the server records, and is never
    /// gained without the user's own yes.
    fn resume(
        &mut self,
        hello: &Value,
        socket: &mut transport::Socket,
    ) -> Result<(), SessionError> {
        let record = &hello["resume"];
        let control = record["control"].as_str().unwrap_or("none");
        let grant = record["grant_id"].as_str().filter(|_| control == "granted");
        self.reconcile_grant(grant);
        if control == "granted" && !self.granted {
            send(socket, json!({"type":"control_release"}))?;
        }
        let request = record["control_request"]
            .as_str()
            .filter(|_| control == "requested");
        self.reconcile_request(request, socket)?;
        let pty = if self.granted {
            self.terminal.report().or_else(|| self.outage.pty())
        } else {
            None
        };
        send(socket, json!({"type":"resume", "pty":pty}))?;
        self.announce_size(socket)?;
        self.sync_sudo(&record["sudo"], socket)?;
        self.sync_desktop(&record["desktop"], socket)?;
        if let Some(event) = self.peer.on_resume(&record["peer"], &self.console) {
            send(socket, event)?;
        }
        self.flush_outage(socket)?;
        if self.console.clear_banner(resume::RESUMED_NOTICE) {
            self.start_repaint();
        }
        Ok(())
    }

    /// The banner covered part of the remote program's screen: shrink the PTY
    /// by a row now and restore it after [`REPAINT_HOLD`], which makes the
    /// program draw its whole screen again (and ConPTY re-emit it).
    fn start_repaint(&mut self) {
        let Some(before @ (rows, cols)) = self.terminal.size() else {
            return;
        };
        if rows < 2 {
            return;
        }
        let nudged = (rows - 1, cols);
        if self.terminal.resize_to(nudged) {
            self.repaint = Some(Repaint {
                due: Instant::now() + REPAINT_HOLD,
                nudged,
                before,
            });
        }
    }

    /// Give the PTY its size back once a repaint nudge has been seen: the
    /// local terminal's current size when it sets the session's, else the
    /// size before the nudge. A resize that arrived meanwhile already set the
    /// size and is kept. The `pty_size` to announce, when this client sets it.
    fn finish_repaint(&mut self) -> Option<Value> {
        let repaint = self
            .repaint
            .take_if(|repaint| Instant::now() >= repaint.due)?;
        if self.terminal.size() != Some(repaint.nudged) {
            return None;
        }
        let governing = self.size.governing();
        if !self.terminal.resize_to(governing.unwrap_or(repaint.before)) {
            return None;
        }
        // A size announced during the nudge was the nudged one.
        governing.and(self.terminal.size_event())
    }

    fn reconcile_grant(&mut self, grant: Option<&str>) {
        if self.granted {
            if grant.is_none() || grant != self.grant_id.as_deref() {
                self.revoke();
                self.console
                    .line("Remote control ended while the connection was down.");
            }
        } else if grant.is_some() && grant == self.approved.as_deref() {
            // The user said yes and the server granted it; only the notice was lost.
            self.approved = None;
            self.answer = None;
            self.granted = true;
            self.grant_id = grant.map(str::to_owned);
            self.console.line(self.format_control_granted());
        }
    }

    fn reconcile_request(
        &mut self,
        request: Option<&str>,
        socket: &mut transport::Socket,
    ) -> Result<(), SessionError> {
        let Some(id) = request else {
            self.approved = None;
            self.answer = None;
            if self.pending.take().is_some() {
                self.console.answered(false);
                self.console
                    .line("The operator withdrew the control request.");
            }
            return Ok(());
        };
        match &self.answer {
            // Answered while disconnected (or the answer was lost): send it now.
            Some((answered, allow)) if answered == id => send(socket, control_response(id, *allow)),
            // Still on screen and unanswered: never ask twice.
            _ if self.pending.as_deref() == Some(id) => Ok(()),
            _ => {
                self.ask(id, None);
                Ok(())
            }
        }
    }

    /// Send output held while disconnected, after a gap notice if some was dropped.
    fn flush_outage(&mut self, socket: &mut transport::Socket) -> Result<(), SessionError> {
        if !self.granted {
            self.outage.discard();
            return Ok(());
        }
        match self.drain_outage(socket) {
            Some(_) => Ok(()),
            None => Err(SessionError::ConnectionLost),
        }
    }

    fn apply_proxy_model(&mut self, event: &Value) {
        if let Some(model) = event["proxy_model"].as_str() {
            if let Some(proxy) = self.proxy.as_mut() {
                if proxy.set_model(model).unwrap_or(false) {
                    let _ = self.terminal.configure_proxy(proxy);
                }
            }
        }
    }

    fn handle_hello(
        &mut self,
        event: &Value,
        socket: &mut transport::Socket,
    ) -> Result<bool, SessionError> {
        self.size.hello(event);
        self.note_operator(
            event["operator"]
                .as_str()
                .or_else(|| event["resume"]["operator"].as_str()),
        );
        self.connected = matches!(event["state"].as_str(), Some("accepted" | "connected"));
        self.resumes = event["resume"].is_object();
        send(socket, caps(self.inline))?;
        if let Some(proxy) = self.proxy.as_mut() {
            if let Some(model) = event["proxy_model"].as_str() {
                let _ = proxy.set_model(model);
            }
            if self.bridge.is_none() {
                self.bridge = bridge::offer(event, proxy)?;
            }
            self.terminal.configure_proxy(proxy)?;
        }
        if let Some(end) = SessionEnd::from_wire(event["state"].as_str().unwrap_or("")) {
            self.revoke();
            self.console.line(end.message());
            return Ok(true);
        }
        if std::mem::take(&mut self.resuming) {
            self.resume(event, socket)?;
        }
        Ok(false)
    }

    fn handle_state_event(&mut self, event: &Value) -> bool {
        match event["state"].as_str().unwrap_or("") {
            "accepted" => {
                self.connected = true;
                self.note_operator(event["operator"].as_str());
                self.apply_proxy_model(event);
                match &self.operator_name {
                    Some(name) => self
                        .console
                        .line(format!("{name} accepted the connection.")),
                    None => self.console.line("Operator accepted the connection."),
                }
                false
            }
            "pending" => {
                let was_connected = self.connected;
                self.revoke();
                self.connected = false;
                self.operator_name = None;
                if was_connected {
                    self.console
                        .line("Session returned to the operator queue. Waiting for an operator...");
                }
                false
            }
            other => {
                if let Some(end) = SessionEnd::from_wire(other) {
                    self.revoke();
                    self.console.line(end.message());
                    true
                } else {
                    false
                }
            }
        }
    }

    fn event(
        &mut self,
        event: &Value,
        socket: &mut transport::Socket,
    ) -> Result<bool, SessionError> {
        if self.sudo_event(event, socket)?
            || self.desktop_event(event, socket)?
            || self.pty_event(event, socket)?
        {
            return Ok(false);
        }
        if let Some(replies) = self.peer_event(event) {
            for reply in replies {
                send(socket, reply)?;
            }
            return Ok(false);
        }
        match event["type"].as_str().unwrap_or("") {
            "hello" => return self.handle_hello(event, socket),
            "state" => return Ok(self.handle_state_event(event)),
            "control_request" if self.connected && !self.is_asking() => {
                if let Some(id) = event["request_id"].as_str() {
                    let by = event["by"].as_str().or_else(|| event["operator"].as_str());
                    self.ask(id, by);
                }
            }
            "control_granted"
                if self.approved.is_some()
                    && event["request_id"].as_str() == self.approved.as_deref() =>
            {
                // The notice names whom the user approved; a `by` on the grant
                // frame must not rename the holder after consent was given.
                self.grant_id = self.approved.take();
                self.answer = None;
                self.granted = true;
                self.console.line(self.format_control_granted());
            }
            "control_revoked" => {
                let had_pending = self.pending.is_some();
                self.sudo.shutdown(&self.console);
                if let Some(exit) = self.terminal.close_event() {
                    send(socket, exit)?;
                }
                self.revoke();
                if had_pending {
                    self.console.answered(false);
                    self.console
                        .line("The operator withdrew the control request.");
                }
            }
            "message" => {
                if let Some(body) = event["body"].as_str() {
                    let sender = event["from_name"]
                        .as_str()
                        .and_then(sanitize_operator_name)
                        .or_else(|| self.operator_name.clone());
                    let label = sender.as_deref().unwrap_or("Operator");
                    self.console.line(format!("{label}: {body}"));
                }
            }
            "open_url" => open_url::handle(
                event,
                self.connected && self.granted,
                &self.console,
                |url| open::that_detached(url).is_ok(),
            ),
            "proxy_ended" => self
                .console
                .line("clud.bot disconnected remote AI inference."),
            "key_request" => {
                eprintln!("Remote key storage is unavailable in this client.");
                send(
                    socket,
                    json!({"type":"key_supplied", "request_id":event["request_id"], "stored":false}),
                )?;
            }
            kind @ ("disconnect" | "denied") => {
                // Leave a remote full-screen program first, or the notice goes with it.
                self.revoke();
                if let Some(end) = SessionEnd::from_wire(kind) {
                    self.console.line(end.message());
                }
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }
}

/// The capabilities this client advertises: `resume` always, `sudo` only
/// where the shell can run under the session leader and the password can be
/// typed hidden, `desktop` only on a terminal with a desktop to drive.
fn caps(inline: bool) -> Value {
    let mut caps = vec!["pty", "resume"];
    if sudo::advertised(inline) {
        caps.push("sudo");
    }
    // Its consent question must be answered on a terminal too.
    if inline {
        caps.push("peer");
    }
    // The answer to the consent question must be typed here.
    if inline && desktop::advertised() {
        caps.push("desktop");
    }
    json!({"type":"caps", "caps":caps, "client":concat!("clud/", env!("CARGO_PKG_VERSION"))})
}

fn control_response(id: &str, allow: bool) -> Value {
    json!({"type":"control_response", "request_id":id, "allow":allow})
}

/// How the server ended a session, from an event's `type` or its `state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionEnd {
    Ended,
    Denied,
    Expired,
}

impl SessionEnd {
    /// `None` for a live state, or one this build does not know.
    fn from_wire(text: &str) -> Option<Self> {
        match text {
            "disconnect" | "ended" => Some(Self::Ended),
            "denied" => Some(Self::Denied),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }

    const fn message(self) -> &'static str {
        match self {
            Self::Ended => "clud.bot has ended a connection to this client.",
            Self::Denied => "clud.bot denied this connection.",
            Self::Expired => "This keyword expired. Run `clud remote connect clud.bot` again.",
        }
    }
}
