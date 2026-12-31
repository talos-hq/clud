//! `clud sudo -- <command>`: the one way an agent obtains a sudo password.
//!
//! An agent's shell tool runs each call in a new session with no controlling
//! terminal, so sudo keys any ticket on the *parent process* (sudoers
//! `timestamp_type=tty` falls back to `ppid` without a tty). A ticket made in
//! one tool call is therefore never visible to the next one, and a ticket made
//! by a helper process is never visible to its caller. This process is the
//! parent of every sudo it runs, which is what makes one prompt cover the
//! command. See `docs/architecture/secret-catalog.md#sudo`.
//!
//! The password goes from lokr's masked prompt to sudo's stdin pipe only. It
//! is never in argv, the environment, a file, or relayed output: one lokr
//! window per authentication speaks the `--session` protocol over a private
//! socketpair, and a wrong password is retried in that same window (#3121). `-A`/`SUDO_ASKPASS`
//! is not used because sudo-rs rejects `-A`; `-S` works on classic sudo,
//! sudo-rs and macOS sudo alike.

use std::io::Write;
use std::time::{Duration, Instant};

use clap::Parser;
use running_process::{
    CommandSpec, NativeProcess, ProcessConfig, ReadStatus, StderrMode, StdinMode, StreamKind,
};
use zeroize::{Zeroize, Zeroizing};

use super::{Failure, Options, Secret};

/// Prompts per invocation, matching sudo's default `passwd_tries`.
pub(crate) const MAX_ATTEMPTS: u32 = 3;
const SUDO: &str = "sudo";
/// How long sudo may take to answer (PAM delays, lecture); user think time
/// at the prompt is not counted.
const VALIDATE_TIMEOUT: Duration = Duration::from_secs(120);
/// If `sudo -S -v` stays silent this long before asking for a password (e.g.
/// Touch ID `pam_tid` on macOS or `pam_fprintd` on Linux waiting on a
/// biometric sensor), tell the user why the command is waiting (#3307).
const SILENT_WAIT_NOTICE_DELAY: Duration = Duration::from_secs(2);
pub(crate) const WAITING_FOR_SUDO_NOTICE: &str =
    "Waiting for sudo... (approve Touch ID / fingerprint or waiting on PAM)";
/// sudo prints this (`-S -p`) each time it reads a password, on every flavour,
/// followed by `:` and the account it asks for (`%p`, spec 5.3).
const PASSWORD_REQUEST: &str = "clud-sudo-password-request";
/// The `-p` prompt: the marker and sudo's `%p` expansion.
const PASSWORD_PROMPT: &str = "clud-sudo-password-request:%p\n";

/// Run one command as root, acquiring the sudo password through lokr's
/// masked prompt only when sudo needs one.
#[derive(Debug, Clone, Default, Parser)]
pub struct SudoOptions {
    /// Why root is needed; shown in the masked prompt.
    #[arg(long, visible_alias = "message", value_name = "TEXT")]
    pub reason: Option<String>,
    /// Print the prompt text and the sudo invocations without prompting or running.
    #[arg(long)]
    pub dry_run: bool,
    /// End this session's administrator access (`sudo -k`) and exit.
    #[arg(long, conflicts_with_all = ["dry_run", "status"])]
    pub forget: bool,
    /// With `--forget`: end administrator access for every clud session of this user.
    #[arg(long, requires = "forget")]
    pub all: bool,
    /// Show whether administrator access is active for this session, its scope and time left.
    #[arg(long, conflicts_with = "dry_run")]
    pub status: bool,
    /// Internal: serve this session's sudo leader on the given socket.
    #[arg(long, hide = true, value_name = "SOCKET")]
    pub internal_leader: Option<std::path::PathBuf>,
    /// Internal (Windows): run as the elevated broker described by SPEC.
    #[arg(long, hide = true, value_name = "SPEC")]
    pub internal_broker: Option<String>,
    /// The command, optionally preceded by sudo options such as `-u USER`.
    ///
    /// The command's stdin is not the caller's when sudo keeps no ticket
    /// (`timestamp_timeout=0`): sudo then reads the password from it and the
    /// command sees end of input. Pass sudo's own `-T`/`--command-timeout`
    /// before the command to bound how long it may run.
    #[arg(
        required_unless_present_any = ["forget", "status", "internal_leader", "internal_broker"],
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "COMMAND"
    )]
    pub command: Vec<String>,
}

/// Long sudo options that take a value as the next word.
const VALUE_OPTIONS: &[&str] = &[
    "--user",
    "--group",
    "--host",
    "--close-from",
    "--chroot",
    "--directory",
    "--command-timeout",
    "--role",
    "--type",
    "--other-user",
];

/// Short options whose value may follow in the same word (`-upostgres`).
const VALUE_SHORT: &[char] = &['u', 'g', 'h', 'C', 'T', 'R', 'D', 'U', 'r', 't'];

/// Options clud owns (`-S -p '' -v`, `-n`, `-k`) or that never run a command.
const RESERVED_SHORT: &[char] = &['A', 'S', 'p', 'k', 'K', 'v', 'l', 'e', 'V'];
const RESERVED_LONG: &[&str] = &[
    "--askpass",
    "--stdin",
    "--prompt",
    "--reset-timestamp",
    "--remove-timestamp",
    "--validate",
    "--list",
    "--edit",
    "--version",
];

/// Reject options clud sets itself, and an empty command.
pub(crate) fn check_command(argv: &[String]) -> Result<(), String> {
    let mut index = 0;
    while let Some(word) = argv.get(index) {
        if word == "--" {
            index += 1;
            break;
        }
        if !word.starts_with('-') || word == "-" {
            break;
        }
        let name = word.split('=').next().unwrap_or(word);
        let reserved = if name.starts_with("--") {
            RESERVED_LONG.contains(&name)
        } else {
            // `-ukevin`: the rest of a cluster after a value option is its value.
            word.chars()
                .skip(1)
                .take_while(|flag| !VALUE_SHORT.contains(flag))
                .any(|flag| RESERVED_SHORT.contains(&flag))
        };
        if reserved {
            return Err(format!(
                "`{word}` is managed by clud sudo (it supplies the password through `-S` and never prompts on a terminal); remove it"
            ));
        }
        let shell = matches!(name, "-i" | "-s" | "--login" | "--shell");
        let takes_next = if name.starts_with("--") {
            VALUE_OPTIONS.contains(&name) && !word.contains('=')
        } else {
            word.chars()
                .skip(1)
                .position(|flag| VALUE_SHORT.contains(&flag))
                .is_some_and(|at| at + 2 == word.chars().count())
        };
        index += if takes_next { 2 } else { 1 };
        if shell && argv.get(index).is_none() {
            return Err(
                "an interactive root shell cannot run under an agent; name the command to run"
                    .into(),
            );
        }
    }
    if argv.get(index).is_none() {
        return Err("missing command: use `clud sudo -- <command> [args...]`".into());
    }
    Ok(())
}

fn user_name() -> String {
    ["USER", "LOGNAME"]
        .iter()
        .find_map(|key| std::env::var(key).ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "this user".into())
}

pub(crate) fn host_name() -> String {
    sysinfo::System::host_name().unwrap_or_else(|| "this computer".into())
}

/// Look up `key` in an explicit caller `env` snapshot, falling back to `ambient`.
fn env_value(env: Option<&[(String, String)]>, key: crate::env::EnvKey) -> Option<String> {
    match env {
        Some(entries) => entries
            .iter()
            .rfind(|(k, _)| crate::env::env_key_eq(k, key.name()))
            .map(|(_, v)| v.clone()),
        None => key.var().ok(),
    }
}

