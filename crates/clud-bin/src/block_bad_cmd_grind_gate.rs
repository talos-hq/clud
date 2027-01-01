//! Bind one gate shell command to native, session-local workflow metadata.
//!
//! Readiness additionally requires the native tool outcome recorded by `evidence`.

use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::hook_event::HookEvent;
use serde_json::Value;

use super::block_bad_cmd_grind_caps::GrindRole;
use super::{block_bad_cmd_gate, block_bad_cmd_grind_caps, HookPayloadView};

const MAX_METADATA_BYTES: u64 = 8192;
const MAX_GOALS: usize = 256;
const MAX_BLOCKERS: usize = 64;
const METADATA_FLUSH_DELAYS_MS: &[u64] = &[10, 20, 40, 80, 160, 320];

#[path = "block_bad_cmd_grind_gate_evidence.rs"]
mod evidence;

#[path = "block_bad_cmd_grind_resume.rs"]
mod resume;

pub(super) fn resume_reason(payload: &HookPayloadView) -> Option<String> {
    resume::reason(payload)
}

pub(super) fn guards_report_tool(tool: &str) -> bool {
    tool == "StructuredOutput"
}

pub(super) fn rewrite(payload: &HookPayloadView) -> Result<String, String> {
    let facts = crate::grind_facts::lookup(payload.session_id.as_deref());
    evidence::rewrite(payload, facts.facts().ok_or("missing valid run facts")?)
}

pub(super) fn observe(event: &HookEvent, raw: &Value, payload: &HookPayloadView) {
    resume::observe(event, raw, payload);
    if payload.grind_role() != Some(GrindRole::Gate) || payload.tool_name != "Bash" {
        return;
    }
    let facts = crate::grind_facts::lookup(payload.session_id.as_deref());
    if let Some(facts) = facts.facts() {
        let _ = evidence::observe(event, raw, payload, facts);
    }
}

pub(super) fn reason(payload: &HookPayloadView) -> Option<String> {
    let role = GrindRole::Gate;
    if let Some(reason) = block_bad_cmd_grind_caps::tool_reason(
        role,
        &payload.tool_name,
        &block_bad_cmd_grind_caps::RunFacts::default(),
    ) {
        return Some(reason);
    }
    let facts = crate::grind_facts::lookup(payload.session_id.as_deref());
    let result = facts
        .facts()
        .ok_or_else(|| "missing valid run facts".to_string())
        .and_then(|facts| {
            if guards_report_tool(&payload.tool_name) {
                evidence::report(payload, facts)
            } else if block_bad_cmd_gate::gates_tool(&payload.tool_name) {
                authorize(payload, facts)?;
                evidence::claim(payload, facts)
            } else {
                Ok(())
            }
        });
    result.err().map(|error| format!("{role}: {error}"))
}

fn authorize(payload: &HookPayloadView, facts: &Value) -> Result<(), String> {
    if payload.tool_name != "Bash" {
        return Err("approved gate checks require the native Bash tool".into());
    }
    if payload
        .tool_input
        .as_ref()
        .and_then(|input| input.get("run_in_background"))
        .is_some_and(|value| value != &Value::Bool(false))
    {
        return Err("gate checks must complete in the foreground".into());
    }
    let check = bound_check(payload, facts)?;
    if check != payload.command {
        return Err("command differs from this agent's approved check".into());
    }
    block_bad_cmd_grind_caps::orchestrator_shell_reason(&check).map_or(Ok(()), Err)
}

fn bound_check(payload: &HookPayloadView, facts: &Value) -> Result<String, String> {
    if facts.get("phase").and_then(Value::as_str) == Some("plan") {
        return Err("checks cannot run during plan-only inspection".into());
    }
    let graph = facts.get("orchestration").ok_or("missing approved graph")?;
    let root = graph.get("session_root").and_then(Value::as_str);
    if root.map(Path::new) != Some(payload.cwd.as_path()) {
        return Err("gate cwd differs from the approved session root".into());
    }
    let label = native_label(payload)?;
    approved_check(graph, &label)
}

