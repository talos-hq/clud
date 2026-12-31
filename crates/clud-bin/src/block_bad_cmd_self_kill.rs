//! talos-hq/clud#3188: refuse commands that kill an ancestor of this session
//! or the user's hosting terminal.
//!
//! In a live `clud.bot` remote-assistance session (`JVLJJ-567VW`), an agent
//! cleaning up extra Flatpak KDE Konsole windows ran `kill 270016 282893 ...`
//! where PID `270016` was the user's own Konsole window hosting
//! `clud remote connect`. Killing `270016` closed the PTY and immediately
//! dropped the remote session.
//!
//! Closing the terminal window remains the user's physical kill switch, so
//! `clud remote connect` intentionally keeps dying on `SIGHUP`. Instead, this
//! PreToolUse guard blocks an agent from signalling:
//! * any PID in its own validated ancestor chain (or `CLUD_REMOTE_CLIENT_PID`'s
//!   ancestor chain),
//! * any pre-existing hosting terminal emulator inferred from environment
//!   markers when `flatpak-spawn --host` / single-instance activation breaks
//!   the direct PPID link,
//! * process-group / broadcast targets (`0`, `-1`, `-<protected_pgid>`), or
//! * name/Flatpak kills (`pkill`, `killall`, `flatpak kill`, `taskkill`,
//!   `Stop-Process`) matching a protected ancestor or hosting terminal.
//!
//! Zero-overhead on non-kill commands: `TopologySnapshot::capture()` runs only
//! when the parsed script actually invokes a kill-family command.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::block_bad_cmd_wait_scan::peel_wrappers;
use super::*;
use crate::shell_ast::Script;

/// Rule id for `CLUD_BAD_CMD_OVERRIDE=kill-session-ancestor:<reason>`.
pub(super) const SELF_KILL_RULE_ID: &str = "kill-session-ancestor";
/// Exported by `clud remote connect` into its PTY shell so the guard can still
/// locate the client process even if an intermediate shell reparents.
pub(crate) const REMOTE_CLIENT_PID_ENV: &str = "CLUD_REMOTE_CLIENT_PID";

const MAX_ANCESTOR_DEPTH: usize = 64;

