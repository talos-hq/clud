//! Delivery of mid-run `/grind` directives (#2996).
//!
//! A rule the user adds while a run's agents are working is recorded by the
//! main session (`clud grind-facts directive`, [`crate::grind_directives`]).
//! This module turns it into a PreToolUse refusal: each grind agent's next
//! guarded tool call is refused once, with the directive as the reason. A
//! refusal reaches the agent before the call runs, so a `git push` issued
//! after the directive was recorded never runs before the agent has seen it.
//!
//! `docs/architecture/grind.md` ("Mid-run directives") owns the contract.

use std::path::Path;
use std::time::SystemTime;

use super::block_bad_cmd_grind_caps::{is_grind_role, GATE};
use super::HookPayloadView;
use crate::grind_directives::{claim, pending, Claim, Directive, MARKER};

/// The refusal that delivers this call's pending directives, or `None` when
/// the call goes on. The caller has already checked the event is PreToolUse.
pub(super) fn reason(payload: &HookPayloadView) -> Option<String> {
    reason_in(
        &crate::grind_facts::facts_dir()?,
        payload,
        SystemTime::now(),
    )
}

/// [`reason`] against `dir`, as of `now`.
pub(super) fn reason_in(dir: &Path, payload: &HookPayloadView, now: SystemTime) -> Option<String> {
    // Only a subagent carries `agent_id`: the main session records
    // directives and is never refused.
    let agent_id = payload.agent_id.as_deref()?;
    // The gate runs one read-only check under the gate-evidence rules and
    // changes nothing, so a directive has nothing to tell it.
    let role = payload.agent_type.as_deref()?;
    if !is_grind_role(role) || role == GATE {
        return None;
    }
    let session_id = payload.session_id.as_deref()?;
    let directives = pending(dir, session_id, agent_id, now);
    let newest = directives.last()?.seq;
    if claim(dir, session_id, agent_id, newest) == Claim::Lost {
        return None;
    }
    Some(refusal(&directives))
}

/// The refusal text for `directives` (oldest first, never empty). Directive
/// numbers are 1-based and the newest pending one is always the run's last,
/// so its `seq` is the total.
fn refusal(directives: &[Directive]) -> String {
    let total = directives.last().map_or(0, |last| last.seq);
    let mut text = format!(
        "{MARKER} The user added a rule to this run after you started. This tool call was NOT \
         run.\n"
    );
    for directive in directives {
        text.push_str(&format!(
            "\nDirective {} (of {total}): {}\n",
            directive.seq, directive.text
        ));
    }
    text.push_str(
        "\nApply every directive to all work in this task, including work you already committed \
         or pushed (fix forward with a new commit). Then repeat this call if it is still correct. \
         The directives stay in force until your task ends. Name each one you applied in your \
         final report.",
    );
    text
}

#[cfg(test)]
#[path = "block_bad_cmd_grind_directive_tests.rs"]
mod tests;
