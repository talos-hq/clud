//! Session sudo leader (#3108, durations #3121 section 6.1/6.3): one prompt
//! covers a clud session's follow-up `clud sudo` calls until the deadline
//! the person typing the password chose.
//!
//! sudo keys a ticket on the parent process when there is no terminal, so a
//! ticket only reaches later commands if one long-lived process is the parent
//! of every `sudo`. The first `clud sudo` in a session starts that process
//! (the *leader*, `clud sudo --internal-leader <socket>`), which listens on a
//! `0600` socket in a `0700` per-user directory. Each call hands the leader
//! its stdin, stdout and stderr (descriptor passing), argv, working directory
//! and environment; the leader runs `sudo` with them and answers the exit
//! code. The password is never stored: only sudo's own ticket outlives a call.
//!
//! A grant exists only when the picker said so (This session, 8 hours or 24 hours). It ends
//! at an absolute deadline on a clock that counts suspend, on `clud sudo
//! --forget [--all]`, when the clud session that asked exits, or when sudo
//! refuses a refresh; every end runs `sudo -k`. "Just this once" leaves no
//! grant: the leader drops the ticket and exits after that one command. See
//! DD-244 for the threat model.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::sudo::{self, SudoOptions};
use super::sudo_grant::{self, Facts};
use crate::platform::sudo_cache as host;
use crate::sync::Deadline;

/// Below every packaged `timestamp_timeout` (5 or 15 minutes).
const KEEPALIVE: Duration = crate::remote_connect::leader::KEEPALIVE;
/// How long a new leader may take to listen.
const START_DEADLINE: Duration = Duration::from_secs(5);
const CONNECT_BUDGET: Duration = Duration::from_millis(250);
const CONTROL_BUDGET: Duration = Duration::from_secs(2);
const COMMAND_REPLY_BUDGET: Duration = Duration::from_secs(30 * 60);
/// How long a leader with no grant waits for the request it was started for.
const FIRST_REQUEST: Duration = Duration::from_secs(60);
/// How often a leader checks that its clud session is still alive.
const SESSION_POLL: Duration = Duration::from_secs(5);
/// At most one per-command notification in this interval.
const COMMAND_NOTICE_GAP: Duration = Duration::from_secs(60);

/// The facts this process can see, for a prompt the leader or this process
/// would open.
pub(crate) fn facts(session: bool) -> Facts {
    Facts {
        policy: sudo_grant::load_policy(),
        caps: sudo_grant::load_capabilities(),
        remote: crate::remote_connect::proxy::active(),
        session,
        user_cap: sudo_grant::user_cap_from(
            std::env::var(sudo_grant::REMEMBER_ENV).ok().as_deref(),
        ),
        leader_failed: false,
        over_the_shoulder: false,
    }
}

/// Why the session leader did not take a request. Nothing was run.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Fallback {
    #[error("remembering is off or unsupported here")]
    Off,
    #[error("there is no clud session")]
    NoSession,
    #[error("the socket directory is unusable: {0}")]
    SocketDir(std::io::Error),
    #[error("the session leader did not start: {0}")]
    Start(std::io::Error),
    #[error("the session leader could not open a password window")]
    NoPrompt,
}

impl Fallback {
    /// A session exists and should have been able to keep access.
    pub(crate) fn leader_failed(&self) -> bool {
        matches!(self, Self::SocketDir(_) | Self::Start(_) | Self::NoPrompt)
    }
}

/// A socket file name for `session`, or `None` outside a clud session. A
/// short digest keeps the path under the 104/108-byte `sun_path` limit
/// whatever the session id looks like.
pub(crate) fn socket_name(session: Option<&str>) -> Option<String> {
    use sha2::{Digest, Sha256};
    let session = session?.trim();
    if session.is_empty() {
        return None;
    }
    let digest = Sha256::digest(session.as_bytes());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    Some(format!("{hex}.sock"))
}

fn socket_path() -> Option<PathBuf> {
    let name = socket_name(crate::env::EnvKey::CludSessionId.var().ok().as_deref())?;
    Some(host::socket_dir().ok()?.join(name))
}

/// The grant's metadata file beside its socket. It grants nothing; it is
/// for `--status` and crash cleanup.
fn metadata_path(socket: &Path) -> PathBuf {
    socket.with_extension("json")
}