/// System/session daemons excluded when picking the session's oldest ancestor
/// start time for env-inferred hosting terminal timestamp gating.
const SESSION_DAEMON_NAMES: &[&str] = &[
    "systemd",
    "init",
    "launchd",
    "flatpak-session-helper",
    "xdg-desktop-portal",
    "dbus-daemon",
    "dbus-broker",
    "explorer",
    "wininit",
    "services",
    "svchost",
    "sddm",
    "gdm",
    "gdm-wayland-session",
    "gdm-x-session",
    "lightdm",
    "kwin_wayland",
    "kwin_x11",
    "plasmashell",
    "gnome-shell",
    "hyprland",
    "sway",
    "login",
    "sshd",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProcessInfo {
    pub pid: u32,
    pub parent_pid: Option<u32>,
    pub name: String,
    pub start_time: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct HostEnvHints {
    pub remote_client_pid: Option<u32>,
    pub konsole_dbus_service: Option<String>,
    pub konsole_active: bool,
    pub kitty_pid: Option<u32>,
    pub tmux: Option<String>,
    pub sty: Option<String>,
    pub wezterm_socket: Option<String>,
    pub term_program: Option<String>,
    pub gnome_terminal_active: bool,
    pub alacritty_active: bool,
    pub ghostty_active: bool,
    pub wt_session_active: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ProtectedSet {
    /// Protected PID -> display process name (e.g. `270016 -> "konsole"`).
    pub pids: BTreeMap<u32, String>,
    /// Normalized lowercase executable stems of protected ancestors/terminals.
    pub names: BTreeSet<String>,
    /// Flatpak app IDs associated with the hosting terminal (lowercase).
    pub flatpak_apps: BTreeSet<String>,
    /// Whether this command is running inside a `clud remote connect` session.
    pub in_remote_session: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Violation {
    pub program: String,
    pub detail: String,
    pub target_pid: Option<u32>,
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn env_pid(name: &str) -> Option<u32> {
    non_empty_env(name)?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|pid| *pid > 1)
}

impl HostEnvHints {
    fn from_process_env() -> Self {
        Self {
            remote_client_pid: env_pid(REMOTE_CLIENT_PID_ENV),
            konsole_dbus_service: non_empty_env("KONSOLE_DBUS_SERVICE"),
            konsole_active: non_empty_env("KONSOLE_VERSION").is_some()
                || non_empty_env("KONSOLE_DBUS_SESSION").is_some(),
            kitty_pid: env_pid("KITTY_PID"),
            tmux: non_empty_env("TMUX"),
            sty: non_empty_env("STY"),
            wezterm_socket: non_empty_env("WEZTERM_UNIX_SOCKET"),
            term_program: non_empty_env("TERM_PROGRAM"),
            gnome_terminal_active: non_empty_env("GNOME_TERMINAL_SERVICE").is_some()
                || non_empty_env("GNOME_TERMINAL_SCREEN").is_some(),
            alacritty_active: non_empty_env("ALACRITTY_SOCKET").is_some()
                || non_empty_env("ALACRITTY_WINDOW_ID").is_some(),
            ghostty_active: non_empty_env("GHOSTTY_RESOURCES_DIR").is_some(),
            wt_session_active: non_empty_env("WT_SESSION").is_some(),
        }
    }
}

fn normalize_proc_name(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches(&['\'', '"'][..]);
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let lower = base.to_ascii_lowercase();
    for suffix in [".exe", ".cmd", ".bat", ".com"] {
        if let Some(stem) = lower.strip_suffix(suffix) {
            if !stem.is_empty() {
                return stem.to_string();
            }
        }
    }
    lower
}

fn is_system_root_pid(pid: u32) -> bool {
    pid <= 1 || (crate::platform::host::WINDOWS && pid == 4)
}

fn is_remote_process_name(norm: &str) -> bool {
    matches!(norm, "clud-remote" | "clud-remote-shell" | "zach-help-me")
}

fn walk_ancestor_chain(
    start_pid: u32,
    by_pid: &HashMap<u32, &ProcessInfo>,
    protected: &mut ProtectedSet,
) -> Option<u64> {
    let mut current = start_pid;
    let mut visited = BTreeSet::new();
    let mut anchor_start: Option<u64> = None;
    let mut fallback_start: Option<u64> = None;

    for _ in 0..MAX_ANCESTOR_DEPTH {
        if is_system_root_pid(current) || !visited.insert(current) {
            break;
        }
        let Some(info) = by_pid.get(&current) else {
            protected
                .pids
                .entry(current)
                .or_insert_with(|| "session-process".into());
            break;
        };
        let norm = normalize_proc_name(&info.name);
        protected
            .pids
            .entry(current)
            .or_insert_with(|| info.name.clone());
        if !norm.is_empty() {
            if is_remote_process_name(&norm) {
                protected.in_remote_session = true;
            }
            protected.names.insert(norm.clone());
        }
        if info.start_time > 0 {
            fallback_start =
                Some(fallback_start.map_or(info.start_time, |prev| prev.min(info.start_time)));
            if !SESSION_DAEMON_NAMES.contains(&norm.as_str()) {
                anchor_start =
                    Some(anchor_start.map_or(info.start_time, |prev| prev.min(info.start_time)));
            }
        }
        match info.parent_pid {
            Some(parent) if parent != current => current = parent,
            _ => break,
        }
    }
    anchor_start.or(fallback_start)
}

fn parse_tmux_pid(tmux: &str) -> Option<u32> {
    tmux.split(',')
        .nth(1)?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|pid| *pid > 1)
}

fn parse_sty_pid(sty: &str) -> Option<u32> {
    sty.split('.')
        .next()?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|pid| *pid > 1)
}

fn parse_trailing_pid(text: &str, prefix: &str) -> Option<u32> {
    let tail = text.rsplit(['/', '\\']).next().unwrap_or(text);
    tail.strip_prefix(prefix)?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|pid| *pid > 1)
}

fn add_verified_hint_pid(
    pid: u32,
    expected_stem: &str,
    by_pid: &HashMap<u32, &ProcessInfo>,
    protected: &mut ProtectedSet,
) {
    if let Some(info) = by_pid.get(&pid) {
        if normalize_proc_name(&info.name).contains(expected_stem) {
            walk_ancestor_chain(pid, by_pid, protected);
        }
    }
}

fn add_explicit_env_pids(
    hints: &HostEnvHints,
    by_pid: &HashMap<u32, &ProcessInfo>,
    protected: &mut ProtectedSet,
) {
    if let Some(pid) = hints.kitty_pid {
        walk_ancestor_chain(pid, by_pid, protected);
    }
    if let Some(pid) = hints.tmux.as_deref().and_then(parse_tmux_pid) {
        walk_ancestor_chain(pid, by_pid, protected);
    }
    if let Some(pid) = hints.sty.as_deref().and_then(parse_sty_pid) {
        walk_ancestor_chain(pid, by_pid, protected);
    }
    if let Some(pid) = hints
        .konsole_dbus_service
        .as_deref()
        .and_then(|s| parse_trailing_pid(s, "org.kde.konsole-"))
    {
        add_verified_hint_pid(pid, "konsole", by_pid, protected);
    }
    if let Some(pid) = hints
        .wezterm_socket
        .as_deref()
        .and_then(|s| parse_trailing_pid(s, "gui-sock-"))
    {
        add_verified_hint_pid(pid, "wezterm", by_pid, protected);
    }
}

fn inferred_terminals(hints: &HostEnvHints) -> (Vec<&'static str>, Vec<&'static str>) {
    let mut stems = Vec::new();
    let mut flatpaks = Vec::new();
    if hints.konsole_active || hints.konsole_dbus_service.is_some() {
        stems.push("konsole");
        flatpaks.push("org.kde.konsole");
    }
    if hints.gnome_terminal_active {
        stems.extend(["gnome-terminal-server", "gnome-terminal"]);
    }
    if hints.alacritty_active {
        stems.push("alacritty");
    }
    if hints.ghostty_active {
        stems.push("ghostty");
    }
    if hints.kitty_pid.is_some() {
        stems.push("kitty");
    }
    if hints.wt_session_active {
        stems.push("windowsterminal");
    }
    if let Some(term) = hints.term_program.as_deref() {
        match term.to_ascii_lowercase().as_str() {
            "wezterm" => {
                stems.extend(["wezterm-gui", "wezterm"]);
                flatpaks.push("org.wezfurlong.wezterm");
            }
            "kitty" => stems.push("kitty"),
            "alacritty" => stems.push("alacritty"),
            "ghostty" => stems.push("ghostty"),
            "konsole" => {
                stems.push("konsole");
                flatpaks.push("org.kde.konsole");
            }
            "iterm.app" => stems.push("iterm2"),
            "apple_terminal" => stems.push("terminal"),
            _ => {}
        }
    }
    (stems, flatpaks)
}

fn attach_inferred_hosting_terminals(
    processes: &[ProcessInfo],
    by_pid: &HashMap<u32, &ProcessInfo>,
    hints: &HostEnvHints,
    anchor_start: Option<u64>,
    protected: &mut ProtectedSet,
) {
    let (stems, flatpaks) = inferred_terminals(hints);
    for app in flatpaks {
        protected.flatpak_apps.insert(app.to_string());
    }
    if protected.names.contains("konsole") {
        protected.flatpak_apps.insert("org.kde.konsole".into());
    }
    if protected.names.contains("wezterm-gui") || protected.names.contains("wezterm") {
        protected
            .flatpak_apps
            .insert("org.wezfurlong.wezterm".into());
    }
    for stem in stems {
        let already_in_chain = protected
            .pids
            .values()
            .any(|name| normalize_proc_name(name) == stem);
        protected.names.insert(stem.to_string());
        if already_in_chain {
            continue;
        }
        let Some(anchor) = anchor_start else {
            continue;
        };
        for info in processes {
            if normalize_proc_name(&info.name) == stem
                && info.start_time > 0
                && info.start_time <= anchor
            {
                walk_ancestor_chain(info.pid, by_pid, protected);
            }
        }
    }
}

/// Pure construction of the protected process set from an observed process
/// table and environment hints.
pub(super) fn build_protected_set(
    self_pid: u32,
    processes: &[ProcessInfo],
    hints: &HostEnvHints,
) -> ProtectedSet {
    let by_pid: HashMap<u32, &ProcessInfo> = processes.iter().map(|p| (p.pid, p)).collect();
    let mut protected = ProtectedSet::default();
    let mut anchor_start = walk_ancestor_chain(self_pid, &by_pid, &mut protected);
    if let Some(rc_pid) = hints.remote_client_pid {
        protected.in_remote_session = true;
        if let Some(rc_start) = walk_ancestor_chain(rc_pid, &by_pid, &mut protected) {
            anchor_start = Some(anchor_start.map_or(rc_start, |prev| prev.min(rc_start)));
        }
    }
    add_explicit_env_pids(hints, &by_pid, &mut protected);
    attach_inferred_hosting_terminals(processes, &by_pid, hints, anchor_start, &mut protected);
    protected
}

fn capture_live_protected_set() -> ProtectedSet {
    let snapshot = crate::process_tree::TopologySnapshot::capture();
    let parents = snapshot.parent_map();
    let processes: Vec<ProcessInfo> = snapshot
        .process_summaries()
        .into_iter()
        .map(|(pid, name, start_time)| ProcessInfo {
            pid,
            parent_pid: parents.get(&pid).copied(),
            name,
            start_time,
        })
        .collect();
    let hints = HostEnvHints::from_process_env();
    build_protected_set(std::process::id(), &processes, &hints)
}

/// Strip wrappers (`env`, `command`, `exec`, `nohup`, `nice`, `timeout`,
/// `sudo`, `builtin`) until the real kill-family command is first.
fn real_command(words: &[String]) -> Vec<String> {
    let mut words = peel_wrappers(words).words;
    for _ in 0..4 {
        let Some(head) = words.first().map(|w| program_name(w)) else {
            break;
        };
        if head == "sudo" {
            let Some(inner) = unwrap_sudo(&words) else {
                break;
            };
            words = peel_wrappers(inner).words;
        } else if head == "builtin" && words.len() > 1 {
            words = peel_wrappers(&words[1..]).words;
        } else {
            break;
        }
    }
    words
}

fn flatpak_subcommand(args: &[String]) -> Option<usize> {
    args.iter()
        .position(|arg| !arg.starts_with('-') || arg == "-")
}

fn is_kill_invocation(words: &[String]) -> bool {
    let words = real_command(words);
    let Some(head) = words.first().map(|w| program_name(w)) else {
        return false;
    };
    match head.as_str() {
        "kill" | "pkill" | "killall" | "taskkill" | "stop-process" | "spps" => true,
        "flatpak" => flatpak_subcommand(&words[1..])
            .and_then(|idx| words.get(1 + idx))
            .is_some_and(|sub| sub.eq_ignore_ascii_case("kill")),
        _ => false,
    }
}

fn is_zero_signal(spec: &str) -> bool {
    let trimmed = spec.trim();
    trimmed == "0"
        || trimmed.eq_ignore_ascii_case("SIGNULL")
        || trimmed.eq_ignore_ascii_case("NULL")
}

fn is_kill_signal_token(token: &str) -> bool {
    !token.is_empty()
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-'))
}

fn is_uppercase_or_numeric_signal(token: &str) -> bool {
    !token.is_empty()
        && (token.chars().all(|c| c.is_ascii_digit())
            || token
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || matches!(c, '+' | '-')))
}