fn env_present(env: Option<&[(String, String)]>, key: crate::env::EnvKey) -> bool {
    env_value(env, key).is_some_and(|v| !v.is_empty())
}

fn user_name_for(env: Option<&[(String, String)]>) -> String {
    [crate::env::EnvKey::User, crate::env::EnvKey::Logname]
        .into_iter()
        .find_map(|key| env_value(env, key).filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "this user".into())
}

/// Where the privileged command will run, as the prompt names it. A remote
/// operator reaches this machine through `clud remote connect`, whose agent
/// shell carries the proxy origin; the password is still for *this* machine.
pub(crate) fn origin_label() -> &'static str {
    if crate::remote_connect::proxy::active() {
        "this computer (requested by a remote operator through clud remote)"
    } else {
        "this computer"
    }
}

/// The clud session that asked, when there is one.
pub(crate) fn requester_label() -> Option<String> {
    requester_label_for(None)
}

fn requester_label_for(env: Option<&[(String, String)]>) -> Option<String> {
    env_value(env, crate::env::EnvKey::CludSessionId)
        .filter(|id| !id.trim().is_empty())
        .map(|id| format!("clud session {}", id.trim()))
}

/// The masked prompt for attempt `attempt` (1-based).
///
/// One structured template shared by every elevation prompt (#3107): the
/// account and host, where the request came from, the exact command (always
/// shown; a reason is added, never substituted), the requester and the try.
pub(crate) fn prompt_options(options: &SudoOptions, attempt: u32) -> Options {
    let title = elevation_title(&user_name(), &host_name());
    let mut lines = Vec::new();
    if attempt > 1 {
        lines.push(format!(
            "sudo rejected the previous password (attempt {attempt} of {MAX_ATTEMPTS})."
        ));
    }
    lines.push(format!(
        "Run as root: {}",
        kernal_api::arguments::join_posix(&options.command)
    ));
    if let Some(reason) = options.reason.as_deref().map(str::trim) {
        if !reason.is_empty() {
            lines.push(format!("Reason: {reason}"));
        }
    }
    lines.push(format!("Where: {}", origin_label()));
    if let Some(requester) = requester_label() {
        lines.push(format!("Requested by: {requester}"));
    }
    lines.push(ELEVATION_NOTICE.to_owned());
    Options {
        internal_vault_stdin: false,
        title,
        label: lines.join("\n"),
        hint: None,
        dry_run: false,
        multiline: false,
        pattern: None,
        to_file: None,
        to_keyring: Vec::new(),
        vault: None,
        to_command: Vec::new(),
        elevation: true,
    }
}

/// The one elevation title, shared with the `clud remote connect` prompt.
pub(crate) fn elevation_title(user: &str, host: &str) -> String {
    format!("Administrator (sudo) password for {user} on {host}")
}

/// What the password is and where it goes; shared with remote connect.
pub(crate) const ELEVATION_NOTICE: &str = "Enter YOUR account password for sudo. It goes only to sudo's stdin and is never stored, shown or sent anywhere else.";

enum Probe {
    Ready,
    NeedsPassword,
    Denied(String),
}

/// sudo's own refusal (not a password problem): no prompt can fix it.
pub(crate) fn is_denial(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    [
        "may not run sudo",
        "not in the sudoers",
        "i'm sorry",
        "is not allowed to",
        "not allowed to execute",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// A sudo whose stdout and stderr are captured together, never relayed.
fn captured_sudo(args: &[&str]) -> NativeProcess {
    let mut argv = vec![SUDO.to_string()];
    argv.extend(args.iter().map(|arg| (*arg).to_string()));
    // English diagnostics so a refusal can be recognized; only these probes.
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(key, _)| !matches!(key.as_str(), "LC_ALL" | "LC_MESSAGES" | "LANG" | "LANGUAGE"))
        .collect();
    env.push(("LC_ALL".into(), "C".into()));
    NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(argv),
        cwd: None,
        env: Some(env),
        capture: true,
        stderr_mode: StderrMode::Stdout,
        stdin_mode: StdinMode::Piped,
        create_process_group: false,
        creationflags: None,
        nice: None,
        address_space_limit_bytes: None,
    })
}

/// Run sudo with captured, discarded output and empty stdin.
fn quiet_sudo(args: &[&str]) -> Result<(i32, String), Failure> {
    let process = captured_sudo(args);
    process.start().map_err(|_| Failure::Unavailable)?;
    process.write_stdin(b"").map_err(|_| Failure::Sink)?;
    let deadline = Instant::now() + VALIDATE_TIMEOUT;
    let mut text = String::new();
    loop {
        match process.read_stream(
            StreamKind::Stdout,
            Some(deadline.saturating_duration_since(Instant::now())),
        ) {
            ReadStatus::Line(mut line) => {
                if text.len() < 4096 {
                    text.push_str(&String::from_utf8_lossy(&line));
                    text.push('\n');
                }
                line.zeroize();
            }
            ReadStatus::Eof => break,
            ReadStatus::Timeout => {
                let _ = process.kill();
                return Err(Failure::Stalled);
            }
        }
    }
    let code = process
        .wait(Some(deadline.saturating_duration_since(Instant::now())))
        .map_err(|_| Failure::Stalled)?;
    Ok((code, text))
}

fn probe() -> Result<Probe, Failure> {
    let (code, text) = quiet_sudo(&["-n", "-v"])?;
    Ok(if code == 0 {
        Probe::Ready
    } else if is_denial(&text) {
        Probe::Denied(text.trim().to_owned())
    } else {
        Probe::NeedsPassword
    })
}

fn password_line(secret: &Secret) -> Zeroizing<Vec<u8>> {
    let mut line = Zeroizing::new(Vec::with_capacity(secret.len() + 1));
    line.extend_from_slice(secret.as_bytes());
    line.push(b'\n');
    line
}

/// The outcome of one `sudo -S -v` session.
enum Auth {
    /// sudo accepted; the password, if sudo asked for one, and the grant
    /// that was honoured (`None`: just this once).
    Granted(Option<Secret>, Option<Granted>),
    /// sudo rejected every password the user gave.
    Rejected(u32),
}

/// When `line` is sudo's password request, the account it names: `%p`
/// expanded, or `None` where the sudo flavour left it unexpanded.
pub(crate) fn requested_account(line: &str) -> Option<Option<String>> {
    let at = line.find(PASSWORD_REQUEST)?;
    let rest = &line[at + PASSWORD_REQUEST.len()..];
    Some(
        rest.strip_prefix(':')
            .map(str::trim)
            .filter(|account| !account.is_empty() && *account != "%p")
            .map(str::to_owned),
    )
}

/// The `open` message for this request's window (spec 4.1).
fn open_message(
    options: &SudoOptions,
    account: Option<&str>,
    facts: &super::sudo_grant::Facts,
    env: Option<&[(String, String)]>,
) -> super::session::Open {
    let remote = crate::remote_connect::proxy::active()
        || env_value(env, crate::env::EnvKey::CludRemoteProxyOrigin)
            .is_some_and(|v| !v.trim().is_empty());
    let host = if remote {
        format!(
            "{} (requested by a remote operator through clud remote)",
            host_name()
        )
    } else {
        host_name()
    };
    let timeout = super::lokr::prompt_timeout_for(env);
    super::session::Open {
        kind: "elevation",
        title: Some("Authentication Required".into()),
        command: Some(kernal_api::arguments::join_posix(&options.command)),
        host: Some(host),
        reason: options
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map(str::to_owned),
        account: Some(account.map_or_else(|| user_name_for(env), str::to_owned)),
        requester: requester_label_for(env),
        max_attempts: Some(MAX_ATTEMPTS),
        durations: facts.picker(super::sudo_grant::until_label),
        deadline_secs: Some(super::session::deadline_secs(timeout)),
        ..super::session::Open::default()
    }
}

