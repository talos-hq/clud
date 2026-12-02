//! `SubagentStart` / `SubagentStop`: give each Claude Code subagent its own
//! bulletin-board identity and bounded worktree lease
//! (docs/architecture/agent-board.md#sub-agents).
//!
//! A Claude Code subagent shares its parent's MCP connections, so the `clud`
//! bridge it calls carries the *parent's* `CLUD_BOARD_ID`. `SubagentStart`
//! mints a child id under the parent's, registers an active board card with
//! the daemon (best-effort, bounded timeout) so peer agents immediately see
//! the subagent occupying its worktree, and hands the id to the subagent as
//! `additionalContext` (along with a warning if a sibling or unrelated active
//! agent is already in that worktree). `SubagentStop` releases the lease
//! immediately when the subagent exits.
//!
//! A `/grind` role holds no board tools, so it still gets `grind_context()`
//! unchanged (#2996), while its card is registered/released on the daemon so
//! external workers can see it occupying the checkout.

use serde_json::{json, Value};

/// Harness event fired when a Claude Code subagent starts.
pub const SUBAGENT_START_EVENT: &str = "SubagentStart";

/// Harness event fired when a Claude Code subagent finishes.
pub const SUBAGENT_STOP_EVENT: &str = "SubagentStop";

/// Longest slice of the harness's agent id kept in the board id.
const AGENT_ID_CHARS: usize = 8;

/// Parsed fields shared by `SubagentStart` and `SubagentStop` hook payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SubagentPayload {
    agent_id: String,
    agent_type: String,
    cwd: String,
}