fn uses_powershell_kill_flags(args: &[String]) -> bool {
    args.iter().any(|arg| {
        matches!(
            arg.to_ascii_lowercase().as_str(),
            "-id" | "-pid" | "-name" | "-processname" | "-inputobject" | "-force"
        )
    })
}

fn check_posix_kill(args: &[String], protected: &ProtectedSet) -> Option<Violation> {
    if uses_powershell_kill_flags(args) {
        return check_stop_process("kill", args, protected);
    }
    let mut after_double_dash = false;
    let mut seen_signal = false;
    let mut signal_is_zero = false;
    let mut operands: Vec<&str> = Vec::new();
    let mut index = 0;

    while index < args.len() {
        let arg = args[index].as_str();
        index += 1;
        if after_double_dash {
            operands.push(arg);
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            continue;
        }
        if matches!(
            arg,
            "-l" | "-L"
                | "--list"
                | "--table"
                | "-h"
                | "--help"
                | "-V"
                | "--version"
                | "-p"
                | "--pid"
        ) {
            return None;
        }
        if matches!(arg, "-s" | "-n" | "--signal") {
            seen_signal = true;
            if let Some(sig) = args.get(index) {
                signal_is_zero = is_zero_signal(sig);
                index += 1;
            }
            continue;
        }
        if let Some(sig) = arg.strip_prefix("--signal=") {
            seen_signal = true;
            signal_is_zero = is_zero_signal(sig);
            continue;
        }
        if matches!(arg, "-q" | "--queue" | "--timeout") {
            index += 1;
            continue;
        }
        if arg.starts_with("--queue=")
            || arg.starts_with("--timeout=")
            || matches!(arg, "-a" | "--all" | "-v" | "--verbose")
        {
            continue;
        }
        if !seen_signal && operands.is_empty() && arg.starts_with('-') && arg.len() > 1 {
            let rest = &arg[1..];
            if is_zero_signal(rest) {
                signal_is_zero = true;
                seen_signal = true;
                continue;
            }
            if is_kill_signal_token(rest) && index < args.len() {
                seen_signal = true;
                continue;
            }
        }
        operands.push(arg);
    }

    if signal_is_zero {
        return None;
    }
    check_kill_operands(&operands, protected)
}

