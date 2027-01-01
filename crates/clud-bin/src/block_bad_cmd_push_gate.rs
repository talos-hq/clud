//! Plain-push gate: in a repository that ships an executable `./push`, refuse a
//! plain `git push` of the current branch and name the `./push` command that
//! does the same thing. A plain push carries no lint proof, so CI lints
//! everything again.
//!
//! The rule only fires when `./push` can express the push exactly: to `origin`,
//! of the checked-out branch, under its own name. Everything else (tags,
//! deletion, other remotes or branches, unknown flags, words only known at run
//! time) is allowed. Only the agent's own command is read, so the `git push`
//! that `./push` or soldr runs is never seen.
//!
//! **Fail open**, like the rest of `block_bad_cmd`. Not a security boundary.

use std::path::{Path, PathBuf};

use super::{git_invocation_target, parse_command, rule_words, ShellDialect};
use crate::platform::grind_scripts::is_executable;
use crate::shell_ast::Invocation;

/// Set to a reason, for one command, to push without `./push`.
pub(super) const PLAIN_PUSH_ENV: &str = "CLUD_PLAIN_PUSH";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Decision {
    Allow,
    /// Allowed only because of [`PLAIN_PUSH_ENV`]; the caller logs the reason.
    Skipped(String),
    Deny(String),
}

/// The directory a `git` or `gh` statement works in, read from the command
/// itself (`git -C DIR`, `cd DIR &&`, `(cd DIR && …)`). `None` when that is
/// only known at run time: the session's directory is then some other
/// repository as likely as not, so no rule may judge the push by it. Shared
/// with the PR-check gate.
pub(super) fn statement_dir(invocation: &Invocation, words: &[String]) -> Option<PathBuf> {
    let git = words.iter().any(|word| {
        let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
        name == "git" || name == "git.exe"
    });
    // `-C "$DIR"` keeps the source text as a word; it is not a directory name.
    let before_push = invocation
        .words
        .iter()
        .take_while(|value| value.as_literal() != Some("push"));
    if git && before_push.into_iter().any(|value| value.is_unknown()) {
        return None;
    }
    if git {
        return git_invocation_target(invocation, words, |verb| verb == "push")
            .ok()
            .flatten();
    }
    invocation.cwd.as_literal().map(PathBuf::from)
}

/// What the rule needs to know about the checkout a push runs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Checkout {
    pub branch: String,
    /// The remote a `git push` without one would use.
    pub default_remote: String,
    /// Whether this `./push` takes `--replace-remote-head SHA`.
    pub exact_lease: bool,
}

/// The `./push` arguments that do what `git push <args>` does, or `None` when
/// `./push` cannot express it.
pub(super) fn replacement(args: &[String], checkout: &Checkout) -> Option<Vec<String>> {
    let mut positional = Vec::new();
    let mut replace_head = None;
    for arg in args {
        match arg.as_str() {
            "-u"
            | "--set-upstream"
            | "-f"
            | "--force"
            | "--force-with-lease"
            | "--force-if-includes"
            | "--no-verify"
            | "-q"
            | "--quiet"
            | "-v"
            | "--verbose"
            | "--progress"
            | "--no-progress"
            | "--porcelain"
            | "--atomic" => {}
            other => {
                if let Some(lease) = other.strip_prefix("--force-with-lease=") {
                    match lease.split_once(':') {
                        None => {}
                        Some((_, sha)) if is_full_sha(sha) && checkout.exact_lease => {
                            replace_head = Some(sha.to_string());
                        }
                        Some(_) => return None,
                    }
                } else if other.starts_with('-') {
                    return None;
                } else {
                    positional.push(other);
                }
            }
        }
    }
    let branch = checkout.branch.as_str();
    if matches!(branch, "" | "HEAD" | "main" | "master") {
        return None;
    }
    let remote = positional
        .first()
        .copied()
        .unwrap_or(checkout.default_remote.as_str());
    if remote != "origin" || positional.len() > 2 {
        return None;
    }
    if let Some(refspec) = positional.get(1) {
        let refspec = refspec.strip_prefix('+').unwrap_or(refspec);
        let (source, target) = refspec.split_once(':').unwrap_or((refspec, refspec));
        let full = format!("refs/heads/{branch}");
        let is_head = |name: &str| name == branch || name == full;
        let source_ok = source == "HEAD" || is_head(source);
        // A bare `HEAD` pushes to the current branch's own name.
        let target_ok = is_head(target) || (target == "HEAD" && source == "HEAD");
        if !source_ok || !target_ok {
            return None;
        }
    }
    // `--no-pr`: a push, and only a push, like the command it replaces.
    let mut flags = vec!["--no-pr".to_string()];
    if let Some(sha) = replace_head {
        flags.push("--replace-remote-head".to_string());
        flags.push(sha);
    }
    Some(flags)
}

