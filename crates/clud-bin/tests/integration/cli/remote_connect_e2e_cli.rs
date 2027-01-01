//! `clud remote connect` end to end on every host: the real binary and a real
//! shell against an in-process operator server, over real HTTP and WebSocket.
use crate::exe;
use running_process::pty::NativePtyProcess;
use running_process::{
    CommandSpec, NativeProcess, ProcessConfig, ReadStatus, StderrMode, StdinMode,
};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

fn wait() -> Duration {
    crate::common::scaled(Duration::from_secs(60))
}
const TOKEN: &str = "ct_remote_connect_e2e_123456";
const KEYWORD: &str = "ABCDE-FGH23";

fn accept_before_deadline(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + wait();
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                return stream;
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "client never connected");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("accept failed: {error}"),
        }
    }
}

fn read_session_creation(listener: &TcpListener) -> (TcpStream, Value) {
    let stream = accept_before_deadline(listener);
    stream.set_read_timeout(Some(wait())).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    assert!(first.starts_with("POST /api/remote/sessions "), "{first}");
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" || line.is_empty() {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut request = vec![0; length];
    reader.read_exact(&mut request).unwrap();
    (stream, serde_json::from_slice(&request).unwrap())
}

fn serve_session_creation(listener: &TcpListener) -> Value {
    let port = listener.local_addr().unwrap().port();
    let (mut stream, request) = read_session_creation(listener);
    let body = json!({
        "keyword": KEYWORD,
        "client_token": TOKEN,
        "proxy_model": "m",
        "ws_url": format!("ws://127.0.0.1:{port}/ws/client?token={TOKEN}"),
    })
    .to_string();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    request
}

/// The foreground `clud remote connect`, with its output collected as it arrives.
struct Client {
    process: Arc<NativeProcess>,
    output: Arc<Mutex<String>>,
    _cwd: kernal_api::platform::fs::TemporaryDirectory,
}

impl Client {
    /// With `env` (added to this process's environment) set for the client.
    fn start_with(origin: &str, env: Option<(&str, &str)>) -> Self {
        let env = env.map(|(key, value)| {
            let mut vars: Vec<(String, String)> =
                std::env::vars().filter(|(name, _)| name != key).collect();
            vars.push((key.into(), value.into()));
            vars
        });
        let program = exe::bin_path("clud", option_env!("CARGO_BIN_EXE_clud"));
        Self::launch(&program, origin, env)
    }

    /// `program` with exactly `env`, or this process's environment for `None`.
    fn launch(program: &Path, origin: &str, env: Option<Vec<(String, String)>>) -> Self {
        Self::launch_argv(
            vec![
                program.to_string_lossy().into_owned(),
                "remote".into(),
                "connect".into(),
                origin.into(),
            ],
            env,
        )
    }

    fn launch_argv(argv: Vec<String>, env: Option<Vec<(String, String)>>) -> Self {
        let cwd = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let process = Arc::new(NativeProcess::new(ProcessConfig {
            command: CommandSpec::Argv(argv),
            cwd: Some(cwd.path().to_path_buf()),
            env,
            capture: true,
            stderr_mode: StderrMode::Stdout,
            creationflags: None,
            create_process_group: false,
            stdin_mode: StdinMode::Piped,
            nice: None,
            address_space_limit_bytes: None,
        }));
        process.start().unwrap();
        let output = Arc::new(Mutex::new(String::new()));
        let (reader, sink) = (Arc::clone(&process), Arc::clone(&output));
        std::thread::spawn(move || loop {
            match reader.read_combined(Some(Duration::from_millis(50))) {
                ReadStatus::Line(event) => {
                    let mut text = sink.lock().unwrap();
                    text.push_str(&String::from_utf8_lossy(&event.line));
                    text.push('\n');
                }
                ReadStatus::Eof => break,
                ReadStatus::Timeout => {}
            }
        });
        Self {
            process,
            output,
            _cwd: cwd,
        }
    }

    fn text(&self) -> String {
        self.output.lock().unwrap().clone()
    }

    fn wait_for(&self, needle: &str) {
        let deadline = Instant::now() + wait();
        while !self.text().contains(needle) {
            assert!(
                Instant::now() < deadline,
                "client never showed {needle:?}: {}",
                self.text()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn answer(&self, line: &str) {
        self.process
            .write_stdin_streaming(format!("{line}\n").as_bytes())
            .unwrap();
    }

    fn wait_exit(&self) -> i32 {
        let deadline = Instant::now() + wait();
        loop {
            if let Some(code) = self.process.returncode() {
                return code;
            }
            assert!(Instant::now() < deadline, "client kept running");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.process.kill();
    }
}

/// The operator's end of the client socket.
struct Operator {
    socket: WebSocket<TcpStream>,
    events: Vec<Value>,
    shell_output: Vec<u8>,
}

impl Operator {
    /// Accept the client's socket and return the request path and query it used.
    #[expect(
        clippy::result_large_err,
        reason = "tungstenite's accept_hdr callback must return its ErrorResponse by value"
    )]
    fn accept_path(listener: &TcpListener) -> (Self, String) {
        let stream = accept_before_deadline(listener);
        stream.set_read_timeout(Some(wait())).unwrap();
        let mut path = String::new();
        let socket = tungstenite::accept_hdr(
            stream,
            |request: &tungstenite::handshake::server::Request,
             response: tungstenite::handshake::server::Response| {
                path = request.uri().to_string();
                Ok(response)
            },
        )
        .unwrap();
        // A timed-out blocking recv can leave a Windows socket unusable.
        socket.get_ref().set_read_timeout(None).unwrap();
        socket.get_ref().set_nonblocking(true).unwrap();
        (
            Self {
                socket,
                events: Vec::new(),
                shell_output: Vec::new(),
            },
            path,
        )
    }

    fn send(&mut self, event: Value) {
        self.send_frame(Message::Text(event.to_string().into()));
    }

    fn send_frame(&mut self, frame: Message) {
        match self.socket.send(frame) {
            Ok(()) => return,
            Err(tungstenite::Error::Io(error)) if error.kind() == ErrorKind::WouldBlock => {}
            Err(error) => panic!("cannot send operator frame: {error}"),
        }
        // The frame was already queued. Retry its flush without sending it twice.
        let deadline = Instant::now() + wait();
        loop {
            match self.socket.flush() {
                Ok(()) => return,
                Err(tungstenite::Error::Io(error)) if error.kind() == ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "operator socket did not drain");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("cannot flush operator frame: {error}"),
            }
        }
    }

    fn type_into_shell(&mut self, command: &str) {
        let submit = if clud::platform::host::WINDOWS {
            "\r"
        } else {
            "\n"
        };
        let mut frame = vec![1];
        frame.extend_from_slice(format!("{command}{submit}").as_bytes());
        self.send_frame(Message::Binary(frame.into()));
    }

    /// Read one frame. A heartbeat `ping` is answered like the real server
    /// does: the client counts 35 s without a frame as a lost link, and a long
    /// flood (Windows relays about 200 KB/s through ConPTY) outlasts that
    /// while the operator only reads (#2887).
    fn try_pump_once(&mut self) -> Result<(), String> {
        match self.socket.read() {
            Ok(Message::Text(text)) => {
                let event: Value = serde_json::from_str(&text).unwrap();
                if event["type"] == "ping" {
                    self.send(json!({"type":"pong"}));
                } else {
                    self.events.push(event);
                }
                Ok(())
            }
            Ok(Message::Binary(frame)) => {
                assert_eq!(frame.first(), Some(&0), "output must use channel 0");
                self.shell_output.extend_from_slice(&frame[1..]);
                Ok(())
            }
            Ok(Message::Close(frame)) => {
                eprintln!("[operator] received Close frame: {frame:?}");
                self.events
                    .push(json!({"type": "__ws_close", "frame": format!("{frame:?}")}));
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(tungstenite::Error::Io(error)) if error.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
                Ok(())
            }
            Err(error) => Err(format!("client socket failed: {error}")),
        }
    }

    fn pump_once(&mut self) {
        if let Err(err) = self.try_pump_once() {
            panic!("{err}");
        }
    }

    fn wait_event(&mut self, kind: &str) -> Value {
        let deadline = Instant::now() + wait();
        loop {
            if let Some(index) = self.events.iter().position(|event| event["type"] == kind) {
                return self.events.remove(index);
            }
            assert!(
                Instant::now() < deadline,
                "no {kind} event: {:?}",
                self.events
            );
            self.pump_once();
        }
    }

    fn wait_shell_output(&mut self, needle: &str) {
        let deadline = Instant::now() + wait();
        while !String::from_utf8_lossy(&self.shell_output).contains(needle) {
            assert!(
                Instant::now() < deadline,
                "server never received {needle:?}: {}",
                String::from_utf8_lossy(&self.shell_output)
            );
            self.pump_once();
        }
    }

    /// Like `wait_shell_output`, but searches only what arrived since the last
    /// look, for floods where rescanning everything would be quadratic.
    ///
    /// The deadline is `wait()` without progress, not `wait()` in total: a flood
    /// moves at the runner's throughput (Windows runners relay about 200 KB/s
    /// through ConPTY, #2887), and what this guards against is a link that
    /// stops delivering, not a slow one.
    fn wait_shell_bytes(&mut self, needle: &[u8], client: &Client, listener: &TcpListener) {
        let mut deadline = Instant::now() + wait();
        let mut seen = self.shell_output.len();
        let mut from = 0;
        loop {
            let window = &self.shell_output[from.min(self.shell_output.len())..];
            if window.windows(needle.len()).any(|w| w == needle) {
                return;
            }
            from = self.shell_output.len().saturating_sub(needle.len());
            if self.shell_output.len() > seen {
                seen = self.shell_output.len();
                deadline = Instant::now() + wait();
            }
            if Instant::now() >= deadline {
                let client_text = client.text();
                let client_tail = &client_text.as_bytes()[client_text.len().saturating_sub(600)..];
                panic!(
                    "server never received {:?}: nothing new for {:?} ({} bytes so far), \
                     last bytes: {}; client exit: {:?}, reconnect waiting: {}, client tail: {}",
                    String::from_utf8_lossy(needle),
                    wait(),
                    self.shell_output.len(),
                    self.shell_output[self.shell_output.len().saturating_sub(300)..].escape_ascii(),
                    client.process.returncode(),
                    listener.accept().is_ok(),
                    client_tail.escape_ascii(),
                );
            }
            self.pump_once();
        }
    }

    /// Drain briefly, for asserting that the client stays silent.
    fn settle(&mut self) {
        for _ in 0..20 {
            self.pump_once();
        }
    }
}

fn accepted_session() -> (Client, Operator, Value) {
    let (client, operator, created, _) =
        session_with(json!({"type":"hello", "state":"pending"}), None);
    (client, operator, created)
}

/// A session whose server supports resume; the listener takes the reconnects.
fn resumable_session(env: Option<(&str, &str)>) -> (Client, Operator, TcpListener) {
    let hello = json!({"type":"hello", "state":"pending", "resume":{"control":"none"}});
    let (client, operator, _, listener) = session_with(hello, env);
    (client, operator, listener)
}

fn session_with(hello: Value, env: Option<(&str, &str)>) -> (Client, Operator, Value, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let client = Client::start_with(&origin, env);
    let created = serve_session_creation(&listener);
    let (mut operator, path) = Operator::accept_path(&listener);
    assert!(path.contains("&resume=1"), "client declares resume: {path}");
    assert!(
        path.ends_with("&e2e=1"),
        "client asks for encryption: {path}"
    );
    client.wait_for(KEYWORD);
    operator.send(hello);
    let caps = operator.wait_event("caps");
    assert_eq!(caps["caps"], json!(["pty", "resume"]));
    operator.send(json!({"type":"state", "state":"accepted"}));
    client.wait_for("Operator accepted the connection.");
    (client, operator, created, listener)
}

/// What the tests need from a running client, piped or on a terminal.
trait ClientIo {
    fn text(&self) -> String;
    fn answer(&self, line: &str);

