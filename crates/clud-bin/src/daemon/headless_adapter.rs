//! Typed CLI adapter for daemon-managed turns.
//!
//! Lifecycle code owns persistence and output draining. This module owns only
//! canonical plan construction and interpretation of individual JSONL lines.

use serde_json::Value;

use super::api_sessions::ApiSessionBackend;
use crate::args::Args;
use crate::backend::{Backend, ResolvedLaunchTarget};
use crate::command::{build_headless_turn_plan, HeadlessTurnRequest, LaunchPlan};

pub struct ManagedTurnPlan {
    pub command: Vec<String>,
    pub cwd: Option<String>,
    pub backend: ApiSessionBackend,
    pub unsafe_mode: bool,
}

impl ManagedTurnPlan {
    pub fn from_launch(plan: LaunchPlan) -> Result<Self, String> {
        let backend = match plan.backend {
            Backend::Claude => ApiSessionBackend::Claude,
            Backend::Codex => ApiSessionBackend::Codex,
            _ => return Err("unsupported API turn backend".into()),
        };
        Ok(Self {
            command: plan.command,
            cwd: plan.cwd,
            backend,
            unsafe_mode: plan.unsafe_mode,
        })
    }
}

pub(super) fn antigravity_turn_plan(
    executable: &str,
    cwd: &std::path::Path,
    model: Option<&str>,
    resume: Option<&str>,
    message: String,
) -> ManagedTurnPlan {
    let mut command = vec![executable.to_string()];
    if let Some(model) = model {
        command.extend(["--model".into(), model.into()]);
    }
    if let Some(id) = resume {
        command.extend(["--conversation".into(), id.into()]);
    }
    command.extend([
        "--print".into(),
        message,
        "--output-format".into(),
        "stream-json".into(),
    ]);
    ManagedTurnPlan {
        command,
        cwd: Some(cwd.to_string_lossy().into_owned()),
        backend: ApiSessionBackend::Antigravity,
        unsafe_mode: false,
    }
}

/// Build a captured initial or resumed provider turn. The request surface has
/// no raw argv or environment fields.
#[allow(dead_code)] // Consumed by the logical-session controller in #1038.
pub(super) fn build_turn_plan(
    args: &Args,
    target: ResolvedLaunchTarget,
    backend_path: &str,
    request: &HeadlessTurnRequest,
) -> Result<LaunchPlan, String> {
    build_headless_turn_plan(args, target, backend_path, request)
}

/// A normalized backend JSONL record for the future session controller.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // The controller lands in the following lifecycle slice.
pub(super) enum BackendEvent {
    ProviderSessionId(String),
    AntigravityResult {
        id: Option<String>,
        payload: Value,
        failed: bool,
    },
    Opaque(Value),
    Malformed {
        line: String,
        error: String,
    },
}

