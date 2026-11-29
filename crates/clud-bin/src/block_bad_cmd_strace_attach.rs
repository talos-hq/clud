//! talos-hq/clud#2998: refuse a `strace`/`ltrace` attach that stops every
//! syscall of its tracees.
//!
//! `-e trace=` only filters what strace *prints*. Without `--seccomp-bpf`
//! every tracee still stops on every syscall and waits for the one tracer
//! to resume it. On 2026-11-28 an agent attached `strace -p` to ~240 user
//! processes (every shell, agent and `uv`) under load ~135; the nice-19
//! tracer became the bottleneck for all of them and interactive terminals
//! fell below one keystroke a second until it was killed. Launch mode
//! (`strace -f ./cmd`) traces only what it starts and is left alone.
//! `perf trace` is not covered: it reads syscalls through tracepoints and
//! does not stop its targets.

use super::block_bad_cmd_wait_scan::peel_wrappers;
use super::*;
use crate::shell_ast::Script;

/// Rule id for `CLUD_BAD_CMD_OVERRIDE=strace-attach-unfiltered:<reason>`.
pub(super) const STRACE_ATTACH_RULE_ID: &str = "strace-attach-unfiltered";

/// Most attach targets allowed even with `--seccomp-bpf`.
const MAX_ATTACH_TARGETS: usize = 8;

/// What to use instead, named in every refusal.
const STRACE_REPLACEMENT: &str = "Attach to one root with a kernel-side filter: `strace --seccomp-bpf -f -e trace=<syscalls> -p <root pid>`. To hunt a signal system-wide, use auditd (`auditctl -a always,exit -F arch=b64 -S kill,tkill,tgkill,pidfd_send_signal`) or bpftrace, which do not stop the processes they watch.";

/// strace short options that take a value (`-p 1`, `-p1`, `-fp1`).
const STRACE_VALUE_SHORT: &str = "abeEIoOpPsSuUX";
/// strace long options that take a value as the next word.
const STRACE_VALUE_LONG: &[&str] = &[
    "--attach",
    "--output",
    "--trace",
    "--signal",
    "--status",
    "--user",
    "--env",
    "--string-limit",
    "--columns",
    "--trace-path",
    "--trace-fds",
    "--inject",
    "--fault",
    "--const-print-style",
    "--summary-columns",
    "--summary-sort-by",
    "--argv0",
];
/// ltrace short options that take a value.
const LTRACE_VALUE_SHORT: &str = "aADeFlnopsuwx";
const LTRACE_VALUE_LONG: &[&str] = &["--output", "--library", "--indent", "--align"];

/// How a tracer was asked to attach.
#[derive(Debug, Default, PartialEq, Eq)]
struct Attach {
    /// Literal targets counted; `usize::MAX` for a command substitution,
    /// whose target count is unbounded.
    targets: usize,
    seccomp: bool,
}

fn count_targets(value: &str) -> usize {
    if value.contains("$(") || value.contains('`') {
        return usize::MAX;
    }
    value
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .count()
        .max(1)
}

/// Parse a tracer's options up to the traced command. `None` when it does
/// not attach.
fn parse_attach(arguments: &[String], value_short: &str, value_long: &[&str]) -> Option<Attach> {
    let mut attach = Attach::default();
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        index += 1;
        if argument == "--" || !argument.starts_with('-') || argument == "-" {
            break; // the launched command starts here
        }
        if let Some(long) = argument.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (long, None),
            };
            if name == "seccomp-bpf" {
                attach.seccomp = true;
                continue;
            }
            let takes_value = value_long.contains(&format!("--{name}").as_str());
            let value = match inline {
                Some(value) => Some(value),
                None if takes_value => {
                    index += 1;
                    arguments.get(index - 1).cloned()
                }
                None => None,
            };
            if name == "attach" {
                attach.targets = attach
                    .targets
                    .saturating_add(value.as_deref().map_or(1, count_targets));
            }
            continue;
        }
        let flags: Vec<char> = argument[1..].chars().collect();
        for (position, flag) in flags.iter().enumerate() {
            if !value_short.contains(*flag) {
                continue;
            }
            let rest: String = flags[position + 1..].iter().collect();
            let value = if rest.is_empty() {
                index += 1;
                arguments.get(index - 1).cloned()
            } else {
                Some(rest)
            };
            if *flag == 'p' {
                attach.targets = attach
                    .targets
                    .saturating_add(value.as_deref().map_or(1, count_targets));
            }
            break;
        }
    }
    (attach.targets > 0).then_some(attach)
}

/// Strip wrappers, `sudo` included, until the real program is first.
fn real_command(words: &[String]) -> Vec<String> {
    let mut words = peel_wrappers(words).words;
    for _ in 0..4 {
        if words.first().map(|word| program_name(word)).as_deref() != Some("sudo") {
            break;
        }
        let Some(inner) = unwrap_sudo(&words) else {
            break;
        };
        words = peel_wrappers(inner).words;
    }
    words
}

/// The refusal text for one invocation's words, if it attaches unsafely.
fn finding(words: &[String]) -> Option<String> {
    let words = real_command(words);
    let head = program_name(words.first()?);
    let arguments = &words[1..];
    match head.as_str() {
        "strace" => {
            let attach = parse_attach(arguments, STRACE_VALUE_SHORT, STRACE_VALUE_LONG)?;
            if !attach.seccomp {
                Some("an `strace` attach without `--seccomp-bpf`: `-e trace=` only filters what is printed, so every tracee still stops on every syscall and waits for the one tracer".to_string())
            } else if attach.targets > MAX_ATTACH_TARGETS {
                Some(format!("an `strace` attach to more than {MAX_ATTACH_TARGETS} targets, which serialises all of them behind one tracer"))
            } else {
                None
            }
        }
        "ltrace" => {
            parse_attach(arguments, LTRACE_VALUE_SHORT, LTRACE_VALUE_LONG)?;
            Some(format!("an `ltrace` attach: ltrace has no `--seccomp-bpf` equivalent, so every tracee stops for the one tracer (the {MAX_ATTACH_TARGETS}-target limit applies too)"))
        }
        _ => None,
    }
}

/// The refusal for an unfiltered tracer attach, unless an audited
/// `CLUD_BAD_CMD_OVERRIDE=strace-attach-unfiltered:<reason>` accepts it.
pub(super) fn strace_attach_reason(
    script: &Script,
    command_text: &str,
    evaluation: &mut CommandEvaluation,
) -> Option<String> {
    let what = script
        .invocations
        .iter()
        .find_map(|invocation| finding(&rule_words(invocation)))?;
    if let Some(override_reason) = accepted_override_reason(STRACE_ATTACH_RULE_ID) {
        evaluation.log_messages.push(format!(
            "BAD_CMD_OVERRIDE accepted rule={STRACE_ATTACH_RULE_ID} reason={override_reason:?} command={command_text:?}"
        ));
        return None;
    }
    Some(format!(
        "[{STRACE_ATTACH_RULE_ID}] Refused {what} (#2998). {STRACE_REPLACEMENT} Override: real env {BAD_CMD_OVERRIDE_ENV}=\"{STRACE_ATTACH_RULE_ID}:<reason>\"."
    ))
}
