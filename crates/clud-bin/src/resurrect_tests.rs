use std::sync::Arc;
use std::thread;

use super::*;
use crate::args::Args;
use crate::gc::{Registry, TerminalHint, TerminalSessionBinding};

fn parse(argv: &[&str]) -> Args {
    Args::parse_from_raw(argv.iter().map(|s| (*s).to_string()).collect())
}

fn sample_binding(
    token: &str,
    harness: &str,
    cwd: &str,
    conversation_id: Option<&str>,
    updated_unix: i64,
) -> TerminalSessionBinding {
    TerminalSessionBinding {
        token: token.to_string(),
        harness: harness.to_string(),
        provider: None,
        model: None,
        effort: None,
        safe: false,
        cwd: cwd.to_string(),
        conversation_id: conversation_id.map(str::to_string),
        title: None,
        terminal_hint: Some(TerminalHint {
            kitty_window_id: Some("12".to_string()),
            kitty_pid: Some(5173),
            pane_tag: None,
            ..TerminalHint::default()
        }),
        created_unix: updated_unix,
        updated_unix,
        last_pid: Some(1000),
    }
}

#[test]
fn issue_3286_same_cwd_two_tokens_survive_crash_and_restore_1_to_1() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let db = dir.path().join("data.sqlite3");
    let shared_cwd = dir.path().join("obs-rust");
    std::fs::create_dir_all(&shared_cwd).unwrap();
    let cwd_str = canonical_cwd(&shared_cwd);

    // Session 1 (Antigravity) and Session 2 (Claude via Codex) launched in the
    // exact same working directory with distinct resurrect tokens.
    let mut b1 = sample_binding("tok-pane-1", "antigravity", &cwd_str, None, 1_000);
    b1.model = Some("gemini-4".to_string());
    let mut b2 = sample_binding("tok-pane-2", "claude", &cwd_str, None, 1_001);
    b2.provider = Some("codex".to_string());
    b2.model = Some("gpt-5.4".to_string());
    b2.effort = Some("high".to_string());
    b2.safe = true;

    with_locked_registry(Some(&db), |reg| {
        assert!(reg.upsert_terminal_session(&b1)?);
        assert!(reg.upsert_terminal_session(&b2)?);
        // Simulate live hook upserts mid-session (no clean exit — process crashes next).
        assert!(!reg.update_terminal_session_conversation(
            "tok-pane-1",
            "conv-aaa-111",
            Some(&cwd_str),
            Some("antigravity"),
            Some("Pane 1 work"),
            1_010,
        )?);
        assert!(!reg.update_terminal_session_conversation(
            "tok-pane-2",
            "conv-bbb-222",
            Some(&cwd_str),
            Some("claude"),
            Some("Pane 2 work"),
            1_020,
        )?);
        Ok(())
    })
    .unwrap();

    // Restore each token independently; each must recover its own exact conversation,
    // harness, provider, model, effort, and safe mode without colliding.
    let loaded_1 = with_locked_registry(Some(&db), |reg| reg.get_terminal_session("tok-pane-1"))
        .unwrap()
        .unwrap();
    let loaded_2 = with_locked_registry(Some(&db), |reg| reg.get_terminal_session("tok-pane-2"))
        .unwrap()
        .unwrap();

    let mut args_1 = parse(&["clud", "--resurrect-token", "tok-pane-1"]);
    let applied_1 = apply_binding_to_args(&mut args_1, &loaded_1, |_, _, _| true);
    assert_eq!(
        applied_1.restored_conversation_id.as_deref(),
        Some("conv-aaa-111")
    );
    assert_eq!(args_1.harness, Some(HarnessSelection::Antigravity));
    assert!(args_1.antigravity);
    assert_eq!(args_1.model.as_deref(), Some("gemini-4"));
    assert_eq!(args_1.resume, Some(Some("conv-aaa-111".to_string())));

    let mut args_2 = parse(&["clud", "--resurrect-token", "tok-pane-2"]);
    let applied_2 = apply_binding_to_args(&mut args_2, &loaded_2, |_, _, _| true);
    assert_eq!(
        applied_2.restored_conversation_id.as_deref(),
        Some("conv-bbb-222")
    );
    assert_eq!(args_2.harness, Some(HarnessSelection::Claude));
    assert_eq!(args_2.provider, Some(ModelProvider::Codex));
    assert_eq!(args_2.model.as_deref(), Some("gpt-5.4"));
    assert_eq!(args_2.effort.as_deref(), Some("high"));
    assert!(args_2.safe);
    assert_eq!(args_2.resume, Some(Some("conv-bbb-222".to_string())));
}

