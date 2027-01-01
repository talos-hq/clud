//! Launch-time wiring for `clud -c` / `--last` (#922).
//!
//! Runs before the launch target is resolved. It picks a session (picker or
//! `--last`), decides how to resume it (`recover::decide`), and rewrites the
//! parsed `Args` so the ordinary plan builder does the rest: `--resume <id>`
//! for a native resume, plus `--fork-session` for a compatible provider
//! switch, or a fresh `--session-id` and a private recovery file for portable
//! recovery. When the user named no provider, the session's recorded route
//! becomes the launch's provider, so a Codex-via-Claude session resumes
//! through Codex.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::sync::{Deadline, Mutex, MutexGuard, WaitError};

use super::hook::RecoveryFile;
use super::import;
use super::index::{self, canonical_cwd, Route, RouteProvider};
use super::picker::{Candidate, PickOutcome, RecoveryChoice};
use super::recover::{self, Decision, ResumeMode, ResumePlan};
use super::transcript::{estimate_resume_tokens, Transcript};
use crate::args::{Args, Command};
use crate::backend::{HarnessSelection, ModelProvider};

/// How many of the newest sessions the picker loads.
pub const MAX_CANDIDATES: usize = 30;

/// The recovery file a portable launch hands to its `SessionStart` hook.
static PENDING_RECOVERY: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Take the pending recovery file, if this launch prepared one.
pub fn take_pending_recovery() -> Option<PathBuf> {
    match lock_pending_recovery() {
        Ok(mut slot) => slot.take(),
        Err(error) => {
            eprintln!("[clud] note: cannot obtain the pending session recovery: {error}");
            None
        }
    }
}

#[track_caller]
fn lock_pending_recovery() -> Result<MutexGuard<'static, Option<PathBuf>>, WaitError> {
    PENDING_RECOVERY.lock_for(
        Deadline::after(Duration::from_millis(250)),
        Duration::from_millis(100),
    )
}

pub struct Environment {
    pub state_dir: PathBuf,
    pub claude_dir: PathBuf,
    pub cwd: PathBuf,
    /// stdin and stdout are both terminals.
    pub interactive: bool,
}

/// Whether this launch should go through the session picker at all.
///
/// Only a plain `clud -c` (or `--last`) whose resolved effective harness is
/// `Backend::Claude`. Delegates target resolution to
/// `backend::resolve_launch_target_from_context` so `--codex --harness claude`,
/// `--provider codex`, model-inferred providers, saved global/per-provider
/// preferences, `--unified`, and env policy all agree with the actual launch
/// (#3372).
pub fn applies_for_preferences(
    args: &Args,
    launch_preferences: &crate::clud_settings::LaunchPreferencesSnapshot,
    env_policy: &crate::metered_policy::EnvPolicy,
) -> bool {
    if !(args.continue_session || args.last) || args.dry_run {
        return false;
    }
    if args.prompt.is_some() || args.message.is_some() || args.resume.is_some() {
        return false;
    }
    if !matches!(args.command, None | Some(Command::Run)) {
        return false;
    }
    crate::backend::resolve_launch_target_from_context(
        args,
        launch_preferences,
        None,
        false,
        env_policy,
    )
    .is_ok_and(|resolved| resolved.target.effective_harness == crate::backend::Backend::Claude)
}

/// Compatibility wrapper using only a global default harness preference.
pub fn applies(args: &Args, default_harness: Option<HarnessSelection>) -> bool {
    let preferences = crate::clud_settings::LaunchPreferencesSnapshot {
        global: crate::clud_settings::GlobalLaunchPreferences {
            model_provider: None,
            harness: default_harness,
        },
        ..Default::default()
    };
    applies_for_preferences(
        args,
        &preferences,
        &crate::metered_policy::EnvPolicy::default(),
    )
}

fn inferred_model_provider(args: &Args) -> Option<ModelProvider> {
    (!args.targets_antigravity() && !args.targets_crush())
        .then(|| {
            args.model
                .as_deref()
                .and_then(crate::provider_catalog::infer_provider)
        })
        .flatten()
}

/// True when the command line names a provider, routing mode, or provider-specific model.
pub fn has_explicit_provider(args: &Args) -> bool {
    args.explicit_model_provider().is_some()
        || args.unified
        || args.mode.is_some()
        || inferred_model_provider(args).is_some()
}