fn parse_payload(stdin: &str) -> Option<SubagentPayload> {
    let payload: Value = serde_json::from_str(stdin).ok()?;
    let pick = |snake: &str, camel: &str| {
        payload
            .get(snake)
            .or_else(|| payload.get(camel))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let cwd = match pick("cwd", "cwd") {
        raw if !raw.trim().is_empty() => raw,
        _ => std::env::current_dir()
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
    };
    Some(SubagentPayload {
        agent_id: pick("agent_id", "agentId"),
        agent_type: pick("agent_type", "agentType"),
        cwd,
    })
}

/// The parent's board id: `CLUD_BOARD_ID`, else `CLUD_SESSION_ID`.
fn parent_board_id() -> String {
    ["CLUD_BOARD_ID", "CLUD_SESSION_ID"]
        .iter()
        .find_map(|key| std::env::var(key).ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_default()
}

fn slug(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

pub(crate) fn short_agent_suffix(agent_id: &str) -> String {
    slug(agent_id).chars().take(AGENT_ID_CHARS).collect()
}

/// `<parent>/<agent_type>-<agent id prefix>`; a stable function of the
/// payload, so a re-fired hook names the same agent.
#[must_use]
pub fn subagent_board_id(parent: &str, agent_type: &str, agent_id: &str) -> String {
    let kind = match slug(agent_type) {
        kind if kind.is_empty() => "agent".to_string(),
        kind => kind,
    };
    let short = short_agent_suffix(agent_id);
    let leaf = if short.is_empty() {
        kind
    } else {
        format!("{kind}-{short}")
    };
    if parent.is_empty() {
        leaf
    } else {
        format!("{parent}/{leaf}")
    }
}

/// Format active same-worktree conflicts for `additionalContext`, excluding
/// the subagent's own parent so a single subagent under its parent gets no
/// false alarm while sibling subagents or unrelated workers warn immediately.
fn format_conflict_warning(conflicts: &[Value], parent: &str) -> String {
    let others: Vec<String> = conflicts
        .iter()
        .filter_map(|entry| {
            let id = entry.get("id")?.as_str()?;
            if !parent.is_empty() && id == parent {
                return None;
            }
            let work = entry
                .get("working_on")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if work.is_empty() {
                Some(format!("`{id}`"))
            } else {
                Some(format!("`{id}` ({work})"))
            }
        })
        .collect();
    if others.is_empty() {
        return String::new();
    }
    format!(
        " WARNING: active agent(s) already occupy this worktree: {}. Coordinate via `board_post` or use another worktree before editing files.",
        others.join(", ")
    )
}

/// The context handed to a subagent that may hold the board tools. A
/// subagent's `tools:` line decides whether it has them, and the hook cannot
/// see that line, so the text is conditional (#2996).
#[must_use]
pub fn context(id: &str, parent: &str, cwd: &str) -> String {
    context_with_warning(id, parent, cwd, "")
}

fn context_with_warning(id: &str, parent: &str, cwd: &str, warning: &str) -> String {
    let parent_line = if parent.is_empty() {
        "Your parent has no board id.".to_string()
    } else {
        format!("Your parent agent's board id is `{parent}`; report to it there.")
    };
    format!(
        "If your tools include `mcp__clud__board_*` (clud's agent bulletin board, the `clud` \
MCP server), your board id is `{id}`; your cwd is `{cwd}`. \
{parent_line} You share your parent's MCP connection, so ALWAYS pass \
`agent_id=\"{id}\"` to board_whoami, board_status, board_read and board_post, \
otherwise you speak as your parent. First call \
`board_status(agent_id=\"{id}\", cwd=\"{cwd}\", working_on=\"<one line>\")` to fill \
your \"what I'm working on now\" slot, update it when your step changes, clear it \
with `working_on=\"\"` when finished, and call `board_read(agent_id=\"{id}\")` \
between major steps for instructions.{warning} \
Without those tools, ignore this; you have no board access."
    )
}

/// The context handed to a `/grind` role. Its `tools:` line holds no board
/// tools, so it gets no board id; a rule added mid-run reaches it as a refused
/// tool call instead (docs/architecture/grind.md, "Mid-run directives").
#[must_use]
pub fn grind_context() -> String {
    format!(
        "You have no agent-board tools; do not look for them. If the user adds a rule while \
you work, your next tool call is refused once with a reason starting `{}`. That \
is not an error: apply the rule, then repeat the call if it is still correct.",
        crate::grind_directives::MARKER
    )
}

fn start_registration_payload(id: &str, parent: &str, parsed: &SubagentPayload) -> Value {
    let mut payload = json!({
        "id": id,
        "cwd": parsed.cwd,
        "kind": if parsed.agent_type.is_empty() { "subagent" } else { parsed.agent_type.as_str() },
        "active": true,
        // Released immediately by SubagentStop on normal exit; 15m cap guards
        // against long-running subagents losing their lease mid-task.
        "lease_ttl_ms": crate::daemon::BOARD_MAX_LEASE_TTL_MS,
    });
    if !parent.is_empty() {
        payload["parent"] = json!(parent);
    }
    payload
}

fn stop_release_payload(id: &str, parent: &str, parsed: &SubagentPayload) -> Value {
    let mut payload = json!({
        "id": id,
        "release": true,
    });
    if !parent.is_empty() {
        payload["parent"] = json!(parent);
    }
    if parsed.agent_type.trim().is_empty() {
        let short = short_agent_suffix(&parsed.agent_id);
        if !short.is_empty() {
            payload["release_match_suffix"] = json!(format!("-{short}"));
        }
    }
    payload
}

/// Handle one `SubagentStart` payload: register an active card with the
/// daemon (best-effort) and print the hook output. Always exits 0: a board
/// identity is a convenience, never a reason to block a subagent.
#[must_use]
pub fn run(stdin: &str) -> i32 {
    let Some(parsed) = parse_payload(stdin) else {
        return 0;
    };
    let parent = parent_board_id();
    let id = subagent_board_id(&parent, &parsed.agent_type, &parsed.agent_id);
    let response =
        crate::daemon::post_board_agent(None, &start_registration_payload(&id, &parent, &parsed));
    let conflicts = response
        .as_ref()
        .and_then(|body| body.get("conflicts"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let output = build_output(&parsed, &parent, conflicts);
    println!("{output}");
    0
}

/// Handle one `SubagentStop` payload: best-effort release the subagent's
/// board lease immediately. Always exits 0.
#[must_use]
pub fn run_stop(stdin: &str) -> i32 {
    let Some(parsed) = parse_payload(stdin) else {
        return 0;
    };
    let parent = parent_board_id();
    let id = subagent_board_id(&parent, &parsed.agent_type, &parsed.agent_id);
    crate::board_hooks::clear_throttle_stamp_for_id(&id);
    let _ = crate::daemon::post_board_agent(None, &stop_release_payload(&id, &parent, &parsed));
    0
}

fn build_output(parsed: &SubagentPayload, parent: &str, conflicts: &[Value]) -> Value {
    let additional = if crate::block_bad_cmd::is_grind_agent(&parsed.agent_type) {
        grind_context()
    } else {
        let id = subagent_board_id(parent, &parsed.agent_type, &parsed.agent_id);
        let warning = format_conflict_warning(conflicts, parent);
        context_with_warning(&id, parent, &parsed.cwd, &warning)
    };
    json!({
        "hookSpecificOutput": {
            "hookEventName": SUBAGENT_START_EVENT,
            "additionalContext": additional,
        }
    })
}

/// The hook's stdout for `stdin`, or `None` when the payload is unusable.
#[must_use]
pub fn output_for(stdin: &str, parent: &str) -> Option<Value> {
    let parsed = parse_payload(stdin)?;
    Some(build_output(&parsed, parent, &[]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_nest_under_the_parent_and_are_slugged() {
        assert_eq!(
            subagent_board_id("sess-1", "Explore", "a1b2c3d4e5f6"),
            "sess-1/explore-a1b2c3d4"
        );
        assert_eq!(subagent_board_id("", "", ""), "agent");
        assert_eq!(
            subagent_board_id("p", "grind editor!", "x"),
            "p/grind-editor-x"
        );
    }

    #[test]
    fn output_carries_id_cwd_and_parent() {
        let stdin = r#"{"hook_event_name":"SubagentStart","agent_id":"abcdef0123","agent_type":"general-purpose","cwd":"/repo","session_id":"s"}"#;
        let out = output_for(stdin, "main-7").unwrap();
        assert_eq!(
            out["hookSpecificOutput"]["hookEventName"],
            SUBAGENT_START_EVENT
        );
        let ctx = out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(ctx.contains("`main-7/general-purpose-abcdef01`"));
        assert!(ctx.contains("/repo"));
        assert!(ctx.contains("`main-7`"));
        assert!(ctx.contains("board_status(agent_id="));
        assert!(output_for("not json", "p").is_none());
    }

    #[test]
    fn camel_case_payload_keys_are_accepted() {
        let stdin = r#"{"hook_event_name":"SubagentStart","agentId":"abcdef0123","agentType":"Explore","cwd":"/repo"}"#;
        let out = output_for(stdin, "boss").unwrap();
        let ctx = out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(ctx.contains("`boss/explore-abcdef01`"));
    }

    #[test]
    fn conflict_warning_skips_parent_but_warns_on_sibling_or_unrelated_agent() {
        let parent_only = vec![json!({"id": "boss", "working_on": "orchestrating"})];
        assert_eq!(format_conflict_warning(&parent_only, "boss"), "");

        let sibling = vec![
            json!({"id": "boss", "working_on": "orchestrating"}),
            json!({"id": "boss/coder-11112222", "working_on": "editing main.rs"}),
        ];
        let warning = format_conflict_warning(&sibling, "boss");
        assert!(warning.contains("WARNING:"));
        assert!(warning.contains("`boss/coder-11112222` (editing main.rs)"));
        assert!(!warning.contains("`boss` ("));
    }

    #[test]
    fn stop_payload_adds_suffix_fallback_when_agent_type_missing() {
        let parsed = parse_payload(r#"{"agentId":"deadbeef99","cwd":"/repo"}"#).unwrap();
        let id = subagent_board_id("boss", &parsed.agent_type, &parsed.agent_id);
        let body = stop_release_payload(&id, "boss", &parsed);
        assert_eq!(body["id"], "boss/agent-deadbeef");
        assert_eq!(body["parent"], "boss");
        assert_eq!(body["release"], true);
        assert_eq!(body["release_match_suffix"], "-deadbeef");
    }

    fn additional(agent_type: &str) -> String {
        let stdin = json!({
            "hook_event_name": SUBAGENT_START_EVENT,
            "agent_id": "abcdef0123",
            "agent_type": agent_type,
            "cwd": "/repo",
            "session_id": "s",
        })
        .to_string();
        output_for(&stdin, "main-7").unwrap()["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn grind_roles_are_not_told_to_use_board_tools() {
        for role in [
            "grind-worker",
            "grind-chaperone",
            "grind-planner",
            "grind-gate",
        ] {
            let ctx = additional(role);
            assert!(!ctx.contains("board_status"), "{role}: {ctx}");
            assert!(!ctx.contains("board_read"), "{role}: {ctx}");
            assert!(!ctx.contains("main-7"), "{role}: {ctx}");
            assert!(ctx.contains("`[clud grind directive]`"), "{role}: {ctx}");
        }
    }

    #[test]
    fn other_agents_get_conditional_board_text() {
        for agent_type in ["general-purpose", "Explore", ""] {
            let ctx = additional(agent_type);
            assert!(
                ctx.starts_with("If your tools include `mcp__clud__board_*`"),
                "{agent_type}: {ctx}"
            );
            assert!(
                ctx.ends_with("Without those tools, ignore this; you have no board access."),
                "{agent_type}: {ctx}"
            );
            assert!(ctx.contains("board_read(agent_id="), "{agent_type}: {ctx}");
        }
    }
}
