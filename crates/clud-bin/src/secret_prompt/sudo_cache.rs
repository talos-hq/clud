//! Session sudo cache (#3108): one prompt covers a clud session's follow-up
//! `clud sudo` calls for a bounded window.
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
//! The leader refreshes the ticket every [`KEEPALIVE`], drops it (`sudo -k`)
//! and exits after [`remember_window`] without a request, at [`CAP`] in any
//! case, or on `clud sudo --forget`. `CLUD_SUDO_REMEMBER_SECS=0` turns the
//! cache off. See DD-244 for the threat model.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::sudo::{self, SudoOptions};
use crate::platform::sudo_cache as host;

/// Default window after the last request.
pub(crate) const DEFAULT_WINDOW: Duration = Duration::from_secs(5 * 60);
/// No window outlives remote connect's cap.
pub(crate) const CAP: Duration = crate::remote_connect::leader::CAP;
/// Below every packaged `timestamp_timeout` (5 or 15 minutes).
const KEEPALIVE: Duration = crate::remote_connect::leader::KEEPALIVE;
/// Seconds; `0` disables the cache.
pub(crate) const WINDOW_ENV: &str = "CLUD_SUDO_REMEMBER_SECS";
/// How long a new leader may take to listen.
const START_DEADLINE: Duration = Duration::from_secs(5);

/// The cache window from `value` (the [`WINDOW_ENV`] text), `None` when off.
pub(crate) fn window_from(value: Option<&str>) -> Option<Duration> {
    match value.map(str::trim) {
        None | Some("") => Some(DEFAULT_WINDOW),
        Some(text) => match text.parse::<u64>() {
            Ok(0) => None,
            Ok(secs) => Some(Duration::from_secs(secs).min(CAP)),
            Err(_) => Some(DEFAULT_WINDOW),
        },
    }
}

pub(crate) fn remember_window() -> Option<Duration> {
    window_from(std::env::var(WINDOW_ENV).ok().as_deref())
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
    let name = socket_name(std::env::var("CLUD_SESSION_ID").ok().as_deref())?;
    Some(host::socket_dir().ok()?.join(name))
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
}

/// Run `options` through the session's leader. `None` means the cache did
/// not handle the call (off, no session, no leader) and nothing was run.
pub(crate) fn run(options: &SudoOptions) -> Option<i32> {
    if !host::SUPPORTED {
        return None;
    }
    let window = remember_window()?;
    let path = socket_path()?;
    let stream = match host::connect(&path) {
        Ok(stream) => stream,
        Err(_) => start_leader(&path, window)?,
    };
    let request = Request::Run {
        command: options.command.clone(),
        reason: options.reason.clone(),
        cwd: std::env::current_dir().ok(),
        env: std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .collect(),
    };
    match exchange(stream, &request, true)? {
        Reply::Done { code, message } => {
            if let Some(message) = message {
                eprintln!("{message}");
            }
            Some(code)
        }
        Reply::NoPrompt | Reply::Forgotten => None,
    }
}

/// `clud sudo --forget`: end the session's leader, dropping its ticket.
pub(crate) fn forget() -> i32 {
    let Some(path) = socket_path() else {
        println!("clud sudo: no clud session; nothing is remembered.");
        return 0;
    };
    let forgotten = host::connect(&path)
        .ok()
        .and_then(|stream| exchange(stream, &Request::Forget, false))
        .is_some();
    if forgotten {
        println!("clud sudo: forgot this session's sudo authorization.");
    } else {
        println!("clud sudo: nothing is remembered for this session.");
    }
    0
}

fn exchange(mut stream: host::Stream, request: &Request, stdio: bool) -> Option<Reply> {
    if stdio {
        host::send_stdio(&stream).ok()?;
    } else {
        stream.write_all(b"N").ok()?;
    }
    let mut line = serde_json::to_vec(request).ok()?;
    line.push(b'\n');
    stream.write_all(&line).ok()?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).ok()?;
    serde_json::from_str(reply.trim_end()).ok()
}

fn start_leader(path: &Path, window: Duration) -> Option<host::Stream> {
    let exe = std::env::current_exe().ok()?;
    let mut argv = vec![
        exe.to_string_lossy().into_owned(),
        "sudo".to_owned(),
        "--internal-leader".to_owned(),
        path.to_string_lossy().into_owned(),
        "--internal-window".to_owned(),
        window.as_secs().to_string(),
    ];
    if matches!(
        crate::multicall::personality_for(exe.as_os_str()),
        Some(crate::multicall::Personality::Secret)
    ) {
        argv.remove(1);
    }
    host::spawn_leader(&argv).ok()?;
    let deadline = Instant::now() + START_DEADLINE;
    let mut pause = Duration::from_millis(10);
    loop {
        if let Ok(stream) = host::connect(path) {
            return Some(stream);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(200));
    }
}

/// When the leader must next act, given its clock.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Next {
    Wait(Duration),
    Refresh,
    Expire,
}

pub(crate) struct Clock {
    started: Instant,
    last_use: Instant,
    last_refresh: Instant,
    window: Duration,
}