#[test]
fn issue_3286_multi_restart_idempotency_preserves_token_and_conversation() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let db = dir.path().join("data.sqlite3");
    let cwd = canonical_cwd(dir.path());

    let initial = sample_binding("tok-stable", "antigravity", &cwd, Some("conv-1"), 2_000);
    with_locked_registry(Some(&db), |reg| reg.upsert_terminal_session(&initial)).unwrap();

    for cycle in 1..=3 {
        let fetched = with_locked_registry(Some(&db), |reg| reg.get_terminal_session("tok-stable"))
            .unwrap()
            .unwrap();
        let mut args = parse(&["clud", "--resurrect-token", "tok-stable"]);
        let applied = apply_binding_to_args(&mut args, &fetched, |_, _, _| true);
        assert_eq!(applied.token, "tok-stable");
        assert_eq!(args.resume, Some(Some("conv-1".to_string())));

        // Simulate re-recording at launch on restart N with conversation_id=None
        // (before hooks fire again): prior conversation_id must be preserved!
        let relaunch = sample_binding("tok-stable", "antigravity", &cwd, None, 2_000 + cycle * 10);
        with_locked_registry(Some(&db), |reg| reg.upsert_terminal_session(&relaunch)).unwrap();
    }

    let final_row = with_locked_registry(Some(&db), |reg| reg.get_terminal_session("tok-stable"))
        .unwrap()
        .unwrap();
    assert_eq!(final_row.conversation_id.as_deref(), Some("conv-1"));
    assert_eq!(final_row.created_unix, 2_000);
}

/// The storm runs 24 concurrent threads opening and updating SQLite WAL
/// concurrently (`RUST-036` cold-open + `BEGIN IMMEDIATE` jittered busy retry).
const STORM_LOCK_BUDGET: Duration = Duration::from_secs(120);

#[test]
fn issue_3286_twenty_way_concurrent_restore_storm_against_sqlite() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let db = Arc::new(dir.path().join("data.sqlite3"));
    let cwd = Arc::new(canonical_cwd(dir.path()));
    let workers = 24usize;
    #[expect(
        clippy::disallowed_types,
        reason = "test-only rendezvous barrier synchronizing parallel worker threads"
    )]
    let barrier = Arc::new(std::sync::Barrier::new(workers));

    let handles: Vec<_> = (0..workers)
        .map(|i| {
            let db = Arc::clone(&db);
            let cwd = Arc::clone(&cwd);
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let token = format!("tok-storm-{i:02}");
                let conv = format!("conv-storm-{i:02}");
                barrier.wait();
                let b = sample_binding(&token, "antigravity", &cwd, None, 3_000 + i as i64);
                with_locked_registry_timeout(Some(db.as_path()), STORM_LOCK_BUDGET, |reg| {
                    reg.upsert_terminal_session(&b)
                })
                .expect("concurrent upsert must succeed without DatabaseAlreadyOpen");
                with_locked_registry_timeout(Some(db.as_path()), STORM_LOCK_BUDGET, |reg| {
                    reg.update_terminal_session_conversation(
                        &token,
                        &conv,
                        Some(&cwd),
                        Some("antigravity"),
                        None,
                        3_100 + i as i64,
                    )
                })
                .expect("concurrent conversation update must succeed");
                let got =
                    with_locked_registry_timeout(Some(db.as_path()), STORM_LOCK_BUDGET, |reg| {
                        reg.get_terminal_session(&token)
                    })
                    .expect("concurrent read must succeed")
                    .expect("inserted token must exist");
                assert_eq!(got.conversation_id.as_deref(), Some(conv.as_str()));
            })
        })
        .collect();

    for h in handles {
        h.join().expect("worker thread must not panic");
    }

    let all = with_locked_registry(Some(db.as_path()), Registry::list_terminal_sessions).unwrap();
    assert_eq!(all.len(), workers);
}