fn check_kill_operands(operands: &[&str], protected: &ProtectedSet) -> Option<Violation> {
    for operand in operands {
        if matches!(*operand, "$$" | "$PPID" | "${PPID}") {
            return Some(Violation {
                program: "kill".into(),
                detail: format!("target `{operand}` refers to the active shell or its parent"),
                target_pid: None,
            });
        }
        let Ok(number) = operand.parse::<i64>() else {
            continue;
        };
        if number == 0 {
            return Some(Violation {
                program: "kill".into(),
                detail: "target `0` signals every process in the current process group".into(),
                target_pid: None,
            });
        }
        if number == -1 {
            return Some(Violation {
                program: "kill".into(),
                detail: "target `-1` broadcasts to every process owned by this user".into(),
                target_pid: None,
            });
        }
        let Ok(pid) = u32::try_from(number.unsigned_abs()) else {
            continue;
        };
        if let Some(name) = protected.pids.get(&pid) {
            let detail = if number < 0 {
                format!("process group `-{pid}` belongs to protected ancestor `{name}`")
            } else {
                format!(
                    "target PID {pid} (`{name}`) is an ancestor/hosting process of this session"
                )
            };
            return Some(Violation {
                program: "kill".into(),
                detail,
                target_pid: Some(pid),
            });
        }
    }
    None
}