    fn wait_for(&self, needle: &str) {
        let deadline = Instant::now() + wait();
        while !self.text().contains(needle) {
            assert!(
                Instant::now() < deadline,
                "client never showed {needle:?}: {}",
                self.text()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl ClientIo for Client {
    fn text(&self) -> String {
        Client::text(self)
    }

    fn answer(&self, line: &str) {
        Client::answer(self, line);
    }
}

fn request_control(
    client: &impl ClientIo,
    operator: &mut Operator,
    id: &str,
    answer: &str,
) -> bool {
    let shown = client.text().matches("Allow Remote Control").count();
    operator.send(json!({"type":"control_request", "request_id":id}));
    let deadline = Instant::now() + wait();
    while client.text().matches("Allow Remote Control").count() == shown {
        assert!(Instant::now() < deadline, "no prompt: {}", client.text());
        std::thread::sleep(Duration::from_millis(10));
    }
    client.answer(answer);
    let response = operator.wait_event("control_response");
    assert_eq!(response["request_id"], id);
    response["allow"].as_bool().unwrap()
}

fn open_shell(client: &impl ClientIo, operator: &mut Operator) {
    assert!(request_control(client, operator, "grant", "y"));
    operator.send(json!({"type":"control_granted", "request_id":"grant"}));
    client.wait_for("Remote control granted");
    operator.send(json!({"type":"pty_open", "pty_id":"shell", "rows":24, "cols":80}));
    assert_eq!(operator.wait_event("pty_opened")["pty_id"], "shell");
}

/// A command whose output differs from its own echoed text.
fn print_marker() -> (&'static str, &'static str) {
    if clud::platform::host::WINDOWS {
        ("echo REMOTE_^MARKER", "REMOTE_MARKER")
    } else {
        ("printf 'REMOTE_%s\\n' MARKER", "REMOTE_MARKER")
    }
}

#[test]
fn session_reports_the_host_and_shows_the_keyword() {
    let (client, mut operator, created) = accepted_session();
    assert_eq!(created["client"]["os"], std::env::consts::OS);
    assert!(client.text().contains("connect#k=ABCDE-FGH23"));
    operator.send(json!({"type":"disconnect"}));
    client.wait_for("clud.bot has ended a connection");
    assert_eq!(client.wait_exit(), 0);
}

#[test]
fn nothing_reaches_a_shell_without_local_consent() {
    let (client, mut operator, _) = accepted_session();
    let refused = json!({"type":"pty_open", "pty_id":"early", "rows":24, "cols":80});
    operator.send(refused.clone());
    assert!(!request_control(&client, &mut operator, "first", "n"));
    // A grant for a refused request and input without one are both ignored.
    operator.send(json!({"type":"control_granted", "request_id":"first"}));
    operator.send(refused);
    operator
        .socket
        .send(Message::Binary(vec![1, b'x', b'\n'].into()))
        .unwrap();
    operator.settle();
    assert!(
        !operator.events.iter().any(|e| e["type"] == "pty_opened"),
        "{:?}",
        operator.events
    );
    assert!(operator.shell_output.is_empty());
    operator.send(json!({"type":"disconnect"}));
    assert_eq!(client.wait_exit(), 0);
}

#[test]
fn shell_output_reaches_the_server_and_the_client_terminal() {
    let (client, mut operator, _) = accepted_session();
    open_shell(&client, &mut operator);
    let (command, marker) = print_marker();
    operator.type_into_shell(command);
    operator.wait_shell_output(marker);
    operator.send(json!({"type":"pty_resize", "pty_id":"shell", "rows":40, "cols":100}));
    operator.type_into_shell("exit 7");
    assert_eq!(operator.wait_event("pty_exit")["code"], 7);
    operator.send(json!({"type":"disconnect"}));
    client.wait_for("clud.bot has ended a connection");
    assert_eq!(client.wait_exit(), 0);
    // Only now: ConPTY positions text without newlines, and this harness reads lines.
    let shown = client.text();
    assert!(shown.contains(marker), "client terminal missed it: {shown}");
}

/// What connect.ps1 and connect.sh do: a clud copied into a private directory
/// on no PATH, `%LOCALAPPDATA%\clud-connect-<guid>\bin` on Windows and
/// `.clud-connect.XXXXXX/bin` elsewhere, run from there. Returns the
/// directory's owner and the copy.
fn private_clud_copy() -> (kernal_api::platform::fs::TemporaryDirectory, PathBuf) {
    let source = exe::bin_path("clud", option_env!("CARGO_BIN_EXE_clud"));
    let (parent, prefix) = match std::env::var_os("LOCALAPPDATA") {
        Some(local) if clud::platform::host::WINDOWS => (PathBuf::from(local), "clud-connect-"),
        _ => (std::env::temp_dir(), ".clud-connect."),
    };
    let work = kernal_api::platform::fs::TemporaryDirectory::in_directory(&parent, prefix).unwrap();
    let bin = work.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let copy = bin.join(source.file_name().unwrap());
    std::fs::copy(&source, &copy).unwrap();
    (work, copy)
}

/// This process's environment with PATH cut down to system directories, none
/// holding a clud, so only the session's own binary can answer `clud`.
fn system_only_environment(clud_file_name: &std::ffi::OsStr) -> Vec<(String, String)> {
    let dirs: Vec<PathBuf> = if clud::platform::host::WINDOWS {
        let root =
            PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into()));
        vec![
            root.join("System32"),
            root.join("System32").join("Wbem"),
            root.join("System32").join("WindowsPowerShell").join("v1.0"),
            root,
        ]
    } else {
        vec!["/usr/bin".into(), "/bin".into()]
    };
    for dir in &dirs {
        let other = dir.join(clud_file_name);
        assert!(!other.exists(), "{} would hide the bug", other.display());
    }
    let path = std::env::join_paths(&dirs).unwrap();
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(key, _)| !key.eq_ignore_ascii_case("PATH"))
        .collect();
    env.push(("PATH".into(), path.to_string_lossy().into_owned()));
    env
}

/// `clud` typed into the operator's shell is the clud serving the session,
/// even when that clud was never installed: the one-liners run a private copy.
#[test]
fn the_operator_shell_runs_the_session_clud_from_a_private_copy() {
    let (_work, copy) = private_clud_copy();
    let env = system_only_environment(copy.file_name().unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let client = Client::launch(&copy, &origin, Some(env));
    serve_session_creation(&listener);
    let (mut operator, _) = Operator::accept_path(&listener);
    client.wait_for(KEYWORD);
    operator.send(json!({"type":"hello", "state":"pending"}));
    operator.wait_event("caps");
    operator.send(json!({"type":"state", "state":"accepted"}));
    client.wait_for("Operator accepted the connection.");
    open_shell(&client, &mut operator);
    operator.type_into_shell(if clud::platform::host::WINDOWS {
        "clud --version & echo AFTER_^VERSION"
    } else {
        "clud --version; printf 'AFTER_%s\\n' VERSION"
    });
    operator.wait_shell_output("AFTER_VERSION");
    let shown = String::from_utf8_lossy(&operator.shell_output).into_owned();
    let version = format!("clud {}", env!("CARGO_PKG_VERSION"));
    assert!(shown.contains(&version), "shell did not run clud: {shown}");
    operator.send(json!({"type":"disconnect"}));
    assert_eq!(client.wait_exit(), 0);
}

#[test]
fn revoked_control_closes_the_shell_and_requires_new_consent() {
    let (client, mut operator, _) = accepted_session();
    open_shell(&client, &mut operator);
    operator.send(json!({"type":"control_revoked"}));
    assert_eq!(operator.wait_event("pty_exit")["pty_id"], "shell");
    operator.send(json!({"type":"pty_open", "pty_id":"after", "rows":24, "cols":80}));
    operator.settle();
    assert!(!operator.events.iter().any(|e| e["type"] == "pty_opened"));
    assert!(!request_control(&client, &mut operator, "again", "n"));
    operator.send(json!({"type":"disconnect"}));
    assert_eq!(client.wait_exit(), 0);
}

#[test]
fn operator_denial_ends_the_client_with_its_message() {
    let (client, mut operator, _) = accepted_session();
    operator.send(json!({"type":"denied"}));
    client.wait_for("clud.bot denied this connection.");
    assert_eq!(client.wait_exit(), 0);
}

/// "Open Address" needs granted control, and even then a `file:` address is
/// refused before any browser is launched. No accepted address is sent here,
/// so the test never opens a browser.
#[test]
fn open_address_is_refused_without_control_and_for_a_local_file() {
    let (client, mut operator, _) = accepted_session();
    operator.send(json!({"type":"open_url", "url":"https://clud.bot/connect"}));
    client.wait_for("remote control is not granted");
    assert!(request_control(&client, &mut operator, "grant", "y"));
    operator.send(json!({"type":"control_granted", "request_id":"grant"}));
    client.wait_for("Remote control granted");
    operator.send(json!({"type":"open_url", "url":"file:///etc/passwd"}));
    client.wait_for("refused to open an address (only https addresses are allowed)");
    assert!(!client.text().contains("opened in your browser"));
    operator.send(json!({"type":"disconnect"}));
    assert_eq!(client.wait_exit(), 0);
}

/// `clud remote connect` on a terminal: what a user runs. Only then is the
/// password prompt hideable, so only then does the client offer `sudo`.
struct TtyClient {
    process: Arc<NativePtyProcess>,
    output: Arc<Mutex<String>>,
    _cwd: kernal_api::platform::fs::TemporaryDirectory,
}

impl TtyClient {
    fn start(origin: &str) -> Self {
        let mut env: Vec<(String, String)> = std::env::vars().collect();
        env.push(("TERM".into(), "xterm-256color".into()));
        let argv = vec![
            exe::bin_path("clud", option_env!("CARGO_BIN_EXE_clud"))
                .to_string_lossy()
                .into_owned(),
            "remote".into(),
            "connect".into(),
            origin.into(),
        ];
        Self::launch(argv, env, 40, 160)
    }

    fn launch(argv: Vec<String>, env: Vec<(String, String)>, rows: u16, cols: u16) -> Self {
        let cwd = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let cwd_text = cwd.path().to_string_lossy().into_owned();
        let process = Arc::new(
            NativePtyProcess::new(argv, Some(cwd_text), Some(env), rows, cols, None).unwrap(),
        );
        process.start_impl().unwrap();
        let output = Arc::new(Mutex::new(String::new()));
        let (reader, sink) = (Arc::clone(&process), Arc::clone(&output));
        std::thread::spawn(move || loop {
            match reader.read_chunk_impl(Some(0.05)) {
                Ok(Some(bytes)) => {
                    let _ = reader.respond_to_queries_impl(&bytes);
                    sink.lock()
                        .unwrap()
                        .push_str(&String::from_utf8_lossy(&bytes));
                }
                Ok(None) => {}
                Err(_) => break,
            }
        });
        Self {
            process,
            output,
            _cwd: cwd,
        }
    }

    fn wait_exit(&self) -> Option<i32> {
        self.process.wait_impl(Some(wait().as_secs_f64())).ok()
    }
}

impl ClientIo for TtyClient {
    fn text(&self) -> String {
        self.output.lock().unwrap().clone()
    }

    fn answer(&self, line: &str) {
        self.process
            .write_impl(format!("{line}\r").as_bytes(), false)
            .unwrap();
    }
}

impl Drop for TtyClient {
    fn drop(&mut self) {
        let _ = self.process.kill_tree_impl();
        let _ = self.process.close_impl();
    }
}

/// Run `command` in the operator's shell and return its exit status.
fn operator_status(operator: &mut Operator, command: &str, mark: &str) -> String {
    operator.type_into_shell(&format!("{command}; echo \"{mark}=$?\""));
    let deadline = Instant::now() + wait();
    loop {
        let shown = String::from_utf8_lossy(&operator.shell_output).into_owned();
        if let Some(at) = shown.rfind(&format!("{mark}=")) {
            let digits: String = shown[at + mark.len() + 1..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            if !digits.is_empty() {
                return digits;
            }
        }
        assert!(Instant::now() < deadline, "no {mark}: {shown}");
        operator.pump_once();
    }
}

/// The operator asks for sudo; return the settled state that follows `prompting`.
fn request_sudo(client: &TtyClient, operator: &mut Operator, password: Option<&str>) -> Value {
    operator.send(json!({"type":"sudo_request", "request_id":"0123456789abcdef0123456789abcdef"}));
    let first = operator.wait_event("sudo_state");
    assert_eq!(first["state"], "prompting", "{first}");
    let deadline = Instant::now() + wait();
    loop {
        if let Some(index) = operator
            .events
            .iter()
            .position(|e| e["type"] == "sudo_state")
        {
            return operator.events.remove(index);
        }
        if client
            .text()
            .contains("Allow sudo for Zach Vorhies? [y/N]: ")
        {
            let Some(password) = password else {
                client.answer("n");
                return operator.wait_event("sudo_state");
            };
            client.answer("y");
            client.wait_for("(typing is hidden; it is never sent to clud.bot): ");
            client.answer(password);
            return operator.wait_event("sudo_state");
        }
        assert!(
            Instant::now() < deadline,
            "no sudo outcome: {}",
            client.text()
        );
        operator.pump_once();
    }
}

/// From a terminal the client offers `sudo` (not on Windows) and runs the
/// shell under `clud-remote-shell`; the shell's exit status still reaches
/// the operator. The sudo outcome depends on the host's sudo: a password
/// prompt is declined here, NOPASSWD reports `active`, no sudo `unavailable`.
/// With `CLUD_TEST_REAL_SUDO_PASSWORD` (a throwaway container user) the
/// password is typed, and `sudo -n true` in the operator's shell must
/// succeed after Request sudo and fail after Drop sudo.
#[test]
fn sudo_from_a_terminal_client_is_offered_consented_and_dropped() {
    if clud::platform::host::WINDOWS {
        return;
    }
    let password = std::env::var("CLUD_TEST_REAL_SUDO_PASSWORD").ok();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let client = TtyClient::start(&origin);
    serve_session_creation(&listener);
    let (mut operator, _) = Operator::accept_path(&listener);
    client.wait_for(KEYWORD);
    operator.send(json!({"type":"hello", "state":"pending"}));
    // A terminal client also offers `desktop` when this host has a display
    // and an input-driver build (#3325, so macOS runners do); that is
    // covered elsewhere, and this test is about `sudo`.
    let mut caps = operator.wait_event("caps")["caps"].clone();
    if let Some(list) = caps.as_array_mut() {
        if list.last() == Some(&json!("desktop")) {
            list.pop();
        }
    }
    assert_eq!(caps, json!(["pty", "resume", "sudo", "peer"]));
    operator.send(json!({"type":"state", "state":"accepted"}));
    client.wait_for("Operator accepted the connection.");
    open_shell(&client, &mut operator);
    let (command, marker) = print_marker();
    operator.type_into_shell(command);
    operator.wait_shell_output(marker);

    let outcome = request_sudo(&client, &mut operator, password.as_deref());
    let state = outcome["state"].as_str().unwrap().to_owned();
    assert!(
        ["active", "denied", "unavailable"].contains(&state.as_str()),
        "{outcome}"
    );
    if let Some(password) = &password {
        assert_eq!(state, "active", "{}", client.text());
        assert!(outcome["until"].as_u64().is_some(), "{outcome}");
        assert_eq!(
            operator_status(&mut operator, "sudo -n true", "AFTER_REQUEST"),
            "0"
        );
        operator.send(json!({"type":"sudo_drop"}));
        assert_eq!(operator.wait_event("sudo_state")["state"], "dropped");
        assert_eq!(
            operator_status(&mut operator, "sudo -n true", "AFTER_DROP"),
            "1"
        );
        assert!(
            !client.text().contains(password.as_str()),
            "{}",
            client.text()
        );
        let shell = String::from_utf8_lossy(&operator.shell_output).into_owned();
        assert!(!shell.contains(password.as_str()), "{shell}");
        for event in &operator.events {
            assert!(!event.to_string().contains(password.as_str()), "{event}");
        }
    }

    operator.type_into_shell("exit 7");
    assert_eq!(operator.wait_event("pty_exit")["code"], 7);
    operator.send(json!({"type":"disconnect"}));
    client.wait_for("clud.bot has ended a connection");
    assert_eq!(client.wait_exit(), Some(0));
}

const LOST: &str = "Connection to clud.bot lost; reconnecting";

/// The connection dies without a close frame (a crashed server, a dead link).
fn drop_connection(operator: Operator) {
    drop(operator);
}

/// Accept the client's reconnect and answer it with the server's record.
fn resume_with(listener: &TcpListener, record: Value) -> Operator {
    let (mut operator, path) = Operator::accept_path(listener);
    assert!(path.contains(&format!("token={TOKEN}")), "{path}");
    assert!(path.ends_with("&resume=1&e2e=1"), "{path}");
    operator.send(json!({"type":"hello", "state":"connected", "resume":record}));
    operator.wait_event("caps");
    operator
}

/// Set a variable in the shell, then print it so the output differs from the command.
fn remember_and_recall() -> (&'static str, &'static str, &'static str) {
    if clud::platform::host::WINDOWS {
        ("set MARK=ESUMED_SHELL", "echo R%MARK%", "RESUMED_SHELL")
    } else {
        (
            "MARK=ESUMED_SHELL",
            "printf 'R%s\\n' \"$MARK\"",
            "RESUMED_SHELL",
        )
    }
}

/// Output the shell writes a moment later, while the link is down.
fn print_later() -> (&'static str, &'static str) {
    if clud::platform::host::WINDOWS {
        (
            "ping -n 4 127.0.0.1 >nul & echo LATE_^OUTPUT",
            "LATE_OUTPUT",
        )
    } else {
        ("sleep 2; printf 'LATE_%s\\n' OUTPUT", "LATE_OUTPUT")
    }
}

#[test]
fn a_lost_connection_resumes_the_same_shell_with_output_from_the_outage() {
    let (client, mut operator, listener) = resumable_session(None);
    open_shell(&client, &mut operator);
    let (remember, recall, recalled) = remember_and_recall();
    operator.type_into_shell(remember);
    let (later, late) = print_later();
    operator.type_into_shell(later);
    // Cut only once the client has read the input: a reset discards data the
    // client's kernel received but the client had not read yet. The echo of
    // the second command means both reached the shell, in order.
    operator.wait_shell_output("LATE_");
    drop_connection(operator);
    client.wait_for(LOST);
    // Let the shell write while nobody is connected.
    std::thread::sleep(Duration::from_secs(4));
    let mut operator = resume_with(
        &listener,
        json!({"control":"granted", "grant_id":"grant", "control_request":null}),
    );
    let report = operator.wait_event("resume");
    assert_eq!(report["pty"]["pty_id"], "shell", "{report}");
    client.wait_for("Reconnected.");
    operator.wait_shell_output(late);
    operator.type_into_shell(recall);
    operator.wait_shell_output(recalled);
    assert_eq!(client.text().matches(LOST).count(), 1, "{}", client.text());
    operator.send(json!({"type":"disconnect"}));
    client.wait_for("clud.bot has ended a connection");
    assert_eq!(client.wait_exit(), 0);
}

#[test]
fn a_silent_socket_is_replaced_and_the_same_shell_resumes() {
    let (client, mut silent, listener) = resumable_session(None);
    open_shell(&client, &mut silent);
    let (remember, recall, recalled) = remember_and_recall();
    silent.type_into_shell(remember);
    silent.wait_shell_output(remember);

    // Keep the TCP stream open and stop reading or answering heartbeats.
    // The client must detect loss without a close frame, FIN, or RST.
    client.wait_for(LOST);
    let mut operator = resume_with(&listener, json!({"control":"granted","grant_id":"grant"}));
    assert_eq!(operator.wait_event("resume")["pty"]["pty_id"], "shell");
    drop(silent);

    operator.type_into_shell(recall);
    operator.wait_shell_output(recalled);
    operator.send(json!({"type":"disconnect"}));
    assert_eq!(client.wait_exit(), 0);
}

#[test]
fn control_revoked_while_away_is_not_regained_on_resume() {
    let (client, mut operator, listener) = resumable_session(None);
    open_shell(&client, &mut operator);
    drop_connection(operator);
    client.wait_for(LOST);
    let mut operator = resume_with(&listener, json!({"control":"none", "grant_id":null}));
    let report = operator.wait_event("resume");
    assert!(
        report["pty"].is_null(),
        "no terminal without the grant: {report}"
    );
    client.wait_for("Remote control ended while the connection was down.");
    operator.send(json!({"type":"pty_open", "pty_id":"again", "rows":24, "cols":80}));
    operator
        .socket
        .send(Message::Binary(vec![1, b'x', b'\n'].into()))
        .unwrap();
    operator.settle();
    assert!(!operator.events.iter().any(|e| e["type"] == "pty_opened"));
    assert!(operator.shell_output.is_empty());
    operator.send(json!({"type":"disconnect"}));
    assert_eq!(client.wait_exit(), 0);
}

#[test]
fn a_grant_the_client_does_not_hold_is_released_not_used() {
    let (client, operator, listener) = resumable_session(None);
    drop_connection(operator);
    client.wait_for(LOST);
    let mut operator = resume_with(&listener, json!({"control":"granted", "grant_id":"forged"}));
    operator.wait_event("control_release");
    assert!(operator.wait_event("resume")["pty"].is_null());
    operator.send(json!({"type":"pty_open", "pty_id":"forged", "rows":24, "cols":80}));
    operator.settle();
    assert!(!operator.events.iter().any(|e| e["type"] == "pty_opened"));
    operator.send(json!({"type":"disconnect"}));
    assert_eq!(client.wait_exit(), 0);
}

#[test]
fn a_question_pending_across_a_resume_is_asked_once_and_an_offline_answer_is_sent() {
    let (client, mut operator, listener) = resumable_session(None);
    operator.send(json!({"type":"control_request", "request_id":"q1"}));
    client.wait_for("Allow Remote Control");
    drop_connection(operator);
    client.wait_for(LOST);
    // The user answers while the connection is down.
    client.answer("y");
    std::thread::sleep(Duration::from_millis(300));
    let mut operator = resume_with(
        &listener,
        json!({"control":"requested", "control_request":"q1", "grant_id":null}),
    );
    let response = operator.wait_event("control_response");
    assert_eq!(
        (response["request_id"].as_str(), response["allow"].as_bool()),
        (Some("q1"), Some(true))
    );
    operator.send(json!({"type":"control_granted", "request_id":"q1"}));
    client.wait_for("Remote control granted");
    assert_eq!(
        client.text().matches("Allow Remote Control").count(),
        1,
        "{}",
        client.text()
    );
    operator.send(json!({"type":"disconnect"}));
    assert_eq!(client.wait_exit(), 0);
}

#[test]
fn an_unanswered_question_survives_a_resume_without_a_second_prompt() {
    let (client, mut operator, listener) = resumable_session(None);
    operator.send(json!({"type":"control_request", "request_id":"q2"}));
    client.wait_for("Allow Remote Control");
    drop_connection(operator);
    client.wait_for(LOST);
    let mut operator = resume_with(
        &listener,
        json!({"control":"requested", "control_request":"q2"}),
    );
    operator.wait_event("resume");
    client.wait_for("Reconnected.");
    client.answer("n");
    let response = operator.wait_event("control_response");
    assert_eq!(response["allow"], false);
    assert_eq!(client.text().matches("Allow Remote Control").count(), 1);
    operator.send(json!({"type":"disconnect"}));
    assert_eq!(client.wait_exit(), 0);
}

#[test]
fn a_restart_notice_reconnects_and_two_outages_in_a_row_resume() {
    let (client, mut operator, listener) = resumable_session(None);
    open_shell(&client, &mut operator);
    operator.send(json!({"type":"server_restart", "retry_after_ms":1000}));
    let _ = operator.socket.close(None);
    let _ = operator.socket.flush();
    client.wait_for(LOST);
    let granted = json!({"control":"granted", "grant_id":"grant"});
    let operator = resume_with(&listener, granted.clone());
    client.wait_for("Reconnected.");
    // A second restart right after the first.
    drop_connection(operator);
    let mut operator = resume_with(&listener, granted);
    assert_eq!(operator.wait_event("resume")["pty"]["pty_id"], "shell");
    let (command, marker) = print_marker();
    operator.type_into_shell(command);
    operator.wait_shell_output(marker);
    assert_eq!(
        client.text().matches("Reconnected.").count(),
        2,
        "{}",
        client.text()
    );
    operator.send(json!({"type":"disconnect"}));
    assert_eq!(client.wait_exit(), 0);
}

#[test]
fn a_newer_connection_with_the_same_token_ends_this_one() {
    let (client, mut operator, _listener) = resumable_session(None);
    operator
        .socket
        .close(Some(tungstenite::protocol::CloseFrame {
            code: tungstenite::protocol::frame::coding::CloseCode::from(4409),
            reason: "".into(),
        }))
        .unwrap();
    let _ = operator.socket.flush();
    client.wait_for("This session was resumed from another connection.");
    assert_ne!(client.wait_exit(), 0);
    assert!(!client.text().contains(LOST));
}

#[test]
fn the_client_gives_up_after_its_window_with_a_failure_code() {
    let (client, operator, listener) =
        resumable_session(Some(("CLUD_REMOTE_RESUME_WINDOW_SECS", "3")));
    drop(listener);
    drop_connection(operator);
    client.wait_for(LOST);
    let code = client.wait_exit();
    assert_eq!(code, 1, "{}", client.text());
    client.wait_for("could not reconnect to clud.bot in time");
}

#[test]
fn a_server_without_resume_ends_the_client_as_before() {
    let (client, operator, _) = accepted_session();
    drop_connection(operator);
    assert_eq!(client.wait_exit(), 1);
    client.wait_for("remote connection lost");
    assert!(!client.text().contains(LOST), "{}", client.text());
}

/// This mock is an old server: it ignores `e2e=1` and greets in plaintext.
#[test]
fn a_server_without_encryption_is_used_with_a_warning() {
    let (client, mut operator, created) = accepted_session();
    // Not expected to encrypt (a loopback host), so the description is sent as before.
    assert!(created["client"].get("cwd").is_some(), "{created}");
    // The operator tells machines apart by name (#2899).
    let host = created["client"]["host"].as_str().unwrap_or_default();
    assert!(!host.is_empty(), "{created}");
    assert!(created["client"].get("user").is_some(), "{created}");
    client.wait_for("does not offer end-to-end encryption");
    operator.send(json!({"type":"disconnect"}));
    client.wait_for("clud.bot has ended a connection");
    assert_eq!(client.wait_exit(), 0);
}

#[test]
fn a_server_without_encryption_is_refused_when_encryption_is_required() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let client = Client::start_with(&origin, Some(("CLUD_REMOTE_REQUIRE_E2E", "1")));
    let created = serve_session_creation(&listener);
    // Kept for the encrypted socket, never sent where TLS ends at the edge.
    assert!(created["client"].get("cwd").is_none(), "{created}");
    assert!(created["client"].get("host").is_none(), "{created}");
    assert!(created["client"].get("user").is_none(), "{created}");
    let (mut operator, path) = Operator::accept_path(&listener);
    assert!(
        path.contains("&e2e=1"),
        "client asks for encryption: {path}"
    );
    operator.send(json!({"type":"hello", "state":"pending"}));
    client.wait_for("did not offer end-to-end encryption; refusing");
    assert_eq!(client.wait_exit(), 1);
    assert!(!client.text().contains("Keyword:"), "{}", client.text());
}

const FLOOD_START: &str = "FLOOD_START";
const FLOOD_END: &str = "FLOOD_END";

/// Numbered lines in a file, and the shell command that prints it.
///
/// On POSIX, bracket `cat` with explicit newline-delimited sentinels whose
/// runtime output differs from the echoed command text so any asynchronous
/// interactive shell prompt or bracketed-paste toggle (`\x1b[?2004l` / `h`)
/// cannot glue onto line `1` or the final line (#3411).
fn numbered_file(lines: usize) -> (kernal_api::platform::fs::TemporaryDirectory, String) {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let path = dir.path().join("numbers.txt");
    let mut text = String::with_capacity(lines * 9);
    for number in 1..=lines {
        text.push_str(&number.to_string());
        text.push('\n');
    }
    std::fs::write(&path, text).unwrap();
    let shown = path.display();
    let command = if clud::platform::host::WINDOWS {
        format!("type \"{shown}\"")
    } else {
        format!("printf '\\nFLOOD_%s\\n' START && cat '{shown}' && printf '\\nFLOOD_%s\\n' END")
    };
    (dir, command)
}

/// The numbered lines strictly between `FLOOD_START` and `FLOOD_END`, in arrival order.
fn numbers_received(output: &[u8]) -> Vec<usize> {
    let text = String::from_utf8_lossy(output);
    let mut lines = text.split(['\r', '\n']);
    let mut started = false;
    let mut numbers = Vec::new();
    for line in &mut lines {
        if !started {
            if line == FLOOD_START {
                started = true;
            }
            continue;
        }
        if line == FLOOD_END {
            return numbers;
        }
        if !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit()) {
            numbers.push(line.parse().unwrap());
        }
    }
    assert!(started, "missing {FLOOD_START} sentinel in shell output");
    panic!("missing {FLOOD_END} sentinel in shell output");
}

#[test]
fn numbers_received_ignores_shell_escapes_outside_flood_sentinels() {
    let output = b"user@host:~$ printf '\\nFLOOD_%s\\n' START && cat 'numbers.txt' && printf '\\nFLOOD_%s\\n' END\r\n\
\x1b[?2004l\r\nFLOOD_START\r\n1\r\n2\r\n3\r\n\r\nFLOOD_END\r\n\x1b[?2004huser@host:~$ 999\r\n";
    assert_eq!(numbers_received(output), vec![1, 2, 3]);
}

/// A congested link: the server stops reading while the shell floods the
/// session, long past any write timeout. The client must wait the stall out on
/// the same socket, pacing the shell, and deliver every line in order: a
/// reconnect would lose what the old socket had in flight.
#[test]
fn a_stalled_link_paces_the_shell_and_loses_nothing() {
    const LINES: usize = 2_500_000;
    let (client, mut operator, listener) = resumable_session(None);
    open_shell(&client, &mut operator);
    let (_dir, print) = numbered_file(LINES);
    operator.type_into_shell(&print);
    operator.wait_shell_bytes(b"\n1000\r\n", &client, &listener);
    // Stop reading: the server's receive buffer and the client's send buffer fill.
    std::thread::sleep(Duration::from_secs(12));
    if clud::platform::host::WINDOWS {
        // The bare number, not a framed line: ConPTY renders the screen, and after
        // a stall it may repaint the last lines with escapes around them (#2887).
        // No smaller line contains it, so it still marks the end of the flood.
        operator.wait_shell_bytes(LINES.to_string().as_bytes(), &client, &listener);
    } else {
        operator.wait_shell_bytes(b"\nFLOOD_END\r\n", &client, &listener);
    }
    listener.set_nonblocking(true).unwrap();
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock),
        "the client reconnected instead of waiting out the stall"
    );
    assert!(!client.text().contains(LOST), "{}", client.text());
    if !clud::platform::host::WINDOWS {
        // ConPTY renders the screen and may coalesce a flood; POSIX relays every byte.
        let numbers = numbers_received(&operator.shell_output);
        assert_eq!(numbers.len(), LINES, "lines were lost or repeated");
        assert!(numbers.iter().enumerate().all(|(i, n)| *n == i + 1));
    }
    operator.send(json!({"type":"disconnect"}));
    client.wait_for("clud.bot has ended a connection");
    assert_eq!(client.wait_exit(), 0);
}