enum LabelScan {
    Found(String),
    Retry(String),
    Fatal(String),
}

fn directory_scan(path: &Path) -> Result<(), LabelScan> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => Ok(()),
        Ok(_) => Err(LabelScan::Fatal(
            "workflow identity directory is not a regular directory".into(),
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            Err(LabelScan::Retry(error.to_string()))
        }
        Err(error) => Err(LabelScan::Fatal(error.to_string())),
    }
}

fn validated_session_dir(payload: &HookPayloadView) -> Result<(PathBuf, String), String> {
    let session = payload.session_id.as_deref().ok_or("missing session id")?;
    let agent = payload
        .agent_id
        .as_deref()
        .ok_or("missing native agent id")?;
    if !crate::grind_facts::valid_session_id(session)
        || !crate::grind_facts::valid_session_id(agent)
    {
        return Err("invalid native identity".into());
    }
    let transcript = payload
        .transcript_path
        .as_deref()
        .ok_or("missing transcript path")?;
    if !transcript.is_absolute()
        || transcript.file_name() != Some(std::ffi::OsStr::new(&format!("{session}.jsonl")))
    {
        return Err("transcript does not identify this parent session".into());
    }
    if !std::fs::symlink_metadata(transcript)
        .map_err(|e| e.to_string())?
        .file_type()
        .is_file()
    {
        return Err("session transcript is not a regular file".into());
    }
    Ok((transcript.with_extension(""), agent.to_owned()))
}

// Claude Code's Workflow runtime writes `agent-<id>.meta.json` asynchronously
// while dispatching the subagent's first model turn (#3405). Give missing or
// partially flushed metadata a small bounded retry window; invalid roles,
// symlinks, oversized files, and ambiguity still fail closed immediately.
fn native_label(payload: &HookPayloadView) -> Result<String, String> {
    let (session_dir, agent) = validated_session_dir(payload)?;
    let mut attempt = scan_native_label(&session_dir, &agent);
    for &delay in METADATA_FLUSH_DELAYS_MS {
        match attempt {
            LabelScan::Found(label) => return Ok(label),
            LabelScan::Fatal(error) => return Err(error),
            LabelScan::Retry(_) => {
                std::thread::sleep(Duration::from_millis(delay));
                attempt = scan_native_label(&session_dir, &agent);
            }
        }
    }
    match attempt {
        LabelScan::Found(label) => Ok(label),
        LabelScan::Retry(error) | LabelScan::Fatal(error) => Err(error),
    }
}

fn scan_native_label(session_dir: &Path, agent: &str) -> LabelScan {
    let agents_dir = session_dir.join("subagents");
    let workflows = agents_dir.join("workflows");
    for path in [session_dir, &agents_dir, &workflows] {
        if let Err(outcome) = directory_scan(path) {
            return outcome;
        }
    }
    // A recurring native /loop keeps prior runs in this session directory.
    // Stream entries with constant memory rather than limiting session lifetime.
    let entries = match std::fs::read_dir(&workflows) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return LabelScan::Retry(error.to_string());
        }
        Err(error) => return LabelScan::Fatal(error.to_string()),
    };
    let mut label = None;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => return LabelScan::Fatal(error.to_string()),
        };
        match entry_label(&entry, agent) {
            Ok(None) => {}
            Ok(Some(found)) if label.is_none() => label = Some(found),
            Ok(Some(_)) => return LabelScan::Fatal("ambiguous native agent metadata".into()),
            Err(outcome) => return outcome,
        }
    }
    label.map_or_else(
        || LabelScan::Retry("missing native agent metadata".into()),
        LabelScan::Found,
    )
}