fn clean_pattern_branch(branch: &str) -> String {
    branch
        .trim()
        .trim_start_matches('^')
        .trim_end_matches('$')
        .to_ascii_lowercase()
}

fn is_plain_name_fragment(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn pkill_pattern_matches_protected(
    pattern: &str,
    full_cmdline: bool,
    exact: bool,
    protected: &ProtectedSet,
) -> Option<String> {
    for raw_branch in pattern.split('|') {
        let branch = clean_pattern_branch(raw_branch);
        if branch.is_empty() {
            continue;
        }
        if protected.flatpak_apps.contains(&branch) {
            return Some(branch);
        }
        if full_cmdline {
            if protected.names.contains(&branch)
                || matches!(
                    branch.as_str(),
                    "clud remote" | "clud-remote" | "clud-remote-shell"
                )
            {
                return Some(branch);
            }
            continue;
        }
        if exact {
            if protected.names.contains(&branch) {
                return Some(branch);
            }
            continue;
        }
        if let Some(matched) = protected.names.iter().find(|name| {
            *name == &branch || (is_plain_name_fragment(&branch) && name.contains(&branch))
        }) {
            return Some(matched.clone());
        }
    }
    None
}

/// The `pkill` options that select by a list of process group or session ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PkillIdList {
    ProcessGroup,
    Session,
}

impl PkillIdList {
    /// The long option's name, as the refusal spells it.
    const fn flag(self) -> &'static str {
        match self {
            Self::ProcessGroup => "pgroup",
            Self::Session => "session",
        }
    }
}

fn check_pkill_pid_list(
    value: &str,
    list: PkillIdList,
    protected: &ProtectedSet,
) -> Option<Violation> {
    let flag = list.flag();
    for part in value.split(',') {
        let Ok(pid) = part.trim().parse::<u32>() else {
            continue;
        };
        if let Some(name) = protected.pids.get(&pid) {
            return Some(Violation {
                program: "pkill".into(),
                detail: format!("{flag} `{pid}` belongs to protected ancestor `{name}`"),
                target_pid: Some(pid),
            });
        }
    }
    None
}

#[derive(Default)]
struct PkillParse<'a> {
    full_cmdline: bool,
    exact: bool,
    signal_is_zero: bool,
    patterns: Vec<&'a str>,
    group_violation: Option<Violation>,
}

impl PkillParse<'_> {
    /// Keep the first protected id any group or session list names.
    fn check_id_list(&mut self, value: Option<&str>, list: PkillIdList, protected: &ProtectedSet) {
        if let Some(value) = value {
            self.group_violation = self
                .group_violation
                .take()
                .or_else(|| check_pkill_pid_list(value, list, protected));
        }
    }
}