/// The route the command line asks for, if it names one.
pub fn requested_route(args: &Args) -> Option<Route> {
    if args.unified || args.mode.is_some() {
        return Some(super::hook::route_from_arg("unified"));
    }
    let provider = args
        .explicit_model_provider()
        .or_else(|| inferred_model_provider(args))?;
    Some(super::hook::route_from_arg(provider.as_str()))
}

/// Point `args` at a session's recorded route (no explicit provider given).
fn launch_on_route(args: &mut Args, route: &Route) {
    match route {
        Route::Claude => {
            args.provider = Some(ModelProvider::Claude);
            args.harness = Some(HarnessSelection::Claude);
        }
        Route::Antigravity => {
            args.antigravity = true;
            args.harness = Some(HarnessSelection::Antigravity);
        }
        Route::ViaClaude(RouteProvider::UnifiedGateway) => args.unified = true,
        Route::ViaClaude(name) => {
            let provider = ModelProvider::ALL
                .iter()
                .copied()
                .find(|p| super::hook::route_from_arg(p.as_str()) == *route);
            if let Some(provider) = provider {
                args.provider = Some(provider);
                args.harness = Some(HarnessSelection::Claude);
            } else {
                eprintln!(
                    "[clud] note: session route {name} is unknown here; using the default provider"
                );
            }
        }
    }
}

/// Load the newest candidates for the picker, skipping missing Claude transcripts
/// while preserving native Antigravity entries (whose history lives in Google's store).
pub fn candidates(state_dir: &Path, cwd: &str) -> Vec<Candidate> {
    index::read(state_dir, cwd)
        .newest_first()
        .into_iter()
        .filter(|entry| entry.route == Route::Antigravity || entry.transcript_path.is_file())
        .take(MAX_CANDIDATES)
        .filter_map(|entry| {
            if entry.route == Route::Antigravity {
                return Some(Candidate {
                    entry: entry.clone(),
                    resume_tokens: 0,
                    checkpoints: Vec::new(),
                });
            }
            let transcript = Transcript::load(&entry.transcript_path).ok()?;
            Some(Candidate {
                entry: entry.clone(),
                resume_tokens: estimate_resume_tokens(&transcript),
                checkpoints: transcript.checkpoints(),
            })
        })
        .collect()
}

/// The session to resume: the `n`th newest for `clud -c N`/`--last`
/// (#2405), otherwise the picker's choice.
fn choose(
    candidates: &[Candidate],
    direct_index: Option<usize>,
    pick: impl FnOnce(Vec<Candidate>) -> std::io::Result<PickOutcome>,
) -> Result<(String, RecoveryChoice), String> {
    if let Some(n) = direct_index {
        let chosen = candidates.get(n).ok_or_else(|| {
            format!(
                "no session {n} here: only {} earlier Claude session(s) found (0 is the newest)",
                candidates.len()
            )
        })?;
        return Ok((chosen.entry.session_id.clone(), RecoveryChoice::Full));
    }
    match pick(candidates.to_vec()).map_err(|e| format!("session picker failed: {e}"))? {
        PickOutcome::Selected { session_id, choice } => Ok((session_id, choice)),
        PickOutcome::Cancelled => Err("cancelled".to_string()),
    }
}