fn entry_label(entry: &std::fs::DirEntry, agent: &str) -> Result<Option<String>, LabelScan> {
    let file_type = match entry.file_type() {
        Ok(file_type) => file_type,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(LabelScan::Fatal(error.to_string())),
    };
    if !file_type.is_dir() {
        return Ok(None);
    }
    directory_scan(&entry.path())?;
    let path = entry.path().join(format!("agent-{agent}.meta.json"));
    match path.try_exists() {
        Ok(true) => {}
        Ok(false) => return Ok(None),
        Err(error) => return Err(LabelScan::Fatal(error.to_string())),
    }
    match read_label_scan(&path) {
        LabelScan::Found(label) => Ok(Some(label)),
        other => Err(other),
    }
}

fn read_label_scan(path: &Path) -> LabelScan {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return LabelScan::Retry(error.to_string());
        }
        Err(error) => return LabelScan::Fatal(error.to_string()),
    };
    if !metadata.file_type().is_file() {
        return LabelScan::Fatal("agent metadata is not a regular file".into());
    }
    let mut bytes = Vec::new();
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return LabelScan::Retry(error.to_string());
        }
        Err(error) => return LabelScan::Fatal(error.to_string()),
    };
    if let Err(error) = file.take(MAX_METADATA_BYTES + 1).read_to_end(&mut bytes) {
        return if error.kind() == ErrorKind::NotFound {
            LabelScan::Retry(error.to_string())
        } else {
            LabelScan::Fatal(error.to_string())
        };
    }
    if bytes.len() as u64 > MAX_METADATA_BYTES {
        return LabelScan::Fatal("agent metadata exceeds size limit".into());
    }
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => return LabelScan::Retry(error.to_string()),
    };
    let recorded = value.get("agentType").and_then(Value::as_str);
    if recorded.and_then(GrindRole::from_agent_type) != Some(GrindRole::Gate) {
        return LabelScan::Fatal("native metadata role differs from grind-gate".into());
    }
    match value
        .get("description")
        .and_then(Value::as_str)
        .filter(|label| !label.is_empty())
    {
        Some(label) => LabelScan::Found(label.to_owned()),
        None => LabelScan::Fatal("missing native task label".into()),
    }
}