/// A grant the person approved and sudo can keep: the session leader holds
/// it until `length` from approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Granted {
    pub choice: super::sudo_grant::Choice,
    pub length: Duration,
    pub facts: super::sudo_grant::Facts,
}

/// Masked prompt backend selected for `clud sudo` via `CLUD_SUDO_PROMPT` (#3599).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptBackend {
    Lokr,
    Askpass,
    Invalid,
}

pub(crate) fn prompt_backend_from_env(value: Option<&str>) -> PromptBackend {
    match value.map(str::trim) {
        None | Some("") => PromptBackend::Lokr,
        Some(value) if value.eq_ignore_ascii_case("lokr") => PromptBackend::Lokr,
        Some(value) if value.eq_ignore_ascii_case("askpass") => PromptBackend::Askpass,
        Some(_) => PromptBackend::Invalid,
    }
}

fn prompt_backend_for(env: Option<&[(String, String)]>) -> PromptBackend {
    prompt_backend_from_env(env_value(env, crate::env::EnvKey::CludSudoPrompt).as_deref())
}

/// Where the passwords for one `sudo -S -v` come from, in the fallback
/// order of spec 5.4: one lokr window, then (Linux) the user's
/// `SUDO_ASKPASS` program, then nothing (exit 5). `CLUD_SUDO_PROMPT=askpass`
/// selects `SUDO_ASKPASS` directly on Linux and fails closed when unavailable.
/// Test fixtures keep the single-shot acquisition.
struct Asker<'a> {
    options: &'a SudoOptions,
    facts: super::sudo_grant::Facts,
    env: Option<&'a [(String, String)]>,
    backend: PromptBackend,
    window: Option<super::session::Window>,
    askpass: Option<std::path::PathBuf>,
    using_askpass: bool,
    /// The duration picked with the latest password.
    choice: super::sudo_grant::Choice,
}

impl<'a> Asker<'a> {
    fn new(
        options: &'a SudoOptions,
        facts: super::sudo_grant::Facts,
        env: Option<&'a [(String, String)]>,
    ) -> Self {
        Self::with_backend(
            options,
            facts,
            env,
            prompt_backend_for(env),
            askpass_program_for(env),
        )
    }

    fn with_backend(
        options: &'a SudoOptions,
        facts: super::sudo_grant::Facts,
        env: Option<&'a [(String, String)]>,
        backend: PromptBackend,
        askpass: Option<std::path::PathBuf>,
    ) -> Self {
        Self {
            options,
            facts,
            env,
            backend,
            window: None,
            askpass,
            using_askpass: false,
            choice: super::sudo_grant::Choice::Once,
        }
    }

    /// The password for attempt `attempt` (1-based).
    fn ask(&mut self, attempt: u32, account: Option<&str>) -> Result<Secret, Failure> {
        if self.backend == PromptBackend::Invalid {
            return Err(Failure::Unavailable);
        }
        if self.backend == PromptBackend::Askpass {
            let program = self.askpass.as_deref().ok_or(Failure::Unavailable)?;
            return askpass(program, self.options, account, self.env);
        }
        if super::test_mode() && !env_present(self.env, crate::env::EnvKey::CludTestLokrBinary) {
            return super::acquire_with(&prompt_options(self.options, attempt), super::acquire);
        }
        if self.using_askpass {
            let program = self.askpass.as_deref().ok_or(Failure::Unavailable)?;
            return askpass(program, self.options, account, self.env);
        }
        if let Some(window) = &mut self.window {
            window.send(&super::session::Reply::Rejected {
                attempt,
                attempts_left: MAX_ATTEMPTS.saturating_sub(attempt) + 1,
                message: None,
            })?;
            let answer = window.answer()?;
            self.choice = super::sudo_grant::Choice::from_id(answer.duration_id.as_deref());
            return Ok(answer.secret);
        }
        let alert: Box<dyn FnOnce()> = Box::new(|| {
            super::lokr::alert_user(
                "Authentication Required — clud",
                "Click the clud password window to type your password.",
            );
        });
        let open = open_message(self.options, account, &self.facts, self.env);
        match super::session::Window::open_with_env(open, Some(alert), self.env) {
            Ok(mut window) => {
                let answer = window.answer()?;
                self.choice = super::sudo_grant::Choice::from_id(answer.duration_id.as_deref());
                self.window = Some(window);
                Ok(answer.secret)
            }
            Err(error @ Failure::Unavailable) => {
                let program = self.askpass.as_deref().ok_or(error)?;
                let secret = askpass(program, self.options, account, self.env);
                self.using_askpass = true;
                secret
            }
            Err(error) => Err(error),
        }
    }

    /// Tell the window sudo is checking the password (lokr already shows it
    /// on `submit`; this keeps the state explicit).
    fn verifying(&mut self) {
        if let Some(window) = &mut self.window {
            let _ = window.send(&super::session::Reply::Verifying);
        }
    }

    /// sudo accepted the password: settle the duration (spec 6.1, 6.4) and
    /// close the window. lokr closes at once on `accepted`; waiting for its
    /// `closed` lets it exit cleanly instead of being killed.
    fn accepted(&mut self) -> Option<Granted> {
        let grant = self.settle_grant();
        let reply = match grant {
            None if self.choice != super::sudo_grant::Choice::Once => {
                super::session::Reply::Downgraded {
                    reason: super::sudo_grant::DOWNGRADED.into(),
                }
            }
            _ => super::session::Reply::Accepted,
        };
        self.conclude(&reply);
        grant
    }

    /// Whether the chosen duration can be delivered, learning this host's
    /// sudo behaviour on the way and caching it for the next prompt.
    fn settle_grant(&mut self) -> Option<Granted> {
        let length = self.facts.grant_length(self.choice)?;
        let mut caps = self.facts.caps;
        caps.keeps_ticket = Some(refresh_ticket());
        if caps.keeps_ticket == Some(true) {
            caps.global = Some(ticket_is_global());
        }
        super::sudo_grant::store_capabilities(caps);
        self.facts.caps = caps;
        if caps.keeps_ticket != Some(true) {
            // timestamp_timeout=0: sudo keeps no ticket to hold.
            return None;
        }
        Some(Granted {
            choice: self.choice,
            length,
            facts: self.facts,
        })
    }

    /// Show a final verdict and keep it up until the user closes it.
    fn conclude(&mut self, reply: &super::session::Reply) {
        if let Some(window) = &mut self.window {
            window.conclude(reply);
        }
    }
}

pub(crate) fn resolve_askpass_program(
    raw: Option<std::ffi::OsString>,
    is_linux: bool,
    allow_real_ui: bool,
) -> Option<std::path::PathBuf> {
    if !is_linux || !allow_real_ui {
        return None;
    }
    let raw = raw?;
    if raw.is_empty() {
        return None;
    }
    let path = std::path::PathBuf::from(raw);
    if !path.is_absolute() {
        return None;
    }
    std::fs::metadata(&path)
        .ok()
        .filter(|meta| meta.is_file() && crate::platform::shim_fs::has_exec_bit(meta))
        .map(|_| path)
}