/// Pick, decide, and rewrite `args`. Returns a one-line note to print, or
/// `None` when the launch should keep Claude's native `--continue`.
pub fn prepare(
    args: &mut Args,
    env: &Environment,
    pick: impl FnOnce(Vec<Candidate>) -> std::io::Result<PickOutcome>,
) -> Result<Option<String>, String> {
    // Scripts: a non-TTY `clud -c` keeps Claude's native continue (#922).
    let direct = args.last || args.continue_index.is_some();
    if !env.interactive && !direct {
        return Ok(None);
    }
    if let Err(error) = import::import_once(&env.state_dir, &env.claude_dir, &env.cwd) {
        eprintln!("[clud] warning: could not import earlier sessions: {error}");
    }
    let cwd = canonical_cwd(&env.cwd);
    let explicit = has_explicit_provider(args);
    let explicit_claude_harness = explicit || args.harness == Some(HarnessSelection::Claude);
    let mut candidates = candidates(&env.state_dir, &cwd);
    if explicit_claude_harness {
        candidates.retain(|c| c.entry.route != Route::Antigravity);
    }
    if candidates.is_empty() {
        if direct {
            return Err("no earlier Claude sessions were found for this directory".to_string());
        }
        return Ok(None);
    }

    let direct_index = direct.then(|| args.continue_index.unwrap_or(0));
    let (session_id, choice) = choose(&candidates, direct_index, pick)?;
    let candidate = candidates
        .iter()
        .find(|c| c.entry.session_id == session_id)
        .ok_or("the selected session disappeared")?;

    let requested = explicit.then(|| requested_route(args)).flatten();
    let (mode, checkpoint) = match &choice {
        RecoveryChoice::Full => (args.resume_mode, None),
        RecoveryChoice::Checkpoint(uuid) => (ResumeMode::Portable, Some(uuid.as_str())),
        RecoveryChoice::RecentHistory => (ResumeMode::Portable, None),
    };
    let window = args
        .model
        .as_deref()
        .or(candidate.entry.model.as_deref())
        .and_then(crate::server_settings::effective_context_window);
    let budget = recover::budget_for_window(window);
    let plan = recover::decide(&Decision {
        mode,
        session_id: &session_id,
        source_route: &candidate.entry.route,
        requested_route: requested.as_ref(),
        checkpoint,
        resume_tokens: candidate.resume_tokens,
        budget_tokens: budget,
    })?;

    if !explicit {
        launch_on_route(args, &candidate.entry.route);
    }
    args.continue_session = false;
    args.last = false;
    args.continue_index = None;
    args.resume_mode = ResumeMode::Auto;
    let title = candidate
        .entry
        .title
        .clone()
        .unwrap_or_else(|| "untitled session".to_string());
    let route = requested.as_ref().unwrap_or(&candidate.entry.route).label();
    let note = match plan {
        ResumePlan::Native { session_id } => {
            args.resume = Some(Some(session_id));
            format!("[clud] resuming \"{title}\" ({route})")
        }
        ResumePlan::ForkedNative { session_id } => {
            args.resume = Some(Some(session_id));
            args.passthrough.push("--fork-session".to_string());
            format!("[clud] resuming \"{title}\" as a fork on {route}")
        }
        ResumePlan::Portable {
            from_session,
            checkpoint,
        } => write_portable_recovery(
            args,
            &env.state_dir,
            &candidate.entry.transcript_path,
            &from_session,
            checkpoint.as_deref(),
            budget,
            &title,
            &route,
        )?,
    };
    Ok(Some(note))
}

#[allow(clippy::too_many_arguments)]
fn write_portable_recovery(
    args: &mut Args,
    state_dir: &Path,
    transcript_path: &Path,
    from_session: &str,
    checkpoint: Option<&str>,
    budget: u64,
    title: &str,
    route: &str,
) -> Result<String, String> {
    let transcript = Transcript::load(transcript_path)
        .map_err(|e| format!("could not read the selected transcript: {e}"))?;
    let recovery = recover::build_recovery(&transcript, from_session, checkpoint, budget)?;
    let new_id = super::new_session_uuid()?;
    let path = index::index_dir(state_dir)
        .join("recovery")
        .join(format!("{new_id}.json"));
    let file = RecoveryFile {
        context: recovery.context,
        lineage: recovery.lineage,
    };
    let bytes = serde_json::to_vec(&file).map_err(|e| e.to_string())?;
    crate::fs_private::write_private_atomic(&path, &bytes)
        .map_err(|e| format!("could not write the recovery file: {e}"))?;
    args.session_recovery_file = Some(path.clone());
    *lock_pending_recovery()
        .map_err(|error| format!("could not publish recovery file: {error}"))? = Some(path);
    args.passthrough.push("--session-id".to_string());
    args.passthrough.push(new_id);
    Ok(format!(
        "[clud] recovering \"{title}\" into a new session on {route} (~{} tokens of history, truncated)",
        crate::session_history::picker::short_tokens(recovery.tokens)
    ))
}

#[cfg(test)]
#[path = "launch_tests.rs"]
mod tests;