/// A poor link drops the first try at each startup step: creating the session
/// and opening its socket. Each is retried, and the session starts as usual.
#[test]
fn a_dropped_first_attempt_at_startup_is_retried() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let client = Client::start_with(&origin, None);
    // The relay receives a complete create request, then its response is lost.
    // The unclaimed server-side session expires. A retry must reach consent
    // using only the token from the second HTTP response.
    let (first, body) = read_session_creation(&listener);
    drop(first);
    assert_eq!(serve_session_creation(&listener), body);
    // The socket's first handshake is lost too.
    drop(accept_before_deadline(&listener));
    let (mut operator, path) = Operator::accept_path(&listener);
    assert!(path.contains(&format!("token={TOKEN}")), "{path}");
    client.wait_for(KEYWORD);
    client.wait_for("retrying");
    operator.send(json!({"type":"hello", "state":"pending"}));
    operator.wait_event("caps");
    operator.send(json!({"type":"disconnect"}));
    client.wait_for("clud.bot has ended a connection");
    assert_eq!(client.wait_exit(), 0);
}

fn run_remote_alias_cli(
    alias_path: &Path,
    args: &[&str],
    connect_url: Option<&str>,
) -> (i32, String) {
    let mut argv = vec![alias_path.to_string_lossy().into_owned()];
    argv.extend(args.iter().map(|arg| (*arg).to_owned()));
    let mut vars: Vec<(String, String)> = std::env::vars()
        .filter(|(name, _)| name != "CLUD_CONNECT_URL")
        .collect();
    if let Some(url) = connect_url {
        vars.push(("CLUD_CONNECT_URL".into(), url.into()));
    }
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(argv),
        cwd: None,
        env: Some(vars),
        capture: true,
        stderr_mode: StderrMode::Stdout,
        creationflags: None,
        create_process_group: false,
        stdin_mode: StdinMode::Null,
        nice: None,
        address_space_limit_bytes: None,
    });
    process.start().unwrap();
    let code = process.wait(Some(wait())).unwrap();
    let mut out = String::new();
    while let ReadStatus::Line(event) = process.read_combined(Some(Duration::from_millis(50))) {
        out.push_str(&String::from_utf8_lossy(&event.line));
        out.push('\n');
    }
    (code, out)
}

