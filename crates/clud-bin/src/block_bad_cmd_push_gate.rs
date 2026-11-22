//! Automatic tree-bound ./push attestation gate (#2897).
//! Detection is cached only for this scan; HEAD and proof are never persisted.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::block_bad_cmd_pr_checks::{command_parts, subcommand};
use super::{block_bad_cmd_shell, ShellDialect};

pub(super) const RULE_ID: &str = "push-gate";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Decision {
    Allow,
    Deny(String),
    ReceiptDeny(String),
}

/// Select attestation or receipt checks per effective project and shell segment.
pub(super) fn evaluate(command: &str, cwd: &Path) -> Option<Decision> {
    evaluate_with(command, cwd, verify_prooft)
}

fn evaluate_with(
    command: &str,
    cwd: &Path,
    mut proof: impl FnMut(&Path) -> Option<bool>,
) -> Option<Decision> {
    if !["push", "create", "ready"]
        .iter()
        .any(|word| command.contains(*word))
    {
        return None;
    }
    if !["push", "create", "ready"]
        .iter()
        .any(|word| command.contains(*word))
    {
        return None;
    }
    let script = block_bad_cmd_shell::parse_command(command, ShellDialect::Posix, Some(cwd));
    let mut roots = HashMap::new();
    let mut detected = false;
    for invocation in &script.invocations {
        let words = block_bad_cmd_shell::rule_words(invocation);
        let Some((program, args)) = command_parts(&words) else {
            continue;
        };
        if !candidate(program, args) || invocation.in_error {
            continue;
        }
        let Some(cwd) = invocation.cwd.as_literal() else {
            continue;
        };
        let Some(root) = command_root(Path::new(cwd), program, args) else {
            continue;
        };
        if !*roots
            .entry(root.clone())
            .or_insert_with(|| is_project(&root))
        {
            // Keep receipt checks scoped to their actual non-push project;
            // an attested sibling command must not suppress this check.
            let command = words
                .iter()
                .map(|s| super::shell_word(s))
                .collect::<Vec<_>>()
                .join(" ");
            match super::block_bad_cmd_pr_checks::evaluate(&command, &root) {
                Some(super::block_bad_cmd_pr_checks::Decision::Deny(reason)) => {
                    return Some(Decision::ReceiptDeny(reason))
                }
                Some(super::block_bad_cmd_pr_checks::Decision::Skipped) => {
                    super::append_log(
                        "PR-CHECKS-OVERRIDE: CLUD_SKIP_PR_CHECKS=1: PR-check gate bypassed",
                    );
                    detected = true;
                }
                Some(super::block_bad_cmd_pr_checks::Decision::Allow) => detected = true,
                None => {}
            }
            continue;
        }
        detected = true;
        if !triggers(program, args, &root) {
            continue;
        }
        let Some(head) = git(&root, &["rev-parse", "HEAD"]) else {
            continue;
        };
        let Some(tree) = git(&root, &["rev-parse", "HEAD^{tree}"]) else {
            continue;
        };
        let Some(trailers) = git(
            &root,
            &[
                "show",
                "-s",
                "--format=%(trailers:key=Local-Gate,valueonly)",
                "HEAD",
            ],
        ) else {
            continue;
        };
        let expected = format!("v1 tree={tree}");
        let attested = trailers.lines().any(|line| line.trim() == expected);
        if attested && proof(&root).unwrap_or(true) {
            continue;
        }
        if super::accepted_override_reason(RULE_ID).is_some() {
            continue;
        }
        return Some(Decision::Deny(format!(
            "PUSH-GATE: This repo pushes through `./push` (ci.yml GATE-014): it runs the local \
             gate (soldr lint: fmt, clippy, Dylint; host tests), stamps the attestation, pushes \
             and opens the PR. Run `./push` (or `./push --no-pr`). HEAD {head} has no valid \
             attestation for tree {tree}.{}",
            super::override_hint(RULE_ID)
        )));
    }
    detected.then_some(Decision::Allow)
}

fn is_project(root: &Path) -> bool {
    let executable = root
        .join("push")
        .metadata()
        .is_ok_and(|meta| meta.is_file() && crate::platform::grind_scripts::is_executable(&meta));
    executable
        && (root.join("ci-attestations.yml").is_file()
            || std::fs::read_to_string(root.join("local-gate.toml"))
                .ok()
                .and_then(|text| text.parse::<toml::Value>().ok())
                .is_some_and(|policy| policy.get("gate").is_some_and(toml::Value::is_table)))
}

fn candidate(program: &str, args: &[String]) -> bool {
    match program {
        "git" => subcommand(args, &["-C", "-c", "--git-dir", "--work-tree"])
            .is_some_and(|(verb, _)| verb == "push"),
        "gh" => subcommand(args, &["-R", "--repo"]).is_some_and(|(verb, tail)| {
            verb == "pr"
                && tail
                    .first()
                    .is_some_and(|s| matches!(s.as_str(), "create" | "ready"))
        }),
        _ => false,
    }
}

// Let Git interpret its own global path options, including repeated -C.
fn command_root(cwd: &Path, program: &str, args: &[String]) -> Option<PathBuf> {
    let mut query = Vec::new();
    if program == "git" {
        let (_, tail) = subcommand(args, &["-C", "-c", "--git-dir", "--work-tree"])?;
        query.extend(
            args[..args.len() - tail.len() - 1]
                .iter()
                .map(String::as_str),
        );
    }
    query.extend(["rev-parse", "--show-toplevel"]);
    git(cwd, &query).map(PathBuf::from)
}