/// Client -> leader, after the stdio handoff.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum Request {
    Run {
        command: Vec<String>,
        reason: Option<String>,
        cwd: Option<PathBuf>,
        env: Vec<(String, String)>,
    },
    Forget,
    Status,
}

/// What `--status` reports, and what the metadata file holds.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct GrantInfo {
    pub grant_id: String,
    pub choice: String,
    pub scope: String,
    pub started_unix: u64,
    pub deadline_unix: u64,
    pub remaining_secs: u64,
}

/// Leader -> client.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum Reply {
    /// The command ran (or was refused) with this exit code; `message` is
    /// clud's own diagnostic, printed by the client.
    Done {
        code: i32,
        message: Option<String>,
    },
    /// No prompt can open from the leader; the caller should prompt itself.
    NoPrompt,
    Forgotten,
    Status(Option<GrantInfo>),
}

/// Run `options` through the session's leader. An error means the leader did
/// not handle the call and nothing was run.
pub(crate) fn run(options: &SudoOptions) -> Result<i32, Fallback> {
    if !host::SUPPORTED || facts(true).picker_hidden() {
        return Err(Fallback::Off);
    }
    let name = socket_name(crate::env::EnvKey::CludSessionId.var().ok().as_deref())
        .ok_or(Fallback::NoSession)?;
    let path = host::socket_dir().map_err(Fallback::SocketDir)?.join(name);
    let stream = match host::connect(&path, Deadline::after(CONNECT_BUDGET)) {
        Ok(stream) => stream,
        Err(error) if leader_is_missing(&error) => start_leader(&path).map_err(Fallback::Start)?,
        Err(error) => {
            eprintln!("clud sudo: cannot connect to the session leader: {error}");
            return Ok(1);
        }
    };
    let request = Request::Run {
        command: options.command.clone(),
        reason: options.reason.clone(),
        cwd: std::env::current_dir().ok(),
        env: std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .collect(),
    };
    match exchange(stream, &request, true) {
        Ok(Reply::Done { code, message }) => {
            if let Some(message) = message {
                eprintln!("{message}");
            }
            Ok(code)
        }
        Ok(Reply::NoPrompt) => Err(Fallback::NoPrompt),
        Ok(_) => {
            eprintln!("clud sudo: unexpected response from the session leader");
            Ok(1)
        }
        Err(error) => {
            // The leader may have started the command. Falling back here
            // could execute the same command twice.
            eprintln!("clud sudo: session leader command outcome unavailable: {error}");
            Ok(1)
        }
    }
}

/// `clud sudo --forget [--all]`: end this session's grant, or every grant
/// of this user, dropping the tickets.
pub(crate) fn forget(all: bool) -> i32 {
    let sockets: Vec<PathBuf> = if all {
        host::socket_dir()
            .ok()
            .and_then(|dir| std::fs::read_dir(dir).ok())
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "sock"))
            .collect()
    } else {
        let Some(path) = socket_path() else {
            println!("clud sudo: no clud session; nothing is remembered.");
            return 0;
        };
        vec![path]
    };
    let mut forgotten = 0;
    let mut failed = false;
    for path in &sockets {
        match control_exchange(path, &Request::Forget) {
            Ok(Some(Reply::Forgotten)) => forgotten += 1,
            Ok(None) => {
                let _ = std::fs::remove_file(metadata_path(path));
            }
            Ok(Some(_)) => {
                failed = true;
                eprintln!("clud sudo: unexpected response to grant revocation");
            }
            Err(error) => {
                failed = true;
                eprintln!("clud sudo: grant revocation could not be confirmed: {error}");
            }
        }
    }
    if failed {
        return 1;
    }
    match (forgotten, all) {
        (0, false) => println!("clud sudo: nothing is remembered for this session."),
        (0, true) => println!("clud sudo: nothing is remembered for any session."),
        (_, false) => println!("clud sudo: forgot this session's administrator access."),
        (count, true) => println!("clud sudo: forgot administrator access for {count} session(s)."),
    }
    0
}

