//! Claude Code calls a client function named `WebSearch`, which in turn
//! makes a separate Messages request for the server tool `web_search`.
use super::{
    invalid, Content, ContentBlock, LocationKind, MessageRole, MessagesRequest, ResponsesTool,
    ResponsesToolKind, ToolDefinition, ToolKind, ToolResultContent, TranslateError,
};
use serde_json::json;
use std::collections::HashSet;

pub(super) fn is_native(def: &ToolDefinition) -> bool {
    def.name == "web_search"
        && def.input_schema.is_none()
        && matches!(
            def.kind,
            Some(ToolKind::WebSearch20250305 | ToolKind::WebSearch20260209)
        )
}

pub(super) fn native_tool(def: &ToolDefinition) -> Result<ResponsesTool, TranslateError> {
    if !def.blocked_domains.is_empty() {
        return Err(invalid("Codex web search does not support blocked_domains"));
    }
    if let Some(location) = def.user_location.as_ref() {
        if location.kind != LocationKind::Approximate {
            return Err(invalid(format!(
                "Codex web search only supports approximate user_location, not `{}`",
                location.kind
            )));
        }
    }
    Ok(ResponsesTool {
        kind: ResponsesToolKind::WebSearch,
        name: String::new(),
        description: None,
        parameters: serde_json::Value::Null,
        strict: None,
        filters: (!def.allowed_domains.is_empty())
            .then(|| json!({"allowed_domains": def.allowed_domains})),
        user_location: def.user_location.clone(),
    })
}

// Claude Code can label plain model prose (even an access refusal) as
// successful results. Count source-less wrappers, not words in the prose.
fn missing_links(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.is_empty()
        || (trimmed.starts_with("Web search results for query:")
            && !trimmed
                .lines()
                .any(|line| line.trim_start().starts_with("Links: [{")))
}

fn failed(content: Option<&ToolResultContent>) -> bool {
    match content {
        Some(ToolResultContent::Text(text)) => missing_links(text),
        Some(ToolResultContent::Blocks(blocks)) => {
            let mut texts: Vec<&str> = Vec::new();
            for block in blocks {
                if let ContentBlock::Text { text } = block {
                    texts.push(text);
                }
            }
            if texts.is_empty() {
                return true;
            }
            let joined = texts.join("\n");
            missing_links(&joined)
        }
        None => true,
    }
}