fn triggers(program: &str, args: &[String], root: &Path) -> bool {
    let flags = if program == "git" {
        &["-C", "-c", "--git-dir", "--work-tree"][..]
    } else {
        &["-R", "--repo"][..]
    };
    let Some((verb, tail)) = subcommand(args, flags) else {
        return false;
    };
    if program == "gh" {
        return verb == "pr"
            && tail
                .first()
                .is_some_and(|s| matches!(s.as_str(), "create" | "ready"));
    }
    verb == "push" && branch_push(tail, root)
}

fn branch_push(args: &[String], root: &Path) -> bool {
    if args.iter().any(|a| matches!(a.as_str(), "--delete" | "-d")) {
        return false;
    }
    let positionals = push_positionals(args);
    let remote = positionals.first().copied().unwrap_or("origin");
    let default = git(
        root,
        &[
            "symbolic-ref",
            "--short",
            &format!("refs/remotes/{remote}/HEAD"),
        ],
    )
    .and_then(|s| {
        s.strip_prefix(format!("{remote}/").as_str())
            .map(str::to_owned)
    });
    let refs = positionals.get(1..).unwrap_or_default();
    if refs.is_empty() {
        if args
            .iter()
            .any(|s| matches!(s.as_str(), "--all" | "--branches" | "--mirror"))
        {
            return true;
        }
        if args.iter().any(|s| s == "--tags") {
            return false;
        }
        let branch = git(root, &["rev-parse", "--symbolic-full-name", "@{push}"])
            .map(|s| {
                s.trim_start_matches(format!("refs/remotes/{remote}/").as_str())
                    .to_owned()
            })
            .or_else(|| git(root, &["symbolic-ref", "--short", "HEAD"]));
        return default.is_none() || branch.as_deref() != default.as_deref();
    }
    let mut refs = refs.iter();
    while let Some(spec) = refs.next() {
        if *spec == "tag" {
            refs.next();
            continue;
        }
        if branch_refspec(spec, root, default.as_deref()) {
            return true;
        }
    }
    false
}

fn push_positionals(args: &[String]) -> Vec<&str> {
    let mut result = Vec::new();
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        match arg.as_str() {
            "--receive-pack" | "--exec" | "--push-option" | "-o" => i += 2,
            "--repo" => {
                if let Some(remote) = args.get(i + 1) {
                    result.insert(0, remote.as_str());
                }
                i += 2;
            }
            a if a.starts_with("--repo=") => {
                result.insert(0, &a[7..]);
                i += 1;
            }
            a if a.starts_with('-') => i += 1,
            _ => {
                result.push(arg.as_str());
                i += 1;
            }
        }
    }
    result
}

fn branch_refspec(spec: &str, root: &Path, default: Option<&str>) -> bool {
    let spec = spec.trim_start_matches('+');
    if spec == ":" {
        return true;
    }
    let (src, dest) = spec.split_once(':').unwrap_or((spec, spec));
    if src.is_empty() || dest.starts_with("refs/tags/") {
        return false;
    }
    let tag_only = !spec.contains(':')
        && !src.starts_with("refs/")
        && git(root, &["show-ref", "--verify", &format!("refs/tags/{src}")]).is_some()
        && git(
            root,
            &["show-ref", "--verify", &format!("refs/heads/{src}")],
        )
        .is_none();
    let dest = if dest == "HEAD" {
        git(root, &["symbolic-ref", "--short", "HEAD"]).unwrap_or_else(|| dest.to_owned())
    } else {
        dest.trim_start_matches("refs/heads/").to_owned()
    };
    !tag_only && default.is_none_or(|d| dest != d)
}

/// All external calls have a deadline, including git on broken/networked filesystems.
fn git(root: &Path, args: &[&str]) -> Option<String> {
    let mut argv = vec!["git".into(), "-C".into(), root.display().to_string()];
    argv.extend(args.iter().map(|s| (*s).to_owned()));
    let output = crate::subprocess::capture_separate(argv, Duration::from_secs(2)).ok()?;
    (output.exit == 0).then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// None means prooft is absent; an installed but failing verifier denies.
fn verify_prooft(root: &Path) -> Option<bool> {
    let path = std::env::var("PATH").unwrap_or_default();
    let prooft = crate::shim_resolve::which("prooft", &path)?;
    let argv = vec![
        prooft.display().to_string(),
        "-C".into(),
        root.display().to_string(),
        "verify".into(),
        "--json".into(),
        "HEAD".into(),
    ];
    Some(
        crate::subprocess::capture_separate(argv, Duration::from_secs(2))
            .ok()
            .is_some_and(|output| {
                output.exit == 0 && output.error.is_none() && lint_gates_valid(&output.stdout)
            }),
    )
}

fn lint_gates_valid(bytes: &[u8]) -> bool {
    let Ok(rows) = serde_json::from_slice::<Vec<serde_json::Value>>(bytes) else {
        return false;
    };
    let mut found = false;
    for row in rows {
        let Some(gate) = row.get("gate").and_then(serde_json::Value::as_str) else {
            return false;
        };
        let parts: Vec<_> = gate.split('/').collect();
        if parts.len() == 3 && parts[0] == "rust" && matches!(parts[2], "fmt" | "clippy" | "dylint")
        {
            found = true;
            if row.get("state").and_then(serde_json::Value::as_str) != Some("valid") {
                return false;
            }
        }
    }
    found
}

#[cfg(test)]
#[path = "block_bad_cmd_push_gate_tests.rs"]
mod block_bad_cmd_push_gate_tests;
