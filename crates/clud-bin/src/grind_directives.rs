//! Mid-run `/grind` directives (#2996): rules the user adds while a run's
//! agents are already working.
//!
//! The main session records a directive with `clud grind-facts directive`,
//! and clud's PreToolUse hook delivers it by refusing each grind agent's next
//! guarded tool call once (`block_bad_cmd_grind_directive`). Nothing here
//! talks to the daemon or the board: the hook already reads the run's facts
//! from `~/.clud/tmp/grind` on every grind-role call, and directives live
//! beside them, so a run without directives costs one failed `open`.
//!
//! Files, all under [`crate::grind_facts::facts_dir`]:
//!
//! - `<session>.directives.jsonl`: append-only, one [`Directive`] per line,
//!   written under the run's `<session>.lock`. It is a separate file, not a
//!   key in the facts JSON, because the router rewrites the facts with the
//!   Write tool several times per run and would drop it.
//! - `<session>.delivered/<agent>-<seq>`: an empty marker meaning that agent
//!   has been shown every directive up to `seq`.
//!
//! `docs/architecture/grind.md` ("Mid-run directives") owns the contract.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::grind_facts::{acquire_task_lock, facts_path_in, valid_session_id, STALE_AFTER};

/// How every delivery starts. The grind agent files and the router skill
/// name this marker, so an agent knows the refusal is a rule, not an error.
pub const MARKER: &str = "[clud grind directive]";

/// Longest directive text, in characters.
pub const MAX_TEXT_CHARS: usize = 2_000;

/// Most directives one run may hold.
pub const MAX_DIRECTIVES: usize = 32;

/// One recorded rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Directive {
    /// 1-based position in the run's directive list.
    pub seq: u64,
    /// When it was recorded, in milliseconds since the Unix epoch.
    pub at_ms: u64,
    /// The rule, as the main session wrote it.
    pub text: String,
}

/// Why [`append`] refused or failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppendError {
    /// The session id is missing or not file-name safe.
    InvalidSession,
    /// The session has no run-facts file, so no grind run is active.
    NoRun,
    /// The text is empty after trimming.
    Empty,
    /// The text has this many characters, over [`MAX_TEXT_CHARS`].
    TooLong(usize),
    /// The run already holds [`MAX_DIRECTIVES`].
    TooMany,
    /// The store could not be read or written.
    Io(String),
}

impl AppendError {
    /// The process exit code: 2 for a refused request, 1 for a failed write.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Io(_) => 1,
            _ => 2,
        }
    }
}

impl std::fmt::Display for AppendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidSession => write!(
                f,
                "{} is missing or invalid; run this from a Claude Code session's shell",
                crate::grind_facts::SESSION_ENV
            ),
            Self::NoRun => f.write_str(
                "no grind run is active in this session; put the rule in the plan instead",
            ),
            Self::Empty => f.write_str("the directive text is empty"),
            Self::TooLong(chars) => write!(
                f,
                "the directive is {chars} characters; the limit is {MAX_TEXT_CHARS}"
            ),
            Self::TooMany => write!(
                f,
                "this run already has {MAX_DIRECTIVES} directives, the limit; finish the run \
                 and put the rules in the next plan"
            ),
            Self::Io(error) => f.write_str(error),
        }
    }
}

/// The directives file for `session_id` under `dir`.
pub fn directives_path_in(dir: &Path, session_id: &str) -> Option<PathBuf> {
    valid_session_id(session_id).then(|| dir.join(format!("{session_id}.directives.jsonl")))
}

/// The directory of delivery markers for `session_id` under `dir`.
fn delivered_dir_in(dir: &Path, session_id: &str) -> Option<PathBuf> {
    valid_session_id(session_id).then(|| dir.join(format!("{session_id}.delivered")))
}

/// `agent_id` as a file-name part. Marker names end in `-<seq>`, so the
/// result never needs to be parsed back apart from that suffix.
fn agent_slug(agent_id: &str) -> String {
    let slug: String = agent_id
        .chars()
        .take(96)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if slug.is_empty() {
        "agent".to_string()
    } else {
        slug
    }
}

/// Every well-formed line of `text`, oldest first. A torn or foreign line is
/// skipped: one bad line must not hide the directives after it.
fn parse(text: &str) -> Vec<Directive> {
    text.lines()
        .filter_map(|line| serde_json::from_str::<Directive>(line).ok())
        .collect()
}