fn parse_pkill_long<'a>(
    long: &'a str,
    args: &'a [String],
    index: &mut usize,
    protected: &ProtectedSet,
    state: &mut PkillParse<'a>,
) {
    const VALUE_LONG: &[&str] = &[
        "--pidfile",
        "--group",
        "--parent",
        "--uid",
        "--euid",
        "--pgroup",
        "--session",
        "--terminal",
        "--signal",
        "--ns",
        "--nslist",
        "--older",
        "--require-handler",
    ];
    let (name, inline) = match long.split_once('=') {
        Some((n, v)) => (n, Some(v)),
        None => (long, None),
    };
    let take_value = |idx: &mut usize| -> Option<&'a str> {
        inline.or_else(|| {
            *idx += 1;
            args.get(*idx - 1).map(String::as_str)
        })
    };
    match name {
        "full" => state.full_cmdline = true,
        "exact" => state.exact = true,
        "signal" => state.signal_is_zero = take_value(index).is_some_and(is_zero_signal),
        "pgroup" => {
            state.check_id_list(take_value(index), PkillIdList::ProcessGroup, protected);
        }
        "session" => state.check_id_list(take_value(index), PkillIdList::Session, protected),
        _ if inline.is_none() && VALUE_LONG.contains(&format!("--{name}").as_str()) => {
            *index += 1;
        }
        _ => {}
    }
}

fn parse_pkill_short<'a>(
    rest: &'a str,
    args: &'a [String],
    index: &mut usize,
    protected: &ProtectedSet,
    state: &mut PkillParse<'a>,
) {
    const VALUE_SHORT: &str = "FGPUgstuO";
    if is_uppercase_or_numeric_signal(rest) {
        state.signal_is_zero = is_zero_signal(rest);
        return;
    }
    let chars: Vec<char> = rest.chars().collect();
    for (pos, flag) in chars.iter().enumerate() {
        match *flag {
            'f' => state.full_cmdline = true,
            'x' => state.exact = true,
            c if VALUE_SHORT.contains(c) => {
                let tail: String = chars[pos + 1..].iter().collect();
                let val = if tail.is_empty() {
                    *index += 1;
                    args.get(*index - 1).cloned()
                } else {
                    Some(tail)
                };
                match c {
                    'g' => {
                        state.check_id_list(val.as_deref(), PkillIdList::ProcessGroup, protected)
                    }
                    's' => state.check_id_list(val.as_deref(), PkillIdList::Session, protected),
                    _ => {}
                }
                break;
            }
            _ => {}
        }
    }
}

fn check_pkill(args: &[String], protected: &ProtectedSet) -> Option<Violation> {
    let mut state = PkillParse::default();
    let mut after_double_dash = false;
    let mut index = 0;

    while index < args.len() {
        let arg = args[index].as_str();
        index += 1;
        if after_double_dash {
            state.patterns.push(arg);
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            continue;
        }
        if matches!(arg, "-h" | "--help" | "-V" | "--version") {
            return None;
        }
        if let Some(long) = arg.strip_prefix("--") {
            parse_pkill_long(long, args, &mut index, protected, &mut state);
        } else if let Some(rest) = arg.strip_prefix('-').filter(|r| !r.is_empty()) {
            parse_pkill_short(rest, args, &mut index, protected, &mut state);
        } else {
            state.patterns.push(arg);
        }
    }

    if state.signal_is_zero {
        return None;
    }
    if let Some(violation) = state.group_violation {
        return Some(violation);
    }
    for pattern in state.patterns {
        if let Some(matched) =
            pkill_pattern_matches_protected(pattern, state.full_cmdline, state.exact, protected)
        {
            return Some(Violation {
                program: "pkill".into(),
                detail: format!(
                    "pattern `{pattern}` matches protected session/terminal process `{matched}`"
                ),
                target_pid: None,
            });
        }
    }
    None
}