#[test]
fn issue_3286_missing_conversation_fallback_never_hijacks_sibling() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let home = dir.path();
    let brain = home.join(".gemini").join("antigravity-cli").join("brain");
    std::fs::create_dir_all(brain.join("conv-live-sibling")).unwrap();

    let binding = sample_binding(
        "tok-deleted",
        "antigravity",
        &canonical_cwd(dir.path()),
        Some("conv-deleted-id"),
        4_000,
    );
    let mut args = parse(&["clud", "--resurrect-token", "tok-deleted", "-c", "0"]);
    let applied = apply_binding_to_args(&mut args, &binding, |harness, cid, cwd| {
        conversation_exists_under(home, harness, cid, cwd)
    });

    assert!(applied.restored_conversation_id.is_none());
    assert!(
        args.resume.is_none(),
        "must not hijack sibling conversation"
    );
    assert!(
        !args.continue_session,
        "must clear -c so fallback starts fresh"
    );
    assert!(!args.last);
    assert!(args.continue_index.is_none());
    let msg = applied.diagnostic.expect("must emit warning diagnostic");
    assert!(msg.contains("conv-deleted-id"), "{msg}");
    assert!(msg.contains("tok-deleted"), "{msg}");
}

#[test]
fn issue_3286_cli_list_show_and_gc_operate_against_sqlite() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let db = dir.path().join("data.sqlite3");
    let cwd = canonical_cwd(dir.path());

    let old = sample_binding("tok-old", "claude", &cwd, Some("conv-old"), 1_000);
    let fresh = sample_binding("tok-fresh", "antigravity", &cwd, Some("conv-fresh"), 5_000);
    with_locked_registry(Some(&db), |reg| {
        reg.upsert_terminal_session(&old)?;
        reg.upsert_terminal_session(&fresh)?;
        Ok(())
    })
    .unwrap();

    let listed = with_locked_registry(Some(&db), Registry::list_terminal_sessions).unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].token, "tok-fresh");
    assert_eq!(listed[1].token, "tok-old");

    let removed = with_locked_registry(Some(&db), |reg| reg.gc_terminal_sessions(2_000)).unwrap();
    assert_eq!(removed, 1);

    let remaining = with_locked_registry(Some(&db), Registry::list_terminal_sessions).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].token, "tok-fresh");
    assert!(
        with_locked_registry(Some(&db), |reg| reg.get_terminal_session("tok-old"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn issue_3286_extract_hook_binding_supports_antigravity_claude_and_codex() {
    let agy_payload = serde_json::json!({
        "conversationId": "a0d97545-a7ec-4148-82af-230a64701eef",
        "workspacePaths": ["/tmp"],
        "invocationNum": 1
    })
    .to_string();
    let (id, cwd, harness) = extract_hook_binding(&agy_payload).unwrap();
    assert_eq!(id, "a0d97545-a7ec-4148-82af-230a64701eef");
    assert!(cwd.is_some());
    assert_eq!(harness.as_deref(), Some("antigravity"));

    let claude_payload = serde_json::json!({
        "session_id": "claude-sess-42",
        "cwd": "/tmp"
    })
    .to_string();
    let (id, cwd, harness) = extract_hook_binding(&claude_payload).unwrap();
    assert_eq!(id, "claude-sess-42");
    assert!(cwd.is_some());
    assert_eq!(harness, None);

    let codex_payload = serde_json::json!({
        "thread_id": "codex-thread-9",
        "cwd": "/tmp"
    })
    .to_string();
    let (id, _cwd, harness) = extract_hook_binding(&codex_payload).unwrap();
    assert_eq!(id, "codex-thread-9");
    assert_eq!(harness.as_deref(), Some("codex"));
}

#[test]
fn issue_3286_resurrect_cli_parses_flags_and_subcommands() {
    let with_flag = parse(&["clud", "--resurrect-token", "tok-1"]);
    assert_eq!(with_flag.resurrect_token.as_deref(), Some("tok-1"));

    let agy_with_flag = parse(&["clud", "--antigravity", "--resurrect-token", "tok-2"]);
    assert!(agy_with_flag.antigravity);
    assert_eq!(agy_with_flag.resurrect_token.as_deref(), Some("tok-2"));

    let list = parse(&["clud", "resurrect", "list", "--json"]);
    assert!(matches!(
        list.command,
        Some(Command::Resurrect {
            subcommand: Some(ResurrectSubcommand::List { json: true })
        })
    ));

    let show = parse(&["clud", "resurrect", "show", "tok-1", "--json"]);
    assert!(matches!(
        show.command,
        Some(Command::Resurrect {
            subcommand: Some(ResurrectSubcommand::Show { ref token, json: true })
        }) if token == "tok-1"
    ));

    let restore = parse(&["clud", "resurrect", "restore", "tok-1"]);
    assert!(matches!(
        restore.command,
        Some(Command::Resurrect {
            subcommand: Some(ResurrectSubcommand::Restore { ref token })
        }) if token == "tok-1"
    ));

    let gc = parse(&["clud", "resurrect", "gc", "--max-age-days", "7"]);
    assert!(matches!(
        gc.command,
        Some(Command::Resurrect {
            subcommand: Some(ResurrectSubcommand::Gc {
                max_age_days: Some(7),
                json: false
            })
        })
    ));
}

#[test]
fn issue_3286_explicit_mismatched_harness_does_not_apply_foreign_model_or_conversation() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let mut binding = sample_binding(
        "tok-agy",
        "antigravity",
        &canonical_cwd(dir.path()),
        Some("agy-conv-1"),
        5_000,
    );
    binding.model = Some("gemini-4".into());
    binding.effort = Some("high".into());

    // Caller explicitly asks for `--claude` alongside an Antigravity token:
    // must NOT inject Antigravity's model, effort, or conversation ID.
    let mut args = parse(&["clud", "--claude", "--resurrect-token", "tok-agy"]);
    let applied = apply_binding_to_args(&mut args, &binding, |_, _, _| true);
    assert!(applied.restored_conversation_id.is_none());
    assert!(args.resume.is_none());
    assert!(args.model.is_none());
    assert!(args.effort.is_none());
}

#[test]
fn issue_3286_rejects_path_traversal_conversation_ids() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let brain = dir
        .path()
        .join(".gemini")
        .join("antigravity-cli")
        .join("brain");
    std::fs::create_dir_all(&brain).unwrap();
    assert!(!conversation_exists_under(
        dir.path(),
        "antigravity",
        "..",
        dir.path()
    ));
    assert!(!conversation_exists_under(
        dir.path(),
        "antigravity",
        ".",
        dir.path()
    ));
    assert!(!conversation_exists_under(
        dir.path(),
        "antigravity",
        "a/b",
        dir.path()
    ));
    assert!(!conversation_exists_under(
        dir.path(),
        "antigravity",
        r"a\b",
        dir.path()
    ));
    assert!(!conversation_exists_under(
        dir.path(),
        "antigravity",
        "",
        dir.path()
    ));
}

#[test]
fn issue_3286_daemon_unreachable_classification() {
    assert!(is_daemon_unreachable(&io::Error::new(
        io::ErrorKind::ConnectionRefused,
        "refused"
    )));
    assert!(is_daemon_unreachable(&io::Error::new(
        io::ErrorKind::NotFound,
        "no daemon.json"
    )));
    assert!(!is_daemon_unreachable(&io::Error::other(
        "unknown gc_op variant"
    )));
    assert!(!is_daemon_unreachable(&io::Error::new(
        io::ErrorKind::TimedOut,
        "daemon busy"
    )));
}

#[test]
fn issue_3300_explicit_provider_flag_blocks_foreign_harness_model_effort_and_conversation() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let mut binding = sample_binding(
        "tok-agy",
        "antigravity",
        &canonical_cwd(dir.path()),
        Some("agy-conv-1"),
        5_000,
    );
    binding.model = Some("gemini-4".into());
    binding.effort = Some("high".into());

    for argv in [
        &[
            "clud",
            "--provider",
            "claude",
            "--resurrect-token",
            "tok-agy",
        ][..],
        &[
            "clud",
            "--provider",
            "deepseek",
            "--resurrect-token",
            "tok-agy",
        ][..],
        &[
            "clud",
            "--provider",
            "codex",
            "--resurrect-token",
            "tok-agy",
        ][..],
        &[
            "clud",
            "--harness",
            "default",
            "--provider",
            "claude",
            "--resurrect-token",
            "tok-agy",
        ][..],
    ] {
        let mut args = parse(argv);
        let applied = apply_binding_to_args(&mut args, &binding, |_, _, _| true);
        assert!(
            applied.restored_conversation_id.is_none(),
            "argv={argv:?} must not leak Antigravity conversation_id"
        );
        assert!(args.resume.is_none(), "argv={argv:?}");
        assert!(args.model.is_none(), "argv={argv:?}");
        assert!(args.effort.is_none(), "argv={argv:?}");
    }
}