/// Every directive recorded for `session_id`, whatever the file's age.
pub fn read_all(dir: &Path, session_id: &str) -> Vec<Directive> {
    directives_path_in(dir, session_id)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map(|text| parse(&text))
        .unwrap_or_default()
}

/// Record `text` as the run's next directive. `now` stamps it.
pub fn append(
    dir: &Path,
    session_id: Option<&str>,
    text: &str,
    now: SystemTime,
) -> Result<Directive, AppendError> {
    let session_id = session_id.ok_or(AppendError::InvalidSession)?;
    let path = directives_path_in(dir, session_id).ok_or(AppendError::InvalidSession)?;
    let facts = facts_path_in(dir, session_id).ok_or(AppendError::InvalidSession)?;
    if !facts.is_file() {
        return Err(AppendError::NoRun);
    }
    let text = text.trim();
    if text.is_empty() {
        return Err(AppendError::Empty);
    }
    let chars = text.chars().count();
    if chars > MAX_TEXT_CHARS {
        return Err(AppendError::TooLong(chars));
    }
    let lock =
        acquire_task_lock(&dir.join(format!("{session_id}.lock"))).map_err(AppendError::Io)?;
    let result = append_locked(&path, text, now);
    // The OS releases the lock on close; the file stays (see `record_task`).
    drop(lock);
    result
}

fn append_locked(path: &Path, text: &str, now: SystemTime) -> Result<Directive, AppendError> {
    use std::io::Write as _;

    let existing = match std::fs::read_to_string(path) {
        Ok(text) => parse(&text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(AppendError::Io(format!("read {}: {error}", path.display()))),
    };
    if existing.len() >= MAX_DIRECTIVES {
        return Err(AppendError::TooMany);
    }
    let directive = Directive {
        seq: existing.last().map_or(0, |last| last.seq) + 1,
        at_ms: now.duration_since(UNIX_EPOCH).map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        }),
        text: text.to_string(),
    };
    let mut line = serde_json::to_string(&directive).map_err(|e| AppendError::Io(e.to_string()))?;
    line.push('\n');
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| file.write_all(line.as_bytes()))
        .map_err(|error| AppendError::Io(format!("write {}: {error}", path.display())))?;
    Ok(directive)
}

/// The highest `seq` any marker of `agent_id` names; 0 when it has none.
fn delivered_seq(dir: &Path, session_id: &str, agent_id: &str) -> u64 {
    let prefix = format!("{}-", agent_slug(agent_id));
    markers(dir, session_id)
        .into_iter()
        .filter_map(|name| name.strip_prefix(&prefix)?.parse::<u64>().ok())
        .max()
        .unwrap_or(0)
}

/// The file names in the session's marker directory.
fn markers(dir: &Path, session_id: &str) -> Vec<String> {
    delivered_dir_in(dir, session_id)
        .and_then(|markers| std::fs::read_dir(markers).ok())
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// The directives `agent_id` has not been shown yet, oldest first.
///
/// Empty when the session has no directives file, or one older than
/// [`STALE_AFTER`] (a dead run's). The missing-file path is a single failed
/// `open`: the hook pays it on every grind-role tool call.
pub fn pending(dir: &Path, session_id: &str, agent_id: &str, now: SystemTime) -> Vec<Directive> {
    use std::io::Read as _;

    let Some(path) = directives_path_in(dir, session_id) else {
        return Vec::new();
    };
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let age = file
        .metadata()
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|mtime| now.duration_since(mtime).ok())
        .unwrap_or_default();
    let mut text = String::new();
    if age > STALE_AFTER || file.read_to_string(&mut text).is_err() {
        return Vec::new();
    }
    let delivered = delivered_seq(dir, session_id, agent_id);
    parse(&text)
        .into_iter()
        .filter(|directive| directive.seq > delivered)
        .collect()
}

/// Whether this call is the one that delivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// This call delivers the directives up to the claimed `seq`.
    Won,
    /// A concurrent call of the same agent (a parallel tool batch) already
    /// delivers them; this call goes on.
    Lost,
}

/// Mark the directives up to `max_seq` as shown to `agent_id`.
///
/// Only "the marker already exists" is a loss. Any other failure still wins:
/// delivering a directive twice is acceptable, losing one is not.
pub fn claim(dir: &Path, session_id: &str, agent_id: &str, max_seq: u64) -> Claim {
    let Some(markers) = delivered_dir_in(dir, session_id) else {
        return Claim::Won;
    };
    let _ = std::fs::create_dir_all(&markers);
    let marker = markers.join(format!("{}-{max_seq}", agent_slug(agent_id)));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(marker)
    {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Claim::Lost,
        _ => Claim::Won,
    }
}

