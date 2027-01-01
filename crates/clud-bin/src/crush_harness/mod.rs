//! Charm's Crush harness: argv and the refusals for options Crush cannot honour.
//!
//! Crush owns its providers and credentials (as Antigravity does), so clud
//! routes no model provider to it and writes no Crush config. The pinned
//! release archive is downloaded only on the first real launch that selects
//! Crush; see [`provision`].

pub mod pin;
pub mod provision;

use crate::args::{Args, Command};
use crate::backend::{Backend, ResolvedLaunchTarget};
use crate::command::has_noninteractive_prompt;

/// Reject options whose meaning Crush does not implement. Never dropped
/// silently: each refusal names the native route.
pub fn unsupported_option(args: &Args) -> Option<&'static str> {
    let headless = has_noninteractive_prompt(args, Backend::Crush);
    if args.message.is_some() {
        Some("Crush does not support --message; use -p for a prompt")
    } else if matches!(args.resume, Some(None)) {
        Some("Crush requires --resume=<session>; use --continue for the last session")
    } else if args.model.is_some() || !args.allow_model.is_empty() {
        Some("Crush does not support clud --model or --allow-model; pass native options after --")
    } else if args.effort.is_some() || args.context_window.is_some() {
        Some("Crush does not support clud --effort or --context-window; pass native options after --")
    } else if args.unattended || args.allow_plan_mode {
        Some("Crush does not support clud --unattended or --allow-plan-mode")
    } else if !args.codex_config_overrides.is_empty() {
        Some("Crush does not support Codex config overrides")
    } else if matches!(args.command, Some(Command::Loop(_))) {
        Some("Crush does not support clud loop: its verifier needs structured output that Crush does not emit")
    } else if args.safe && headless {
        Some("Crush run approves every permission, so clud cannot keep --safe for a headless prompt; drop --safe or run interactively")
    } else {
        None
    }
}

/// Emit Crush's flags before any prompt. Native passthrough goes here too,
/// before the `--` that precedes the prompt, so the builder must not append
/// it again.
pub fn append_launch_args(args: &Args, target: ResolvedLaunchTarget, command: &mut Vec<String>) {
    if target.effective_harness != Backend::Crush {
        return;
    }
    if has_noninteractive_prompt(args, Backend::Crush) {
        command.extend(["run".into(), "--yolo".into()]);
    } else if args.safe {
        command.push("--normal".into());
    } else {
        command.push("--yolo".into());
    }
    if args.continue_session || args.last {
        command.push("--continue".into());
    } else if let Some(Some(session)) = &args.resume {
        command.extend(["--session".into(), session.clone()]);
    }
    command.extend(args.passthrough.iter().cloned());
}

#[cfg(test)]
mod tests;