/// `SUDO_ASKPASS`, when set to an executable file (Linux only, spec 5.4).
fn askpass_program_for(env: Option<&[(String, String)]>) -> Option<std::path::PathBuf> {
    // Tests never reach a real desktop dialog through the user's askpass.
    let raw = match env {
        Some(_) => env_value(env, crate::env::EnvKey::SudoAskpass).map(std::ffi::OsString::from),
        None => crate::env::EnvKey::SudoAskpass.get_os(),
    };
    resolve_askpass_program(
        raw,
        crate::platform::host::LINUX,
        !super::real_ui_disabled() && !super::test_mode(),
    )
}

/// Run the user's askpass program and read one line from its stdout into
/// memory. It has no picker, so this is `Just this once` only.
fn askpass(
    program: &std::path::Path,
    options: &SudoOptions,
    account: Option<&str>,
    env: Option<&[(String, String)]>,
) -> Result<Secret, Failure> {
    let prompt = format!(
        "Password for {} to run as root: {}",
        account.map_or_else(|| user_name_for(env), str::to_owned),
        kernal_api::arguments::join_posix(&options.command)
    );
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(vec![program.to_string_lossy().into_owned(), prompt]),
        cwd: None,
        env: env.map(<[(String, String)]>::to_vec),
        capture: true,
        stderr_mode: StderrMode::Pipe,
        stdin_mode: StdinMode::Null,
        create_process_group: true,
        creationflags: None,
        nice: None,
        address_space_limit_bytes: None,
    });
    process.start().map_err(|_| Failure::Unavailable)?;
    let timeout = super::lokr::prompt_timeout_for(env);
    let secret = match process.read_stream(StreamKind::Stdout, Some(timeout)) {
        ReadStatus::Line(mut line) => {
            let text = String::from_utf8(std::mem::take(&mut line))
                .map(Zeroizing::new)
                .map_err(|error| {
                    error.into_bytes().zeroize();
                    Failure::Invalid
                });
            line.zeroize();
            text
        }
        ReadStatus::Eof => Err(Failure::Cancelled),
        ReadStatus::Timeout => {
            let _ = process.kill();
            return Err(Failure::TimedOut);
        }
    };
    match process.wait(Some(timeout)) {
        Ok(0) => secret,
        Ok(_) => Err(Failure::Cancelled),
        Err(_) => {
            let _ = process.kill();
            Err(Failure::TimedOut)
        }
    }
}

/// Read the next line from `sudo -S -v`, notifying once via `on_silent_wait`
/// if sudo stays silent past `wait_delay` before its first password prompt
/// (e.g. `pam_tid` Touch ID or `pam_fprintd` biometric wait; #3307).
fn read_sudo_prompt_line(
    process: &NativeProcess,
    attempts: u32,
    notified_waiting: &mut bool,
    wait_delay: Duration,
    total_timeout: Duration,
    on_silent_wait: &mut dyn FnMut(),
) -> ReadStatus<Vec<u8>> {
    let deadline = Instant::now() + total_timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return ReadStatus::Timeout;
        }
        let silent_probe = attempts == 0 && !*notified_waiting && wait_delay < remaining;
        let slice = if silent_probe { wait_delay } else { remaining };
        match process.read_stream(StreamKind::Stdout, Some(slice)) {
            ReadStatus::Timeout if silent_probe => {
                *notified_waiting = true;
                on_silent_wait();
            }
            status => return status,
        }
    }
}

fn notify_silent_sudo_wait() {
    eprintln!("clud sudo: {WAITING_FOR_SUDO_NOTICE}");
    if !super::test_mode() && !super::real_ui_disabled() {
        super::lokr::notify_user(
            "Waiting for sudo...",
            "sudo is waiting for authentication (e.g. Touch ID or fingerprint).",
        );
    }
}

/// One `sudo -S -p <marker> -v` session. sudo prints the marker each time it
/// reads a password; the first request opens one lokr window and each later
/// one is a retry in that window. Keeping stdin open until sudo exits means a
/// wrong password costs exactly one PAM failure: closing it after one line
/// makes sudo read an empty password too, which `pam_faillock` (Arch's
/// default) counts against the account.
fn authenticate(
    options: &SudoOptions,
    facts: super::sudo_grant::Facts,
    env: Option<&[(String, String)]>,
) -> Result<Auth, Failure> {
    let process = captured_sudo(&["-S", "-p", PASSWORD_PROMPT, "-v"]);
    process.start().map_err(|_| Failure::Sink)?;
    let mut asker = Asker::new(options, facts, env);
    let mut attempts = 0;
    let mut notified_waiting = false;
    let mut last: Option<Secret> = None;
    loop {
        match read_sudo_prompt_line(
            &process,
            attempts,
            &mut notified_waiting,
            SILENT_WAIT_NOTICE_DELAY,
            VALIDATE_TIMEOUT,
            &mut notify_silent_sudo_wait,
        ) {
            ReadStatus::Line(mut line) => {
                let account = requested_account(&String::from_utf8_lossy(&line));
                line.zeroize();
                let Some(account) = account else {
                    continue;
                };
                if attempts == MAX_ATTEMPTS {
                    let _ = process.kill();
                    break;
                }
                attempts += 1;
                let secret = asker.ask(attempts, account.as_deref()).inspect_err(|_| {
                    let _ = process.kill();
                })?;
                if process
                    .write_stdin_streaming(&password_line(&secret))
                    .is_err()
                {
                    let _ = process.kill();
                    return Err(Failure::Sink);
                }
                asker.verifying();
                last = Some(secret);
            }
            ReadStatus::Eof => break,
            ReadStatus::Timeout => {
                let _ = process.kill();
                asker.conclude(&super::session::Reply::Failed {
                    reason: "sudo stopped answering. Nothing was run.".into(),
                });
                return Err(Failure::Stalled);
            }
        }
    }
    let code = process
        .wait(Some(VALIDATE_TIMEOUT))
        .map_err(|_| Failure::Stalled)?;
    if code == 0 {
        let grant = asker.accepted();
        Ok(Auth::Granted(last, grant))
    } else {
        asker.conclude(&super::session::Reply::Rejected {
            attempt: attempts,
            attempts_left: 0,
            message: None,
        });
        Ok(Auth::Rejected(attempts))
    }
}

/// Replace any occurrence of the password in relayed output.
pub(crate) fn redact(line: &[u8], secret: &[u8]) -> Vec<u8> {
    if secret.is_empty() || line.len() < secret.len() {
        return line.to_vec();
    }
    let mut out = Vec::with_capacity(line.len());
    let mut index = 0;
    while index < line.len() {
        if line[index..].starts_with(secret) {
            out.extend_from_slice(b"[redacted]");
            index += secret.len();
        } else {
            out.push(line[index]);
            index += 1;
        }
    }
    out
}

/// Where and with what environment the privileged command runs. The
/// in-process path inherits both; the session leader runs each request in
/// its caller's directory and environment.
#[derive(Debug, Default)]
pub(crate) struct Context {
    pub cwd: Option<std::path::PathBuf>,
    pub env: Option<Vec<(String, String)>>,
    /// What the duration picker may offer for this request.
    pub facts: super::sudo_grant::Facts,
}