/// The agents shown directive `seq`, sorted.
fn delivered_to(dir: &Path, session_id: &str, seq: u64) -> Vec<String> {
    let mut agents: Vec<String> = markers(dir, session_id)
        .into_iter()
        .filter_map(|name| {
            let (agent, marked) = name.rsplit_once('-')?;
            (marked.parse::<u64>().ok()? >= seq).then(|| agent.to_string())
        })
        .collect();
    agents.sort();
    agents.dedup();
    agents
}

/// `{"directives": [{seq, at_ms, text, delivered_to}]}` for `session_id`.
pub fn report(dir: &Path, session_id: &str) -> serde_json::Value {
    let directives: Vec<serde_json::Value> = read_all(dir, session_id)
        .into_iter()
        .map(|directive| {
            serde_json::json!({
                "seq": directive.seq,
                "at_ms": directive.at_ms,
                "text": directive.text,
                "delivered_to": delivered_to(dir, session_id, directive.seq),
            })
        })
        .collect();
    serde_json::json!({ "directives": directives })
}

/// Remove the session's directives and delivery markers; missing is fine.
pub fn clear(dir: &Path, session_id: &str) -> std::io::Result<()> {
    let missing_ok = |result: std::io::Result<()>| match result {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    };
    if let Some(path) = directives_path_in(dir, session_id) {
        missing_ok(std::fs::remove_file(path))?;
    }
    if let Some(markers) = delivered_dir_in(dir, session_id) {
        missing_ok(std::fs::remove_dir_all(markers))?;
    }
    Ok(())
}

