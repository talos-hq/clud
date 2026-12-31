//! Bounded ghd waits for the gh shim (#3216).

use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::dispatch::GhSession;
use crate::subprocess::{capture_separate, CapturedOutput};

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(30);
const WAIT_TIMEOUT: &str = "1800";
const WAIT_PROCESS_TIMEOUT: Duration = Duration::from_secs(1830);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Pr,
    Run,
}

struct Watch<'a> {
    kind: Kind,
    id: &'a str,
    repo: Option<&'a str>,
    exit_status: bool,
}

impl<'a> Watch<'a> {
    fn parse(words: &'a [&str], fail_fast_enabled: bool) -> Option<Self> {
        let (kind, rest) = match words {
            ["pr", "checks", rest @ ..] if fail_fast_enabled => (Kind::Pr, rest),
            ["run", "watch", rest @ ..] => (Kind::Run, rest),
            _ => return None,
        };
        let mut id = None;
        let mut repo = None;
        let mut watching = kind == Kind::Run;
        let mut exit_status = false;
        let mut repo_next = false;
        for &word in rest {
            match word {
                _ if repo_next => {
                    repo = Some(word);
                    repo_next = false;
                }
                "--watch" if kind == Kind::Pr => watching = true,
                "--fail-fast" if kind == Kind::Pr => exit_status = true,
                "--exit-status" if kind == Kind::Run => exit_status = true,
                "--repo" | "-R" if repo.is_none() => repo_next = true,
                _ if repo.is_none() && word.starts_with("--repo=") => repo = Some(&word[7..]),
                _ if repo.is_none() && word.starts_with("-R") && word.len() > 2 => {
                    repo = Some(&word[2..]);
                }
                _ if id.is_none() && numeric_id(word) => id = Some(word),
                _ => return None,
            }
        }
        (watching && !repo_next).then_some(Self {
            kind,
            id: id?,
            repo,
            exit_status,
        })
    }
}

fn numeric_id(word: &str) -> bool {
    word.bytes().all(|byte| byte.is_ascii_digit()) && word.parse::<i64>().is_ok_and(|id| id > 0)
}

fn repository(value: &str) -> bool {
    let valid = |part: &str| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    };
    value
        .split_once('/')
        .is_some_and(|(owner, repo)| valid(owner) && valid(repo))
}

fn argv(exe: &Path, args: &[&str]) -> Option<Vec<String>> {
    Some(
        std::iter::once(exe.to_str()?)
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect(),
    )
}

