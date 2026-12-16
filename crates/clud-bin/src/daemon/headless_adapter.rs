//! Typed CLI adapter for daemon-managed turns.
//!
//! Lifecycle code owns persistence and output draining. This module owns only
//! canonical plan construction and interpretation of individual JSONL lines.

use serde::{de::DeserializeOwned, Deserialize, Deserializer};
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
    pub soul_env: Vec<(String, String)>,
    pub resurrect_token: Option<String>,
    pub(crate) overlay: Option<crate::antigravity_cli::mcp::AntigravityOverlay>,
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
            soul_env: plan.soul_env,
            resurrect_token: plan.resurrect_token,
            overlay: None,
        })
    }
}

pub(super) fn antigravity_turn_plan(
    executable: &str,
    cwd: &std::path::Path,
    model: Option<&str>,
    resume: Option<&str>,
    permissions: crate::antigravity_cli::PermissionMode,
    message: String,
    overlay: Option<crate::antigravity_cli::mcp::AntigravityOverlay>,
) -> ManagedTurnPlan {
    let add_dir = overlay
        .as_ref()
        .map(|o| o.add_dir_path().to_string_lossy().into_owned());
    let settings = overlay
        .as_ref()
        .and_then(|o| o.settings_path())
        .map(|p| p.to_string_lossy().into_owned());
    let command = crate::antigravity_cli::LaunchOptions {
        model,
        conversation: resume,
        prompt: Some(&message),
        permissions,
        add_dir: add_dir.as_deref(),
        settings: settings.as_deref(),
        ..Default::default()
    }
    .argv(executable);
    ManagedTurnPlan {
        command,
        cwd: Some(cwd.to_string_lossy().into_owned()),
        backend: ApiSessionBackend::Antigravity,
        unsafe_mode: false,
        soul_env: Vec::new(),
        resurrect_token: None,
        overlay,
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

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClaudeWireEvent {
    System {
        #[serde(flatten)]
        subtype: ClaudeSystemEvent,
    },
}

#[derive(Deserialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
enum ClaudeSystemEvent {
    Init { session_id: String },
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum CodexWireEvent {
    #[serde(rename = "thread.started")]
    ThreadStarted { thread_id: String },
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum AntigravityWireEvent {
    Init { conversation_id: String },
    Result { result: Value },
}

#[derive(Default, Deserialize)]
struct AntigravityResultIdentity {
    #[serde(default, deserialize_with = "optional_wire_field")]
    conversation_id: Option<String>,
    #[serde(default, deserialize_with = "optional_wire_field")]
    status: Option<AntigravityStatus>,
}

fn optional_wire_field<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let raw = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(raw).ok())
}

#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum AntigravityStatus {
    Success,
    #[serde(other)]
    Other,
}

/// Parse one JSONL record without treating future provider events as errors.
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
    let identity = match backend {
        ApiSessionBackend::Claude => match ClaudeWireEvent::deserialize(&value) {
            Ok(ClaudeWireEvent::System {
                subtype: ClaudeSystemEvent::Init { session_id },
            }) => Some(session_id),
            Err(_) => None,
        },
        ApiSessionBackend::Codex => match CodexWireEvent::deserialize(&value) {
            Ok(CodexWireEvent::ThreadStarted { thread_id }) => Some(thread_id),
            Err(_) => None,
        },
        ApiSessionBackend::Antigravity => match AntigravityWireEvent::deserialize(&value) {
            Ok(AntigravityWireEvent::Init { conversation_id }) => Some(conversation_id),
            Ok(AntigravityWireEvent::Result { result }) => {
                let identity = AntigravityResultIdentity::deserialize(&result).unwrap_or_default();
                return BackendEvent::AntigravityResult {
                    id: identity.conversation_id.filter(|id| !id.is_empty()),
                    failed: !matches!(identity.status, Some(AntigravityStatus::Success)),
                    payload: result,
                };
            }
            Err(_) => None,
        },
    };
    identity
        .filter(|id| !id.is_empty())
        .map(BackendEvent::ProviderSessionId)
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
            // The subagent board-hook settings, pinned by
            // `claude_turns_register_the_subagent_board_hooks` (#3123).
            if let Some(index) = command.iter().position(|arg| arg == "--settings") {
                command.drain(index..index + 2);
            }
        } else {
            let mut hook_override_count = 0usize;
            for prefix in ["hooks.PreToolUse=", "hooks.state="] {
                if let Some(index) = command.iter().position(|arg| arg.starts_with(prefix)) {
                    hook_override_count += 1;
                    assert_eq!(command[index - 1], "-c");
                    assert!(index > command.iter().position(|arg| arg == "exec").unwrap());
                    command.drain(index - 1..index + 1);
                }
            }
            assert!(
                hook_override_count == 0 || hook_override_count == 2,
                "hooks.PreToolUse and hooks.state must be injected or skipped together"
            );
            let index = command
                .iter()
                .position(|arg| arg.starts_with("developer_instructions="))
                .unwrap();
            assert_eq!(command[index - 1], "-c");
            assert!(index > command.iter().position(|arg| arg == "exec").unwrap());
            command.drain(index - 1..index + 1);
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
    fn claude_turns_register_the_subagent_board_hooks() {
        // A daemon turn builds no settings file, so a subagent inside a
        // `session_start` Claude session got no SubagentStart board id (#3123).
        for session in [
            HeadlessSession::Initial {
                claude_session_id: Some("claude-uuid".to_string()),
            },
            HeadlessSession::Resume {
                provider_session_id: "claude-uuid".to_string(),
            },
        ] {
            let plan = build_turn_plan(
                &args(&["clud"]),
                target(Backend::Claude),
                "claude",
                &request(session),
            )
            .unwrap();
            let index = plan
                .command
                .iter()
                .position(|arg| arg == "--settings")
                .expect("--settings present");
            assert!(index < plan.command.iter().position(|arg| arg == "-p").unwrap());
            let settings: serde_json::Value =
                serde_json::from_str(&plan.command[index + 1]).expect("inline JSON settings");
            for event in ["SubagentStart", "SubagentStop"] {
                assert_eq!(
                    settings["hooks"][event][0]["hooks"][0]["command"],
                    crate::clud_hooks_compile::dispatcher_command(event),
                    "{event}"
                );
            }
        }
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
    fn antigravity_turn_plan_attaches_overlay_add_dir_and_holds_lifetime() {
        let cwd = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let mcp_plan =
            crate::antigravity_cli::mcp::build_plan(&crate::antigravity_cli::mcp::McpPlanInput {
                is_interactive: false,
                safe: false,
                computer_use: false,
                no_computer_use: true,
                allow_secrets: false,
                cwd: Some(cwd.path()),
                clud_bridge: Some((
                    std::path::Path::new("/opt/clud"),
                    serde_json::json!({
                        "type": "stdio",
                        "command": "/opt/venv/bin/python",
                        "args": ["-m", "clud.mcp_server"],
                    }),
                )),
                clud_exe: None,
                ..Default::default()
            });
        let overlay = crate::antigravity_cli::mcp::materialize_for_daemon_turn(&mcp_plan)
            .unwrap()
            .expect("daemon overlay");
        let overlay_path = overlay.add_dir_path().to_path_buf();
        let plan = antigravity_turn_plan(
            "agy",
            cwd.path(),
            Some("gemini-model"),
            None,
            crate::antigravity_cli::PermissionMode::SkipPermissions,
            "hello".into(),
            Some(overlay),
        );
        assert!(plan
            .command
            .windows(2)
            .any(|pair| pair == ["--add-dir", overlay_path.to_string_lossy().as_ref()]));
        assert!(overlay_path.join(".agents/mcp_config.json").is_file());
        drop(plan);
        assert!(!overlay_path.exists());
    }

    #[test]
    fn antigravity_result_fields_decode_independently() {
        for (line, expected_id, failed) in [
            (
                r#"{"event":"result","result":{"conversation_id":17,"status":"SUCCESS"}}"#,
                None,
                false,
            ),
            (
                r#"{"event":"result","result":{"conversation_id":"google-id","status":17}}"#,
                Some("google-id"),
                true,
            ),
        ] {
            let BackendEvent::AntigravityResult {
                id, failed: actual, ..
            } = parse_backend_event(ApiSessionBackend::Antigravity, line)
            else {
                panic!("expected an Antigravity result");
            };
            assert_eq!(id.as_deref(), expected_id);
            assert_eq!(actual, failed);
        }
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