fn is_full_sha(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn deny_reason(root: &Path, cwd: &Path, flags: &[String]) -> String {
    let mut command = format!("./push {}", flags.join(" "));
    if root != cwd {
        command = format!("(cd {} && {command})", root.display());
    }
    format!(
        "This repository publishes with ./push, not git push: it lints, stamps the proof that \
         lets CI skip lint, and pushes with a lease. Commit, then run `{command}` (drop --no-pr \
         to open the PR too). Only if ./push fails for a reason outside your change: \
         `{PLAIN_PUSH_ENV}=\"<reason>\" git push ...` (logged; CI then lints everything again)."
    )
}

/// The repository's `./push`, if it is the attesting kind: an executable
/// script at the root that runs prooft. Returns its `exact_lease` support.
fn attesting_push(root: &Path) -> Option<bool> {
    let script = root.join("push");
    let meta = std::fs::metadata(&script).ok()?;
    if !meta.is_file() || !is_executable(&meta) {
        return None;
    }
    let text = std::fs::read_to_string(&script).ok()?;
    if !text.starts_with("#!") || !text.to_ascii_lowercase().contains("prooft") {
        return None;
    }
    let flag = "--replace-remote-head";
    let helper = std::fs::read_to_string(root.join("ci/push.py")).unwrap_or_default();
    Some(text.contains(flag) || helper.contains(flag))
}

fn checkout(cwd: &Path, exact_lease: bool) -> Option<Checkout> {
    let git = |args: &[&str]| {
        crate::worktrees::run_git(cwd, args)
            .ok()
            .map(|out| out.trim().to_string())
            .filter(|out| !out.is_empty())
    };
    let branch = git(&["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    let default_remote = git(&["config", "--get", &format!("branch.{branch}.pushRemote")])
        .or_else(|| git(&["config", "--get", "remote.pushDefault"]))
        .or_else(|| git(&["config", "--get", &format!("branch.{branch}.remote")]))
        .unwrap_or_else(|| "origin".to_string());
    Some(Checkout {
        branch,
        default_remote,
        exact_lease,
    })
}

/// The decision for `command` run in `cwd`. `env_reason` is
/// [`PLAIN_PUSH_ENV`] from the hook's own environment.
pub(super) fn evaluate(
    command: &str,
    cwd: &Path,
    dialect: ShellDialect,
    env_reason: Option<&str>,
) -> Decision {
    if !command.contains("push") {
        return Decision::Allow;
    }
    let mut result = Decision::Allow;
    for invocation in &parse_command(command, dialect, Some(cwd)).invocations {
        let words = rule_words(invocation);
        let Some(git) = words.iter().position(|w| {
            let name = w.rsplit(['/', '\\']).next().unwrap_or(w);
            name == "git" || name == "git.exe"
        }) else {
            continue;
        };
        // Only `git` itself or a transparent wrapper before it, not `echo git push`.
        if !words[..git]
            .iter()
            .all(|w| w.contains('=') || matches!(w.as_str(), "env" | "ghd" | "command"))
        {
            continue;
        }
        let Some(args) = push_args(&words[git + 1..]) else {
            continue;
        };
        let Some(target) = statement_dir(invocation, &words) else {
            continue;
        };
        let Some(root) = crate::worktrees::run_git(&target, &["rev-parse", "--show-toplevel"])
            .ok()
            .map(|out| PathBuf::from(out.trim()))
            .filter(|root| !root.as_os_str().is_empty())
        else {
            continue;
        };
        let Some(exact_lease) = attesting_push(&root) else {
            continue;
        };
        let Some(state) = checkout(&target, exact_lease) else {
            continue;
        };
        let Some(flags) = replacement(args, &state) else {
            continue;
        };
        let reason = invocation
            .env
            .iter()
            .rev()
            .find(|(key, _)| key == PLAIN_PUSH_ENV)
            .and_then(|(_, value)| value.as_literal())
            .or(env_reason)
            .map(str::trim)
            .filter(|reason| !reason.is_empty());
        match reason {
            Some(reason) => result = Decision::Skipped(reason.to_string()),
            None => return Decision::Deny(deny_reason(&root, cwd, &flags)),
        }
    }
    result
}

/// What follows the `push` subcommand, when this `git` call is one.
fn push_args(args: &[String]) -> Option<&[String]> {
    let mut i = 0;
    while let Some(word) = args.get(i) {
        if matches!(word.as_str(), "-C" | "-c" | "--git-dir" | "--work-tree") {
            i += 2;
        } else if word.starts_with('-') {
            i += 1;
        } else {
            return (word == "push").then(|| &args[i + 1..]);
        }
    }
    None
}

#[cfg(test)]
#[path = "block_bad_cmd_push_gate_tests.rs"]
mod block_bad_cmd_push_gate_tests;