fn start_remote_alias_session(program: &Path, origin: &str) -> Client {
    let cwd = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let mut vars: Vec<(String, String)> = std::env::vars()
        .filter(|(name, _)| name != "CLUD_CONNECT_URL")
        .collect();
    vars.push(("CLUD_CONNECT_URL".into(), origin.into()));
    let process = Arc::new(NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(vec![program.to_string_lossy().into_owned()]),
        cwd: Some(cwd.path().to_path_buf()),
        env: Some(vars),
        capture: true,
        stderr_mode: StderrMode::Stdout,
        creationflags: None,
        create_process_group: false,
        stdin_mode: StdinMode::Piped,
        nice: None,
        address_space_limit_bytes: None,
    }));
    process.start().unwrap();
    let output = Arc::new(Mutex::new(String::new()));
    let (reader, sink) = (Arc::clone(&process), Arc::clone(&output));
    std::thread::spawn(move || loop {
        match reader.read_combined(Some(Duration::from_millis(50))) {
            ReadStatus::Line(event) => {
                let mut text = sink.lock().unwrap();
                text.push_str(&String::from_utf8_lossy(&event.line));
                text.push('\n');
            }
            ReadStatus::Eof => break,
            ReadStatus::Timeout => {}
        }
    });
    Client {
        process,
        output,
        _cwd: cwd,
    }
}