/// `clud sudo --status`.
pub(crate) fn status() -> i32 {
    let Some(path) = socket_path() else {
        println!("clud sudo: no clud session; no administrator access is remembered.");
        return 0;
    };
    match control_exchange(&path, &Request::Status) {
        Ok(Some(Reply::Status(Some(info)))) => {
            println!(
                "clud sudo: administrator access is active for {} ({}), {} left. Revoke with: clud sudo --forget",
                info.scope,
                info.choice,
                sudo_grant::remaining_label(info.remaining_secs)
            );
        }
        Ok(None | Some(Reply::Status(None))) => {
            if std::fs::remove_file(metadata_path(&path)).is_ok() {
                println!("clud sudo: no administrator access is active (removed a stale record from a leader that exited).");
            } else {
                println!("clud sudo: no administrator access is active for this session.");
            }
        }
        Ok(Some(_)) => {
            eprintln!("clud sudo: unexpected response to grant status query");
            return 1;
        }
        Err(error) => {
            eprintln!("clud sudo: grant status is unavailable: {error}");
            return 1;
        }
    }
    0
}

fn leader_is_missing(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    )
}

fn control_exchange(path: &Path, request: &Request) -> std::io::Result<Option<Reply>> {
    match host::connect(path, Deadline::after(CONNECT_BUDGET)) {
        Ok(stream) => exchange(stream, request, false).map(Some),
        Err(error) if leader_is_missing(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn exchange(mut stream: host::Stream, request: &Request, stdio: bool) -> std::io::Result<Reply> {
    stream.set_write_deadline(Deadline::after(CONTROL_BUDGET));
    if stdio {
        host::send_stdio(&stream)?;
    } else {
        stream.write_all(b"N")?;
    }
    let mut line = serde_json::to_vec(request)?;
    line.push(b'\n');
    stream.write_all(&line)?;
    let budget = if stdio {
        COMMAND_REPLY_BUDGET
    } else {
        CONTROL_BUDGET
    };
    stream.set_read_deadline(Deadline::after(budget));
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply)?;
    Ok(serde_json::from_str(reply.trim_end())?)
}

fn start_leader(path: &Path) -> std::io::Result<host::Stream> {
    let exe = std::env::current_exe()?;
    let mut argv = vec![
        exe.to_string_lossy().into_owned(),
        "sudo".to_owned(),
        "--internal-leader".to_owned(),
        path.to_string_lossy().into_owned(),
    ];
    if matches!(
        crate::multicall::personality_for(exe.as_os_str()),
        Some(crate::multicall::Personality::Secret)
    ) {
        argv.remove(1);
    }
    host::spawn_leader(&argv)?;
    let deadline = Instant::now() + START_DEADLINE;
    let mut pause = Duration::from_millis(10);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        if let Ok(stream) = host::connect(path, Deadline::after(remaining.min(CONNECT_BUDGET))) {
            return Ok(stream);
        }
        std::thread::sleep(pause.min(deadline.saturating_duration_since(Instant::now())));
        pause = (pause * 2).min(Duration::from_millis(200));
    }
}

/// When the leader must next act. Times are on the suspend-aware clock.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Next {
    Wait(Duration),
    Refresh,
    Expire,
}

/// The leader's clock: an absolute deadline once a grant exists, a short
/// wait for the first request before that.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Clock {
    /// The first request must arrive by then; `None` once one was served.
    first_by: Option<Duration>,
    grant: Option<Duration>,
    last_refresh: Duration,
    refresh: bool,
}

impl Clock {
    pub(crate) fn new(now: Duration) -> Self {
        Self {
            first_by: Some(now + FIRST_REQUEST),
            grant: None,
            last_refresh: now,
            refresh: true,
        }
    }

    /// A grant of `length` approved at `now`. `refresh: false` is the
    /// `sudo-policy` mode: sudo's own timeout ends it.
    pub(crate) fn grant(&mut self, now: Duration, length: Duration, refresh: bool) {
        self.grant = Some(now + length);
        self.last_refresh = now;
        self.refresh = refresh;
    }

    pub(crate) fn served(&mut self) {
        self.first_by = None;
    }

    pub(crate) fn refreshed(&mut self, now: Duration) {
        self.last_refresh = now;
    }

    pub(crate) fn deadline(&self) -> Option<Duration> {
        self.grant
    }