fn supported_version(stdout: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(stdout) else {
        return false;
    };
    let mut words = text.split_whitespace();
    if words.next() != Some("ghd") {
        return false;
    }
    let Some(version) = words.next() else {
        return false;
    };
    let version = version.split('+').next().unwrap_or_default();
    let (core, pre) = version
        .split_once('-')
        .map_or((version, None), |(core, pre)| (core, Some(pre)));
    let parts = core
        .split('.')
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>();
    matches!(parts.as_deref(), Ok([major, minor, patch]) if
        (*major, *minor, *patch) >= (0, 3, 0)
        && (pre.is_none() || (*major, *minor, *patch) > (0, 3, 0)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repository {
    name_with_owner: String,
    url: String,
}

fn default_repo(gh: &Path) -> Option<String> {
    let output = capture_separate(
        argv(gh, &["repo", "view", "--json", "nameWithOwner,url"])?,
        SNAPSHOT_TIMEOUT,
    )
    .ok()?;
    if output.exit != 0 {
        return None;
    }
    let repo: Repository = serde_json::from_slice(&output.stdout).ok()?;
    repo.url
        .starts_with("https://github.com/")
        .then_some(repo.name_with_owner)
}

pub(super) fn run(session: &GhSession, args: &[OsString]) -> Option<i32> {
    let ghd = session.ghd_for_wait()?;
    let words: Vec<_> = args
        .iter()
        .map(|word| word.to_str())
        .collect::<Option<_>>()?;
    let request = Watch::parse(&words, session.fail_fast)?;
    if !session.github_dot_com {
        return None;
    }
    let version = capture_separate(argv(ghd, &["--version"])?, PROBE_TIMEOUT).ok()?;
    if version.exit != 0 || !supported_version(&version.stdout) {
        return None;
    }
    let repo = request
        .repo
        .map(str::to_owned)
        .or_else(|| default_repo(&session.target))?;
    if !repository(&repo) {
        return None;
    }
    let target = format!("{repo}#{}", request.id);
    let args = match request.kind {
        Kind::Pr => argv(ghd, &["pr-wait", &target, "--timeout", WAIT_TIMEOUT]),
        Kind::Run => argv(
            ghd,
            &[
                "wait",
                "run",
                &target,
                "--until",
                "completed",
                "--timeout",
                WAIT_TIMEOUT,
            ],
        ),
    }?;
    let deadline = Instant::now() + WAIT_PROCESS_TIMEOUT;
    let result = capture_separate(args, WAIT_PROCESS_TIMEOUT).ok()?;
    match request.kind {
        Kind::Pr => pr_result(&session.target, &request, &repo, &words, &result, deadline),
        Kind::Run => run_result(&request, &result),
    }
}

crate::wire_enum::wire_enum! {
    /// gh's summary of one check. Any other bucket is settled and not failed.
    enum CheckBucket {
        Fail = "fail",
        Pending = "pending",
    }
}

#[derive(Deserialize)]
struct Check {
    bucket: CheckBucket,
    name: String,
    link: String,
}

fn pr_result(
    gh: &Path,
    request: &Watch<'_>,
    repo: &str,
    words: &[&str],
    result: &CapturedOutput,
    deadline: Instant,
) -> Option<i32> {
    if result.exit == 4 || result.error.is_some() {
        eprintln!("clud gh shim: ghd PR-check wait reached its deadline");
        return Some(8);
    }
    if !matches!(result.exit, 0 | 3 | 10) {
        return None;
    }
    // A decisive PR result can precede the end of advisory checks, or be
    // caused by a queue/PR event. Ask gh for the actual check buckets once.
    let snapshot = capture_separate(
        argv(
            gh,
            &[
                "pr",
                "checks",
                request.id,
                "-R",
                repo,
                "--json",
                "bucket,name,link",
            ],
        )?,
        SNAPSHOT_TIMEOUT.min(deadline.saturating_duration_since(Instant::now())),
    )
    .ok()?;
    if snapshot.exit != 0 {
        return continue_pr_checks(gh, words, deadline);
    }
    let checks: Vec<Check> = serde_json::from_slice(&snapshot.stdout).ok()?;
    let failed = checks.iter().any(|check| check.bucket == CheckBucket::Fail);
    if checks.is_empty()
        || ((!request.exit_status || !failed)
            && checks
                .iter()
                .any(|check| check.bucket == CheckBucket::Pending))
    {
        return continue_pr_checks(gh, words, deadline);
    }
    for check in checks {
        println!("{}\t{}\t{}", check.name, check.bucket, check.link);
    }
    Some(i32::from(failed))
}

fn continue_pr_checks(gh: &Path, words: &[&str], deadline: Instant) -> Option<i32> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Some(8);
    }
    let result = capture_separate(argv(gh, words)?, remaining).ok()?;
    print!("{}", String::from_utf8_lossy(&result.stdout));
    eprint!("{}", String::from_utf8_lossy(&result.stderr));
    Some(if result.error.is_some() {
        8
    } else {
        result.exit
    })
}

crate::wire_enum::wire_enum! {
    /// ghd's run state. Only `completed` settles a wait.
    enum RunState {
        Completed = "completed",
    }
}

#[derive(Deserialize)]
struct RunResult {
    state: RunState,
    conclusion: Option<String>,
}

fn run_result(request: &Watch<'_>, result: &CapturedOutput) -> Option<i32> {
    if result.exit == 4 || result.error.is_some() {
        eprintln!("clud gh shim: ghd Actions run wait reached its deadline");
        return Some(124);
    }
    let report: RunResult = serde_json::from_slice(&result.stdout).ok()?;
    if report.state != RunState::Completed || !matches!(result.exit, 0 | 10) {
        return None;
    }
    let conclusion = report.conclusion.as_deref()?;
    println!("Run {} completed with '{conclusion}'", request.id);
    Some(i32::from(request.exit_status && conclusion != "success"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_state_keeps_unknown_text() {
        crate::wire_enum::assert_wire_round_trip(RunState::known());
        crate::wire_enum::assert_wire_round_trip(CheckBucket::known());
    }

    #[test]
    fn accepts_release_versions_with_the_wait_command() {
        for banner in ["ghd 0.3.0 (linux)", "ghd 0.3.1", "ghd 1.0.0+build"] {
            assert!(supported_version(banner.as_bytes()), "{banner}");
        }
        for banner in [
            "ghd 0.2.9",
            "ghd 0.3.0-rc.1",
            "ghd 0.foo.3.0",
            "other 1.0.0",
        ] {
            assert!(!supported_version(banner.as_bytes()), "{banner}");
        }
    }

    #[test]
    fn only_numeric_unfiltered_watch_commands_are_eligible() {
        let pr = Watch::parse(&["pr", "checks", "2", "--watch", "-R", "o/r"], true).unwrap();
        assert_eq!(pr.id, "2");
        assert_eq!(pr.repo, Some("o/r"));
        for args in [
            &["pr", "checks", "branch", "--watch"][..],
            &["pr", "checks", "2", "--watch", "--json", "name"],
            &["pr", "checks", "2", "--watch", "--required"],
            &["pr", "checks", "2", "--watch", "-i", "3"],
            &["run", "watch"],
        ] {
            assert!(Watch::parse(args, true).is_none(), "{args:?}");
        }
    }
}