impl Clock {
    pub(crate) fn new(now: Instant, window: Duration) -> Self {
        Self {
            started: now,
            last_use: now,
            last_refresh: now,
            window: window.min(CAP),
        }
    }

    pub(crate) fn used(&mut self, now: Instant) {
        self.last_use = now;
        self.last_refresh = now;
    }

    pub(crate) fn refreshed(&mut self, now: Instant) {
        self.last_refresh = now;
    }

    pub(crate) fn next(&self, now: Instant) -> Next {
        let expiry = (self.last_use + self.window).min(self.started + CAP);
        if now >= expiry {
            return Next::Expire;
        }
        let refresh = self.last_refresh + KEEPALIVE;
        if now >= refresh {
            return Next::Refresh;
        }
        Next::Wait(expiry.min(refresh) - now)
    }
}

/// The hidden `clud sudo --internal-leader <socket>` entry point.
pub(crate) fn lead(path: &Path, window: Duration) -> i32 {
    let Ok(listener) = host::bind(path) else {
        return 1;
    };
    let mut clock = Clock::new(Instant::now(), window);
    loop {
        let wait = match clock.next(Instant::now()) {
            Next::Expire => break,
            Next::Refresh => {
                if !sudo::refresh_ticket() {
                    break;
                }
                clock.refreshed(Instant::now());
                continue;
            }
            Next::Wait(wait) => wait,
        };
        let Ok(Some(stream)) = host::accept(&listener, wait) else {
            continue;
        };
        if !host::same_user(&stream) {
            continue;
        }
        if serve(stream) {
            break;
        }
        clock.used(Instant::now());
    }
    sudo::drop_ticket();
    let _ = std::fs::remove_file(path);
    0
}

/// Serve one connection; `true` when the leader should exit.
fn serve(mut stream: host::Stream) -> bool {
    let fds = host::recv_stdio(&stream).ok();
    let mut line = String::new();
    if BufReader::new(&stream).read_line(&mut line).is_err() {
        return false;
    }
    let Ok(request) = serde_json::from_str::<Request>(line.trim_end()) else {
        return false;
    };
    let (reply, exit) = match request {
        Request::Forget => (Reply::Forgotten, true),
        Request::Run {
            command,
            reason,
            cwd,
            env,
        } => {
            let Some(fds) = fds else {
                return false;
            };
            if sudo::check_command(&command).is_err() {
                return false;
            }
            let options = SudoOptions {
                reason,
                dry_run: false,
                forget: false,
                internal_leader: None,
                internal_window: None,
                command,
            };
            let context = sudo::Context {
                cwd,
                env: Some(env),
            };
            let reply = match host::redirect_stdio(&fds) {
                Ok(guard) => {
                    let outcome = sudo::execute(&options, &context);
                    drop(guard);
                    match outcome {
                        sudo::Exec::Ran(code) => Reply::Done {
                            code,
                            message: None,
                        },
                        sudo::Exec::Refused(code, message)
                        | sudo::Exec::Rejected(code, message) => Reply::Done {
                            code,
                            message: Some(message),
                        },
                        sudo::Exec::NoPrompt(..) => Reply::NoPrompt,
                    }
                }
                Err(_) => Reply::NoPrompt,
            };
            (reply, false)
        }
    };
    if let Ok(mut text) = serde_json::to_vec(&reply) {
        text.push(b'\n');
        let _ = stream.write_all(&text);
    }
    exit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_defaults_caps_and_turns_off() {
        assert_eq!(window_from(None), Some(DEFAULT_WINDOW));
        assert_eq!(window_from(Some("")), Some(DEFAULT_WINDOW));
        assert_eq!(window_from(Some("0")), None);
        assert_eq!(window_from(Some("60")), Some(Duration::from_secs(60)));
        assert_eq!(window_from(Some("999999")), Some(CAP));
        assert_eq!(window_from(Some("soon")), Some(DEFAULT_WINDOW));
    }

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
    }

    #[test]
    fn clock_refreshes_then_expires_after_idle_window_and_cap() {
        let start = Instant::now();
        let window = Duration::from_secs(300);
        let mut clock = Clock::new(start, window);
        assert_eq!(clock.next(start), Next::Wait(KEEPALIVE));
        assert_eq!(clock.next(start + KEEPALIVE), Next::Refresh);
        clock.refreshed(start + KEEPALIVE);
        assert_eq!(clock.next(start + window), Next::Expire);
        // A request restarts the idle window.
        clock.used(start + Duration::from_secs(200));
        assert!(matches!(
            clock.next(start + Duration::from_secs(301)),
            Next::Wait(_) | Next::Refresh
        ));
        // ...but never past the cap.
        let mut busy = Clock::new(start, CAP);
        busy.used(start + CAP - Duration::from_secs(1));
        assert_eq!(busy.next(start + CAP), Next::Expire);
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
        let reply = Reply::Done {
            code: 4,
            message: Some("x".into()),
        };
        let text = serde_json::to_string(&reply).unwrap();
        assert_eq!(serde_json::from_str::<Reply>(&text).unwrap(), reply);
    }
}