fn check_killall(args: &[String], protected: &ProtectedSet) -> Option<Violation> {
    const VALUE_FLAGS: &[&str] = &[
        "-s",
        "--signal",
        "-u",
        "--user",
        "-o",
        "--older-than",
        "-y",
        "--younger-than",
        "-Z",
        "--context",
        "-n",
        "--ns",
    ];
    let mut signal_is_zero = false;
    let mut regexp = false;
    let mut after_double_dash = false;
    let mut names: Vec<&str> = Vec::new();
    let mut index = 0;

    while index < args.len() {
        let arg = args[index].as_str();
        index += 1;
        if after_double_dash {
            names.push(arg);
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            continue;
        }
        if matches!(arg, "-l" | "--list" | "-V" | "--version" | "-h" | "--help") {
            return None;
        }
        if matches!(arg, "-s" | "--signal") {
            if let Some(sig) = args.get(index) {
                signal_is_zero = is_zero_signal(sig);
                index += 1;
            }
            continue;
        }
        if let Some(sig) = arg.strip_prefix("--signal=") {
            signal_is_zero = is_zero_signal(sig);
            continue;
        }
        if matches!(arg, "-r" | "--regexp") {
            regexp = true;
            continue;
        }
        if VALUE_FLAGS.contains(&arg) {
            index += 1;
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            let rest = &arg[1..];
            if is_uppercase_or_numeric_signal(rest) {
                signal_is_zero = is_zero_signal(rest);
            }
            continue;
        }
        names.push(arg);
    }

    if signal_is_zero {
        return None;
    }
    for name in names {
        let norm = normalize_proc_name(name);
        let matched = if regexp {
            pkill_pattern_matches_protected(name, false, false, protected)
        } else if protected.names.contains(&norm) {
            Some(norm)
        } else {
            None
        };
        if let Some(matched) = matched {
            return Some(Violation {
                program: "killall".into(),
                detail: format!(
                    "target `{name}` matches protected session/terminal process `{matched}`"
                ),
                target_pid: None,
            });
        }
    }
    None
}

fn check_flatpak_kill(args: &[String], protected: &ProtectedSet) -> Option<Violation> {
    let sub_idx = flatpak_subcommand(args)?;
    if !args.get(sub_idx)?.eq_ignore_ascii_case("kill") {
        return None;
    }
    for arg in &args[sub_idx + 1..] {
        if arg.starts_with('-') {
            continue;
        }
        let app = arg.trim().to_ascii_lowercase();
        if protected.flatpak_apps.contains(&app) {
            return Some(Violation {
                program: "flatpak kill".into(),
                detail: format!(
                    "target `{arg}` is the Flatpak app hosting this session's terminal"
                ),
                target_pid: None,
            });
        }
    }
    None
}

/// What a `taskkill` target flag names.
#[derive(Clone, Copy)]
enum TaskkillTarget {
    Pid,
    Image,
}

fn check_taskkill(args: &[String], protected: &ProtectedSet) -> Option<Violation> {
    let mut index = 0;
    while index < args.len() {
        let raw = args[index].as_str();
        let lower = raw.to_ascii_lowercase();
        index += 1;
        let (target, value) = if let Some(val) = lower
            .strip_prefix("/pid:")
            .or_else(|| lower.strip_prefix("-pid:"))
        {
            (TaskkillTarget::Pid, Some(val.to_string()))
        } else if matches!(lower.as_str(), "/pid" | "-pid") {
            let val = args.get(index).cloned();
            index += 1;
            (TaskkillTarget::Pid, val)
        } else if let Some(val) = lower
            .strip_prefix("/im:")
            .or_else(|| lower.strip_prefix("-im:"))
        {
            (TaskkillTarget::Image, Some(val.to_string()))
        } else if matches!(lower.as_str(), "/im" | "-im") {
            let val = args.get(index).cloned();
            index += 1;
            (TaskkillTarget::Image, val)
        } else {
            continue;
        };
        let Some(val) = value else {
            continue;
        };
        match target {
            TaskkillTarget::Pid => {
                if let Ok(pid) = val.trim().parse::<u32>() {
                    if let Some(name) = protected.pids.get(&pid) {
                        return Some(Violation {
                        program: "taskkill".into(),
                        detail: format!(
                            "target PID {pid} (`{name}`) is an ancestor/hosting process of this session"
                        ),
                        target_pid: Some(pid),
                    });
                    }
                }
            }
            TaskkillTarget::Image => {
                let norm = normalize_proc_name(&val);
                if protected.names.contains(&norm) {
                    return Some(Violation {
                        program: "taskkill".into(),
                        detail: format!(
                            "image `{val}` matches protected session/terminal process `{norm}`"
                        ),
                        target_pid: None,
                    });
                }
            }
        }
    }
    None
}

fn collect_comma_values(args: &[String], index: &mut usize) -> Vec<String> {
    let mut values = Vec::new();
    while let Some(token) = args.get(*index) {
        if token.starts_with('-') && values.is_empty() {
            break;
        }
        *index += 1;
        let continues = token.ends_with(',');
        for part in token.split(',') {
            let cleaned = part.trim().trim_matches(&['\'', '"'][..]);
            if !cleaned.is_empty() {
                values.push(cleaned.to_string());
            }
        }
        if !continues {
            break;
        }
    }
    values
}

