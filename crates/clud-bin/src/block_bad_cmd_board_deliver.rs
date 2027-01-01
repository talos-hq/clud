//! Opt-in event-driven board direct-message delivery at `PostToolUse` (#2955).
//!
//! When `CLUD_BOARD_HOOK_DELIVER=1` is set, tool completions atomically claim
//! unread directly-addressed messages from the daemon (`/v1/board/messages`
//! with `direct_only=true&claim=true`) and return them as `additionalContext`
//! on the existing model turn — eliminating extra `board_read` poll turns while
//! emitting zero stdout bytes when the inbox is empty.
//!
//! Safety & coordination invariants:
//! - Opt-in via `CLUD_BOARD_HOOK_DELIVER` (`1`/`true`/`yes`); default off.
//! - Optional authorized-sender allowlist via `CLUD_BOARD_HOOK_SENDERS`
//!   (comma-separated exact sender ids). Anonymous (`from == ""`) and
//!   self-addressed (`from == caller_id`) messages are never auto-delivered.
//! - Broadcasts (`to == "all"`) are never claimed here and remain explicitly
//!   readable via `board_read`.
//! - Atomic per-recipient cursor coordination inside the daemon prevents
//!   duplicate deliveries across parallel tool completions and simultaneous
//!   manual `board_read` calls.
//! - Subagent isolation: when `agent_id` is present, requires `agent_type`
//!   so a subagent can never claim its parent's direct messages.
//! - Fast-path no-op when `daemon.json` is absent; bounded 150ms connect /
//!   300ms total timeout; always fails open with exit code 0.

use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;

use crate::board_subagent::subagent_board_id;
use crate::daemon::{read_api_info, resolve_board_state_dir, ApiClient};
use crate::hook_event::HookEvent;

use super::HookPayloadView;

pub(super) const HOOK_SENDERS_ENV: &str = "CLUD_BOARD_HOOK_SENDERS";

const CONNECT_TIMEOUT: Duration = Duration::from_millis(150);
const REQUEST_TIMEOUT: Duration = Duration::from_millis(300);
const MAX_HOOK_BATCH: usize = 8;

#[derive(Debug, Deserialize, Default)]
struct DeliveredMessage {
    cursor: u64,
    #[serde(default)]
    from: String,
    #[serde(default)]
    body: String,
}

#[derive(Debug, Deserialize, Default)]
struct DeliveredPage {
    #[serde(default)]
    messages: Vec<DeliveredMessage>,
    /// Set to `true` only by daemons that actually honored `claim=true`.
    /// Older daemons omit this field; requiring it prevents infinite duplicate
    /// injection loops during rolling upgrades.
    #[serde(default)]
    claimed: bool,
}

fn is_enabled_value(raw: Option<&str>) -> bool {
    raw.is_some_and(crate::env_flag::flag_value)
}

fn is_enabled() -> bool {
    is_enabled_value(
        crate::env::EnvKey::CludBoardHookDeliver
            .var()
            .ok()
            .as_deref(),
    )
}

fn authorized_senders() -> Option<String> {
    parse_senders_csv(std::env::var(HOOK_SENDERS_ENV).ok().as_deref())
}

fn parse_senders_csv(raw: Option<&str>) -> Option<String> {
    let items: Vec<&str> = raw?
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    (!items.is_empty()).then(|| items.join(","))
}

fn is_board_read_tool(tool_name: &str) -> bool {
    let lower = tool_name.trim().to_ascii_lowercase();
    lower == "board_read" || lower.ends_with("__board_read")
}