fn approved_check(graph: &Value, label: &str) -> Result<String, String> {
    let repo = graph
        .get("session_repo")
        .and_then(Value::as_str)
        .filter(|repo| !repo.is_empty())
        .ok_or("missing approved session repository")?;
    let goals = graph
        .get("goals")
        .and_then(Value::as_array)
        .ok_or("missing approved goals")?;
    if goals.len() > MAX_GOALS {
        return Err("approved graph exceeds gate lookup limit".into());
    }
    let mut check = None;
    for goal in goals {
        let id = goal
            .get("id")
            .and_then(Value::as_str)
            .ok_or("missing approved goal id")?;
        let blockers = goal
            .get("blockers")
            .and_then(Value::as_array)
            .ok_or("missing blockers")?;
        if blockers.len() > MAX_BLOCKERS {
            return Err("approved goal exceeds blocker lookup limit".into());
        }
        for (index, blocker) in blockers.iter().enumerate() {
            if label != format!("gate:{id}:{index}") {
                continue;
            }
            if check.is_some() {
                return Err("ambiguous approved gate label".into());
            }
            if goal.get("repo").and_then(Value::as_str) != Some(repo) {
                return Err("gate belongs to a different repository session".into());
            }
            if !matches!(
                blocker.get("when").and_then(Value::as_str),
                Some("released" | "tag" | "published")
            ) {
                return Err("gate is not an approved publication condition".into());
            }
            check = Some(
                blocker
                    .get("check")
                    .and_then(Value::as_str)
                    .filter(|command| !command.trim().is_empty())
                    .ok_or("missing approved check")?
                    .to_owned(),
            );
        }
    }
    check.ok_or_else(|| "native task label has no approved gate".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Fixture {
        root: kernal_api::platform::fs::TemporaryDirectory,
        payload: HookPayloadView,
        facts: Value,
    }

    impl Fixture {
        fn new() -> Self {
            let root = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
            let transcript = root.path().join("session.jsonl");
            std::fs::write(&transcript, "{}").unwrap();
            let payload = HookPayloadView {
                tool_name: "Bash".into(),
                command: "echo CHECK_LEFT".into(),
                cwd: root.path().into(),
                tool_input: None,
                agent_id: Some("left-agent".into()),
                agent_type: Some(GrindRole::Gate.agent_type().into()),
                session_id: Some("session".into()),
                transcript_path: Some(transcript),
            };
            let facts = json!({"orchestration": {
                "session_repo": "o/r", "session_root": root.path(),
                "goals": [{"id": "downstream", "repo": "o/r", "blockers": [
                    {"goal": "left", "when": "released", "check": "echo CHECK_LEFT"},
                    {"goal": "right", "when": "published", "check": "echo CHECK_RIGHT"}
                ]}]
            }});
            let fixture = Self {
                root,
                payload,
                facts,
            };
            fixture.metadata("wf-one", "left-agent", "gate:downstream:0");
            fixture.metadata("wf-one", "right-agent", "gate:downstream:1");
            fixture
        }

        fn metadata(&self, workflow: &str, agent: &str, label: &str) -> std::path::PathBuf {
            let directory = self
                .root
                .path()
                .join("session/subagents/workflows")
                .join(workflow);
            std::fs::create_dir_all(&directory).unwrap();
            let path = directory.join(format!("agent-{agent}.meta.json"));
            std::fs::write(
                &path,
                json!({
                    "agentType": GrindRole::Gate.agent_type(), "description": label
                })
                .to_string(),
            )
            .unwrap();
            path
        }

        fn allowed(&self) -> bool {
            authorize(&self.payload, &self.facts).is_ok()
        }
    }

    #[test]
    fn readiness_requires_a_successful_native_outcome_for_this_binding() {
        let mut fixture = Fixture::new();
        let mut report = fixture.payload.clone();
        report.tool_name = "StructuredOutput".into();
        report.tool_input = Some(json!({"ready": true}));
        assert!(evidence::report(&report, &fixture.facts).is_err());
        evidence::claim(&fixture.payload, &fixture.facts).unwrap();
        assert!(evidence::claim(&fixture.payload, &fixture.facts).is_err());
        assert!(evidence::report(&report, &fixture.facts).is_err());
        let state: Value = serde_json::from_slice(
            &std::fs::read(fixture.root.path().join("session/gate-left-agent.json")).unwrap(),
        )
        .unwrap();
        let nonce = state["nonce"].as_str().unwrap();
        let response = json!({"tool_response": {"interrupted": false,
            "stdout": format!("actual output\nCLUD_GATE_EXIT_{nonce}:0\n")}});
        evidence::observe(
            &HookEvent::PostToolUse,
            &response,
            &fixture.payload,
            &fixture.facts,
        )
        .unwrap();
        assert!(evidence::report(&report, &fixture.facts).is_ok());
        fixture.facts["orchestration"]["goals"][0]["blockers"][0]["check"] = json!("echo CHANGED");
        assert!(evidence::report(&report, &fixture.facts).is_err());
    }

    #[test]
    fn failed_interrupted_and_unknown_outcomes_cannot_release_a_gate() {
        for (event, response) in [
            (&HookEvent::PostToolUseFailure, json!({})),
            (
                &HookEvent::PostToolUse,
                json!({"tool_response": {"interrupted": true}}),
            ),
            (&HookEvent::PostToolUse, json!({})),
        ] {
            let fixture = Fixture::new();
            evidence::claim(&fixture.payload, &fixture.facts).unwrap();
            evidence::observe(event, &response, &fixture.payload, &fixture.facts).unwrap();
            let mut report = fixture.payload.clone();
            report.tool_name = "StructuredOutput".into();
            report.tool_input = Some(json!({"ready": true}));
            assert!(evidence::report(&report, &fixture.facts).is_err());
            report.tool_input = Some(json!({"ready": false}));
            assert!(evidence::report(&report, &fixture.facts).is_ok());
        }
    }

    #[test]
    fn background_requests_cannot_claim_an_execution() {
        let mut fixture = Fixture::new();
        fixture.payload.tool_input = Some(json!({"run_in_background": true}));
        assert!(authorize(&fixture.payload, &fixture.facts).is_err());
    }

    #[test]
    fn nonzero_and_unfinished_receipts_cannot_report_ready() {
        for (status, extra) in [
            (1, json!({})),
            (0, json!({"backgroundTaskId": "still-running"})),
            (0, json!({"timedOutAfterMs": 1000})),
            (0, json!({"backgroundedByUser": true})),
            (0, json!({"noExitStatus": true})),
        ] {
            let fixture = Fixture::new();
            evidence::claim(&fixture.payload, &fixture.facts).unwrap();
            let path = fixture.root.path().join("session/gate-left-agent.json");
            let state: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            let nonce = state["nonce"].as_str().unwrap();
            let mut response = json!({"interrupted": false,
                "stdout": format!("CLUD_GATE_EXIT_{nonce}:{status}\n")});
            response
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            evidence::observe(
                &HookEvent::PostToolUse,
                &json!({"tool_response": response}),
                &fixture.payload,
                &fixture.facts,
            )
            .unwrap();
            let mut report = fixture.payload.clone();
            report.tool_name = "StructuredOutput".into();
            report.tool_input = Some(json!({"ready": true}));
            assert!(evidence::report(&report, &fixture.facts).is_err());
        }
    }

    #[test]
    fn each_agent_may_execute_only_its_own_approved_check() {
        let mut fixture = Fixture::new();
        assert!(fixture.allowed());
        fixture.payload.command = "echo CHECK_RIGHT".into();
        assert!(!fixture.allowed());
        fixture.payload.agent_id = Some("right-agent".into());
        assert!(fixture.allowed());
        fixture.payload.command = "echo CHECK_LEFT".into();
        assert!(!fixture.allowed());
    }

    #[test]
    fn approved_posix_text_is_not_authorized_in_other_shells() {
        let mut fixture = Fixture::new();
        fixture.payload.command = "echo %CANARY%".into();
        fixture.facts["orchestration"]["goals"][0]["blockers"][0]["check"] =
            json!(fixture.payload.command);
        assert!(fixture.allowed());
        for tool in [
            "cmd",
            "PowerShell",
            "powershell",
            "pwsh",
            "shell",
            "exec_command",
            "bash",
        ] {
            fixture.payload.tool_name = tool.into();
            assert!(!fixture.allowed(), "{tool}");
            assert!(reason(&fixture.payload).is_some(), "{tool}");
        }
    }

    #[test]
    fn check_text_is_exact_and_remains_read_only() {
        let mut fixture = Fixture::new();
        for command in [
            "echo CHECK_LEFT; true",
            "echo CHECK_LEFT > output",
            " echo CHECK_LEFT",
        ] {
            fixture.payload.command = command.into();
            assert!(!fixture.allowed(), "{command}");
        }
        fixture.payload.command = "gh release create v1 --repo o/r".into();
        fixture.facts["orchestration"]["goals"][0]["blockers"][0]["check"] =
            json!(fixture.payload.command);
        assert!(!fixture.allowed());
    }

    #[test]
    fn missing_or_mismatched_native_identity_is_denied() {
        let fixture = Fixture::new();
        for (session, agent) in [
            (None, Some("left-agent")),
            (Some("session"), None),
            (Some("../session"), Some("left-agent")),
            (Some("session"), Some("../left-agent")),
            (Some("other-session"), Some("left-agent")),
            (Some("session"), Some("unknown")),
        ] {
            let mut payload = fixture.payload.clone();
            payload.session_id = session.map(str::to_owned);
            payload.agent_id = agent.map(str::to_owned);
            assert!(authorize(&payload, &fixture.facts).is_err());
        }
        let mut payload = fixture.payload.clone();
        payload.transcript_path = None;
        assert!(authorize(&payload, &fixture.facts).is_err());
    }

    #[test]
    fn duplicate_metadata_and_unapproved_labels_fail_closed() {
        let fixture = Fixture::new();
        fixture.metadata("wf-two", "left-agent", "gate:downstream:1");
        assert!(!fixture.allowed());
        let fixture = Fixture::new();
        fixture.metadata("wf-one", "left-agent", "gate:unapproved:0");
        assert!(!fixture.allowed());
    }

    #[test]
    fn malformed_role_and_oversized_metadata_fail_closed() {
        for data in [
            "{}".into(),
            "not json".into(),
            "x".repeat(8193),
            json!({"agentType": "grind-editor", "description": "gate:downstream:0"}).to_string(),
        ] {
            let fixture = Fixture::new();
            let path = fixture.metadata("wf-one", "left-agent", "gate:downstream:0");
            std::fs::write(path, data).unwrap();
            assert!(!fixture.allowed());
        }
    }

    #[test]
    fn session_root_repository_phase_and_condition_must_match() {
        for change in [
            json!({"root": "/other"}),
            json!({"repo": "o/other"}),
            json!({"phase": "plan"}),
            json!({"condition": "merged"}),
        ] {
            let mut fixture = Fixture::new();
            if let Some(root) = change.get("root") {
                fixture.facts["orchestration"]["session_root"] = root.clone();
            }
            if let Some(repo) = change.get("repo") {
                fixture.facts["orchestration"]["goals"][0]["repo"] = repo.clone();
            }
            if let Some(phase) = change.get("phase") {
                fixture.facts["phase"] = phase.clone();
            }
            if let Some(condition) = change.get("condition") {
                fixture.facts["orchestration"]["goals"][0]["blockers"][0]["when"] =
                    condition.clone();
            }
            assert!(!fixture.allowed(), "{change}");
        }
    }

    #[test]
    fn gate_identity_survives_more_than_sixty_four_prior_workflows() {
        let fixture = Fixture::new();
        for index in 0..128 {
            fixture.metadata(&format!("wf-prior-{index}"), "unrelated", "unused");
        }
        assert!(fixture.allowed());
        fixture.metadata("wf-duplicate", "left-agent", "gate:downstream:0");
        assert!(!fixture.allowed());
    }

    #[test]
    fn duplicate_approved_labels_are_denied() {
        let mut fixture = Fixture::new();
        let goal = fixture.facts["orchestration"]["goals"][0].clone();
        fixture.facts["orchestration"]["goals"]
            .as_array_mut()
            .unwrap()
            .push(goal);
        assert!(!fixture.allowed());
    }

    #[test]
    fn native_label_waits_for_async_workflow_metadata_to_flush() {
        let mut fixture = Fixture::new();
        fixture.payload.agent_id = Some("delayed-agent".into());
        let dir = fixture
            .root
            .path()
            .join("session/subagents/workflows/wf-delayed");
        let target = dir.join("agent-delayed-agent.meta.json");
        let writer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                target,
                json!({
                    "agentType": GrindRole::Gate.agent_type(),
                    "description": "gate:downstream:0"
                })
                .to_string(),
            )
            .unwrap();
        });
        assert!(fixture.allowed());
        writer.join().unwrap();
    }

    #[test]
    fn native_label_waits_for_partial_metadata_json_to_complete() {
        let mut fixture = Fixture::new();
        fixture.payload.agent_id = Some("partial-agent".into());
        let path = fixture.metadata("wf-partial", "partial-agent", "gate:downstream:0");
        std::fs::write(&path, "{\"agentType\": \"grind-gate\"").unwrap();
        let target = path.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            std::fs::write(
                target,
                json!({
                    "agentType": GrindRole::Gate.agent_type(),
                    "description": "gate:downstream:0"
                })
                .to_string(),
            )
            .unwrap();
        });
        assert!(fixture.allowed());
        writer.join().unwrap();
    }

    #[test]
    fn native_label_still_fails_closed_when_metadata_never_appears() {
        let mut fixture = Fixture::new();
        fixture.payload.agent_id = Some("never-appears".into());
        let err = native_label(&fixture.payload).unwrap_err();
        assert_eq!(err, "missing native agent metadata");
    }
}