/// Run the privileged command, relaying its output line by line.
fn run_privileged(command: &[String], secret: Option<&Secret>, context: &Context) -> i32 {
    let mut argv = vec![SUDO.to_string()];
    match secret {
        Some(_) => argv.extend(["-S".into(), "-p".into(), String::new()]),
        None => argv.push("-n".into()),
    }
    argv.extend(command.iter().cloned());
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(argv),
        cwd: context.cwd.clone(),
        env: context.env.clone(),
        capture: true,
        stderr_mode: StderrMode::Pipe,
        stdin_mode: if secret.is_some() {
            StdinMode::Piped
        } else {
            StdinMode::Inherit
        },
        create_process_group: false,
        creationflags: None,
        nice: None,
        address_space_limit_bytes: None,
    });
    if process.start().is_err() {
        eprintln!("clud sudo: could not start sudo");
        return 1;
    }
    if let Some(secret) = secret {
        // sudo reads one line; the command then sees end of input.
        if process.write_stdin(&password_line(secret)).is_err() {
            let _ = process.kill();
            eprintln!("clud sudo: could not hand the password to sudo");
            return 1;
        }
    }
    let empty = Zeroizing::new(String::new());
    let secret_bytes = secret.unwrap_or(&empty).as_bytes();
    loop {
        match process.read_combined(None) {
            ReadStatus::Line(mut event) => {
                let line = redact(&event.line, secret_bytes);
                event.line.zeroize();
                let _ = match event.stream {
                    StreamKind::Stdout => write_line(&mut std::io::stdout().lock(), &line),
                    StreamKind::Stderr => write_line(&mut std::io::stderr().lock(), &line),
                };
            }
            ReadStatus::Eof => break,
            ReadStatus::Timeout => {}
        }
    }
    crate::subprocess::wait_for_subprocess_exit(&process, Duration::from_millis(250)).unwrap_or(1)
}

fn write_line(writer: &mut dyn Write, line: &[u8]) -> std::io::Result<()> {
    writer.write_all(line)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn dry_run(options: &SudoOptions) -> i32 {
    let prompt = prompt_options(options, 1);
    let command = kernal_api::arguments::join_posix(&options.command);
    println!(
        "{}\n{}\nPrompt engine: {}\nIf sudo needs no password: sudo -n {command}\nOtherwise: sudo -S -v with one lokr window (at most 3 tries in it, and a choice of Just this once | This session | 8 hours | 24 hours, default once), then sudo -n {command} (or sudo -S -p '' {command} when sudo keeps no ticket)",
        prompt.title,
        prompt.label,
        super::lokr::preview()
    );
    0
}

/// Exit code for a prompt nobody answered, distinct from cancel (3).
pub(crate) const EXIT_PROMPT_TIMEOUT: i32 = 4;
/// Exit code when no masked prompt can be shown at all.
pub(crate) const EXIT_NO_PROMPT: i32 = 5;

/// Name what is missing when no masked prompt could open (#3109, #3599).
pub(crate) fn unavailable_reason_for(
    backend: PromptBackend,
    display: bool,
    wayland: bool,
    tty: bool,
) -> &'static str {
    match backend {
        PromptBackend::Invalid => {
            "CLUD_SUDO_PROMPT must be 'lokr' or 'askpass' (unset defaults to 'lokr')"
        }
        PromptBackend::Askpass => {
            if crate::platform::host::LINUX {
                "CLUD_SUDO_PROMPT=askpass requires SUDO_ASKPASS to point to an existing executable file (absolute path)"
            } else {
                "CLUD_SUDO_PROMPT=askpass requires SUDO_ASKPASS on Linux"
            }
        }
        PromptBackend::Lokr => unavailable_reason(display, wayland, tty),
    }
}

pub(crate) fn unavailable_message_for(
    backend: PromptBackend,
    display: bool,
    wayland: bool,
    tty: bool,
) -> String {
    let reason = unavailable_reason_for(backend, display, wayland, tty);
    format!("clud sudo: no masked prompt is available: {reason}. Do not ask for the password in chat; report that sudo could not be authorized here.")
}

pub(crate) fn timeout_message(
    host: &str,
    timeout_secs: u64,
    is_linux: bool,
    has_wayland: bool,
) -> String {
    let mut message = format!(
        "clud sudo: nobody answered the sudo prompt on {host} within {timeout_secs}s; nothing was run. The window may be behind other windows; ask the user to watch for it, then retry once."
    );
    if is_linux && has_wayland {
        message.push_str(
            " On Wayland, if the prompt window could not take input, click the window directly, retry with `env -u WAYLAND_DISPLAY` (X11/XWayland), or set `CLUD_SUDO_PROMPT=askpass` with `SUDO_ASKPASS` pointing to an executable askpass helper.",
        );
    }
    message
}

/// Name what is missing when no masked prompt could open (#3109).
pub(crate) fn unavailable_reason(display: bool, wayland: bool, tty: bool) -> &'static str {
    if crate::platform::host::LINUX && !display && !wayland && !tty {
        "no desktop session (neither DISPLAY nor WAYLAND_DISPLAY is set) and no controlling terminal"
    } else {
        "lokr could not be installed or started; run `clud doctor` to check the lokr companion"
    }
}

fn has_tty() -> bool {
    std::fs::File::open("/dev/tty").is_ok()
}

/// clud's exit code and message for a failure that ran nothing.
pub(crate) fn failure_message(error: Failure) -> (i32, String) {
    failure_message_for(error, None)
}

pub(crate) fn failure_message_for(
    error: Failure,
    env: Option<&[(String, String)]>,
) -> (i32, String) {
    match error {
        Failure::Cancelled => (3, "clud sudo: cancelled; nothing was run.".into()),
        Failure::TimedOut => (
            EXIT_PROMPT_TIMEOUT,
            timeout_message(
                &host_name(),
                super::lokr::prompt_timeout_for(env).as_secs(),
                crate::platform::host::LINUX,
                env_present(env, crate::env::EnvKey::WaylandDisplay),
            ),
        ),
        Failure::Unavailable => (
            EXIT_NO_PROMPT,
            unavailable_message_for(
                prompt_backend_for(env),
                env_present(env, crate::env::EnvKey::Display),
                env_present(env, crate::env::EnvKey::WaylandDisplay),
                has_tty(),
            ),
        ),
        Failure::Stalled => (
            1,
            format!(
                "clud sudo: sudo stopped answering for {}s (a PAM module or sudo itself stalled); nothing was run.",
                VALIDATE_TIMEOUT.as_secs()
            ),
        ),
        _ => (
            1,
            "clud sudo: could not acquire the password; nothing was run.".into(),
        ),
    }
}

/// The result of one privileged request.
pub(crate) enum Exec {
    /// The command ran with this exit code.
    Ran(i32),
    /// Nothing ran; clud's exit code and message.
    Refused(i32, String),
    /// sudo rejected every password; a partial ticket may need dropping.
    Rejected(i32, String),
    /// No masked prompt could open here; nothing ran.
    NoPrompt(i32, String),
}

/// Probe, prompt if needed, and run `options.command` in `context`.
pub(crate) fn execute(options: &SudoOptions, context: &Context) -> (Exec, Option<Granted>) {
    match authorize(options, context) {
        Ok((secret, grant)) => (
            Exec::Ran(run_validated(&options.command, secret.as_ref(), context)),
            grant,
        ),
        Err(exec) => (exec, None),
    }
}