/// Parse one JSONL record without treating future provider events as errors.
#[allow(dead_code)] // The worker output observer lands in the following slice.
pub(super) fn parse_backend_event(backend: ApiSessionBackend, line: &str) -> BackendEvent {
    let value = match serde_json::from_str::<Value>(line) {
        Ok(value) => value,
        Err(error) => {
            return BackendEvent::Malformed {
                line: line.to_string(),
                error: error.to_string(),
            }
        }
    };
    if backend == ApiSessionBackend::Antigravity {
        if let Some(payload) = value.get("result").filter(|_| value["event"] == "result") {
            return BackendEvent::AntigravityResult {
                id: payload["conversation_id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned),
                failed: payload["status"] != "SUCCESS",
                payload: payload.clone(),
            };
        }
        if value["event"] == "init" {
            if let Some(id) = value["conversation_id"]
                .as_str()
                .filter(|id| !id.is_empty())
            {
                return BackendEvent::ProviderSessionId(id.to_string());
            }
        }
        return BackendEvent::Opaque(value);
    }
    let identity = match backend {
        ApiSessionBackend::Claude => value
            .get("type")
            .and_then(Value::as_str)
            .filter(|kind| *kind == "system")
            .and_then(|_| value.get("subtype").and_then(Value::as_str))
            .filter(|kind| *kind == "init")
            .and_then(|_| value.get("session_id").and_then(Value::as_str)),
        ApiSessionBackend::Codex => value
            .get("type")
            .and_then(Value::as_str)
            .filter(|kind| *kind == "thread.started")
            .and_then(|_| value.get("thread_id").and_then(Value::as_str)),
        ApiSessionBackend::Antigravity => unreachable!("Antigravity was handled above"),
    };
    identity
        .filter(|id| !id.is_empty())
        .map(|id| BackendEvent::ProviderSessionId(id.to_string()))
        .unwrap_or(BackendEvent::Opaque(value))
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::backend::{HarnessSelection, PreferenceSource, RoutingMode};
    use crate::command::HeadlessSession;

    fn args(raw: &[&str]) -> Args {
        Args::try_parse_from(raw).unwrap()
    }

    fn target(backend: Backend) -> ResolvedLaunchTarget {
        ResolvedLaunchTarget {
            routing_mode: RoutingMode::Direct,
            model_provider: backend.as_model_provider(),
            requested_harness: HarnessSelection::Default,
            effective_harness: backend,
            provider_source: PreferenceSource::BuiltInDefault,
            harness_source: PreferenceSource::BuiltInDefault,
        }
    }

    fn request(session: HeadlessSession) -> HeadlessTurnRequest {
        HeadlessTurnRequest {
            message: "hello".to_string(),
            cwd: std::env::current_dir().unwrap(),
            session,
        }
    }

    fn command_without_deletion_policy(plan: &LaunchPlan) -> Vec<String> {
        let mut command = plan.command.clone();
        if command[0] == "claude" {
            assert_eq!(command[1], "--append-system-prompt");
            assert!(command[2].contains(&crate::deletion_rules::generated().instructions));
            command.drain(1..3);
            // Fixed policy tokens, not part of the argv these tests pin (#2233):
            // the dropped-tool list and the bounded subagent definition.
            command.retain(|arg| {
                !arg.starts_with("--disallowedTools=") && !arg.starts_with("--agents=")
            });
        } else {
            for prefix in [
                "hooks.PreToolUse=",
                "hooks.state=",
                "developer_instructions=",
            ] {
                let index = command
                    .iter()
                    .position(|arg| arg.starts_with(prefix))
                    .unwrap();
                assert_eq!(command[index - 1], "-c");
                assert!(index > command.iter().position(|arg| arg == "exec").unwrap());
                command.drain(index - 1..index + 1);
            }
        }
        command
    }

    #[test]
    fn claude_initial_and_resume_use_stream_json_identity_argv() {
        let initial = build_turn_plan(
            &args(&["clud", "--safe", "--model", "claude-test"]),
            target(Backend::Claude),
            "claude",
            &request(HeadlessSession::Initial {
                claude_session_id: Some("claude-uuid".to_string()),
            }),
        )
        .unwrap();
        assert_eq!(
            command_without_deletion_policy(&initial),
            [
                "claude",
                "--model",
                "claude-test",
                "--output-format",
                "stream-json",
                "--verbose",
                "--session-id",
                "claude-uuid",
                "-p",
                "hello"
            ]
        );
        assert_eq!(initial.launch_mode, crate::backend::LaunchMode::Subprocess);
        assert!(!initial.stream_json_progress);

        let resumed = build_turn_plan(
            &args(&["clud", "--safe"]),
            target(Backend::Claude),
            "claude",
            &request(HeadlessSession::Resume {
                provider_session_id: "claude-uuid".to_string(),
            }),
        )
        .unwrap();
        assert!(resumed
            .command
            .windows(3)
            .any(|window| window == ["--resume", "claude-uuid", "-p"]));
    }

    #[test]
    fn codex_initial_and_resume_use_exec_json() {
        let initial = build_turn_plan(
            &args(&["clud", "--codex", "--safe", "--model", "gpt-test"]),
            target(Backend::Codex),
            "codex",
            &request(HeadlessSession::Initial {
                claude_session_id: None,
            }),
        )
        .unwrap();
        assert_eq!(
            command_without_deletion_policy(&initial),
            [
                "codex",
                "-c",
                r#"approvals_reviewer="auto_review""#,
                "exec",
                "--json",
                "-m",
                "gpt-test",
                "hello"
            ]
        );
        let resumed = build_turn_plan(
            // This is the CLI-shaped resume input the HTTP/lifecycle slice
            // will translate into a typed request; the adapter must not fall
            // back to Codex's interactive `resume` argv.
            &args(&[
                "clud",
                "--codex",
                "--safe",
                "-r",
                "thread-123",
                "-p",
                "hello",
            ]),
            target(Backend::Codex),
            "codex",
            &request(HeadlessSession::Resume {
                provider_session_id: "thread-123".to_string(),
            }),
        )
        .unwrap();
        assert_eq!(
            command_without_deletion_policy(&resumed),
            [
                "codex",
                "-c",
                r#"approvals_reviewer="auto_review""#,
                "exec",
                "resume",
                "--json",
                "thread-123",
                "hello"
            ]
        );
    }

    #[test]
    fn parser_extracts_ids_and_keeps_unknown_and_malformed_records() {
        assert_eq!(
            parse_backend_event(
                ApiSessionBackend::Claude,
                r#"{"type":"system","subtype":"init","session_id":"claude-uuid"}"#
            ),
            BackendEvent::ProviderSessionId("claude-uuid".to_string())
        );
        assert_eq!(
            parse_backend_event(
                ApiSessionBackend::Codex,
                r#"{"type":"thread.started","thread_id":"thread-123"}"#
            ),
            BackendEvent::ProviderSessionId("thread-123".to_string())
        );
        assert!(matches!(
            parse_backend_event(
                ApiSessionBackend::Codex,
                r#"{"type":"future.event","data":1}"#
            ),
            BackendEvent::Opaque(_)
        ));
        assert!(matches!(
            parse_backend_event(ApiSessionBackend::Claude, "not json"),
            BackendEvent::Malformed { .. }
        ));
    }

    #[test]
    fn headless_request_rejects_relative_cwd_and_missing_identity() {
        let request = HeadlessTurnRequest {
            message: "hello".to_string(),
            cwd: "relative".into(),
            session: HeadlessSession::Initial {
                claude_session_id: None,
            },
        };
        assert!(build_turn_plan(
            &args(&["clud"]),
            target(Backend::Claude),
            "claude",
            &request
        )
        .is_err());
    }
}
