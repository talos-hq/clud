//! Delivery rules for mid-run `/grind` directives (#2996).

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::super::block_bad_cmd_grind_caps::GrindRole;
use super::super::HookPayloadView;
use super::reason_in;
use crate::grind_directives::{append, MARKER};
use crate::grind_facts::facts_path_in;

const RUN: &str = "11111111-aaaa-4bbb-8ccc-000000000001";
const OTHER_RUN: &str = "22222222-aaaa-4bbb-8ccc-000000000002";

struct World {
    _root: kernal_api::platform::fs::TemporaryDirectory,
    dir: PathBuf,
}

impl World {
    /// A facts directory with an active run for each of the two sessions.
    fn new() -> Self {
        let root = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let dir = root.path().join("grind");
        std::fs::create_dir_all(&dir).unwrap();
        for session in [RUN, OTHER_RUN] {
            std::fs::write(facts_path_in(&dir, session).unwrap(), "{}").unwrap();
        }
        Self { _root: root, dir }
    }

    fn directive(&self, session: &str, text: &str) {
        append(&self.dir, Some(session), text, SystemTime::now()).unwrap();
    }

    fn call(&self, payload: &HookPayloadView) -> Option<String> {
        reason_in(&self.dir, payload, SystemTime::now())
    }
}

fn payload(agent_id: Option<&str>, agent_type: Option<&str>, session: &str) -> HookPayloadView {
    HookPayloadView {
        tool_name: "Bash".into(),
        command: "git push origin HEAD".into(),
        cwd: Path::new("/repo").to_path_buf(),
        tool_input: None,
        agent_id: agent_id.map(str::to_string),
        agent_type: agent_type.map(str::to_string),
        session_id: Some(session.into()),
        transcript_path: None,
    }
}

fn worker(agent_id: &str) -> HookPayloadView {
    payload(Some(agent_id), Some(GrindRole::Worker.agent_type()), RUN)
}

#[test]
fn a_grind_worker_call_is_refused_once_with_every_pending_directive() {
    let world = World::new();
    assert_eq!(world.call(&worker("w1")), None);
    world.directive(RUN, "no symbols in the PyPI upload");
    world.directive(RUN, "wheels carry the stripped binary");
    let refusal = world.call(&worker("w1")).unwrap();
    assert_eq!(
        refusal,
        "[clud grind directive] The user added a rule to this run after you started. This tool \
         call was NOT run.\n\
         \n\
         Directive 1 (of 2): no symbols in the PyPI upload\n\
         \n\
         Directive 2 (of 2): wheels carry the stripped binary\n\
         \n\
         Apply every directive to all work in this task, including work you already committed or \
         pushed (fix forward with a new commit). Then repeat this call if it is still correct. \
         The directives stay in force until your task ends. Name each one you applied in your \
         final report."
    );
    assert!(refusal.starts_with(MARKER));
    assert_eq!(world.call(&worker("w1")), None);
    assert_eq!(world.call(&worker("w1")), None);
}

#[test]
fn a_later_directive_is_delivered_alone() {
    let world = World::new();
    world.directive(RUN, "first rule");
    assert!(world.call(&worker("w1")).is_some());
    world.directive(RUN, "second rule");
    let refusal = world.call(&worker("w1")).unwrap();
    assert!(refusal.contains("Directive 2 (of 2): second rule"));
    assert!(!refusal.contains("first rule"));
    assert_eq!(world.call(&worker("w1")), None);
}

#[test]
fn an_agent_started_after_the_directive_gets_it_at_its_first_call() {
    let world = World::new();
    world.directive(RUN, "first rule");
    assert!(world.call(&worker("w1")).is_some());
    let late = world.call(&worker("w2")).unwrap();
    assert!(late.contains("Directive 1 (of 1): first rule"));
    for role in ["grind-chaperone", "grind-integrator", "grind-planner"] {
        let refusal = world.call(&payload(Some(role), Some(role), RUN));
        assert!(refusal.is_some(), "{role} gets the directive");
    }
}

#[test]
fn the_main_session_non_grind_agents_and_the_gate_are_never_refused() {
    let world = World::new();
    world.directive(RUN, "a rule");
    for exempt in [
        payload(None, None, RUN),
        payload(None, Some(GrindRole::Worker.agent_type()), RUN),
        payload(Some("a1"), None, RUN),
        payload(Some("a1"), Some("general-purpose"), RUN),
        payload(Some("g1"), Some(GrindRole::Gate.agent_type()), RUN),
    ] {
        assert_eq!(world.call(&exempt), None, "{exempt:?}");
    }
    let mut no_session = worker("w1");
    no_session.session_id = None;
    assert_eq!(world.call(&no_session), None);
    // None of the exempt calls consumed the worker's delivery.
    assert!(world.call(&worker("a1")).is_some());
}

#[test]
fn another_sessions_directives_are_not_delivered() {
    let world = World::new();
    world.directive(OTHER_RUN, "the other run's rule");
    assert_eq!(world.call(&worker("w1")), None);
    assert!(world
        .call(&payload(
            Some("w1"),
            Some(GrindRole::Worker.agent_type()),
            OTHER_RUN
        ))
        .is_some());
}
