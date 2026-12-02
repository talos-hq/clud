//! Workspace history from Antigravity's ACP stdio endpoint.

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

use running_process::{
    NativeProcess, ProcessConfig, ReadStatus, StderrMode, StdinMode, StreamKind,
};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Session {
    session_id: String,
    title: Option<String>,
    updated_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    sessions: Vec<Session>,
    next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LatestSession {
    pub session_id: String,
    pub title: Option<String>,
    pub updated_at: Option<String>,
}

pub(super) fn list(executable: &str, cwd: &Path) -> Result<Vec<(String, String)>, String> {
    let sessions = fetch_sessions(executable, cwd, Duration::from_secs(15))?;
    Ok(format_sessions(sessions))
}

pub(super) fn latest_for_cwd(
    executable: &str,
    cwd: &Path,
) -> Result<Option<LatestSession>, String> {
    let sessions = fetch_sessions(executable, cwd, Duration::from_secs(3))?;
    Ok(newest_unique_sessions(sessions)
        .into_iter()
        .next()
        .map(|session| LatestSession {
            session_id: session.session_id,
            title: session.title,
            updated_at: session.updated_at,
        }))
}

fn fetch_sessions(executable: &str, cwd: &Path, timeout: Duration) -> Result<Vec<Session>, String> {
    let process = NativeProcess::new(ProcessConfig {
        command: crate::subprocess::command_spec_for_subprocess(vec![
            executable.to_string(),
            "acp".to_string(),
        ]),
        cwd: Some(cwd.to_path_buf()),
        env: None,
        capture: true,
        stderr_mode: StderrMode::Pipe,
        creationflags: crate::win_creation_flags::invisible_helper_creationflags(),
        create_process_group: false,
        stdin_mode: StdinMode::Piped,
        nice: None,
        address_space_limit_bytes: None,
    });
    process.start().map_err(|error| error.to_string())?;
    let result = read_history(&process, cwd, Instant::now() + timeout);
    let _ = process.close_stdin();
    if process.wait(Some(Duration::from_millis(500))).is_err() {
        let _ = process.kill();
        let _ = process.wait(Some(Duration::from_secs(1)));
    }
    result
}

fn read_history(
    process: &NativeProcess,
    cwd: &Path,
    deadline: Instant,
) -> Result<Vec<Session>, String> {
    let initialized = request(
        process,
        1,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
        deadline,
    )?;
    if initialized["protocolVersion"] != 1 {
        return Err("Antigravity returned an unsupported ACP version".into());
    }
    let mut sessions = Vec::new();
    let mut cursors = HashSet::new();
    let mut cursor = None;
    for id in 2..=101 {
        let mut params = json!({"cwd": cwd});
        if let Some(cursor) = cursor.take() {
            params["cursor"] = Value::String(cursor);
        }
        let value = request(process, id, "session/list", params, deadline)?;
        let page: Page = serde_json::from_value(value).map_err(|error| error.to_string())?;
        sessions.extend(page.sessions);
        match page.next_cursor {
            None => return Ok(sessions),
            Some(next) if cursors.insert(next.clone()) => cursor = Some(next),
            Some(_) => return Err("Antigravity repeated an ACP history cursor".into()),
        }
    }
    Err("Antigravity ACP history exceeded the page limit".into())
}

fn request(
    process: &NativeProcess,
    id: u64,
    method: &str,
    params: Value,
    deadline: Instant,
) -> Result<Value, String> {
    let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    process
        .write_stdin_streaming(format!("{frame}\n").as_bytes())
        .map_err(|error| error.to_string())?;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!("Antigravity ACP {method} timed out"));
        }
        match process.read_stream(StreamKind::Stdout, Some(remaining)) {
            ReadStatus::Line(bytes) => {
                if bytes.len() > 1024 * 1024 {
                    return Err("Antigravity ACP response exceeded 1 MiB".into());
                }
                let reply: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
                if reply["id"] == id {
                    return reply.get("result").cloned().ok_or_else(|| {
                        format!("Antigravity ACP {method} failed: {}", reply["error"])
                    });
                }
            }
            ReadStatus::Eof => return Err(format!("Antigravity ACP closed during {method}")),
            ReadStatus::Timeout => return Err(format!("Antigravity ACP {method} timed out")),
        }
    }
}

fn newest_unique_sessions(mut sessions: Vec<Session>) -> Vec<Session> {
    // Antigravity emits updatedAt in UTC ISO 8601. Preserve the server's
    // order for equal values and place sessions without a timestamp last.
    fn utc_order(session: &Session) -> Option<&str> {
        session
            .updated_at
            .as_deref()
            .map(|stamp| stamp.trim_end_matches('Z'))
    }
    sessions.sort_by(|left, right| utc_order(right).cmp(&utc_order(left)));
    let mut seen = HashSet::new();
    sessions
        .into_iter()
        .filter(|session| {
            super::is_conversation_id(&session.session_id)
                && seen.insert(session.session_id.clone())
        })
        .collect()
}

fn format_sessions(sessions: Vec<Session>) -> Vec<(String, String)> {
    newest_unique_sessions(sessions)
        .into_iter()
        .map(|session| {
            let title = session
                .title
                .unwrap_or_else(|| "Untitled conversation".into());
            let detail = match session.updated_at {
                Some(timestamp) => format!("{timestamp}  {title}"),
                None => title,
            };
            (session.session_id, detail)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_unique_native_ids_in_recency_order() {
        let older = "07bded7d-8f7d-42e9-b861-5cd9273ad562";
        let newer = "d98d0331-5827-4e47-9f53-e7b311b5bb2c";
        let undated = "29993dff-d845-470a-84ae-811b061933b4";
        let page: Page = serde_json::from_value(json!({
            "sessions": [
                {"sessionId": older, "updatedAt": "2026-11-30T12:00:00Z", "title": "Earlier"},
                {"sessionId": newer, "updatedAt": "2026-11-30T12:00:00.021Z", "title": "Later"},
                {"sessionId": newer, "title": "Duplicate"},
                {"sessionId": undated},
                {"sessionId": "invalid", "title": "Invalid ID"}
            ],
            "nextCursor": "page-two"
        }))
        .unwrap();
        assert_eq!(page.next_cursor.as_deref(), Some("page-two"));
        let rows = format_sessions(page.sessions);
        assert_eq!(
            rows.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
            [newer, older, undated]
        );
        assert!(rows[0].1.ends_with("Later"));
        assert_eq!(rows[2].1, "Untitled conversation");
    }
}