// Reconstruct from this request only. No mutable state across sessions,
// and no counter increment when the bridge retries the same HTTP request.
pub(super) fn pause_client_search(request: &MessagesRequest) -> bool {
    if !request
        .tools
        .iter()
        .flatten()
        .any(|d| d.name == "WebSearch")
    {
        return false;
    }
    let mut pending = HashSet::new();
    let mut misses = 0;
    for message in &request.messages {
        let Content::Blocks(blocks) = &message.content else {
            if message.role == MessageRole::User {
                pending.clear();
                misses = 0;
            }
            continue;
        };
        for block in blocks {
            match block {
                ContentBlock::Text { text }
                    if message.role == MessageRole::User
                        && !text.trim_start().starts_with("<system-reminder>") =>
                {
                    pending.clear();
                    misses = 0;
                }
                ContentBlock::Image { .. } if message.role == MessageRole::User => {
                    pending.clear();
                    misses = 0;
                }
                ContentBlock::ToolUse { id, name, .. }
                    if name == "WebSearch" && message.role == MessageRole::Assistant =>
                {
                    pending.insert(id);
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    is_error,
                    content,
                } if pending.remove(tool_use_id) => {
                    if *is_error || failed(content.as_ref()) {
                        misses += 1;
                    } else {
                        misses = 0;
                    }
                }
                _ => {}
            }
        }
    }
    misses >= 2
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex_translate::{translate_bytes, TranslateOptions};
    use serde_json::Value;

    fn wire(body: &Value) -> Result<Value, TranslateError> {
        let translated =
            translate_bytes(body.to_string().as_bytes(), &TranslateOptions::default())?;
        Ok(json!(translated.request))
    }

    #[test]
    fn native_search_preserves_scope_location_and_choice() {
        let mut body = json!({
            "messages": [{"role": "user", "content": "find"}],
            "tools": [{
                "type": "web_search_20250305",
                "name": "web_search",
                "allowed_domains": ["example.org"],
                "user_location": {
                    "type": "approximate",
                    "city": "Austin",
                    "region": "TX",
                    "country": "US",
                    "timezone": "America/Chicago"
                }
            }],
            "tool_choice": {"type": "tool", "name": "web_search"}
        });
        let out = wire(&body).unwrap();
        assert_eq!(
            out["tools"],
            json!([{
                "type": "web_search",
                "filters": {"allowed_domains": ["example.org"]},
                "user_location": {
                    "type": "approximate",
                    "city": "Austin",
                    "region": "TX",
                    "country": "US",
                    "timezone": "America/Chicago"
                }
            }])
        );
        assert_eq!(out["tool_choice"], json!({"type": "web_search"}));
        assert_eq!(out["include"][1], "web_search_call.action.sources");

        let mut v2 = body.clone();
        v2["tools"][0]["type"] = json!("web_search_20260209");
        assert_eq!(wire(&v2).unwrap()["tools"][0]["type"], "web_search");

        let mut bad_loc = body.clone();
        bad_loc["tools"][0]["user_location"]["type"] = json!("exact");
        assert!(wire(&bad_loc).is_err());

        body["tools"][0]["blocked_domains"] = json!(["example.net"]);
        assert!(wire(&body).is_err());
    }

    #[test]
    fn source_less_success_and_error_pause_only_search_until_next_prompt() {
        let mut body = json!({"messages":[{"role":"user","content":"find"}],
            "tools":[{"name":"WebSearch"},{"name":"Read"}],"tool_choice":{"type":"tool","name":"WebSearch"}});
        for id in ["a", "b"] {
            assert_eq!(wire(&body).unwrap()["tools"][0]["name"], "WebSearch");
            body["messages"].as_array_mut().unwrap().extend([
                json!({"role":"assistant","content":[{"type":"tool_use","id":id,"name":"WebSearch","input":{"query":id}}]}),
                json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"is_error":id=="a","content":"Web search results for query: x\n\nUnavailable"}]})]);
        }
        let out = wire(&body).unwrap();
        assert_eq!(out["tools"][0]["name"], "Read");
        assert_eq!(out["tools"].as_array().unwrap().len(), 1);
        assert!(out.get("tool_choice").is_none());
        assert!(out["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["role"] == "developer"));

        let mut success = body.clone();
        success["messages"][4]["content"][0]["content"] =
            json!("Web search results for query: x\n\nLinks: [{\"url\":\"https://example.org\"}]");
        assert_eq!(wire(&success).unwrap()["tools"][0]["name"], "WebSearch");

        body["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"user","content":"try now"}));
        let recovered = wire(&body).unwrap();
        assert_eq!(recovered["tools"][0]["name"], "WebSearch");
        assert!(!recovered["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["role"] == "developer"));
    }

    #[test]
    fn unrelated_tools_and_system_reminders_preserve_turn_failure_guard() {
        let body = json!({
            "messages": [
                {"role": "user", "content": "find docs"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "ws1", "name": "WebSearch", "input": {"query": "q1"}}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "ws1", "is_error": false, "content": [{"type": "text", "text": "Web search results for query: q1\n\nLinks: []\n\nNo access"}]},
                    {"type": "text", "text": "<system-reminder>keep going</system-reminder>"}
                ]},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "r1", "name": "Read", "input": {"path": "README.md"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "r1", "is_error": false, "content": "file body"}]},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "ws2", "name": "WebSearch", "input": {"query": "q2"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "ws2", "is_error": false, "content": ""}]}
            ],
            "tools": [{"name": "WebSearch"}, {"name": "Read"}]
        });
        let out = wire(&body).unwrap();
        assert_eq!(out["tools"].as_array().unwrap().len(), 1);
        assert_eq!(out["tools"][0]["name"], "Read");
    }

    #[test]
    fn split_text_blocks_with_links_count_as_verified_search_success() {
        let body = json!({
            "messages": [
                {"role": "user", "content": "find docs"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "ws1", "name": "WebSearch", "input": {"query": "q1"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "ws1", "is_error": true, "content": "boom"}]},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "ws2", "name": "WebSearch", "input": {"query": "q2"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "ws2", "is_error": false, "content": [
                    {"type": "text", "text": "Web search results for query: q2"},
                    {"type": "text", "text": "Links: [{\"title\":\"Docs\",\"url\":\"https://example.org/docs\"}]"}
                ]}]}
            ],
            "tools": [{"name": "WebSearch"}, {"name": "Read"}]
        });
        let out = wire(&body).unwrap();
        assert_eq!(out["tools"][0]["name"], "WebSearch");
    }
}