#[test]
fn issue_3300_matching_provider_flag_restores_saved_binding_normally() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let cwd = canonical_cwd(dir.path());

    let mut claude_binding =
        sample_binding("tok-claude", "claude", &cwd, Some("claude-conv-1"), 5_000);
    claude_binding.provider = Some("claude".into());
    claude_binding.model = Some("claude-opus-4-6".into());
    claude_binding.effort = Some("max".into());

    let mut args = parse(&[
        "clud",
        "--provider",
        "claude",
        "--resurrect-token",
        "tok-claude",
    ]);
    let applied = apply_binding_to_args(&mut args, &claude_binding, |_, _, _| true);
    assert_eq!(
        applied.restored_conversation_id.as_deref(),
        Some("claude-conv-1")
    );
    assert_eq!(args.resume, Some(Some("claude-conv-1".to_string())));
    assert_eq!(args.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(args.effort.as_deref(), Some("max"));

    let mut codex_binding =
        sample_binding("tok-codex", "codex", &cwd, Some("codex-thread-1"), 5_000);
    codex_binding.provider = Some("codex".into());
    codex_binding.model = Some("gpt-5.4".into());
    codex_binding.effort = Some("high".into());

    let mut codex_args = parse(&[
        "clud",
        "--provider",
        "codex",
        "--resurrect-token",
        "tok-codex",
    ]);
    let applied_codex = apply_binding_to_args(&mut codex_args, &codex_binding, |_, _, _| true);
    assert_eq!(
        applied_codex.restored_conversation_id.as_deref(),
        Some("codex-thread-1")
    );
    assert_eq!(codex_args.resume, Some(Some("codex-thread-1".to_string())));
    assert_eq!(codex_args.model.as_deref(), Some("gpt-5.4"));
    assert_eq!(codex_args.effort.as_deref(), Some("high"));

    // Bare `--harness default` (without --provider) still restores the saved
    // harness alongside its model/effort/conversation_id so it never leaks
    // Antigravity settings onto a different default harness.
    let mut agy_binding = sample_binding(
        "tok-agy-default",
        "antigravity",
        &cwd,
        Some("agy-conv-9"),
        5_000,
    );
    agy_binding.model = Some("gemini-4".into());
    let mut default_harness_args = parse(&[
        "clud",
        "--harness",
        "default",
        "--resurrect-token",
        "tok-agy-default",
    ]);
    let applied_default =
        apply_binding_to_args(&mut default_harness_args, &agy_binding, |_, _, _| true);
    assert_eq!(
        applied_default.restored_conversation_id.as_deref(),
        Some("agy-conv-9")
    );
    assert_eq!(
        default_harness_args.harness,
        Some(HarnessSelection::Antigravity)
    );
    assert!(default_harness_args.antigravity);
    assert_eq!(default_harness_args.model.as_deref(), Some("gemini-4"));
}