/// `clud grind-facts directive [--] <text>...`. Returns the exit code.
pub(crate) fn directive_cli(
    args: &[String],
    session_id: Option<&str>,
    dir: &Path,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> i32 {
    let words = match args {
        [first, rest @ ..] if first == "--" => rest,
        other => other,
    };
    match append(dir, session_id, &words.join(" "), SystemTime::now()) {
        Ok(directive) => {
            let _ = writeln!(
                out,
                "directive {} recorded; delivered at each agent's next tool call",
                directive.seq
            );
            0
        }
        Err(error) => {
            let _ = writeln!(err, "clud grind-facts directive: {error}");
            error.exit_code()
        }
    }
}

/// `clud grind-facts directives`. Returns the exit code.
pub(crate) fn directives_cli(
    session_id: Option<&str>,
    dir: &Path,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> i32 {
    let Some(session_id) = session_id.filter(|id| valid_session_id(id)) else {
        let _ = writeln!(
            err,
            "clud grind-facts directives: {}",
            AppendError::InvalidSession
        );
        return 2;
    };
    let _ = writeln!(out, "{}", report(dir, session_id));
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const A: &str = "11111111-aaaa-4bbb-8ccc-000000000001";
    const B: &str = "22222222-aaaa-4bbb-8ccc-000000000002";

    /// A facts directory holding an active run for `session`.
    fn run_dir(session: &str) -> (kernal_api::platform::fs::TemporaryDirectory, PathBuf) {
        let root = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let dir = root.path().join("grind");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(facts_path_in(&dir, session).unwrap(), "{}").unwrap();
        (root, dir)
    }

    fn add(dir: &Path, session: &str, text: &str) -> Directive {
        append(dir, Some(session), text, SystemTime::now()).unwrap()
    }

    #[test]
    fn append_assigns_increasing_seq_and_survives_concurrent_writers() {
        let (_root, dir) = run_dir(A);
        assert_eq!(add(&dir, A, " first rule ").seq, 1);
        assert_eq!(read_all(&dir, A)[0].text, "first rule");
        std::thread::scope(|scope| {
            for i in 0..8 {
                let dir = &dir;
                scope.spawn(move || add(dir, A, &format!("rule {i}")));
            }
        });
        let seqs: Vec<u64> = read_all(&dir, A).iter().map(|d| d.seq).collect();
        assert_eq!(seqs, (1..=9).collect::<Vec<u64>>());
    }

    #[test]
    fn directive_text_limits_are_rejected() {
        let (_root, dir) = run_dir(A);
        let now = SystemTime::now();
        assert_eq!(append(&dir, Some(A), "  \n", now), Err(AppendError::Empty));
        let long = "x".repeat(MAX_TEXT_CHARS + 1);
        assert_eq!(
            append(&dir, Some(A), &long, now),
            Err(AppendError::TooLong(MAX_TEXT_CHARS + 1))
        );
        assert!(append(&dir, Some(A), &"x".repeat(MAX_TEXT_CHARS), now).is_ok());
        for i in 1..MAX_DIRECTIVES {
            add(&dir, A, &format!("rule {i}"));
        }
        assert_eq!(
            append(&dir, Some(A), "one more", now),
            Err(AppendError::TooMany)
        );
        assert_eq!(read_all(&dir, A).len(), MAX_DIRECTIVES);
        assert_eq!(
            append(&dir, None, "x", now),
            Err(AppendError::InvalidSession)
        );
        assert_eq!(
            append(&dir, Some("../x"), "x", now),
            Err(AppendError::InvalidSession)
        );
        assert_eq!(append(&dir, Some(B), "x", now), Err(AppendError::NoRun));
        assert_eq!(AppendError::NoRun.exit_code(), 2);
        assert_eq!(AppendError::Io(String::new()).exit_code(), 1);
    }

    #[test]
    fn pending_is_empty_without_a_file_and_for_a_stale_file() {
        let (_root, dir) = run_dir(A);
        let now = SystemTime::now();
        assert!(pending(&dir, A, "w1", now).is_empty());
        add(&dir, A, "rule");
        assert_eq!(pending(&dir, A, "w1", now).len(), 1);
        let later = now + STALE_AFTER + Duration::from_secs(3_600);
        assert!(pending(&dir, A, "w1", later).is_empty());
        assert!(pending(&dir, "../x", "w1", now).is_empty());
    }

    #[test]
    fn pending_returns_only_directives_after_the_agents_marker() {
        let (_root, dir) = run_dir(A);
        let now = SystemTime::now();
        add(&dir, A, "one");
        add(&dir, A, "two");
        assert_eq!(claim(&dir, A, "old", 2), Claim::Won);
        add(&dir, A, "three");
        let texts = |agent: &str| -> Vec<String> {
            pending(&dir, A, agent, now)
                .into_iter()
                .map(|d| d.text)
                .collect()
        };
        assert_eq!(texts("old"), ["three"]);
        assert_eq!(texts("new"), ["one", "two", "three"]);
        // `old-1` is another agent, not `old` at seq 1.
        assert_eq!(claim(&dir, A, "old-1", 3), Claim::Won);
        assert_eq!(texts("old"), ["three"]);
    }

    #[test]
    fn only_one_concurrent_claim_wins() {
        let (_root, dir) = run_dir(A);
        let claims: Vec<Claim> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| claim(&dir, A, "w1", 1)))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(claims.iter().filter(|c| **c == Claim::Won).count(), 1);
        assert_eq!(claim(&dir, A, "w2", 1), Claim::Won);
    }

    #[test]
    fn a_claim_error_other_than_exists_still_delivers() {
        let (_root, dir) = run_dir(A);
        // A file where the marker directory belongs: the marker cannot be made.
        std::fs::write(delivered_dir_in(&dir, A).unwrap(), "").unwrap();
        assert_eq!(claim(&dir, A, "w1", 1), Claim::Won);
        assert_eq!(claim(&dir, A, "w1", 1), Claim::Won);
        assert_eq!(claim(&dir, "../x", "w1", 1), Claim::Won);
    }

    #[test]
    fn clear_removes_directives_and_markers() {
        let (_root, dir) = run_dir(A);
        std::fs::write(facts_path_in(&dir, B).unwrap(), "{}").unwrap();
        add(&dir, A, "rule");
        add(&dir, B, "other run");
        claim(&dir, A, "w1", 1);
        clear(&dir, A).unwrap();
        assert!(read_all(&dir, A).is_empty());
        assert!(!delivered_dir_in(&dir, A).unwrap().exists());
        assert_eq!(read_all(&dir, B).len(), 1);
        clear(&dir, A).unwrap();
    }

    #[test]
    fn report_names_the_agents_each_directive_reached() {
        let (_root, dir) = run_dir(A);
        add(&dir, A, "one");
        claim(&dir, A, "early", 1);
        add(&dir, A, "two");
        claim(&dir, A, "late", 2);
        let report = report(&dir, A);
        let rows = report["directives"].as_array().unwrap();
        assert_eq!(
            rows[0]["delivered_to"],
            serde_json::json!(["early", "late"])
        );
        assert_eq!(rows[1]["delivered_to"], serde_json::json!(["late"]));
        assert_eq!(rows[1]["text"], "two");
    }
}