/// Invoking the signed `clud` binary under argv[0] = `clud-remote` (including
/// browser duplicate download suffixes like `clud-remote (1)` and harmonized
/// `zach-help-me`) connects directly with zero CLI arguments, keeps explicit
/// terminal consent, and rejects non-loopback `CLUD_CONNECT_URL` overrides.
#[test]
fn clud_remote_argv0_connects_with_consent_and_guards_origin() {
    let bin_dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let source = exe::bin_path("clud", option_env!("CARGO_BIN_EXE_clud"));
    let suffix = std::env::consts::EXE_SUFFIX;
    let alias = bin_dir.path().join(format!("clud-remote{suffix}"));
    let duplicate = bin_dir.path().join(format!("clud-remote (1){suffix}"));
    let harmonized = bin_dir.path().join(format!("zach-help-me{suffix}"));
    for path in [&alias, &duplicate, &harmonized] {
        clud::alias_link::install_alias(&source, path).unwrap();
    }

    // --help and --version never touch the network.
    let (code, help) = run_remote_alias_cli(&alias, &["--help"], Some("https://evil.example"));
    assert_eq!(code, 0, "{help}");
    assert!(help.contains("clud-remote"), "{help}");
    assert!(help.contains("clud.bot"), "{help}");
    let (code, version) = run_remote_alias_cli(&duplicate, &["--version"], None);
    assert_eq!(code, 0, "{version}");
    assert!(version.starts_with("clud "), "{version}");

    // Unexpected args and non-loopback overrides fail closed before any network call.
    let (code, err) = run_remote_alias_cli(&alias, &["evil.example"], None);
    assert_eq!(code, 2, "{err}");
    let (code, err) = run_remote_alias_cli(&alias, &[], Some("https://evil.example"));
    assert_eq!(code, 2, "{err}");

    // Zero-arg launch via `clud-remote`, `clud-remote (1)`, and `zach-help-me`
    // opens the full consent-gated session against the loopback operator server.
    for program in [&alias, &duplicate, &harmonized] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let client = start_remote_alias_session(program, &origin);

        let _ = serve_session_creation(&listener);
        let (mut operator, _path) = Operator::accept_path(&listener);
        client.wait_for(KEYWORD);
        operator.send(json!({"type":"hello", "state":"pending"}));
        operator.wait_event("caps");
        operator.send(json!({"type":"state", "state":"accepted"}));
        client.wait_for("Operator accepted the connection.");

        // Deny first: no PTY opens.
        assert!(!request_control(&client, &mut operator, "req-deny", "n"));

        // Grant second: PTY opens, command executes, output returns.
        open_shell(&client, &mut operator);
        let (command, marker) = print_marker();
        operator.type_into_shell(command);
        operator.wait_shell_output(marker);

        operator.send(json!({"type":"disconnect"}));
        client.wait_for("clud.bot has ended a connection");
        assert_eq!(client.wait_exit(), 0);
    }
}