/// Probe, and prompt when sudo needs a password. `Ok` carries the password
/// sudo accepted (if it asked) and the grant approved with it.
fn authorize(
    options: &SudoOptions,
    context: &Context,
) -> Result<(Option<Secret>, Option<Granted>), Exec> {
    match probe() {
        Ok(Probe::Ready) => return Ok((None, None)),
        Ok(Probe::Denied(text)) => {
            return Err(Exec::Refused(1, format!("{text}\nclud sudo: sudo refuses this account; a password cannot help, so no prompt was opened.")));
        }
        Ok(Probe::NeedsPassword) => {}
        Err(Failure::Stalled) => {
            let (code, message) = failure_message_for(Failure::Stalled, context.env.as_deref());
            return Err(Exec::Refused(code, message));
        }
        Err(_) => {
            return Err(Exec::Refused(
                1,
                "clud sudo: sudo is not available on this system".into(),
            ))
        }
    }
    Err(
        match authenticate(options, context.facts, context.env.as_deref()) {
            Ok(Auth::Granted(secret, grant)) => return Ok((secret, grant)),
            Ok(Auth::Rejected(0)) => Exec::Rejected(
                1,
                "clud sudo: `sudo -S -v` failed before asking for a password; nothing was run."
                    .into(),
            ),
            Ok(Auth::Rejected(attempts)) => Exec::Rejected(
                1,
                format!("clud sudo: sudo rejected the password {attempts} times; nothing was run."),
            ),
            Err(error @ Failure::Unavailable) => {
                let (code, message) = failure_message_for(error, context.env.as_deref());
                Exec::NoPrompt(code, message)
            }
            Err(error) => {
                let (code, message) = failure_message_for(error, context.env.as_deref());
                Exec::Refused(code, message)
            }
        },
    )
}

/// `clud sudo [--reason TEXT] -- <command>`.
pub fn run(options: &SudoOptions) -> i32 {
    if crate::platform::host::WINDOWS {
        // UAC and an elevated broker, not sudo (#3121 section 6.2).
        return super::sudo_windows::run(options);
    }
    if let Some(socket) = &options.internal_leader {
        return super::sudo_cache::lead(socket);
    }
    if options.forget {
        return super::sudo_cache::forget(options.all);
    }
    if options.status {
        return super::sudo_cache::status();
    }
    if let Err(message) = check_command(&options.command) {
        eprintln!("clud sudo: {message}");
        return 2;
    }
    if options.dry_run {
        return dry_run(options);
    }
    if let Some(code) = super::sudo_cache::run(options) {
        return code;
    }
    // In-process: no leader holds a grant, so only "Just this once" is offered.
    let context = Context {
        facts: super::sudo_cache::facts(false),
        ..Context::default()
    };
    match execute(options, &context).0 {
        Exec::Ran(code) => finish(code),
        Exec::Rejected(code, message) => {
            eprintln!("{message}");
            finish(code)
        }
        Exec::Refused(code, message) | Exec::NoPrompt(code, message) => {
            eprintln!("{message}");
            code
        }
    }
}

/// Prefer the ticket this process now holds; fall back to `-S` when sudo
/// keeps none (`timestamp_timeout=0`).
fn run_validated(command: &[String], secret: Option<&Secret>, context: &Context) -> i32 {
    match (quiet_sudo(&["-n", "-v"]), secret) {
        (Ok((0, _)), _) | (_, None) => run_privileged(command, None, context),
        (_, Some(secret)) => run_privileged(command, Some(secret), context),
    }
}

/// Keep the leader's ticket alive; `false` once sudo no longer has one.
pub(crate) fn refresh_ticket() -> bool {
    matches!(
        crate::tools::sudo::SudoClient::new().call_with_deadline(
            crate::tools::sudo::SudoRequest::ValidateNonInteractive,
            VALIDATE_TIMEOUT,
        ),
        Ok(out) if out.code == 0
    )
}

/// Whether a process that is not this one's child shares its ticket
/// (`timestamp_type=global`). Without a terminal sudo keys a ticket on the
/// parent process, so a `sudo -n true` under an intermediate shell only
/// succeeds when the ticket is the user's, not this process's (spec 6.1).
fn ticket_is_global() -> bool {
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(vec![
            "/bin/sh".into(),
            "-c".into(),
            // Not the last command, so the shell cannot exec sudo in place.
            format!("{SUDO} -n true; status=$?; exit $status"),
        ]),
        cwd: None,
        env: None,
        capture: true,
        stderr_mode: StderrMode::Stdout,
        stdin_mode: StdinMode::Null,
        create_process_group: false,
        creationflags: None,
        nice: None,
        address_space_limit_bytes: None,
    });
    if process.start().is_err() {
        return false;
    }
    let ok = matches!(
        crate::subprocess::wait_or_terminate(&process, VALIDATE_TIMEOUT),
        Ok(0)
    );
    let _ = process.drain_combined();
    ok
}

/// Drop the leader's ticket.
pub(crate) fn drop_ticket() {
    let _ = crate::tools::sudo::SudoClient::new().call_with_deadline(
        crate::tools::sudo::SudoRequest::DropTicket,
        VALIDATE_TIMEOUT,
    );
}

