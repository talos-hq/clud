//! A private `cua-driver mcp` child that clud itself calls tools on, for
//! remote desktop control (`remote_connect::desktop`).
//!
//! Unlike the agent's MCP server ([`super::serve::mcp`]), nothing here is
//! proxied: clud is the MCP client. The driver always runs cua's `standard`
//! profile, so input into OS security prompts (UAC, polkit, macOS
//! authorization) is refused, never sent, whatever the launch's own mode.
//! Contract: `docs/architecture/remote-assistance.md#desktop-control`.

use serde_json::{json, Value};

use super::lazy_mcp::{self, DriverLink};
use super::serve;
use super::session_env::PermissionMode;

/// One tool-call outcome. `Err` carries the driver's own refusal text, which
/// stays on this machine: callers report only a closed code to the server.
pub type CallResult = Result<Value, String>;

/// A started, initialized driver.
pub struct DriverClient {
    link: DriverLink,
    next_id: u64,
}

impl DriverClient {
    /// Provisions the driver when missing (verified download, stall detection
    /// only), starts it with its stderr dropped, and completes the MCP
    /// handshake. Blocking: run it off the session loop.
    pub fn start() -> Result<Self, String> {
        let driver = serve::ensure_driver()?;
        let env = serve::driver_env(PermissionMode::Standard);
        let link = serve::spawn_driver_with(&driver.path, env, false)?;
        let mut client = Self { link, next_id: 0 };
        let params = json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "clud-remote-desktop", "version": env!("CARGO_PKG_VERSION") },
        });
        lazy_mcp::ask(&mut client.link, "desktop-initialize", "initialize", params)?;
        lazy_mcp::send_value(
            &mut client.link,
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )?;
        Ok(client)
    }

    /// Calls one tool and waits for its answer. Blocking.
    pub fn call(&mut self, tool: &str, arguments: &Value) -> CallResult {
        self.next_id += 1;
        let id = format!("desktop-{}", self.next_id);
        let result = lazy_mcp::ask(
            &mut self.link,
            &id,
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        )?;
        tool_outcome(result)
    }
}

impl Drop for DriverClient {
    fn drop(&mut self) {
        // Closing stdin ends `cua-driver mcp`; `finish` then reaps it.
        let finish = std::mem::replace(&mut self.link.finish, Box::new(|| 0));
        self.link.send = Box::new(|_| Ok(()));
        let _ = finish();
    }
}

/// A `tools/call` result: MCP reports a tool's own failure in-band as
/// `isError: true` with text content, not as a JSON-RPC error.
pub fn tool_outcome(result: Value) -> CallResult {
    if result["isError"].as_bool() != Some(true) {
        return Ok(result);
    }
    let text = result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join(" ");
    Err(if text.is_empty() {
        "the cua driver refused the action".to_owned()
    } else {
        text
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_successful_call_passes_its_result_through() {
        let result = json!({"content":[{"type":"text","text":"clicked"}]});
        assert_eq!(tool_outcome(result.clone()), Ok(result));
    }

    #[test]
    fn an_in_band_tool_error_becomes_err_with_its_text() {
        let result =
            json!({"isError":true,"content":[{"type":"text","text":"point_outside_window"}]});
        assert_eq!(tool_outcome(result), Err("point_outside_window".to_owned()));
    }

    #[test]
    fn an_in_band_error_without_text_still_fails() {
        assert!(tool_outcome(json!({"isError":true,"content":[]})).is_err());
    }
}