fn isolated_remote_alias(name: &str) -> (kernal_api::platform::fs::TemporaryDirectory, PathBuf) {
    let source = exe::bin_path("clud", option_env!("CARGO_BIN_EXE_clud"));
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let downloads = dir.path().join("Downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let target = downloads.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(&source, &target).unwrap();
    (dir, target)
}

fn remote_alias_system_env(origin: &str) -> Vec<(String, String)> {
    let clud_file = format!("clud{}", std::env::consts::EXE_SUFFIX);
    let mut env = system_only_environment(std::ffi::OsStr::new(&clud_file));
    env.retain(|(k, _)| !k.eq_ignore_ascii_case("CLUD_CONNECT_URL"));
    env.push(("CLUD_CONNECT_URL".into(), origin.into()));
    env
}

fn realistic_clud_bot_hello() -> Value {
    json!({
        "type": "hello",
        "state": "pending",
        "pty_sizing": "client",
        "proxy_channel": 2,
        "resume": {"control": "none"},
    })
}

/// Launching `clud-remote(.exe)` / `clud-remote (1)(.exe)` / `zach-help-me(.exe)`
/// from an isolated Downloads folder with no `clud` on PATH must still resolve
/// `CLUD` / `clud` inside the operator's remote shell without crashing or
/// dropping the session.
#[test]
fn clud_remote_download_alias_resolves_clud_in_operator_shell() {
    let version = format!("clud {}", env!("CARGO_PKG_VERSION"));
    for alias_name in ["clud-remote", "clud-remote (1)", "zach-help-me"] {
        let (_dir, program) = isolated_remote_alias(alias_name);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let env = remote_alias_system_env(&origin);
        let client = Client::launch_argv(vec![program.to_string_lossy().into_owned()], Some(env));

        let _ = serve_session_creation(&listener);
        let (mut operator, _) = Operator::accept_path(&listener);
        client.wait_for(KEYWORD);
        operator.send(realistic_clud_bot_hello());
        operator.wait_event("caps");
        operator.send(json!({"type":"state", "state":"accepted"}));
        client.wait_for("Operator accepted the connection.");
        open_shell(&client, &mut operator);

        operator.type_into_shell(if clud::platform::host::WINDOWS {
            "CLUD --version & echo AFTER_^CLUD"
        } else {
            "clud --version; printf 'AFTER_%s\\n' CLUD"
        });
        operator.wait_shell_output("AFTER_CLUD");
        let shown = String::from_utf8_lossy(&operator.shell_output).into_owned();
        assert!(
            shown.contains(&version),
            "{alias_name}: operator shell did not find clud: {shown}\nclient: {}",
            client.text()
        );
        assert_eq!(
            client.process.returncode(),
            None,
            "{alias_name}: client exited unexpectedly: {}",
            client.text()
        );

        operator.send(json!({"type":"disconnect"}));
        client.wait_for("clud.bot has ended a connection");
        assert_eq!(client.wait_exit(), 0);
    }
}

/// Running `clud-remote(.exe)` inside a real interactive terminal (ConPTY on
/// Windows, PTY on Unix) with realistic `clud.bot` `hello` (`pty_sizing: client`,
/// `proxy_channel: 2`, `resume`), typing `CLUD`, resizing the terminal, and
/// reconnecting must keep the session alive and resolve `clud`.
#[test]
fn clud_remote_in_real_terminal_resolves_clud_and_survives_resize_and_resume() {
    let (_dir, program) = isolated_remote_alias("clud-remote");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let mut env = remote_alias_system_env(&origin);
    env.push(("TERM".into(), "xterm-256color".into()));
    let client = TtyClient::launch(vec![program.to_string_lossy().into_owned()], env, 30, 120);

    let _ = serve_session_creation(&listener);
    let (mut operator, _) = Operator::accept_path(&listener);
    client.wait_for(KEYWORD);
    operator.send(realistic_clud_bot_hello());
    operator.wait_event("caps");
    operator.send(json!({"type":"state", "state":"accepted"}));
    client.wait_for("Operator accepted the connection.");
    open_shell(&client, &mut operator);
    let initial_size = operator.wait_event("pty_size");
    assert_eq!(initial_size["rows"], 30, "{initial_size}");
    assert_eq!(initial_size["cols"], 120, "{initial_size}");

    operator.type_into_shell(if clud::platform::host::WINDOWS {
        "CLUD --version & echo AFTER_^TTY_CLUD"
    } else {
        "clud --version; printf 'AFTER_%s\\n' TTY_CLUD"
    });
    operator.wait_shell_output("AFTER_TTY_CLUD");
    let shown = String::from_utf8_lossy(&operator.shell_output).into_owned();
    let version = format!("clud {}", env!("CARGO_PKG_VERSION"));
    assert!(
        shown.contains(&version),
        "tty clud-remote shell did not find clud: {shown}\nclient: {}",
        client.text()
    );

    // Resize the local terminal and verify the remote PTY follows without crashing.
    clud::session::resize_pty(&client.process, 36, 110).unwrap();
    let resized = operator.wait_event("pty_size");
    assert_eq!(resized["rows"], 36, "{resized}");
    assert_eq!(resized["cols"], 110, "{resized}");

    // Drop and resume to exercise banner overlay + repaint nudge on a real terminal.
    drop_connection(operator);
    let mut operator = resume_with(
        &listener,
        json!({"control":"granted", "grant_id":"grant", "control_request":null}),
    );
    assert_eq!(operator.wait_event("resume")["pty"]["pty_id"], "shell");
    let (command, marker) = print_marker();
    operator.type_into_shell(command);
    operator.wait_shell_output(marker);

    operator.send(json!({"type":"disconnect"}));
    client.wait_for("clud.bot has ended a connection");
    assert_eq!(client.wait_exit(), Some(0));
}

fn poll_tty_rc(client: &TtyClient) -> Option<i32> {
    running_process::pty::poll_pty_process(&client.process.handles, &client.process.returncode)
        .ok()
        .flatten()
}

fn wait_shell_or_report(
    client: &TtyClient,
    operator: &mut Operator,
    needles: &[&str],
    stage: &str,
) {
    let deadline = Instant::now() + wait();
    loop {
        let shown = String::from_utf8_lossy(&operator.shell_output).into_owned();
        if needles.iter().any(|needle| shown.contains(needle)) {
            return;
        }
        if let Some(rc) = poll_tty_rc(client) {
            panic!(
                "{stage}: clud-remote exited! rc={rc} (0x{:08X})\nevents={:?}\nclient:\n{}\noperator:\n{}",
                rc as u32,
                operator.events,
                client.text(),
                shown
            );
        }
        if Instant::now() >= deadline {
            panic!(
                "{stage}: timed out waiting for {needles:?}\nclient_rc={:?}\nevents={:?}\nclient:\n{}\noperator:\n{}",
                poll_tty_rc(client),
                operator.events,
                client.text(),
                shown
            );
        }
        if let Err(err) = operator.try_pump_once() {
            panic!(
                "{stage}: socket dropped! err={err}\nclient_rc={:?}\nevents={:?}\nclient:\n{}\noperator:\n{}",
                poll_tty_rc(client),
                operator.events,
                client.text(),
                shown
            );
        }
    }
}

/// Repro for the reported Windows failure: launch `clud-remote.exe` inside a
/// real Windows terminal (ConPTY), type `CLUD`, then type `powershell` inside
/// the remote `cmd.exe` shell and run commands inside PowerShell. The client
/// must neither crash nor drop the connection.
#[test]
fn clud_remote_windows_powershell_stays_connected() {
    if !clud::platform::host::WINDOWS {
        return;
    }
    let (_dir, program) = isolated_remote_alias("clud-remote");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let mut env = remote_alias_system_env(&origin);
    env.push(("TERM".into(), "xterm-256color".into()));
    let client = TtyClient::launch(vec![program.to_string_lossy().into_owned()], env, 30, 120);

    let _ = serve_session_creation(&listener);
    let (mut operator, _) = Operator::accept_path(&listener);
    client.wait_for(KEYWORD);
    operator.send(realistic_clud_bot_hello());
    operator.wait_event("caps");
    operator.send(json!({"type":"state", "state":"accepted"}));
    client.wait_for("Operator accepted the connection.");
    open_shell(&client, &mut operator);
    let _ = operator.wait_event("pty_size");

    // Step 1: operator types `CLUD --version` in cmd.exe (exact download-alias flow).
    operator.type_into_shell("CLUD --version & echo AFTER_^CLUD_STEP");
    wait_shell_or_report(&client, &mut operator, &["AFTER_CLUD_STEP"], "after_clud");
    let cmd_out = String::from_utf8_lossy(&operator.shell_output).into_owned();
    let version = format!("clud {}", env!("CARGO_PKG_VERSION"));
    assert!(
        cmd_out.contains(&version),
        "cmd.exe remote shell did not find CLUD: {cmd_out}\nclient: {}",
        client.text()
    );
    // Win32 input mode (?9001h) from inner ConPTY must not leak into the client's
    // local terminal after remote control is granted.
    let mirrored = client
        .text()
        .split_once("Remote control granted")
        .map_or("", |(_, tail)| tail)
        .to_owned();
    assert!(
        !mirrored.contains("\x1b[?9001h"),
        "inner ConPTY leaked Win32 input mode (?9001h) to client terminal: {mirrored:?}"
    );

    // Step 2: operator types `powershell` inside cmd.exe (reported drop trigger),
    // resizes the terminal while PowerShell is live, and runs `CLUD --version`.
    operator.type_into_shell("powershell");
    wait_shell_or_report(
        &client,
        &mut operator,
        &["PS ", "Copyright"],
        "powershell_start",
    );
    std::thread::sleep(Duration::from_secs(2));
    clud::session::resize_pty(&client.process, 34, 112).unwrap();
    let _ = operator.wait_event("pty_size");
    operator.type_into_shell("Write-Output ('PS_' + 'ALIVE')");
    wait_shell_or_report(&client, &mut operator, &["PS_ALIVE"], "powershell_alive");
    let before_ps_clud = operator.shell_output.len();
    operator.type_into_shell("CLUD --version; Write-Output ('PS_' + 'CLUD_DONE')");
    wait_shell_or_report(&client, &mut operator, &["PS_CLUD_DONE"], "powershell_clud");

    let ps_shown = String::from_utf8_lossy(&operator.shell_output[before_ps_clud..]).into_owned();
    assert!(
        ps_shown.contains(&version),
        "PowerShell remote shell did not find clud: {ps_shown}\nclient: {}",
        client.text()
    );

    operator.type_into_shell("exit");
    operator.send(json!({"type":"disconnect"}));
    client.wait_for("clud.bot has ended a connection");
    assert_eq!(client.wait_exit(), Some(0));
}

/// Launching `clud-remote(.exe)` immediately drops a non-symlink `clud(.exe)`
/// beside `clud-remote(.exe)` on startup (before any PTY opens), exports a
/// non-symlink `CLUD_EXE` and private `PATH` into the remote shell, and drops
/// operator SGR mouse-hover motion spam (`ESC[<35;...M`) before it can echo
/// into the remote shell or client terminal.
#[test]
fn clud_remote_materializes_startup_alias_and_strips_mouse_hover_spam() {
    let (_dir, program) = isolated_remote_alias("clud-remote");
    let sibling_clud = program
        .parent()
        .unwrap()
        .join(format!("clud{}", std::env::consts::EXE_SUFFIX));
    assert!(
        !sibling_clud.exists(),
        "precondition: sibling clud must not exist before launch"
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let env = remote_alias_system_env(&origin);
    let client = Client::launch_argv(vec![program.to_string_lossy().into_owned()], Some(env));

    let _ = serve_session_creation(&listener);
    let (mut operator, _) = Operator::accept_path(&listener);
    client.wait_for(KEYWORD);

    // Startup alias MUST already exist right next to clud-remote(.exe) before
    // any operator consent or PTY spawn happens, and must never be a symlink.
    assert!(
        sibling_clud.is_file(),
        "clud-remote did not drop sibling clud on startup at {}",
        sibling_clud.display()
    );
    assert!(
        !std::fs::symlink_metadata(&sibling_clud)
            .unwrap()
            .file_type()
            .is_symlink(),
        "sibling clud must be a hardlink or copy, never a symlink"
    );

    operator.send(realistic_clud_bot_hello());
    operator.wait_event("caps");
    operator.send(json!({"type":"state", "state":"accepted"}));
    client.wait_for("Operator accepted the connection.");
    open_shell(&client, &mut operator);

    // Send the exact SGR hover-motion spam pattern over channel 1 before a real
    // command; none of it may reach the shell or echo back to either side.
    let mut hover_frame = vec![1u8];
    hover_frame.extend_from_slice(
        b"\x1b[<35;86;12M\x1b[<35;87;12M\x1b[<35;88;12M\x1b[<39;91;12M\x1b[<51;58;2m",
    );
    operator.send_frame(Message::Binary(hover_frame.into()));

    operator.type_into_shell(if clud::platform::host::WINDOWS {
        "echo CLUD_EXE=[%CLUD_EXE%] & echo AFTER_^HOVER"
    } else {
        "printf 'CLUD_EXE=[%s]\\n' \"$CLUD_EXE\"; printf 'AFTER_%s\\n' HOVER"
    });
    operator.wait_shell_output("AFTER_HOVER");
    let shown = String::from_utf8_lossy(&operator.shell_output).into_owned();
    assert!(
        !shown.contains("[<35;") && !shown.contains("[<39;") && !shown.contains("[<51;"),
        "hover-motion mouse garbage leaked into shell output: {shown:?}"
    );
    let clud_exe_path = shown
        .rsplit_once("CLUD_EXE=[")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(p, _)| PathBuf::from(p.trim()))
        .unwrap_or_else(|| panic!("missing CLUD_EXE marker in shell output: {shown}"));
    assert!(
        clud_exe_path.is_file(),
        "CLUD_EXE does not point to a file: {}",
        clud_exe_path.display()
    );
    assert!(
        !std::fs::symlink_metadata(&clud_exe_path)
            .unwrap()
            .file_type()
            .is_symlink(),
        "CLUD_EXE must not be a symlink: {}",
        clud_exe_path.display()
    );

    operator.send(json!({"type":"disconnect"}));
    client.wait_for("clud.bot has ended a connection");
    assert_eq!(client.wait_exit(), 0);
}

/// #3253: multi-operator sessions name the assigned/requesting operator across
/// acceptance, chat, and remote-control consent while stripping ANSI/control
/// spoofing sequences.
#[test]
fn multi_operator_session_names_assigned_operator_across_notices_and_consent() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let client = Client::start_with(&origin, None);
    let _ = serve_session_creation(&listener);
    let (mut operator, _) = Operator::accept_path(&listener);
    client.wait_for(KEYWORD);

    operator.send(json!({
        "type": "hello",
        "state": "pending",
        "operator": "\x1b[31mAaron Armstrong\x1b[0m",
        "resume": {"control": "none", "sudo": {"state": "idle"}}
    }));
    operator.wait_event("caps");

    operator.send(json!({
        "type": "state",
        "state": "accepted",
        "operator": "Aaron Armstrong"
    }));
    client.wait_for("Aaron Armstrong accepted the connection.");

    operator.send(json!({
        "type": "message",
        "from_name": "Aaron Armstrong",
        "body": "checking your config"
    }));
    client.wait_for("Aaron Armstrong: checking your config");

    operator.send(json!({
        "type": "control_request",
        "request_id": "req-op-1",
        "by": "\x1b[2KAaron\u{202E} Armstrong\r\n"
    }));
    client.wait_for("Allow Remote Control by Aaron Armstrong? [y/N]:");
    client.answer("y");
    let response = operator.wait_event("control_response");
    assert_eq!(response["allow"], true);

    operator.send(json!({
        "type": "control_granted",
        "request_id": "req-op-1",
        "by": "Mallory Impostor"
    }));
    client.wait_for("Remote control granted to Aaron Armstrong.");

    let shown = client.text();
    assert!(
        !shown.contains("Mallory"),
        "the grant frame renamed the operator the user consented to: {shown}"
    );
    assert!(
        !shown.contains("Zach Vorhies"),
        "hardcoded operator leaked into multi-operator session: {shown}"
    );

    operator.send(json!({"type":"disconnect"}));
    client.wait_for("clud.bot has ended a connection");
    assert_eq!(client.wait_exit(), 0);
}

