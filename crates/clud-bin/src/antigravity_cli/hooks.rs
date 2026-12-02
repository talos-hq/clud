//! Native Antigravity CLI (`agy`) lifecycle hooks adapter (`#3052`).
//!
//! Antigravity discovers `<dir>/.agents/hooks.json` for every `--add-dir <dir>`
//! passed at launch. This module compiles clud's session-scoped hook
//! registrations into Antigravity's native named-hook schema and translates
//! `clud-cmd-scan`'s internal hook verdict into Antigravity's stdout JSON
//! contract (`decision` / `reason` / `overwrite` for `PreToolUse`, `{}` for
//! `PostToolUse` / `PreInvocation`, and `decision` / `reason` for `Stop`).

use serde_json::{json, Map, Value};

use crate::clud_hooks_compile::DISPATCHER_BINARY;

/// Top-level hook name emitted into session-scoped `.agents/hooks.json`.
pub const ANTIGRAVITY_HOOK_NAME: &str = "clud-cmd-scan";

/// Command format flag passed to `clud-cmd-scan` by Antigravity hook entries.
pub const ANTIGRAVITY_FORMAT_FLAG: &str = "antigravity";

/// Per-hook execution timeout (seconds) in `.agents/hooks.json`.
pub const ANTIGRAVITY_HOOK_TIMEOUT_SECS: u64 = 30;

/// Antigravity `PreInvocation` event (runs before each model call and carries
/// `lastUserInput`, the closest equivalent to Claude's `UserPromptSubmit`).
pub const PRE_INVOCATION_EVENT: &str = "PreInvocation";

/// Build the `clud-cmd-scan` command string for one Antigravity hook event.
#[must_use]
pub fn antigravity_dispatcher_command(event: &str) -> String {
    format!("{DISPATCHER_BINARY} --format {ANTIGRAVITY_FORMAT_FLAG} --event {event}")
}

/// Compile clud's launch-scoped Antigravity `.agents/hooks.json` document.
///
/// - Normal launches (`unsafe_mode == false`) register `PreToolUse` (matcher
///   `"*"`, covering shell `run_command`, file editors, and subagent tools),
///   `PostToolUse` (matcher `"run_command"`), `PreInvocation` (flat list for
///   worktree consent & declared hooks), and `Stop` (flat list).
/// - `--unsafe` launches (`unsafe_mode == true`) register only `PreToolUse` so
///   settings-file authority (`~/.clud/settings.json`) remains enforced while
///   `CLUD_UNSAFE=1` in the child environment bypasses command policy, matching
///   Claude's `settings_authority_fragment`.
#[must_use]
pub fn build_hooks_document(unsafe_mode: bool) -> Value {
    let pre_tool_use = json!([{
        "matcher": "*",
        "hooks": [{
            "type": "command",
            "command": antigravity_dispatcher_command("PreToolUse"),
            "timeout": ANTIGRAVITY_HOOK_TIMEOUT_SECS,
        }]
    }]);

    if unsafe_mode {
        return json!({
            ANTIGRAVITY_HOOK_NAME: {
                "PreToolUse": pre_tool_use,
            }
        });
    }

    json!({
        ANTIGRAVITY_HOOK_NAME: {
            "PreToolUse": pre_tool_use,
            "PostToolUse": [{
                "matcher": "run_command",
                "hooks": [{
                    "type": "command",
                    "command": antigravity_dispatcher_command("PostToolUse"),
                    "timeout": ANTIGRAVITY_HOOK_TIMEOUT_SECS,
                }]
            }],
            "PreInvocation": [{
                "type": "command",
                "command": antigravity_dispatcher_command(PRE_INVOCATION_EVENT),
                "timeout": ANTIGRAVITY_HOOK_TIMEOUT_SECS,
            }],
            "Stop": [{
                "type": "command",
                "command": antigravity_dispatcher_command("Stop"),
                "timeout": ANTIGRAVITY_HOOK_TIMEOUT_SECS,
            }],
        }
    })
}

/// Detect whether a raw hook payload on stdin uses Antigravity's camelCase
/// `hooks.json` wire schema (`toolCall`, or `conversationId` + `workspacePaths`).
#[must_use]
pub fn is_antigravity_payload(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    if object.get("toolCall").is_some_and(Value::is_object) {
        return true;
    }
    object
        .get("conversationId")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty())
        && (object.contains_key("workspacePaths")
            || object.contains_key("artifactDirectoryPath")
            || object.contains_key("invocationNum")
            || object.contains_key("terminationReason"))
}

/// Translate `clud-cmd-scan`'s internal Claude-shaped JSON output and exit code
/// into Antigravity's stdout JSON contract for `event`.
///
/// Antigravity requires every hook command to print one JSON object on stdout
/// and exit 0:
/// - `PreToolUse`: `{"decision": "allow"|"deny"|"ask", "reason"?, "overwrite"?}`
/// - `PostToolUse`: `{}`
/// - `PreInvocation`: `{}`
/// - `Stop`: `{"decision": "allow"}` or `{"decision": "continue", "reason": ...}`
#[must_use]
pub fn translate_hook_output(event: &str, claude_output: Option<&Value>, exit_code: i32) -> Value {
    match event {
        "PreToolUse" => translate_pre_tool_use(claude_output, exit_code),
        "PostToolUse" | "PostToolUseFailure" | PRE_INVOCATION_EVENT => json!({}),
        "Stop" => translate_stop(claude_output, exit_code),
        _ => json!({}),
    }
}

