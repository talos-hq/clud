//! `clud sudo -- <command>` on Windows (talos-hq/clud#3121 section 6.2).
//!
//! Windows has no ticket and no password clud could usefully collect: UAC
//! elevates one process at a time and asks on the secure desktop. So:
//!
//! 1. clud shows lokr's **consent** window (no password field): the exact
//!    command, the agent's reason and the duration picker, `OK`
//!    focused by Enter, Escape cancels. UAC cannot show any of that.
//! 2. On `OK`, clud starts itself elevated through UAC
//!    (`ShellExecuteExW("runas")`) as the **broker**
//!    (`clud sudo --internal-broker SPEC`).
//! 3. The broker listens on a named pipe whose DACL lets only the calling
//!    user read and write (and only Administrators add instances), rejects
//!    remote clients, and checks that each client is this clud image running
//!    under the requesting clud session. It runs each command with its
//!    elevated token in the caller's directory and environment and relays
//!    stdout, stderr and the exit code back over the pipe.
//! 4. `Just this once`: the broker serves that one command and exits.
//!    `This session | 8 hours | 24 hours`: it stays until an absolute deadline,
//!    `clud sudo --forget [--all]`, or the clud session's exit, so later calls
//!    in the session run with no window and no UAC prompt.
//!
//! An already elevated clud (or UAC off) runs the command directly and shows
//! nothing. Nothing reusable is stored: the only lasting thing is the broker
//! process; its record file is for `--status` and `--forget --all`.
//! Tests never reach UAC or a real window: test mode starts the broker
//! without `runas` and answers the consent from fixtures.

use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use base64::Engine as _;
use running_process::{
    CommandSpec, NativeProcess, ProcessConfig, ReadStatus, StderrMode, StdinMode, StreamKind,
};
use serde::{Deserialize, Serialize};

use super::session::{self, Reply as WindowReply};
use super::sudo::{self, SudoOptions};
use super::sudo_cache::{self, Clock, End, GrantInfo, Next, Reply, Request};
use super::sudo_grant::{self, Choice, Facts};
use super::Failure;
use crate::platform::sudo_broker as host;
use crate::platform::sudo_cache as records;

/// JSON control frame (request, reply).
const FRAME_JSON: u8 = b'J';
/// One line of the command's stdout / stderr.
const FRAME_OUT: u8 = b'O';
const FRAME_ERR: u8 = b'E';
const MAX_FRAME: usize = 1 << 20;
/// How long the elevated broker may take to listen after UAC.
const START_DEADLINE: Duration = Duration::from_secs(20);
/// How often a broker checks that its clud session is alive.
const SESSION_POLL: Duration = Duration::from_secs(5);
/// At most one per-command notification in this interval.
const COMMAND_NOTICE_GAP: Duration = Duration::from_secs(60);

pub(crate) const DECLINED: &str = "Windows did not grant administrator access. Nothing was run.";
const FOOTER_SELF: &str = "Windows asks you to confirm next. clud never sees a password.";
const FOOTER_OTHER: &str =
    "Windows asks an administrator to sign in next. Runs as the administrator account you sign in with.";

fn write_frame(writer: &mut impl Write, kind: u8, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let len = u32::try_from(payload.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(kind);
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(payload);
    writer.write_all(&frame)?;
    writer.flush()
}

fn read_frame(reader: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut header = [0u8; 5];
    reader.read_exact(&mut header)?;
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > MAX_FRAME || !matches!(header[0], FRAME_JSON | FRAME_OUT | FRAME_ERR) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    Ok((header[0], payload))
}

fn write_json(writer: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    let payload = serde_json::to_vec(value).map_err(io::Error::other)?;
    write_frame(writer, FRAME_JSON, &payload)
}

/// What the elevated broker is told when UAC starts it. It travels as one
/// base64 argv word, so no quoting can split it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BrokerSpec {
    pub pipe: String,
    /// The choice's id (`once`, `session`, `8h`, `24h`); the broker re-checks it
    /// against its own reading of the policy file.
    pub grant: String,
    /// The calling user's SID: the only non-admin the pipe admits.
    pub client_sid: String,
    /// The clud session process whose descendants may use the broker, and
    /// whose exit ends the grant.
    pub session: Option<u32>,
    /// Where the grant record goes (the caller's `%LOCALAPPDATA%`).
    pub record: Option<PathBuf>,
}

impl BrokerSpec {
    pub(crate) fn encode(&self) -> String {
        let json = serde_json::to_vec(self).unwrap_or_default();
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json)
    }

    pub(crate) fn decode(text: &str) -> Option<Self> {
        let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(text.trim())
            .ok()?;
        serde_json::from_slice(&json).ok()
    }
}