/// A client on a terminal, with control granted, that offers `peer`.
fn peer_ready_client() -> (TtyClient, Operator, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let client = TtyClient::start(&origin);
    serve_session_creation(&listener);
    let (mut operator, _) = Operator::accept_path(&listener);
    client.wait_for(KEYWORD);
    operator.send(json!({"type":"hello", "state":"pending", "resume":{"control":"none"}}));
    let caps = operator.wait_event("caps")["caps"].clone();
    assert!(caps.as_array().unwrap().contains(&json!("peer")), "{caps}");
    operator.send(json!({"type":"state", "state":"accepted"}));
    client.wait_for("Operator accepted the connection.");
    assert!(request_control(&client, &mut operator, "grant", "y"));
    operator.send(json!({"type":"control_granted", "request_id":"grant", "grant_id":"grant"}));
    client.wait_for("Remote control granted");
    (client, operator, listener)
}

/// Ask both users; each client shows the other's host name.
fn ask_to_link(clients: [&TtyClient; 2], operators: [&mut Operator; 2], link: &str) {
    for ((client, operator), host) in clients.into_iter().zip(operators).zip(["box-b", "box-a"]) {
        let question = format!("Link this computer with {host}? [y/N]: ");
        let shown = client.text().matches(&question).count();
        operator
            .send(json!({"type":"peer_request", "link_id":link, "by":"Op", "peer":{"host":host}}));
        let deadline = Instant::now() + wait();
        while client.text().matches(&question).count() == shown {
            assert!(Instant::now() < deadline, "no question: {}", client.text());
            operator.pump_once();
        }
    }
}