    pub(crate) fn next(&self, now: Duration) -> Next {
        let Some(deadline) = self.grant else {
            return match self.first_by {
                Some(by) if now < by => Next::Wait((by - now).min(SESSION_POLL)),
                _ => Next::Expire,
            };
        };
        if now >= deadline {
            return Next::Expire;
        }
        let refresh_at = self.last_refresh + KEEPALIVE;
        if self.refresh && now >= refresh_at {
            return Next::Refresh;
        }
        let mut wake = deadline;
        if self.refresh {
            wake = wake.min(refresh_at);
        }
        Next::Wait((wake - now).min(SESSION_POLL))
    }
}

/// Why a grant ended, for the notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    Deadline,
    Forgotten,
    SessionExited,
    RefreshRefused,
    NoGrant,
}

impl End {
    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::Deadline => "the time chosen ran out",
            Self::Forgotten => "it was revoked with clud sudo --forget",
            Self::SessionExited => "the clud session that asked for it ended",
            Self::RefreshRefused => "sudo no longer accepts the ticket",
            Self::NoGrant => "",
        }
    }
}

/// The clud session process a request came from (`RUNNING_PROCESS_ORIGINATOR
/// = CLUD:<pid>`), which the leader watches.
pub(crate) fn session_pid(env: &[(String, String)]) -> Option<u32> {
    env.iter()
        .find(|(key, _)| key == running_process::ORIGINATOR_ENV_VAR)
        .and_then(|(_, value)| value.strip_prefix("CLUD:"))
        .and_then(|pid| pid.trim().parse().ok())
        .filter(|pid| *pid > 0)
}