fn translate_pre_tool_use(claude_output: Option<&Value>, exit_code: i32) -> Value {
    let specific = claude_output.and_then(|out| out.get("hookSpecificOutput"));
    let permission = specific
        .and_then(|spec| spec.get("permissionDecision"))
        .and_then(Value::as_str);
    let reason = specific
        .and_then(|spec| {
            spec.get("permissionDecisionReason")
                .or_else(|| spec.get("additionalContext"))
        })
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty());
    let updated_input = specific
        .and_then(|spec| spec.get("updatedInput"))
        .and_then(Value::as_object)
        .cloned();

    let decision = match permission {
        Some("deny") => "deny",
        Some("ask") => "ask",
        Some("allow") => "allow",
        _ if exit_code != 0 => "deny",
        _ => "allow",
    };

    let mut out = Map::new();
    out.insert("decision".to_string(), Value::String(decision.to_string()));
    if let Some(reason) = reason {
        out.insert("reason".to_string(), Value::String(reason.to_string()));
    } else if decision == "deny" {
        out.insert(
            "reason".to_string(),
            Value::String("blocked by clud safety hook".to_string()),
        );
    }
    if let Some(overwrite) = updated_input {
        out.insert("overwrite".to_string(), Value::Object(overwrite));
    }
    Value::Object(out)
}

fn translate_stop(claude_output: Option<&Value>, exit_code: i32) -> Value {
    let blocked = claude_output
        .and_then(|out| out.get("decision"))
        .and_then(Value::as_str)
        == Some("block")
        || exit_code != 0;
    if !blocked {
        return json!({ "decision": "allow" });
    }
    let reason = claude_output
        .and_then(|out| out.get("reason"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty());
    let mut out = Map::new();
    out.insert(
        "decision".to_string(),
        Value::String("continue".to_string()),
    );
    if let Some(reason) = reason {
        out.insert("reason".to_string(), Value::String(reason.to_string()));
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_hooks_document_emits_valid_antigravity_schema() {
        let doc = build_hooks_document(false);
        let root = doc[ANTIGRAVITY_HOOK_NAME].as_object().expect("named hook");
        assert_eq!(root["PreToolUse"][0]["matcher"], "*");
        assert_eq!(
            root["PreToolUse"][0]["hooks"][0]["command"],
            "clud-cmd-scan --format antigravity --event PreToolUse"
        );
        assert_eq!(root["PreToolUse"][0]["hooks"][0]["timeout"], 30);

        assert_eq!(root["PostToolUse"][0]["matcher"], "run_command");
        assert_eq!(
            root["PostToolUse"][0]["hooks"][0]["command"],
            "clud-cmd-scan --format antigravity --event PostToolUse"
        );

        // Flat list (no matcher/hooks wrapper) for PreInvocation and Stop.
        assert_eq!(
            root["PreInvocation"][0]["command"],
            "clud-cmd-scan --format antigravity --event PreInvocation"
        );
        assert_eq!(
            root["Stop"][0]["command"],
            "clud-cmd-scan --format antigravity --event Stop"
        );
    }

    #[test]
    fn build_hooks_document_unsafe_keeps_only_settings_authority_pre_tool_use() {
        let doc = build_hooks_document(true);
        let root = doc[ANTIGRAVITY_HOOK_NAME].as_object().expect("named hook");
        assert!(root.contains_key("PreToolUse"));
        assert!(!root.contains_key("PostToolUse"));
        assert!(!root.contains_key("PreInvocation"));
        assert!(!root.contains_key("Stop"));
    }

    #[test]
    fn detects_antigravity_payload_shapes() {
        assert!(is_antigravity_payload(&json!({
            "toolCall": {
                "id": "toolu_01",
                "name": "run_command",
                "args": { "CommandLine": "ls" }
            },
            "conversationId": "conv-1",
            "cwd": "/repo"
        })));
        assert!(is_antigravity_payload(&json!({
            "conversationId": "conv-1",
            "workspacePaths": ["/repo"],
            "invocationNum": 1,
            "lastUserInput": "use a worktree"
        })));
        assert!(!is_antigravity_payload(&json!({
            "tool_name": "Bash",
            "tool_input": { "command": "ls" },
            "session_id": "sess-1"
        })));
    }

    #[test]
    fn translate_pre_tool_use_covers_allow_deny_ask_and_overwrite() {
        assert_eq!(
            translate_hook_output("PreToolUse", None, 0),
            json!({ "decision": "allow" })
        );

        let deny = json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": "use soldr cargo"
            }
        });
        assert_eq!(
            translate_hook_output("PreToolUse", Some(&deny), 2),
            json!({ "decision": "deny", "reason": "use soldr cargo" })
        );

        let rewrite = json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "allow",
                "updatedInput": { "CommandLine": "clud safe-rm foo" }
            }
        });
        assert_eq!(
            translate_hook_output("PreToolUse", Some(&rewrite), 0),
            json!({
                "decision": "allow",
                "overwrite": { "CommandLine": "clud safe-rm foo" }
            })
        );

        let ask = json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "ask",
                "updatedInput": { "CommandLine": "rm -rf /tmp/x && echo done" }
            }
        });
        assert_eq!(
            translate_hook_output("PreToolUse", Some(&ask), 0),
            json!({
                "decision": "ask",
                "overwrite": { "CommandLine": "rm -rf /tmp/x && echo done" }
            })
        );
    }

    #[test]
    fn translate_post_tool_use_and_stop_honor_antigravity_contracts() {
        assert_eq!(translate_hook_output("PostToolUse", None, 0), json!({}));
        assert_eq!(translate_hook_output("PreInvocation", None, 0), json!({}));
        assert_eq!(
            translate_hook_output("Stop", None, 0),
            json!({ "decision": "allow" })
        );
        assert_eq!(
            translate_hook_output(
                "Stop",
                Some(&json!({ "decision": "block", "reason": "tests still running" })),
                2
            ),
            json!({ "decision": "continue", "reason": "tests still running" })
        );
    }
}