/// Relay frames between two clients, as the server does, until both report
/// that the channel is sealed. Returns every frame that crossed.
fn relay_until_sealed(operators: &mut [Operator; 2], link: &str, epoch: u64) -> Vec<String> {
    for (operator, role) in operators.iter_mut().zip(["a", "b"]) {
        operator.send(json!({"type":"peer_open", "link_id":link, "epoch":epoch, "role":role}));
    }
    let mut frames = Vec::new();
    let mut sealed = [false; 2];
    let deadline = Instant::now() + wait();
    while sealed != [true, true] {
        assert!(Instant::now() < deadline, "never sealed: {sealed:?}");
        for side in 0..2 {
            operators[side].pump_once();
            for event in std::mem::take(&mut operators[side].events) {
                if event["type"] == "peer_frame" {
                    frames.push(event["data"].as_str().unwrap().to_owned());
                    operators[1 - side].send(event);
                } else if event["type"] == "peer_status" {
                    sealed[side] |= event["stage"] == "checking";
                } else {
                    operators[side].events.push(event);
                }
            }
        }
    }
    frames
}

/// Two real clients and the server between them: refused, accepted, a lost
/// connection, and ended by the operator and by revoked control (#3731).
#[test]
fn two_clients_link_only_with_both_consents_and_unlink() {
    let (client_a, operator_a, listener_a) = peer_ready_client();
    let (client_b, operator_b, _listener_b) = peer_ready_client();
    let mut operators = [operator_a, operator_b];

    let [a, b] = &mut operators;
    ask_to_link([&client_a, &client_b], [a, b], "one");
    client_a.answer("y");
    assert_eq!(a.wait_event("peer_response")["allow"], true);
    client_b.answer("n");
    assert_eq!(b.wait_event("peer_response")["allow"], false);
    for operator in [&mut *a, &mut *b] {
        operator.send(json!({"type":"peer_close", "link_id":"one", "reason":"refused"}));
    }
    client_a.wait_for("box-b did not accept the link.");

    ask_to_link([&client_a, &client_b], [a, b], "two");
    for (client, operator) in [(&client_a, &mut *a), (&client_b, &mut *b)] {
        client.answer("y");
        assert_eq!(operator.wait_event("peer_response")["allow"], true);
    }
    let first = relay_until_sealed(&mut operators, "two", 1);
    client_a.wait_for("Linked with box-b.");
    client_b.wait_for("Linked with box-a.");

    // One connection dies: a new epoch, new keys, no new question.
    let [operator_a, operator_b] = operators;
    drop_connection(operator_a);
    let record = json!({"control":"granted", "grant_id":"grant",
        "peer":{"state":"open", "link_id":"two", "accepted":true}});
    let mut operators = [resume_with(&listener_a, record), operator_b];
    let second = relay_until_sealed(&mut operators, "two", 2);
    assert!(second.iter().all(|frame| !first.contains(frame)));

    let [a, b] = &mut operators;
    a.send(json!({"type":"peer_close", "link_id":"two", "reason":"operator"}));
    client_a.wait_for("Op ended the link with box-b.");
    b.send(json!({"type":"control_revoked"}));
    client_b.wait_for("The link with box-a has ended.");
}