/// A grant id: unique enough to tell grants apart in `--status`; it
/// authorizes nothing.
fn grant_id(started: u64) -> String {
    use sha2::{Digest, Sha256};
    let seed = format!("{}:{started}:{:?}", std::process::id(), Instant::now());
    let digest = Sha256::digest(seed.as_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// The leader's state across requests.
struct Leader {
    path: PathBuf,
    clock: Clock,
    session: Option<u32>,
    info: Option<GrantInfo>,
    last_notice: Option<Instant>,
}

impl Leader {
    fn status(&self, now: Duration) -> Option<GrantInfo> {
        let deadline = self.clock.deadline()?;
        let mut info = self.info.clone()?;
        info.remaining_secs = deadline.saturating_sub(now).as_secs();
        Some(info)
    }

    fn start_grant(&mut self, grant: sudo::Granted, now: Duration) {
        let refresh = !grant.facts.policy.sudo_policy_only;
        self.clock.grant(now, grant.length, refresh);
        let started = unix_now();
        let info = GrantInfo {
            grant_id: grant_id(started),
            choice: grant.choice.label().to_owned(),
            scope: grant.facts.scope().to_owned(),
            started_unix: started,
            deadline_unix: started + grant.length.as_secs(),
            remaining_secs: grant.length.as_secs(),
        };
        if let Ok(text) = serde_json::to_vec_pretty(&info) {
            let _ = host::write_private(&metadata_path(&self.path), &text);
        }
        super::lokr::notify_user(
            "clud: administrator access granted",
            &format!(
                "Until {}, {} can run any command as administrator without asking again. Revoke with: clud sudo --forget",
                sudo_grant::until_label(grant.length),
                info.scope
            ),
        );
        self.info = Some(info);
    }

    /// One notification per privileged command during a grant, at most one
    /// a minute, unless turned off.
    fn notice_command(&mut self, command: &[String]) {
        if self.info.is_none()
            || crate::env::EnvKey::CludSudoNotifyCommands.is_disabled()
            || self
                .last_notice
                .is_some_and(|at| at.elapsed() < COMMAND_NOTICE_GAP)
        {
            return;
        }
        self.last_notice = Some(Instant::now());
        super::lokr::notify_user(
            "clud ran a command as administrator",
            &kernal_api::arguments::join_posix(command),
        );
    }

    fn session_alive(&self) -> bool {
        self.session
            .is_none_or(crate::platform::session_registry::os_probe_is_alive)
    }

    /// Drop the ticket (when requested), unlink the socket and metadata files,
    /// and close the listener exactly once. Called before replying to a
    /// terminal request so the next `clud sudo` never connects to an exiting
    /// leader or has its new socket unlinked by the old one.
    fn teardown_listener(&self, listener: &mut Option<host::Listener>, drop_ticket: bool) {
        if listener.is_none() {
            return;
        }
        if drop_ticket {
            sudo::drop_ticket();
        }
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(metadata_path(&self.path));
        let _ = listener.take();
    }

    /// Wait for and serve requests until the leader should exit.
    fn serve_until_end(&mut self, listener: &mut Option<host::Listener>) -> End {
        loop {
            let now = host::suspend_aware_now();
            if !self.session_alive() {
                return End::SessionExited;
            }
            let wait = match self.clock.next(now) {
                Next::Expire if self.info.is_some() => return End::Deadline,
                Next::Expire => return End::NoGrant,
                Next::Refresh => {
                    if !sudo::refresh_ticket() {
                        return End::RefreshRefused;
                    }
                    self.clock.refreshed(host::suspend_aware_now());
                    continue;
                }
                Next::Wait(wait) => wait,
            };
            let Some(active) = listener.as_ref() else {
                return End::NoGrant;
            };
            let Ok(Some(stream)) = host::accept(active, wait) else {
                continue;
            };
            if !host::same_user(&stream) {
                continue;
            }
            match self.serve(stream, listener) {
                Served::Forget => return End::Forgotten,
                Served::Ran if self.info.is_none() => return End::NoGrant,
                Served::Ran | Served::Other => {}
            }
        }
    }

    /// Serve one connection.
    fn serve(&mut self, mut stream: host::Stream, listener: &mut Option<host::Listener>) -> Served {
        let fds = host::recv_stdio(&stream).ok();
        let mut line = String::new();
        if BufReader::new(&mut stream).read_line(&mut line).is_err() {
            return Served::Other;
        }
        let Ok(request) = serde_json::from_str::<Request>(line.trim_end()) else {
            return Served::Other;
        };
        let (reply, served) = match request {
            Request::Forget => (Reply::Forgotten, Served::Forget),
            Request::Status => (
                Reply::Status(self.status(host::suspend_aware_now())),
                Served::Other,
            ),
            Request::Run {
                command,
                reason,
                cwd,
                env,
            } => {
                let Some(fds) = fds else {
                    return Served::Other;
                };
                if sudo::check_command(&command).is_err() {
                    return Served::Other;
                }
                if self.session.is_none() {
                    self.session = session_pid(&env);
                }
                self.clock.served();
                (self.run(command, reason, cwd, env, &fds), Served::Ran)
            }
        };
        if matches!(served, Served::Forget) {
            self.teardown_listener(listener, true);
        } else if matches!(served, Served::Ran) && self.info.is_none() {
            // `self.run` already dropped the one-shot ticket; retire the socket
            // before replying so the next command starts a fresh leader.
            self.teardown_listener(listener, false);
        }
        if let Ok(mut text) = serde_json::to_vec(&reply) {
            stream.set_write_deadline(Deadline::after(CONTROL_BUDGET));
            text.push(b'\n');
            let _ = stream.write_all(&text);
        }
        served
    }

    fn run(
        &mut self,
        command: Vec<String>,
        reason: Option<String>,
        cwd: Option<PathBuf>,
        env: Vec<(String, String)>,
        fds: &host::StdioFds,
    ) -> Reply {
        self.notice_command(&command);
        let options = SudoOptions {
            reason,
            command,
            ..SudoOptions::default()
        };
        let context = sudo::Context {
            cwd,
            env: Some(env),
            facts: facts(true),
        };
        let Ok(guard) = host::redirect_stdio(fds) else {
            return Reply::NoPrompt;
        };
        let (outcome, grant) = sudo::execute(&options, &context);
        drop(guard);
        if let Some(grant) = grant {
            self.start_grant(grant, host::suspend_aware_now());
        }
        if self.info.is_none() {
            // Just this once: no ticket outlives the call, even briefly.
            sudo::drop_ticket();
        }
        match outcome {
            sudo::Exec::Ran(code) => Reply::Done {
                code,
                message: None,
            },
            sudo::Exec::Refused(code, message) | sudo::Exec::Rejected(code, message) => {
                Reply::Done {
                    code,
                    message: Some(message),
                }
            }
            sudo::Exec::NoPrompt(..) => Reply::NoPrompt,
        }
    }
}

/// What serving one connection did.
enum Served {
    Ran,
    Forget,
    Other,
}

/// The hidden `clud sudo --internal-leader <socket>` entry point.
pub(crate) fn lead(path: &Path) -> i32 {
    let Ok(listener) = host::bind(path) else {
        return 1;
    };
    let mut listener = Some(listener);
    let mut leader = Leader {
        path: path.to_path_buf(),
        clock: Clock::new(host::suspend_aware_now()),
        session: None,
        info: None,
        last_notice: None,
    };
    let end = leader.serve_until_end(&mut listener);
    leader.teardown_listener(&mut listener, true);
    if leader.info.is_some() && end != End::NoGrant {
        super::lokr::notify_user(
            "clud: administrator access ended",
            &format!("Administrator access ended because {}.", end.text()),
        );
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    #[test]
    fn socket_name_needs_a_session_and_is_short_and_path_free() {
        assert_eq!(socket_name(None), None);
        assert_eq!(socket_name(Some("  ")), None);
        let name = socket_name(Some("../../etc")).unwrap();
        assert!(!name.contains('/'), "{name}");
        assert_eq!(name.len(), "0123456789abcdef.sock".len());
        assert_ne!(socket_name(Some("a")), socket_name(Some("b")));
        assert_eq!(
            socket_name(Some(&"x".repeat(500))).unwrap().len(),
            name.len()
        );
        assert!(metadata_path(Path::new("/r/ab.sock")).ends_with("ab.json"));
    }

    #[test]
    fn without_a_grant_the_leader_only_waits_for_its_first_request() {
        let start = Duration::from_secs(1000);
        let mut clock = Clock::new(start);
        assert!(matches!(clock.next(start), Next::Wait(wait) if wait <= SESSION_POLL));
        assert_eq!(clock.next(start + FIRST_REQUEST), Next::Expire);
        // Once a "just this once" request is served there is nothing to keep.
        clock.served();
        assert_eq!(clock.next(start + Duration::from_secs(1)), Next::Expire);
    }

    #[test]
    fn a_grant_refreshes_then_ends_at_its_absolute_deadline() {
        let start = Duration::from_secs(1000);
        let mut clock = Clock::new(start);
        clock.served();
        clock.grant(start, HOUR, true);
        assert_eq!(clock.deadline(), Some(start + HOUR));
        assert!(matches!(clock.next(start), Next::Wait(_)));
        assert_eq!(clock.next(start + KEEPALIVE), Next::Refresh);
        clock.refreshed(start + KEEPALIVE);
        // Use does not extend it: the deadline counts from approval.
        assert!(matches!(
            clock.next(start + HOUR - Duration::from_secs(1)),
            Next::Refresh | Next::Wait(_)
        ));
        assert_eq!(clock.next(start + HOUR), Next::Expire);
        // A machine that slept past the deadline wakes with the grant gone.
        assert_eq!(clock.next(start + 3 * HOUR), Next::Expire);
    }

    #[test]
    fn sudo_policy_mode_never_refreshes() {
        let start = Duration::from_secs(5);
        let mut clock = Clock::new(start);
        clock.grant(start, HOUR, false);
        assert!(matches!(clock.next(start + KEEPALIVE * 3), Next::Wait(_)));
        assert_eq!(clock.next(start + HOUR), Next::Expire);
    }

    #[test]
    fn the_watched_session_comes_from_the_originator_marker() {
        let env = |value: &str| {
            vec![(
                running_process::ORIGINATOR_ENV_VAR.to_owned(),
                value.to_owned(),
            )]
        };
        assert_eq!(session_pid(&env("CLUD:4242")), Some(4242));
        assert_eq!(session_pid(&env("OTHER:1")), None);
        assert_eq!(session_pid(&env("CLUD:0")), None);
        assert_eq!(session_pid(&[]), None);
    }

    #[test]
    fn protocol_round_trips() {
        let request = Request::Run {
            command: vec!["id".into()],
            reason: None,
            cwd: Some(PathBuf::from("/tmp")),
            env: vec![("A".into(), "b".into())],
        };
        let text = serde_json::to_string(&request).unwrap();
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), request);
        let status = Reply::Status(Some(GrantInfo {
            grant_id: "ab".into(),
            choice: "This session".into(),
            scope: "this clud session".into(),
            started_unix: 1,
            deadline_unix: 3601,
            remaining_secs: 3600,
        }));
        let text = serde_json::to_string(&status).unwrap();
        assert_eq!(serde_json::from_str::<Reply>(&text).unwrap(), status);
    }
}