/// Drop the ticket this process created; it is useless to anyone else.
fn finish(code: i32) -> i32 {
    drop_ticket();
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn command_check_accepts_plain_commands_and_target_options() {
        for argv in [
            &["apt-get", "install", "-y", "foo"][..],
            &["-u", "postgres", "psql", "-c", "select 1"],
            &["--user=postgres", "psql"],
            &["-E", "-H", "make", "install"],
            &["-Eu", "postgres", "psql"],
            &["-ukevin", "id"],
            &["--", "id", "-u"],
            &["-i", "systemctl", "restart", "nginx"],
        ] {
            assert!(check_command(&words(argv)).is_ok(), "{argv:?}");
        }
    }

    #[test]
    fn command_check_refuses_clud_owned_options_and_empty_commands() {
        for argv in [
            &[][..],
            &["-u", "postgres"],
            &["-A", "id"],
            &["-S", "id"],
            &["-nS", "id"],
            &["-p", "x", "id"],
            &["-k", "id"],
            &["-v"],
            &["-l"],
            &["--askpass", "id"],
            &["--stdin", "id"],
            &["--prompt=x", "id"],
            &["-i"],
            &["-s"],
        ] {
            assert!(check_command(&words(argv)).is_err(), "{argv:?}");
        }
    }

    #[test]
    fn prompt_names_account_host_command_reason_and_retry() {
        let options =
            SudoOptions::try_parse_from(["sudo", "--", "apt-get", "install", "-y", "foo"]).unwrap();
        let first = prompt_options(&options, 1);
        assert!(first
            .title
            .starts_with("Administrator (sudo) password for "));
        assert!(first
            .label
            .starts_with("Run as root: apt-get install -y foo\n"));
        assert!(first.label.contains("\nWhere: this computer"));
        assert!(first.label.ends_with(ELEVATION_NOTICE));
        assert!(super::super::parse_context(&first.title).is_ok());
        let retry = prompt_options(&options, 2);
        assert!(retry
            .label
            .starts_with("sudo rejected the previous password (attempt 2 of 3).\n"));
        let reasoned = SudoOptions::try_parse_from([
            "sudo",
            "--reason",
            "Install the foo package",
            "--",
            "apt-get",
            "install",
        ])
        .unwrap();
        let label = prompt_options(&reasoned, 1).label;
        // A reason is added to the command, never substituted for it.
        assert!(
            label.starts_with("Run as root: apt-get install\nReason: Install the foo package\n")
        );
    }

    #[test]
    fn unavailable_names_the_missing_piece() {
        let missing = unavailable_reason(false, false, false);
        if crate::platform::host::LINUX {
            assert!(missing.contains("DISPLAY"), "{missing}");
            assert!(missing.contains("controlling terminal"), "{missing}");
        }
        assert!(unavailable_reason(true, false, false).contains("lokr"));
    }

    #[test]
    fn unavailable_prompt_never_blames_missing_lokr_binary() {
        let (code, message) = failure_message(Failure::Unavailable);
        assert_eq!(code, EXIT_NO_PROMPT);
        assert!(
            message.contains("no masked prompt is available"),
            "{message}"
        );
    }

    #[test]
    fn exit_codes_distinguish_cancel_timeout_and_no_prompt() {
        let codes = [3, EXIT_PROMPT_TIMEOUT, EXIT_NO_PROMPT, 1];
        let unique: std::collections::BTreeSet<_> = codes.iter().collect();
        assert_eq!(unique.len(), codes.len());
    }

    #[test]
    fn denial_text_is_recognized_on_both_sudo_flavours() {
        assert!(is_denial("Sorry, user bob may not run sudo on host."));
        assert!(is_denial("bob is not in the sudoers file."));
        assert!(is_denial(
            "sudo-rs: I'm sorry bob. I'm afraid I can't do that"
        ));
        assert!(!is_denial("sudo: a password is required"));
        assert!(!is_denial(
            "sudo-rs: interactive authentication is required"
        ));
    }

    #[test]
    fn relayed_output_never_contains_the_password() {
        assert_eq!(
            redact(b"echo pw-123 and pw-123", b"pw-123"),
            b"echo [redacted] and [redacted]".to_vec()
        );
        assert_eq!(redact(b"plain", b"pw-123"), b"plain".to_vec());
        assert_eq!(redact(b"plain", b""), b"plain".to_vec());
    }

    #[test]
    fn password_request_names_the_account_sudo_asks_for() {
        assert_eq!(
            requested_account("clud-sudo-password-request:alice"),
            Some(Some("alice".into()))
        );
        // A flavour that does not expand %p, or prints nothing after it.
        assert_eq!(
            requested_account("clud-sudo-password-request:%p"),
            Some(None)
        );
        assert_eq!(requested_account("clud-sudo-password-request:"), Some(None));
        assert_eq!(requested_account("clud-sudo-password-request"), Some(None));
        assert_eq!(requested_account("Sorry, try again."), None);
        assert!(PASSWORD_PROMPT.starts_with(PASSWORD_REQUEST));
    }

    #[test]
    fn open_message_carries_command_account_and_a_bounded_deadline() {
        let options = SudoOptions::try_parse_from([
            "sudo",
            "--reason",
            "  Install foo ",
            "--",
            "apt-get",
            "install",
        ])
        .unwrap();
        let facts = super::super::sudo_grant::Facts::default();
        let open = open_message(&options, Some("root"), &facts, None);
        assert_eq!(open.kind, "elevation");
        assert_eq!(open.command.as_deref(), Some("apt-get install"));
        assert_eq!(open.reason.as_deref(), Some("Install foo"));
        assert_eq!(open.account.as_deref(), Some("root"));
        assert_eq!(open.max_attempts, Some(MAX_ATTEMPTS));
        assert!(open.deadline_secs.is_some_and(|secs| secs <= 285));
        // Outside a session only "Just this once" is enabled, and it is first.
        let durations = open.durations.unwrap();
        assert_eq!(durations.len(), 4);
        assert_eq!(durations[0].id, "once");
        assert!(durations[0].enabled);
        assert!(durations[1..].iter().all(|option| !option.enabled));
    }

    #[test]
    fn password_reaches_sudo_as_one_stdin_line() {
        let line = password_line(&Zeroizing::new("synthetic".into()));
        assert_eq!(&line[..], b"synthetic\n");
    }

    #[test]
    fn silent_sudo_wait_triggers_indicator_once_before_prompt_arrives() {
        if !crate::platform::host::UNIX {
            return;
        }
        let process = NativeProcess::new(ProcessConfig {
            command: CommandSpec::Argv(vec![
                "/bin/sh".into(),
                "-c".into(),
                "sleep 0.18; printf 'clud-sudo-password-request:alice\\n'".into(),
            ]),
            cwd: None,
            env: None,
            capture: true,
            stderr_mode: StderrMode::Stdout,
            stdin_mode: StdinMode::Null,
            create_process_group: false,
            creationflags: None,
            nice: None,
            address_space_limit_bytes: None,
        });
        process.start().expect("start slow-pam stub");
        let mut notified = false;
        let mut notice_count = 0u32;
        let status = read_sudo_prompt_line(
            &process,
            0,
            &mut notified,
            Duration::from_millis(40),
            Duration::from_secs(5),
            &mut || notice_count += 1,
        );
        let _ = process.wait(Some(Duration::from_secs(2)));
        assert!(notified, "silent-wait indicator should have fired");
        assert_eq!(notice_count, 1, "indicator must fire at most once");
        match status {
            ReadStatus::Line(line) => {
                assert_eq!(
                    requested_account(&String::from_utf8_lossy(&line)),
                    Some(Some("alice".into()))
                );
            }
            other => panic!("expected prompt line after silent wait, got {other:?}"),
        }
    }

    #[test]
    fn fast_sudo_prompt_skips_silent_wait_indicator() {
        if !crate::platform::host::UNIX {
            return;
        }
        let process = NativeProcess::new(ProcessConfig {
            command: CommandSpec::Argv(vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf 'clud-sudo-password-request:bob\\n'".into(),
            ]),
            cwd: None,
            env: None,
            capture: true,
            stderr_mode: StderrMode::Stdout,
            stdin_mode: StdinMode::Null,
            create_process_group: false,
            creationflags: None,
            nice: None,
            address_space_limit_bytes: None,
        });
        process.start().expect("start fast-pam stub");
        let mut notified = false;
        let mut notice_count = 0u32;
        let status = read_sudo_prompt_line(
            &process,
            0,
            &mut notified,
            Duration::from_secs(2),
            Duration::from_secs(5),
            &mut || notice_count += 1,
        );
        let _ = process.wait(Some(Duration::from_secs(2)));
        assert!(!notified);
        assert_eq!(notice_count, 0);
        match status {
            ReadStatus::Line(line) => {
                assert_eq!(
                    requested_account(&String::from_utf8_lossy(&line)),
                    Some(Some("bob".into()))
                );
            }
            other => panic!("expected immediate prompt line, got {other:?}"),
        }
    }

    #[test]
    fn prompt_backend_parses_askpass_case_insensitively_and_defaults_to_lokr() {
        assert_eq!(prompt_backend_from_env(None), PromptBackend::Lokr);
        assert_eq!(prompt_backend_from_env(Some("")), PromptBackend::Lokr);
        assert_eq!(prompt_backend_from_env(Some("lokr")), PromptBackend::Lokr);
        assert_eq!(prompt_backend_from_env(Some(" LOKR ")), PromptBackend::Lokr);
        assert_eq!(
            prompt_backend_from_env(Some("askpass")),
            PromptBackend::Askpass
        );
        assert_eq!(
            prompt_backend_from_env(Some("  ASKPASS ")),
            PromptBackend::Askpass
        );
        assert_eq!(
            prompt_backend_from_env(Some("askpas")),
            PromptBackend::Invalid
        );
        assert_eq!(
            prompt_backend_from_env(Some("/usr/bin/ksshaskpass")),
            PromptBackend::Invalid
        );
    }

    #[test]
    fn askpass_backend_bypasses_lokr_and_reads_masked_line_from_helper() {
        if !crate::platform::host::UNIX {
            return;
        }
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().expect("tempdir");
        let helper = dir.path().join("fake-askpass.sh");
        let marker = dir.path().join("called.txt");
        let script = format!(
            "#!/bin/sh\nprintf '%s|%s' \"$1\" \"$ASKPASS_CALLER_ENV\" > '{}'\nprintf 'synthetic-askpass-secret\\n'\n",
            marker.display()
        );
        std::fs::write(&helper, script).expect("write helper");
        let chmod = NativeProcess::new(ProcessConfig {
            command: CommandSpec::Argv(vec![
                "chmod".into(),
                "+x".into(),
                helper.to_string_lossy().into_owned(),
            ]),
            cwd: None,
            env: None,
            capture: true,
            stderr_mode: StderrMode::Stdout,
            stdin_mode: StdinMode::Null,
            create_process_group: false,
            creationflags: None,
            nice: None,
            address_space_limit_bytes: None,
        });
        chmod.start().expect("start chmod");
        assert_eq!(chmod.wait(Some(Duration::from_secs(5))).ok(), Some(0));

        let resolved = resolve_askpass_program(Some(helper.clone().into_os_string()), true, true);
        assert_eq!(resolved.as_deref(), Some(helper.as_path()));

        let caller_env = vec![
            ("CLUD_SUDO_PROMPT".to_owned(), "askpass".to_owned()),
            ("ASKPASS_CALLER_ENV".to_owned(), "propagated-ok".to_owned()),
            ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
        ];
        let options =
            SudoOptions::try_parse_from(["sudo", "--", "id", "-u"]).expect("parse options");
        let mut asker = Asker::with_backend(
            &options,
            super::super::sudo_grant::Facts::default(),
            Some(&caller_env),
            PromptBackend::Askpass,
            resolved,
        );
        let secret = asker.ask(1, Some("alice")).expect("askpass succeeds");
        assert_eq!(secret.as_str(), "synthetic-askpass-secret");
        let recorded = std::fs::read_to_string(&marker).expect("helper ran");
        assert_eq!(
            recorded,
            "Password for alice to run as root: id -u|propagated-ok"
        );
    }

    #[test]
    fn askpass_backend_fails_closed_when_sudo_askpass_is_missing_or_invalid() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().expect("tempdir");
        let missing = dir.path().join("does-not-exist");
        let non_exec = dir.path().join("not-executable.sh");
        std::fs::write(&non_exec, "#!/bin/sh\n").expect("write non-exec");
        if crate::platform::host::UNIX {
            let _ = crate::platform::shim_fs::set_mode(&non_exec, 0o644);
            assert_eq!(
                resolve_askpass_program(Some(non_exec.into_os_string()), true, true),
                None
            );
        }
        assert_eq!(resolve_askpass_program(None, true, true), None);
        assert_eq!(
            resolve_askpass_program(Some(std::ffi::OsString::from("")), true, true),
            None
        );
        assert_eq!(
            resolve_askpass_program(
                Some(std::ffi::OsString::from("relative/askpass")),
                true,
                true
            ),
            None
        );
        assert_eq!(
            resolve_askpass_program(Some(missing.into_os_string()), true, true),
            None
        );
        assert_eq!(
            resolve_askpass_program(Some(dir.path().as_os_str().to_os_string()), true, true),
            None
        );

        let caller_env = vec![("CLUD_SUDO_PROMPT".to_owned(), "askpass".to_owned())];
        let options = SudoOptions::try_parse_from(["sudo", "--", "id"]).expect("parse");
        let mut asker = Asker::with_backend(
            &options,
            super::super::sudo_grant::Facts::default(),
            Some(&caller_env),
            PromptBackend::Askpass,
            None,
        );
        assert_eq!(asker.ask(1, Some("alice")), Err(Failure::Unavailable));

        let (code, message) = failure_message_for(Failure::Unavailable, Some(&caller_env));
        assert_eq!(code, EXIT_NO_PROMPT);
        assert!(message.contains("CLUD_SUDO_PROMPT=askpass"), "{message}");
        assert!(message.contains("SUDO_ASKPASS"), "{message}");

        let bad_env = vec![("CLUD_SUDO_PROMPT".to_owned(), "typo-backend".to_owned())];
        let mut bad_asker = Asker::with_backend(
            &options,
            super::super::sudo_grant::Facts::default(),
            Some(&bad_env),
            PromptBackend::Invalid,
            None,
        );
        assert_eq!(bad_asker.ask(1, Some("alice")), Err(Failure::Unavailable));
        let (bad_code, bad_msg) = failure_message_for(Failure::Unavailable, Some(&bad_env));
        assert_eq!(bad_code, EXIT_NO_PROMPT);
        assert!(
            bad_msg.contains("CLUD_SUDO_PROMPT must be 'lokr' or 'askpass'"),
            "{bad_msg}"
        );
    }

    #[test]
    fn explicit_caller_env_overrides_leader_ambient_env_for_open_and_diagnostics() {
        let caller_env = vec![
            ("CLUD_SESSION_ID".to_owned(), "sess-caller-99".to_owned()),
            (
                "CLUD_REMOTE_PROXY_ORIGIN".to_owned(),
                "https://clud.bot".to_owned(),
            ),
            (
                "CLUD_SECRET_PROMPT_TIMEOUT_SECS".to_owned(),
                "42".to_owned(),
            ),
            ("CLUD_SUDO_REMEMBER_SECS".to_owned(), "0".to_owned()),
            ("WAYLAND_DISPLAY".to_owned(), "wayland-caller".to_owned()),
        ];
        let facts = super::super::sudo_cache::facts_for_env(true, Some(&caller_env));
        assert!(facts.remote);
        assert!(facts.picker_hidden());

        let options = SudoOptions::try_parse_from(["sudo", "--", "id"]).expect("parse");
        let open = open_message(&options, None, &facts, Some(&caller_env));
        assert_eq!(
            open.requester.as_deref(),
            Some("clud session sess-caller-99")
        );
        assert_eq!(open.deadline_secs, Some(42));
        assert!(open
            .host
            .as_deref()
            .is_some_and(|h| h.contains("clud remote")));

        let (_, timed_out) = failure_message_for(Failure::TimedOut, Some(&caller_env));
        if crate::platform::host::LINUX {
            assert!(timed_out.contains("within 42s"), "{timed_out}");
            assert!(timed_out.contains("WAYLAND_DISPLAY"), "{timed_out}");
            assert!(
                timed_out.contains("CLUD_SUDO_PROMPT=askpass"),
                "{timed_out}"
            );
        }
    }

    #[test]
    fn timeout_message_includes_wayland_fallback_hint_only_when_wayland_is_active_on_linux() {
        let with_wayland = timeout_message("devbox", 300, true, true);
        assert!(
            with_wayland.contains("nobody answered the sudo prompt on devbox within 300s"),
            "{with_wayland}"
        );
        assert!(with_wayland.contains("WAYLAND_DISPLAY"), "{with_wayland}");
        assert!(
            with_wayland.contains("CLUD_SUDO_PROMPT=askpass"),
            "{with_wayland}"
        );
        assert!(with_wayland.contains("SUDO_ASKPASS"), "{with_wayland}");

        let without_wayland = timeout_message("devbox", 300, true, false);
        assert!(
            !without_wayland.contains("WAYLAND_DISPLAY"),
            "{without_wayland}"
        );
        assert!(
            !without_wayland.contains("SUDO_ASKPASS"),
            "{without_wayland}"
        );

        let non_linux = timeout_message("macbox", 300, false, true);
        assert!(!non_linux.contains("WAYLAND_DISPLAY"), "{non_linux}");
        assert!(!non_linux.contains("SUDO_ASKPASS"), "{non_linux}");
    }
}