#[test]
fn issue_3302_codex_conversation_exists_checks_sessions_store_and_falls_back_safely() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let home = dir.path();

    // Conservative when ~/.codex/sessions does not exist.
    assert!(conversation_exists_under(
        home,
        "codex",
        "01a1a5ed-757d-7dc2-806a-accb8ba0b306",
        home
    ));

    // Create Codex's dated rollout layout with one live sibling session.
    let day_dir = home
        .join(".codex")
        .join("sessions")
        .join("2026")
        .join("12")
        .join("15");
    std::fs::create_dir_all(&day_dir).unwrap();
    std::fs::write(
        day_dir.join("rollout-2026-12-15T10-00-00-01a1a5ed-live-1111.jsonl"),
        "{\"type\":\"session_meta\"}\n",
    )
    .unwrap();

    assert!(conversation_exists_under(
        home,
        "codex",
        "01a1a5ed-live-1111",
        home
    ));
    assert!(!conversation_exists_under(
        home,
        "codex",
        "01a1a5ed-deleted-2222",
        home
    ));

    let binding = sample_binding(
        "tok-codex-deleted",
        "codex",
        &canonical_cwd(home),
        Some("01a1a5ed-deleted-2222"),
        6_000,
    );
    let mut args = parse(&["clud", "--resurrect-token", "tok-codex-deleted", "-c", "0"]);
    let applied = apply_binding_to_args(&mut args, &binding, |harness, cid, cwd| {
        conversation_exists_under(home, harness, cid, cwd)
    });
    assert!(applied.restored_conversation_id.is_none());
    assert!(
        args.resume.is_none(),
        "must not hijack live sibling codex thread"
    );
    assert!(!args.continue_session);
    assert!(!args.last);
    let msg = applied
        .diagnostic
        .expect("must warn on deleted codex thread");
    assert!(msg.contains("01a1a5ed-deleted-2222"), "{msg}");
    assert!(msg.contains("tok-codex-deleted"), "{msg}");
}