fn parent_board_id() -> Option<String> {
    ["CLUD_BOARD_ID", "CLUD_SESSION_ID"].iter().find_map(|key| {
        std::env::var(key)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
}

/// Resolve the board recipient id for this hook invocation.
///
/// Subagents (`agent_id` present) require a non-empty `agent_type` so they
/// derive `<parent>/<agent_type>-<short>` and never steal their parent's mail.
fn resolve_recipient_id(
    parent: Option<&str>,
    agent_id: Option<&str>,
    agent_type: Option<&str>,
) -> Option<String> {
    let raw_agent_id = agent_id.map(str::trim).filter(|s| !s.is_empty());
    if let Some(sub_id) = raw_agent_id {
        let sub_type = agent_type.map(str::trim).filter(|s| !s.is_empty())?;
        let parent = parent.unwrap_or("");
        let derived = subagent_board_id(parent, sub_type, sub_id);
        return (!derived.is_empty()).then_some(derived);
    }
    parent
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn percent_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn build_claim_path(recipient: &str, allow_from: Option<&str>) -> String {
    let mut path = format!(
        "/v1/board/messages?to={}&direct_only=true&claim=true&limit={MAX_HOOK_BATCH}",
        percent_encode(recipient)
    );
    if let Some(senders) = allow_from.map(str::trim).filter(|s| !s.is_empty()) {
        path.push_str("&allow_from=");
        path.push_str(&percent_encode(senders));
    }
    path
}

fn format_delivery_context(recipient: &str, messages: &[DeliveredMessage]) -> Option<String> {
    if messages.is_empty() {
        return None;
    }
    let mut out = format!(
        "[clud board] {} new direct message{} for `{recipient}` (delivered automatically at tool completion; reply with `mcp__clud__board_post` if needed):",
        messages.len(),
        if messages.len() == 1 { "" } else { "s" }
    );
    for msg in messages {
        let _ = write!(out, "\n- [#{} from {}] {}", msg.cursor, msg.from, msg.body);
    }
    Some(out)
}

fn parse_claimed_page(recipient: &str, value: serde_json::Value) -> Option<String> {
    let page: DeliveredPage = serde_json::from_value(value).ok()?;
    if !page.claimed {
        return None;
    }
    format_delivery_context(recipient, &page.messages)
}

fn claim_from_state_dir(
    state_dir: &Path,
    recipient: &str,
    allow_from: Option<&str>,
) -> Option<String> {
    if !state_dir.join("daemon.json").is_file() {
        return None;
    }
    let info = read_api_info(state_dir).ok()?;
    let endpoint = info.endpoint()?;
    let client = ApiClient::with_timeout(endpoint, Some(CONNECT_TIMEOUT), REQUEST_TIMEOUT);
    let path = build_claim_path(recipient, allow_from);
    let (status, value) = client.get(&path).ok()?;
    if status != 200 {
        return None;
    }
    parse_claimed_page(recipient, value)
}

/// Check for and atomically claim unread direct board messages on `PostToolUse`
/// / `PostToolUseFailure`. Returns `None` (zero stdout) when opted out, empty,
/// or on any error.
pub(super) fn check_and_claim(event: &HookEvent, payload: &HookPayloadView) -> Option<String> {
    if !matches!(
        event,
        HookEvent::PostToolUse | HookEvent::PostToolUseFailure
    ) {
        return None;
    }
    if !is_enabled() {
        return None;
    }
    if is_board_read_tool(&payload.tool_name) {
        return None;
    }
    let parent = parent_board_id();
    let recipient = resolve_recipient_id(
        parent.as_deref(),
        payload.agent_id.as_deref(),
        payload.agent_type.as_deref(),
    )?;
    let state_dir = resolve_board_state_dir(None)?;
    let allow_from = authorized_senders();
    claim_from_state_dir(&state_dir, &recipient, allow_from.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enabled_flag_parses_truthy_values_only() {
        assert!(is_enabled_value(Some("1")));
        assert!(is_enabled_value(Some("true")));
        assert!(is_enabled_value(Some("YES")));
        assert!(!is_enabled_value(None));
        assert!(!is_enabled_value(Some("")));
        assert!(!is_enabled_value(Some("0")));
        assert!(!is_enabled_value(Some("false")));
    }

    #[test]
    fn recipient_resolution_isolates_subagents_and_skips_untyped_subagent() {
        assert_eq!(
            resolve_recipient_id(Some("boss-1"), None, None).as_deref(),
            Some("boss-1")
        );
        assert_eq!(
            resolve_recipient_id(Some("boss-1"), Some("abc12345ffff"), Some("Explore")).as_deref(),
            Some("boss-1/explore-abc12345")
        );
        // Subagent without agent_type must NOT fall back to parent's inbox.
        assert_eq!(
            resolve_recipient_id(Some("boss-1"), Some("abc12345"), None),
            None
        );
        assert_eq!(resolve_recipient_id(None, None, None), None);
    }

    #[test]
    fn skips_board_read_tool_completions() {
        assert!(is_board_read_tool("mcp__clud__board_read"));
        assert!(is_board_read_tool("board_read"));
        assert!(!is_board_read_tool("Bash"));
        assert!(!is_board_read_tool("mcp__clud__board_post"));
    }

    #[test]
    fn claim_path_encodes_recipient_and_optional_sender_allowlist() {
        assert_eq!(
            build_claim_path("boss/explore-1234", None),
            "/v1/board/messages?to=boss%2Fexplore-1234&direct_only=true&claim=true&limit=8"
        );
        assert_eq!(
            build_claim_path("boss-1", Some("clud,hermes")),
            "/v1/board/messages?to=boss-1&direct_only=true&claim=true&limit=8&allow_from=clud%2Chermes"
        );
    }

    #[test]
    fn formats_attributed_messages_and_returns_none_when_empty() {
        assert_eq!(format_delivery_context("boss-1", &[]), None);
        let msg = DeliveredMessage {
            cursor: 42,
            from: "hermes".to_string(),
            body: "please stop editing auth.rs".to_string(),
        };
        let text = format_delivery_context("boss-1", &[msg]).expect("formatted");
        assert!(text.contains("[clud board] 1 new direct message for `boss-1`"));
        assert!(text.contains("[#42 from hermes] please stop editing auth.rs"));
    }

    #[test]
    fn missing_daemon_json_returns_none_immediately() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        assert_eq!(claim_from_state_dir(dir.path(), "boss-1", None), None);
    }

    #[test]
    fn unacknowledged_older_daemon_response_is_ignored_to_prevent_duplicate_storms() {
        let legacy = serde_json::json!({
            "messages": [
                {"cursor": 1, "from": "hermes", "body": "replayed backlog"}
            ],
            "next_cursor": 1
        });
        assert_eq!(parse_claimed_page("boss-1", legacy), None);

        let acked = serde_json::json!({
            "messages": [
                {"cursor": 1, "from": "hermes", "body": "fresh direct steer"}
            ],
            "next_cursor": 1,
            "claimed": true
        });
        let text = parse_claimed_page("boss-1", acked).expect("acknowledged delivery");
        assert!(text.contains("[#1 from hermes] fresh direct steer"));
    }
}