/// The pipe name for `stem` (a session digest), scoped to `sid`.
pub(crate) fn pipe_name(sid: &str, stem: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(sid.as_bytes());
    let user: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
    format!("clud-sudo-{user}-{stem}")
}

/// This session's stem, or `None` outside a clud session.
fn session_stem() -> Option<String> {
    let name = sudo_cache::socket_name(std::env::var("CLUD_SESSION_ID").ok().as_deref())?;
    Some(name.trim_end_matches(".sock").to_owned())
}

/// A stem for a one-shot broker outside any session.
fn once_stem() -> String {
    use sha2::{Digest, Sha256};
    let seed = format!("{}:{:?}", std::process::id(), std::time::SystemTime::now());
    let digest = Sha256::digest(seed.as_bytes());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("once-{hex}")
}

/// The command as the consent window shows it, quoted the way Windows
/// splits a command line.
pub(crate) fn display_command(command: &[String]) -> String {
    command
        .iter()
        .map(|word| {
            if !word.is_empty() && !word.contains([' ', '\t', '"']) {
                word.clone()
            } else {
                format!("\"{}\"", word.replace('"', "\\\""))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The command to run, after an optional `--`. sudo options mean nothing to
/// UAC, so a leading option is refused rather than run as a program.
pub(crate) fn command_words(argv: &[String]) -> Result<&[String], String> {
    let words = match argv.first() {
        Some(first) if first == "--" => &argv[1..],
        _ => argv,
    };
    match words.first() {
        None => Err("missing command: use `clud sudo -- <command> [args...]`".into()),
        Some(first) if first.starts_with('-') && first != "-" => Err(format!(
            "`{first}`: sudo options are not available on Windows, where UAC runs the command as an administrator; remove it"
        )),
        Some(_) => Ok(words),
    }
}

/// Elevate only in production: tests must never reach UAC.
fn elevate_for_real() -> bool {
    !super::test_mode()
}

/// Tests run on hosted runners that are already elevated; this makes them
/// exercise the consent and broker path anyway.
fn treat_as_elevated() -> bool {
    host::is_elevated()
        && !(super::test_mode() && std::env::var_os("CLUD_TEST_SUDO_FORCE_BROKER").is_some())
}

/// `clud sudo` on Windows.
pub(crate) fn run(options: &SudoOptions) -> i32 {
    if let Some(spec) = &options.internal_broker {
        return match BrokerSpec::decode(spec) {
            Some(spec) => broker(&spec),
            None => 2,
        };
    }
    if options.forget {
        return forget(options.all);
    }
    if options.status {
        return status();
    }
    let command = match command_words(&options.command) {
        Ok(command) => command.to_vec(),
        Err(message) => {
            eprintln!("clud sudo: {message}");
            return 2;
        }
    };
    if options.dry_run {
        println!(
            "Authentication Required\nRun as administrator: {}\nPrompt engine: {}\nIf clud is already elevated: run it directly.\nOtherwise: a lokr consent window (no password field; Just this once | This session | 8 hours | 24 hours, default once), then the Windows UAC prompt for an elevated clud broker, which runs the command and relays its output.",
            display_command(&command),
            crate::managed_lokr::preview()
        );
        return 0;
    }
    if treat_as_elevated() {
        return run_direct(&command);
    }
    client(options, &command)
}

/// Already elevated: run with this process's stdio.
fn run_direct(command: &[String]) -> i32 {
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(resolve(command, None, None)),
        cwd: None,
        env: None,
        capture: false,
        stderr_mode: StderrMode::Pipe,
        stdin_mode: StdinMode::Inherit,
        create_process_group: false,
        creationflags: None,
        nice: None,
        address_space_limit_bytes: None,
    });
    if let Err(error) = process.start() {
        eprintln!("clud sudo: could not start {}: {error}", command[0]);
        return 1;
    }
    crate::subprocess::wait_for_subprocess_exit(&process, Duration::from_millis(250)).unwrap_or(1)
}

/// Resolve argv[0] against the caller's PATH and directory: the broker
/// starts it with an explicit environment.
fn resolve(
    command: &[String],
    cwd: Option<&std::path::Path>,
    env: Option<&[(String, String)]>,
) -> Vec<String> {
    let mut argv = command.to_vec();
    let path = env.and_then(|env| {
        env.iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
            .map(|(_, value)| value.clone())
    });
    let base = cwd
        .map(std::path::Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok());
    let found = match (path, base) {
        (Some(path), Some(base)) => which::which_in(&argv[0], Some(path), base).ok(),
        _ => which::which(&argv[0]).ok(),
    };
    if let Some(found) = found {
        argv[0] = found.to_string_lossy().into_owned();
    }
    argv
}

/// The caller's side: reuse a live grant, or ask, elevate and run.
fn client(options: &SudoOptions, command: &[String]) -> i32 {
    let sid = match host::user_sid() {
        Ok(sid) => sid,
        Err(error) => {
            eprintln!("clud sudo: could not read this account's identity: {error}");
            return 1;
        }
    };
    let stem = session_stem();
    let mut facts = sudo_cache::facts(stem.is_some());
    facts.over_the_shoulder = host::elevates_as_other_account();
    if let Some(stem) = &stem {
        if let Some(stream) = connect_trusted(&pipe_name(&sid, stem)) {
            // A grant is live: no window, no UAC.
            return exchange_run(stream, options, command);
        }
    }
    let (choice, mut window) = match consent(options, command, &facts) {
        Ok(consent) => consent,
        Err((code, message)) => {
            eprintln!("{message}");
            return code;
        }
    };
    let stem = stem.unwrap_or_else(once_stem);
    let pipe = pipe_name(&sid, &stem);
    let spec = BrokerSpec {
        pipe: pipe.clone(),
        grant: choice.id().to_owned(),
        client_sid: sid,
        session: sudo_cache::session_pid(&env_pairs()),
        record: records::socket_dir()
            .ok()
            .map(|dir| dir.join(format!("{stem}.json"))),
    };
    let Ok(exe) = std::env::current_exe() else {
        conclude(&mut window, DECLINED);
        eprintln!("clud sudo: cannot find clud's own executable; nothing was run.");
        return 1;
    };
    let args = vec![
        "sudo".to_owned(),
        "--internal-broker".to_owned(),
        spec.encode(),
    ];
    match host::start(&exe, &args, elevate_for_real()) {
        host::Elevation::Started => {}
        host::Elevation::Declined => {
            conclude(&mut window, DECLINED);
            eprintln!("clud sudo: administrator access was declined at the Windows prompt; nothing was run.");
            return 3;
        }
        host::Elevation::Refused(reason) => {
            conclude(&mut window, DECLINED);
            eprintln!(
                "clud sudo: Windows refused to elevate ({}); nothing was run.",
                reason.trim()
            );
            return 1;
        }
    }
    let Some(stream) = wait_for_broker(&pipe) else {
        conclude(
            &mut window,
            "The elevated helper did not start. Nothing was run.",
        );
        eprintln!(
            "clud sudo: the elevated clud helper did not answer within {}s; nothing was run.",
            START_DEADLINE.as_secs()
        );
        return 1;
    };
    if let Some(window) = &mut window {
        let honoured = choice == Choice::Once || facts.grant_length(choice).is_some();
        let reply = if honoured {
            WindowReply::Accepted
        } else {
            WindowReply::Downgraded {
                reason: "Approved for this command only.".into(),
            }
        };
        window.conclude(&reply);
    }
    exchange_run(stream, options, command)
}

fn env_pairs() -> Vec<(String, String)> {
    std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

fn conclude(window: &mut Option<session::Window>, reason: &str) {
    if let Some(window) = window {
        window.conclude(&WindowReply::Failed {
            reason: reason.to_owned(),
        });
    }
}

type Consent = (Choice, Option<session::Window>);

/// Ask in lokr's consent window. `Err` carries clud's exit code and message.
fn consent(
    options: &SudoOptions,
    command: &[String],
    facts: &Facts,
) -> Result<Consent, (i32, String)> {
    if super::test_mode() && std::env::var_os("CLUD_TEST_LOKR_BINARY").is_none() {
        // Fixture answers; never a window, never UAC.
        if std::env::var_os("CLUD_TEST_SECRET_PROMPT_CANCEL").is_some() {
            return Err(sudo::failure_message(Failure::Cancelled));
        }
        let picked = Choice::from_id(std::env::var("CLUD_TEST_SUDO_DURATION").ok().as_deref());
        let choice = if facts.why_disabled(picked).is_none() && !facts.picker_hidden() {
            picked
        } else {
            Choice::Once
        };
        return Ok((choice, None));
    }
    let open = session::Open {
        kind: "consent",
        title: Some("Authentication Required".into()),
        command: Some(display_command(command)),
        host: Some(sudo::host_name()),
        reason: options
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map(str::to_owned),
        requester: sudo::requester_label(),
        durations: facts.picker(sudo_grant::until_label),
        deadline_secs: Some(session::deadline_secs(super::lokr::prompt_timeout())),
        footer: Some(
            if host::elevates_as_other_account() {
                FOOTER_OTHER
            } else {
                FOOTER_SELF
            }
            .to_owned(),
        ),
        ..session::Open::default()
    };
    let alert: Box<dyn FnOnce()> = Box::new(|| {
        super::lokr::alert_user(
            "Authentication Required — clud",
            "Click the clud window, then press Enter to continue.",
        );
    });
    let mut window = match session::Window::open(open, Some(alert)) {
        Ok(window) => window,
        Err(Failure::Unavailable) => {
            return Err((
                sudo::EXIT_NO_PROMPT,
                format!(
                    "clud sudo: no consent window is available: lokr {}.{}.{} or newer is needed to show the command before Windows asks; run `clud doctor --prompt`. Do not ask for a password in chat; report that administrator access could not be requested here.",
                    session::CONSENT_SINCE.0,
                    session::CONSENT_SINCE.1,
                    session::CONSENT_SINCE.2
                ),
            ))
        }
        Err(error) => return Err(sudo::failure_message(error)),
    };
    let answer = window.answer().map_err(sudo::failure_message)?;
    // The consent window sends an empty secret frame; nothing to keep.
    drop(answer.secret);
    let mut choice = Choice::from_id(answer.duration_id.as_deref());
    if facts.why_disabled(choice).is_some() {
        choice = Choice::Once;
    }
    let _ = window.send(&WindowReply::Verifying);
    Ok((choice, Some(window)))
}

/// Connect to a broker pipe and check that the server is this clud image.
fn connect_trusted(pipe: &str) -> Option<std::fs::File> {
    let stream = host::connect(pipe).ok()?;
    let own = std::env::current_exe().ok()?;
    let server = host::server_pid(&stream).and_then(host::process_image)?;
    same_image(&server, &own).then_some(stream)
}

fn same_image(a: &std::path::Path, b: &std::path::Path) -> bool {
    let canon = |path: &std::path::Path| {
        std::fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .to_lowercase()
    };
    canon(a) == canon(b)
}

fn wait_for_broker(pipe: &str) -> Option<std::fs::File> {
    let deadline = Instant::now() + START_DEADLINE;
    let mut pause = Duration::from_millis(20);
    loop {
        if let Some(stream) = connect_trusted(pipe) {
            return Some(stream);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(250));
    }
}

/// Send one `Run` and relay the broker's output; the command's exit code.
fn exchange_run<S: Read + Write>(mut stream: S, options: &SudoOptions, command: &[String]) -> i32 {
    let request = Request::Run {
        command: command.to_vec(),
        reason: options.reason.clone(),
        cwd: std::env::current_dir().ok(),
        env: env_pairs(),
    };
    if write_json(&mut stream, &request).is_err() {
        eprintln!("clud sudo: could not reach the elevated clud helper; nothing was run.");
        return 1;
    }
    relay(
        &mut stream,
        &mut io::stdout().lock(),
        &mut io::stderr().lock(),
    )
}

/// Copy output frames until the final reply; its exit code.
pub(crate) fn relay(stream: &mut impl Read, out: &mut impl Write, err: &mut impl Write) -> i32 {
    loop {
        match read_frame(stream) {
            Ok((FRAME_OUT, line)) => {
                let _ = out.write_all(&line).and_then(|()| out.flush());
            }
            Ok((FRAME_ERR, line)) => {
                let _ = err.write_all(&line).and_then(|()| err.flush());
            }
            Ok((_, json)) => {
                return match serde_json::from_slice::<Reply>(&json) {
                    Ok(Reply::Done { code, message }) => {
                        if let Some(message) = message {
                            let _ = writeln!(err, "{message}");
                        }
                        code
                    }
                    _ => {
                        let _ = writeln!(
                            err,
                            "clud sudo: the elevated clud helper answered something unexpected."
                        );
                        1
                    }
                };
            }
            Err(_) => {
                let _ = writeln!(
                    err,
                    "clud sudo: the elevated clud helper ended without reporting the command's exit code."
                );
                return 1;
            }
        }
    }
}

/// One-shot exchange for `--status` / `--forget`.
fn ask(pipe: &str, request: &Request) -> Option<Reply> {
    let mut stream = connect_trusted(pipe)?;
    write_json(&mut stream, request).ok()?;
    match read_frame(&mut stream).ok()? {
        (FRAME_JSON, json) => serde_json::from_slice(&json).ok(),
        _ => None,
    }
}

fn status() -> i32 {
    let (Some(stem), Ok(sid)) = (session_stem(), host::user_sid()) else {
        println!("clud sudo: no clud session; no administrator access is remembered.");
        return 0;
    };
    match ask(&pipe_name(&sid, &stem), &Request::Status) {
        Some(Reply::Status(Some(info))) => println!(
            "clud sudo: administrator access is active for {} ({}), {} left. Revoke with: clud sudo --forget",
            info.scope,
            info.choice,
            sudo_grant::remaining_label(info.remaining_secs)
        ),
        _ => println!("clud sudo: no administrator access is active for this session."),
    }
    0
}

fn forget(all: bool) -> i32 {
    let Ok(sid) = host::user_sid() else {
        println!("clud sudo: nothing is remembered.");
        return 0;
    };
    let stems: Vec<String> = if all {
        records::socket_dir()
            .ok()
            .and_then(|dir| std::fs::read_dir(dir).ok())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                (path.extension()? == "json")
                    .then(|| path.file_stem()?.to_str().map(str::to_owned))
                    .flatten()
            })
            .collect()
    } else {
        let Some(stem) = session_stem() else {
            println!("clud sudo: no clud session; nothing is remembered.");
            return 0;
        };
        vec![stem]
    };
    let mut forgotten = 0;
    for stem in &stems {
        if matches!(
            ask(&pipe_name(&sid, stem), &Request::Forget),
            Some(Reply::Forgotten)
        ) {
            forgotten += 1;
        } else if let Ok(dir) = records::socket_dir() {
            // A broker that died left its record; nothing is elevated.
            let _ = std::fs::remove_file(dir.join(format!("{stem}.json")));
        }
    }
    match (forgotten, all) {
        (0, false) => println!("clud sudo: nothing is remembered for this session."),
        (0, true) => println!("clud sudo: nothing is remembered for any session."),
        (_, false) => println!("clud sudo: forgot this session's administrator access."),
        (count, true) => println!("clud sudo: forgot administrator access for {count} session(s)."),
    }
    0
}

/// The elevated broker's state.
struct Broker {
    spec: BrokerSpec,
    image: Option<PathBuf>,
    clock: Clock,
    /// The approved grant length; `None` is just this once.
    length: Option<Duration>,
    facts: Facts,
    info: Option<GrantInfo>,
    last_notice: Option<Instant>,
}

/// What serving one connection did.
enum Served {
    Ran,
    Forget,
    Other,
}

/// Whether the elevated broker runs under a different account SID than the
/// requesting caller (over-the-shoulder UAC or Windows Administrator
/// Protection shadow admin). Fails closed (`true`) when the broker cannot
/// verify its own SID (#3307).
pub(crate) fn is_cross_account_elevation(broker_sid: Option<&str>, client_sid: &str) -> bool {
    match broker_sid {
        Some(own) if !own.is_empty() => !own.eq_ignore_ascii_case(client_sid),
        _ => true,
    }
}

/// Build the broker's effective policy and record path after checking whether
/// elevation crossed an account boundary (#3307).
fn broker_policy(
    spec: &BrokerSpec,
    base_facts: Facts,
    cross_account: bool,
) -> (Facts, Option<Duration>, Option<PathBuf>) {
    let facts = Facts {
        session: spec.session.is_some(),
        over_the_shoulder: base_facts.over_the_shoulder || cross_account,
        ..base_facts
    };
    let choice = Choice::from_id(Some(&spec.grant));
    let length = facts.grant_length(choice);
    let record = if cross_account {
        None
    } else {
        spec.record.clone()
    };
    (facts, length, record)
}

/// `clud sudo --internal-broker SPEC`: the elevated side.
fn broker(spec: &BrokerSpec) -> i32 {
    let Ok(listener) = host::listen(&spec.pipe, &spec.client_sid) else {
        return 1;
    };
    // The broker reads the policy file itself: the caller's word is not enough.
    let cross_account =
        is_cross_account_elevation(host::user_sid().ok().as_deref(), &spec.client_sid);
    let (facts, length, effective_record) = broker_policy(
        spec,
        sudo_cache::facts(spec.session.is_some()),
        cross_account,
    );
    let mut effective_spec = spec.clone();
    effective_spec.record = effective_record.clone();
    let mut broker = Broker {
        spec: effective_spec,
        image: std::env::current_exe().ok(),
        clock: Clock::new(records::suspend_aware_now()),
        length,
        facts,
        info: None,
        last_notice: None,
    };
    let end = broker.serve_until_end(&listener);
    if let Some(record) = &effective_record {
        let _ = std::fs::remove_file(record);
    }
    if broker.info.is_some() && end != End::NoGrant {
        super::lokr::notify_user(
            "clud: administrator access ended",
            &format!("Administrator access ended because {}.", end.text()),
        );
    }
    0
}

impl Broker {
    fn session_alive(&self) -> bool {
        self.spec
            .session
            .is_none_or(crate::platform::session_registry::os_probe_is_alive)
    }

    fn serve_until_end(&mut self, listener: &host::Listener) -> End {
        loop {
            if !self.session_alive() {
                return End::SessionExited;
            }
            let now = records::suspend_aware_now();
            let wait = match self.clock.next(now) {
                Next::Expire if self.info.is_some() => return End::Deadline,
                Next::Expire => return End::NoGrant,
                // A broker holds no ticket to refresh.
                Next::Refresh => SESSION_POLL,
                Next::Wait(wait) => wait,
            };
            let Ok(Some(stream)) = host::accept(listener, wait) else {
                continue;
            };
            if !self.trusted_peer(&stream) {
                continue;
            }
            match self.serve(stream) {
                Served::Forget => return End::Forgotten,
                Served::Ran if self.info.is_none() => return End::NoGrant,
                Served::Ran | Served::Other => {}
            }
        }
    }

    /// The client must be this clud image, running under the session that
    /// asked (spec 6.2, 6.3). Same-user processes can still reach it; this
    /// raises the cost, it is not a boundary.
    fn trusted_peer(&self, stream: &std::fs::File) -> bool {
        let Some(pid) = host::client_pid(stream) else {
            return false;
        };
        let image_ok = match (&self.image, host::process_image(pid)) {
            (Some(own), Some(peer)) => same_image(own, &peer),
            _ => false,
        };
        let tree_ok = self
            .spec
            .session
            .is_none_or(|session| host::is_descendant(pid, session));
        image_ok && tree_ok
    }

    fn serve<S: Read + Write>(&mut self, mut stream: S) -> Served {
        let Ok((FRAME_JSON, json)) = read_frame(&mut stream) else {
            return Served::Other;
        };
        let Ok(request) = serde_json::from_slice::<Request>(&json) else {
            return Served::Other;
        };
        match request {
            Request::Forget => {
                let _ = write_json(&mut stream, &Reply::Forgotten);
                Served::Forget
            }
            Request::Status => {
                let _ = write_json(&mut stream, &Reply::Status(self.status()));
                Served::Other
            }
            Request::Run {
                command, cwd, env, ..
            } => {
                if command_words(&command).is_err() {
                    let _ = write_json(
                        &mut stream,
                        &Reply::Done {
                            code: 2,
                            message: Some("clud sudo: missing command".into()),
                        },
                    );
                    return Served::Other;
                }
                self.clock.served();
                if self.info.is_none() {
                    if let Some(length) = self.length {
                        self.start_grant(length);
                    }
                }
                self.notice(&command);
                let code = run_relayed(&command, cwd, env, &mut stream);
                let _ = write_json(
                    &mut stream,
                    &Reply::Done {
                        code,
                        message: None,
                    },
                );
                Served::Ran
            }
        }
    }

    fn status(&self) -> Option<GrantInfo> {
        let deadline = self.clock.deadline()?;
        let mut info = self.info.clone()?;
        info.remaining_secs = deadline
            .saturating_sub(records::suspend_aware_now())
            .as_secs();
        Some(info)
    }

    fn start_grant(&mut self, length: Duration) {
        self.clock
            .grant(records::suspend_aware_now(), length, false);
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let info = GrantInfo {
            grant_id: self
                .spec
                .pipe
                .rsplit('-')
                .next()
                .unwrap_or_default()
                .to_owned(),
            choice: Choice::from_id(Some(&self.spec.grant)).label().to_owned(),
            scope: self.facts.scope().to_owned(),
            started_unix: started,
            deadline_unix: started + length.as_secs(),
            remaining_secs: length.as_secs(),
        };
        if let (Some(record), Ok(text)) = (&self.spec.record, serde_json::to_vec_pretty(&info)) {
            let _ = records::write_private(record, &text);
        }
        super::lokr::notify_user(
            "clud: administrator access granted",
            &format!(
                "Until {}, {} can run any command as administrator without asking again. Revoke with: clud sudo --forget",
                sudo_grant::until_label(length),
                info.scope
            ),
        );
        self.info = Some(info);
    }

    /// Every command goes to the Application event log; during a grant the
    /// user also gets at most one notification a minute.
    fn notice(&mut self, command: &[String]) {
        let shown = display_command(command);
        if !super::test_mode() {
            host::log_event(&format!("clud sudo ran as administrator: {shown}"));
        }
        if self.info.is_none()
            || std::env::var(sudo_grant::NOTIFY_COMMANDS_ENV).is_ok_and(|value| value.trim() == "0")
            || self
                .last_notice
                .is_some_and(|at| at.elapsed() < COMMAND_NOTICE_GAP)
        {
            return;
        }
        self.last_notice = Some(Instant::now());
        super::lokr::notify_user("clud ran a command as administrator", &shown);
    }
}

/// Run `command` elevated in the caller's directory and environment,
/// relaying its output; its exit code.
fn run_relayed(
    command: &[String],
    cwd: Option<PathBuf>,
    env: Vec<(String, String)>,
    stream: &mut impl Write,
) -> i32 {
    let Ok(words) = command_words(command) else {
        return 2;
    };
    let argv = resolve(words, cwd.as_deref(), Some(&env));
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(argv),
        cwd,
        env: Some(env),
        capture: true,
        stderr_mode: StderrMode::Pipe,
        stdin_mode: StdinMode::Null,
        create_process_group: false,
        creationflags: None,
        nice: None,
        address_space_limit_bytes: None,
    });
    if let Err(error) = process.start() {
        let line = format!("clud sudo: could not start {}: {error}\n", words[0]);
        let _ = write_frame(stream, FRAME_ERR, line.as_bytes());
        return 1;
    }
    loop {
        match process.read_combined(None) {
            ReadStatus::Line(event) => {
                let mut line = event.line;
                line.push(b'\n');
                let kind = match event.stream {
                    StreamKind::Stdout => FRAME_OUT,
                    StreamKind::Stderr => FRAME_ERR,
                };
                // If the caller went away, the command still finishes.
                let _ = write_frame(stream, kind, &line);
            }
            ReadStatus::Eof => break,
            ReadStatus::Timeout => {}
        }
    }
    crate::subprocess::wait_for_subprocess_exit(&process, Duration::from_millis(250)).unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn broker_spec_survives_one_argv_word() {
        let spec = BrokerSpec {
            pipe: "clud-sudo-aa-bb".into(),
            grant: "8h".into(),
            client_sid: "S-1-5-21-1-2-3-1001".into(),
            session: Some(4242),
            record: Some(PathBuf::from(
                r"C:\Users\a b\AppData\Local\clud\sudo\bb.json",
            )),
        };
        let word = spec.encode();
        assert!(word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_eq!(BrokerSpec::decode(&word), Some(spec));
        assert_eq!(BrokerSpec::decode("not base64!"), None);
    }

    #[test]
    fn pipe_names_are_per_user_and_per_session() {
        let a = pipe_name("S-1-5-21-1-1001", "0011");
        assert_eq!(a, pipe_name("S-1-5-21-1-1001", "0011"));
        assert_ne!(a, pipe_name("S-1-5-21-1-1002", "0011"));
        assert_ne!(a, pipe_name("S-1-5-21-1-1001", "0012"));
        assert!(a.starts_with("clud-sudo-") && a.ends_with("-0011"));
        assert!(!a.contains(['\\', '/']));
    }

    #[test]
    fn commands_drop_a_leading_separator_and_refuse_sudo_options() {
        assert_eq!(
            command_words(&words(&["--", "whoami"])).unwrap(),
            ["whoami"]
        );
        assert_eq!(
            command_words(&words(&["net", "session"])).unwrap(),
            ["net", "session"]
        );
        assert!(command_words(&words(&["-u", "bob", "whoami"])).is_err());
        assert!(command_words(&words(&["--"])).is_err());
        assert!(command_words(&[]).is_err());
    }

    #[test]
    fn display_quotes_words_windows_would_split() {
        assert_eq!(
            display_command(&words(&["reg", "add", r"HKLM\A B", "/v", "x\"y"])),
            r#"reg add "HKLM\A B" /v "x\"y""#
        );
    }

    #[test]
    fn relay_copies_output_and_returns_the_exit_code() {
        let mut wire = Vec::new();
        write_frame(&mut wire, FRAME_OUT, b"RAN\n").unwrap();
        write_frame(&mut wire, FRAME_ERR, b"warn\n").unwrap();
        write_json(
            &mut wire,
            &Reply::Done {
                code: 7,
                message: Some("note".into()),
            },
        )
        .unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(relay(&mut wire.as_slice(), &mut out, &mut err), 7);
        assert_eq!(out, b"RAN\n");
        assert_eq!(String::from_utf8(err).unwrap(), "warn\nnote\n");
    }

    #[test]
    fn a_broker_that_vanishes_mid_command_is_an_error_not_success() {
        let mut wire = Vec::new();
        write_frame(&mut wire, FRAME_OUT, b"partial\n").unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(relay(&mut wire.as_slice(), &mut out, &mut err), 1);
        assert!(String::from_utf8(err)
            .unwrap()
            .contains("without reporting"));
        assert!(read_frame(&mut [b'X', 0, 0, 0, 0].as_slice()).is_err());
    }

    /// A duplex in-memory stream: reads a script, records writes.
    struct Duplex {
        input: io::Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl Read for Duplex {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.input.read(buf)
        }
    }

    impl Write for Duplex {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn broker_for(grant: &str) -> Broker {
        let facts = Facts {
            session: true,
            ..Facts::default()
        };
        Broker {
            spec: BrokerSpec {
                pipe: "clud-sudo-aa-bb".into(),
                grant: grant.into(),
                client_sid: "S-1-5-21-1".into(),
                session: None,
                record: None,
            },
            image: None,
            clock: Clock::new(records::suspend_aware_now()),
            length: facts.grant_length(Choice::from_id(Some(grant))),
            facts,
            info: None,
            last_notice: None,
        }
    }

    fn request(value: &Request) -> Duplex {
        let mut input = Vec::new();
        write_json(&mut input, value).unwrap();
        Duplex {
            input: io::Cursor::new(input),
            output: Vec::new(),
        }
    }

    fn echo(text: &str) -> Vec<String> {
        if crate::platform::host::WINDOWS {
            words(&["cmd", "/d", "/c", &format!("echo {text}")])
        } else {
            words(&["sh", "-c", &format!("echo {text}; exit 3")])
        }
    }

    #[test]
    fn once_runs_one_command_and_keeps_nothing() {
        let mut broker = broker_for("once");
        let mut stream = request(&Request::Run {
            command: echo("BROKER-RAN"),
            reason: None,
            cwd: None,
            env: std::env::vars().collect(),
        });
        assert!(matches!(broker.serve(&mut stream), Served::Ran));
        assert!(broker.info.is_none(), "just this once leaves no grant");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = relay(&mut stream.output.as_slice(), &mut out, &mut err);
        assert!(String::from_utf8_lossy(&out).contains("BROKER-RAN"));
        if !crate::platform::host::WINDOWS {
            assert_eq!(code, 3, "the command's exit code comes back");
        }
        assert_eq!(
            broker.clock.next(records::suspend_aware_now()),
            Next::Expire
        );
    }

    #[test]
    fn a_grant_starts_with_the_first_command_and_answers_status_and_forget() {
        let mut broker = broker_for("session");
        assert_eq!(broker.length, Some(sudo_grant::SESSION_CAP));
        let mut stream = request(&Request::Run {
            command: echo("x"),
            reason: None,
            cwd: None,
            env: std::env::vars().collect(),
        });
        assert!(matches!(broker.serve(&mut stream), Served::Ran));
        let info = broker.status().expect("a grant is active");
        assert_eq!(info.choice, "This session");
        assert!(info.remaining_secs > sudo_grant::SESSION_CAP.as_secs() - 100);
        let mut stream = request(&Request::Status);
        assert!(matches!(broker.serve(&mut stream), Served::Other));
        let mut stream = request(&Request::Forget);
        assert!(matches!(broker.serve(&mut stream), Served::Forget));
    }

    #[test]
    fn a_policy_cap_turns_a_long_grant_into_once() {
        let facts = Facts {
            session: true,
            policy: sudo_grant::Policy {
                max_remember: Some(Choice::Once),
                ..sudo_grant::Policy::default()
            },
            ..Facts::default()
        };
        assert_eq!(facts.grant_length(Choice::Day), None);
    }

    #[test]
    fn cross_account_elevation_forces_once_and_skips_record_write() {
        assert!(!is_cross_account_elevation(
            Some("S-1-5-21-1-2-3-1001"),
            "S-1-5-21-1-2-3-1001"
        ));
        assert!(!is_cross_account_elevation(
            Some("s-1-5-21-1-2-3-1001"),
            "S-1-5-21-1-2-3-1001"
        ));
        assert!(is_cross_account_elevation(
            Some("S-1-5-21-1-2-3-500"),
            "S-1-5-21-1-2-3-1001"
        ));
        assert!(is_cross_account_elevation(None, "S-1-5-21-1-2-3-1001"));

        let record_dir =
            std::env::temp_dir().join(format!("clud-sudo-ots-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&record_dir);
        let record_path = record_dir.join("cross-account.json");
        let _ = std::fs::remove_file(&record_path);
        let spec = BrokerSpec {
            pipe: "clud-sudo-aa-bb".into(),
            grant: "8h".into(),
            client_sid: "S-1-5-21-1-2-3-1001".into(),
            session: Some(4242),
            record: Some(record_path.clone()),
        };
        let (facts, length, effective_record) = broker_policy(
            &spec,
            Facts {
                session: true,
                ..Facts::default()
            },
            true,
        );
        assert_eq!(
            facts.why_disabled(Choice::Session),
            Some(sudo_grant::WHY_OVER_THE_SHOULDER)
        );
        assert_eq!(facts.why_disabled(Choice::Once), None);
        assert_eq!(length, None);
        assert_eq!(effective_record, None);

        let mut effective_spec = spec;
        effective_spec.record = effective_record;
        let mut broker = Broker {
            spec: effective_spec,
            image: None,
            clock: Clock::new(records::suspend_aware_now()),
            length,
            facts,
            info: None,
            last_notice: None,
        };
        let mut stream = request(&Request::Run {
            command: echo("OTS-ONCE"),
            reason: None,
            cwd: None,
            env: std::env::vars().collect(),
        });
        assert!(matches!(broker.serve(&mut stream), Served::Ran));
        assert!(
            broker.info.is_none(),
            "cross-account broker must downgrade to Just this once"
        );
        assert!(
            !record_path.exists(),
            "cross-account broker must not write caller %LOCALAPPDATA% record"
        );
    }
}