#[test]
fn issue_3302_codex_hook_capture_detects_turn_id_and_transcript_without_clobbering_metadata() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let db = dir.path().join("data.sqlite3");
    let cwd = canonical_cwd(dir.path());

    // Codex PreToolUse payload uses session_id + turn_id (not thread_id).
    let turn_payload = serde_json::json!({
        "session_id": "01a1a5ed-codex-turn-1",
        "turn_id": "turn-42",
        "cwd": cwd
    })
    .to_string();
    let (id, extracted_cwd, harness) = extract_hook_binding(&turn_payload).unwrap();
    assert_eq!(id, "01a1a5ed-codex-turn-1");
    assert!(extracted_cwd.is_some());
    assert_eq!(harness.as_deref(), Some("codex"));

    // Codex payload with transcript_path under .codex/sessions/rollout-*.jsonl.
    let transcript_payload = serde_json::json!({
        "session_id": "01a1a5ed-codex-rollout-2",
        "transcript_path": "/home/alice/.codex/sessions/2026/12/15/rollout-2026-12-15T10-00-00-01a1a5ed-codex-rollout-2.jsonl",
        "cwd": cwd
    })
    .to_string();
    let (id2, _, harness2) = extract_hook_binding(&transcript_payload).unwrap();
    assert_eq!(id2, "01a1a5ed-codex-rollout-2");
    assert_eq!(harness2.as_deref(), Some("codex"));

    // Pre-existing Codex token binding metadata must not be clobbered on live update.
    let mut initial = sample_binding("tok-codex-meta", "codex", &cwd, None, 7_000);
    initial.provider = Some("codex".into());
    initial.model = Some("gpt-5.4".into());
    initial.effort = Some("high".into());
    initial.safe = true;
    with_locked_registry(Some(&db), |reg| {
        reg.upsert_terminal_session(&initial)?;
        reg.update_terminal_session_conversation(
            "tok-codex-meta",
            &id,
            Some(&cwd),
            harness.as_deref(),
            None,
            7_050,
        )?;
        Ok(())
    })
    .unwrap();

    let updated = with_locked_registry(Some(&db), |reg| reg.get_terminal_session("tok-codex-meta"))
        .unwrap()
        .unwrap();
    assert_eq!(
        updated.conversation_id.as_deref(),
        Some("01a1a5ed-codex-turn-1")
    );
    assert_eq!(updated.harness, "codex");
    assert_eq!(updated.provider.as_deref(), Some("codex"));
    assert_eq!(updated.model.as_deref(), Some("gpt-5.4"));
    assert_eq!(updated.effort.as_deref(), Some("high"));
    assert!(updated.safe);
    assert_eq!(updated.created_unix, 7_000);
    assert_eq!(updated.updated_unix, 7_050);

    // CODEX_THREAD_ID env fallback when hook JSON omits session/thread id.
    let minimal_payload = serde_json::json!({ "cwd": cwd }).to_string();
    let (env_id, _, env_harness) =
        extract_hook_binding_with_env(&minimal_payload, Some("01a1a5ed-env-thread-3")).unwrap();
    assert_eq!(env_id, "01a1a5ed-env-thread-3");
    assert_eq!(env_harness.as_deref(), Some("codex"));

    // Inherited CODEX_THREAD_ID must NOT mislabel a foreign Claude session_id payload.
    let foreign_claude_payload = serde_json::json!({
        "session_id": "claude-sess-unrelated",
        "cwd": cwd
    })
    .to_string();
    let (foreign_id, _, foreign_harness) =
        extract_hook_binding_with_env(&foreign_claude_payload, Some("01a1a5ed-outer-codex"))
            .unwrap();
    assert_eq!(foreign_id, "claude-sess-unrelated");
    assert_eq!(foreign_harness, None);
}