fn check_stop_process(
    program: &str,
    args: &[String],
    protected: &ProtectedSet,
) -> Option<Violation> {
    let mut index = 0;
    while index < args.len() {
        let raw = args[index].as_str();
        let lower = raw.to_ascii_lowercase();
        index += 1;
        if matches!(lower.as_str(), "-id" | "-pid") {
            for val in collect_comma_values(args, &mut index) {
                if let Ok(pid) = val.parse::<u32>() {
                    if let Some(name) = protected.pids.get(&pid) {
                        return Some(Violation {
                            program: program.into(),
                            detail: format!(
                                "target PID {pid} (`{name}`) is an ancestor/hosting process of this session"
                            ),
                            target_pid: Some(pid),
                        });
                    }
                }
            }
            continue;
        }
        if matches!(lower.as_str(), "-name" | "-processname") {
            for val in collect_comma_values(args, &mut index) {
                let norm = normalize_proc_name(&val);
                if protected.names.contains(&norm) {
                    return Some(Violation {
                        program: program.into(),
                        detail: format!(
                            "target `{val}` matches protected session/terminal process `{norm}`"
                        ),
                        target_pid: None,
                    });
                }
            }
            continue;
        }
        if raw.starts_with('-') {
            continue;
        }
        for part in raw.split(',') {
            if let Ok(pid) = part.trim().parse::<u32>() {
                if let Some(name) = protected.pids.get(&pid) {
                    return Some(Violation {
                        program: program.into(),
                        detail: format!(
                            "target PID {pid} (`{name}`) is an ancestor/hosting process of this session"
                        ),
                        target_pid: Some(pid),
                    });
                }
            }
        }
    }
    None
}

/// Evaluate one invocation's words against `protected`.
pub(super) fn finding_for_words(words: &[String], protected: &ProtectedSet) -> Option<Violation> {
    let words = real_command(words);
    let head = program_name(words.first()?);
    let args = &words[1..];
    match head.as_str() {
        "kill" => check_posix_kill(args, protected),
        "pkill" => check_pkill(args, protected),
        "killall" => check_killall(args, protected),
        "flatpak" => check_flatpak_kill(args, protected),
        "taskkill" => check_taskkill(args, protected),
        "stop-process" | "spps" => check_stop_process(&words[0], args, protected),
        _ => None,
    }
}

/// Pure script-level check against an injected `ProtectedSet` (used by tests
/// and by [`self_kill_reason`]).
pub(super) fn finding_for_script(script: &Script, protected: &ProtectedSet) -> Option<Violation> {
    script
        .invocations
        .iter()
        .find_map(|invocation| finding_for_words(&rule_words(invocation), protected))
}

pub(super) fn format_denial(violation: &Violation, protected: &ProtectedSet) -> String {
    let impact = if protected.in_remote_session {
        "terminating it would kill the user's terminal and drop the active `clud remote connect` session"
    } else {
        "terminating it would kill this agent session or its hosting terminal"
    };
    let advice = match violation.target_pid {
        Some(pid) => format!(
            "Keep PID {pid} alive and target only the specific child process you spawned."
        ),
        None => "Target only the specific child PID you spawned instead of signalling an ancestor or session-wide group.".into(),
    };
    format!(
        "[{SELF_KILL_RULE_ID}] Refused `{}`: {} — {impact} (#3188). {advice} Override: real env {BAD_CMD_OVERRIDE_ENV}=\"{SELF_KILL_RULE_ID}:<reason>\".",
        violation.program, violation.detail
    )
}

/// Script-level built-in guard (#3188): refuses commands that kill an ancestor
/// process or hosting terminal unless an audited override accepts it.
pub(super) fn self_kill_reason(
    script: &Script,
    command_text: &str,
    evaluation: &mut CommandEvaluation,
) -> Option<String> {
    let has_kill = script
        .invocations
        .iter()
        .any(|invocation| is_kill_invocation(&rule_words(invocation)));
    if !has_kill {
        return None;
    }
    let protected = capture_live_protected_set();
    let violation = finding_for_script(script, &protected)?;
    if let Some(override_reason) = accepted_override_reason(SELF_KILL_RULE_ID) {
        evaluation.log_messages.push(format!(
            "BAD_CMD_OVERRIDE accepted rule={SELF_KILL_RULE_ID} reason={override_reason:?} command={command_text:?}"
        ));
        return None;
    }
    Some(format_denial(&violation, &protected))
}