#[test]
fn issue_3301_apply_token_env_sets_and_replaces_resurrect_token() {
    let mut env = vec![
        ("PATH".to_string(), "/usr/bin".to_string()),
        (ENV_RESURRECT_TOKEN.to_string(), "tok-old".to_string()),
    ];
    apply_token_env(&mut env, Some("tok-new"));
    let tokens: Vec<&str> = env
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(ENV_RESURRECT_TOKEN))
        .map(|(_, v)| v.as_str())
        .collect();
    assert_eq!(tokens, vec!["tok-new"]);

    // Blank / None leaves existing env untouched.
    apply_token_env(&mut env, None);
    apply_token_env(&mut env, Some("   "));
    let tokens_after: Vec<&str> = env
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(ENV_RESURRECT_TOKEN))
        .map(|(_, v)| v.as_str())
        .collect();
    assert_eq!(tokens_after, vec!["tok-new"]);
}

#[test]
fn issue_3301_build_launch_plan_populates_resurrect_token_for_antigravity_and_claude() {
    let claude_args = parse(&["clud", "--claude", "--resurrect-token", "tok-plan-claude"]);
    let claude_plan =
        crate::command::build_launch_plan(&claude_args, crate::backend::Backend::Claude, "claude");
    assert_eq!(
        claude_plan.resurrect_token.as_deref(),
        Some("tok-plan-claude")
    );

    let agy_args = parse(&["clud", "--antigravity", "--resurrect-token", "tok-plan-agy"]);
    let agy_plan =
        crate::command::build_launch_plan(&agy_args, crate::backend::Backend::Antigravity, "agy");
    assert_eq!(agy_plan.resurrect_token.as_deref(), Some("tok-plan-agy"));
}

#[test]
fn issue_3580_terminal_hint_env_capture_reads_kitty_and_desktop_vars() {
    let empty = terminal_hint_from_env_lookup(|_| None);
    assert!(empty.is_none());

    let hint = terminal_hint_from_env_lookup(|key| match key {
        "KITTY_WINDOW_ID" => Some("42".into()),
        "KITTY_PID" => Some("9001".into()),
        "KITTY_RESURRECT_TAG" => Some("pane-alpha".into()),
        "CLUD_DESKTOP_ID" => Some("Desktop_4".into()),
        "CLUD_DESKTOP_NAME" => Some("Clud".into()),
        "CLUD_OUTPUT_NAME" => Some("DP-3".into()),
        "CLUD_OS_WINDOW_ID" => Some("os-7".into()),
        "CLUD_WORKSPACE_GROUP" => Some("infra".into()),
        _ => None,
    })
    .expect("env lookup must populate hint");

    assert_eq!(hint.kitty_window_id.as_deref(), Some("42"));
    assert_eq!(hint.kitty_pid, Some(9001));
    assert_eq!(hint.pane_tag.as_deref(), Some("pane-alpha"));
    assert_eq!(hint.desktop_id.as_deref(), Some("Desktop_4"));
    assert_eq!(hint.desktop_name.as_deref(), Some("Clud"));
    assert_eq!(hint.output_name.as_deref(), Some("DP-3"));
    assert_eq!(hint.os_window_id.as_deref(), Some("os-7"));
    assert_eq!(hint.workspace_group.as_deref(), Some("infra"));
}

#[test]
fn issue_3580_set_hint_cli_parses_single_and_batch_modes() {
    let single = parse(&[
        "clud",
        "resurrect",
        "set-hint",
        "tok-desk-1",
        "--desktop-id",
        "Desktop_4",
        "--desktop-name",
        "Clud",
        "--output-name",
        "HDMI-A-1",
        "--os-window-id",
        "os-win-9",
        "--workspace-group",
        "core",
        "--kitty-window-id",
        "14",
        "--kitty-pid",
        "7777",
        "--pane-tag",
        "pane-main",
        "--json",
    ]);
    match single.command {
        Some(Command::Resurrect {
            subcommand: Some(ResurrectSubcommand::SetHint(set_args)),
        }) => {
            assert_eq!(set_args.token.as_deref(), Some("tok-desk-1"));
            assert!(set_args.batch_json.is_none());
            assert_eq!(set_args.desktop_id.as_deref(), Some("Desktop_4"));
            assert_eq!(set_args.desktop_name.as_deref(), Some("Clud"));
            assert_eq!(set_args.output_name.as_deref(), Some("HDMI-A-1"));
            assert_eq!(set_args.os_window_id.as_deref(), Some("os-win-9"));
            assert_eq!(set_args.workspace_group.as_deref(), Some("core"));
            assert_eq!(set_args.kitty_window_id.as_deref(), Some("14"));
            assert_eq!(set_args.kitty_pid, Some(7777));
            assert_eq!(set_args.pane_tag.as_deref(), Some("pane-main"));
            assert!(set_args.json);
        }
        other => panic!("unexpected parsed command: {other:?}"),
    }

    let batch = parse(&[
        "clud",
        "resurrect",
        "set-hint",
        "--batch-json",
        "-",
        "--json",
    ]);
    match batch.command {
        Some(Command::Resurrect {
            subcommand: Some(ResurrectSubcommand::SetHint(set_args)),
        }) => {
            assert!(set_args.token.is_none());
            assert_eq!(
                set_args.batch_json.as_deref(),
                Some(std::path::Path::new("-"))
            );
            assert!(set_args.json);
        }
        other => panic!("unexpected parsed batch command: {other:?}"),
    }
}

#[test]
fn issue_3580_set_hint_and_show_list_json_round_trip_with_desktop_metadata() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let db = dir.path().join("data.sqlite3");
    let cwd = canonical_cwd(dir.path());

    let b1 = sample_binding("tok-desk-a", "claude", &cwd, Some("conv-a"), 1_000);
    let b2 = sample_binding("tok-desk-b", "antigravity", &cwd, Some("conv-b"), 1_010);
    with_locked_registry(Some(&db), |reg| {
        reg.upsert_terminal_session(&b1)?;
        reg.upsert_terminal_session(&b2)?;
        Ok(())
    })
    .unwrap();

    // Parse typed batch JSON payload and apply directly to the registry.
    let batch_payload = r#"[
        {
            "token": "tok-desk-a",
            "desktop_id": "Desktop_4",
            "desktop_name": "Clud",
            "output_name": "DP-3",
            "os_window_id": "os-1",
            "workspace_group": "agents"
        },
        {
            "token": "tok-nonexistent",
            "desktop_id": "Desktop_9"
        },
        {
            "token": "tok-desk-b",
            "desktop_id": "Desktop_5",
            "desktop_name": "FastLED"
        }
    ]"#;
    let parsed_updates = parse_batch_hint_json(batch_payload).expect("batch json must parse");
    let count = with_locked_registry(Some(&db), |reg| {
        reg.update_terminal_session_hints_batch(&parsed_updates, 2_000)
    })
    .unwrap();
    assert_eq!(count, 2);

    // Subsequent hook conversation update must preserve compositor desktop placement.
    with_locked_registry(Some(&db), |reg| {
        reg.update_terminal_session_conversation(
            "tok-desk-a",
            "conv-a-next",
            Some(&cwd),
            Some("claude"),
            Some("Updated title"),
            2_100,
        )
    })
    .unwrap();

    let rows = with_locked_registry(Some(&db), Registry::list_terminal_sessions).unwrap();
    let list_json = serde_json::to_string(&rows).unwrap();
    let decoded_rows: Vec<TerminalSessionBinding> = serde_json::from_str(&list_json).unwrap();
    let row_a = decoded_rows
        .iter()
        .find(|r| r.token == "tok-desk-a")
        .expect("tok-desk-a must be listed");
    assert_eq!(row_a.conversation_id.as_deref(), Some("conv-a-next"));
    let hint_a = row_a.terminal_hint.as_ref().expect("hint must serialize");
    assert_eq!(hint_a.desktop_id.as_deref(), Some("Desktop_4"));
    assert_eq!(hint_a.desktop_name.as_deref(), Some("Clud"));
    assert_eq!(hint_a.output_name.as_deref(), Some("DP-3"));
    assert_eq!(hint_a.os_window_id.as_deref(), Some("os-1"));
    assert_eq!(hint_a.workspace_group.as_deref(), Some("agents"));
    // Original kitty coords preserved too.
    assert_eq!(hint_a.kitty_window_id.as_deref(), Some("12"));
    assert_eq!(hint_a.kitty_pid, Some(5173));

    // Verify human `show` output renders desktop fields when present.
    let rendered_lines = format_show_lines(row_a);
    let rendered = rendered_lines.join("\n");
    assert!(
        rendered.contains("desktop_id:      Desktop_4"),
        "{rendered}"
    );
    assert!(rendered.contains("desktop_name:    Clud"), "{rendered}");
    assert!(rendered.contains("output_name:     DP-3"), "{rendered}");
    assert!(rendered.contains("os_window_id:    os-1"), "{rendered}");
    assert!(rendered.contains("workspace_group: agents"), "{rendered}");
}
