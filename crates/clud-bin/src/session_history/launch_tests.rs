use super::*;
use crate::session_history::transcript::tests::{assistant, compact_summary, user};
use serde_json::Value;

fn parse(raw: &[&str]) -> Args {
    Args::parse_from_raw(raw.iter().map(|s| (*s).to_string()).collect())
}

/// A cwd, an empty Claude config dir and a state dir, all temporary.
struct Fixture {
    _root: kernal_api::platform::fs::TemporaryDirectory,
    env: Environment,
}

fn fixture(interactive: bool) -> Fixture {
    let root = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let cwd = root.path().join("proj");
    std::fs::create_dir_all(&cwd).unwrap();
    let env = Environment {
        state_dir: root.path().join("state"),
        claude_dir: root.path().join("claude"),
        cwd,
        interactive,
    };
    Fixture { _root: root, env }
}

/// Write a synthetic transcript and index it with an authoritative route.
fn add_session(fx: &Fixture, id: &str, activity: &str, route: Route, records: &[Value]) {
    let path = fx.env.state_dir.join(format!("{id}.jsonl"));
    std::fs::create_dir_all(&fx.env.state_dir).unwrap();
    let lines: Vec<String> = records
        .iter()
        .map(|r| {
            let mut r = r.clone();
            r["sessionId"] = Value::String(id.into());
            r["cwd"] = Value::String(fx.env.cwd.to_string_lossy().into_owned());
            r.to_string()
        })
        .collect();
    std::fs::write(&path, lines.join("\n")).unwrap();
    let cwd = canonical_cwd(&fx.env.cwd);
    index::update(&fx.env.state_dir, &cwd, |index| {
        index.imported = true;
        index.upsert(index::SessionEntry {
            session_id: id.into(),
            transcript_path: path.clone(),
            route: route.clone(),
            route_inferred: false,
            model: None,
            title: Some(format!("title {id}")),
            last_activity: Some(activity.into()),
            compact_checkpoints: 0,
            lineage: None,
        })
    })
    .unwrap();
}

fn simple(fx: &Fixture, id: &str, activity: &str, route: Route) {
    add_session(
        fx,
        id,
        activity,
        route,
        &[user("01", None, "prompt"), assistant("02", "01", "answer")],
    );
}

/// `PENDING_RECOVERY` is process-global; tests that set it take this first.
static PENDING_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn pending_guard() -> std::sync::MutexGuard<'static, ()> {
    PENDING_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn never_pick(_: Vec<Candidate>) -> std::io::Result<PickOutcome> {
    panic!("the picker must not open")
}

#[test]
fn applies_only_to_plain_claude_harness_continues() {
    assert!(applies(&parse(&["clud", "-c"]), None));
    assert!(applies(&parse(&["clud", "--last"]), None));
    assert!(applies(&parse(&["clud", "-c", "--deepseek"]), None));
    assert!(!applies(&parse(&["clud"]), None));
    assert!(!applies(&parse(&["clud", "-c", "-p", "hi"]), None));
    assert!(!applies(&parse(&["clud", "-c", "--codex"]), None));
    assert!(!applies(
        &parse(&["clud", "-c", "--harness", "codex"]),
        None
    ));
    assert!(!applies(&parse(&["clud", "-c", "--dry-run"]), None));
    // A saved Codex harness keeps Codex's own resume (and rejects `--claude`
    // without `--harness claude|default`, so the picker does not open for a
    // launch target that will fail validation).
    assert!(!applies(
        &parse(&["clud", "-c"]),
        Some(HarnessSelection::Codex)
    ));
    assert!(!applies(
        &parse(&["clud", "-c", "--claude"]),
        Some(HarnessSelection::Codex)
    ));
    assert!(applies(
        &parse(&["clud", "-c", "--claude", "--harness", "claude"]),
        Some(HarnessSelection::Codex)
    ));
    assert!(applies(
        &parse(&["clud", "-c", "--claude", "--harness", "default"]),
        Some(HarnessSelection::Codex)
    ));
}

/// RED -> GREEN anchor for #922: before, `-c` only forwarded `--continue`.
/// A non-TTY `-c` still does, byte for byte, so scripts are unaffected.
#[test]
fn non_tty_continue_keeps_native_behavior() {
    let fx = fixture(false);
    simple(&fx, "a", "2026-01-01T00:00:00Z", Route::Claude);
    let mut args = parse(&["clud", "-c"]);
    assert_eq!(prepare(&mut args, &fx.env, never_pick), Ok(None));
    assert!(args.continue_session, "--continue must survive for scripts");
    assert!(args.resume.is_none());
}

#[test]
fn last_resumes_the_newest_session_natively_without_a_picker() {
    let fx = fixture(false);
    simple(&fx, "old", "2026-01-01T00:00:00Z", Route::Claude);
    simple(&fx, "new", "2026-02-01T00:00:00Z", Route::Claude);
    let mut args = parse(&["clud", "--last"]);
    let note = prepare(&mut args, &fx.env, never_pick).unwrap().unwrap();
    assert!(note.contains("title new"), "{note}");
    assert_eq!(args.resume, Some(Some("new".into())));
    assert!(!args.continue_session && !args.last);
    assert_eq!(args.provider, Some(ModelProvider::Claude));
}

/// RED -> GREEN anchor for #2405: `clud -c 0` forwarded `0` as the prompt.
/// `-c N` now resumes the Nth newest session without the picker; 0 is the
/// last save spot.
#[test]
fn continue_index_resumes_the_nth_newest_session_without_a_picker() {
    let fx = fixture(false);
    simple(&fx, "old", "2026-01-01T00:00:00Z", Route::Claude);
    simple(&fx, "new", "2026-02-01T00:00:00Z", Route::Claude);
    for (argv, want) in [
        (vec!["clud", "-c", "0"], "new"),
        (vec!["clud", "--continue", "1"], "old"),
        (vec!["clud", "--continue=0"], "new"),
    ] {
        let mut args = parse(&argv);
        assert!(
            args.passthrough.is_empty(),
            "{argv:?}: {:?}",
            args.passthrough
        );
        assert!(applies(&args, None), "{argv:?}");
        prepare(&mut args, &fx.env, never_pick).unwrap().unwrap();
        assert_eq!(args.resume, Some(Some(want.into())), "{argv:?}");
        assert!(!args.continue_session && args.continue_index.is_none());
    }
    let mut args = parse(&["clud", "-c", "5"]);
    let err = prepare(&mut args, &fx.env, never_pick).unwrap_err();
    assert!(err.contains("no session 5"), "{err}");
    let args = parse(&["clud", "-c", "fix the bug"]);
    assert_eq!(args.continue_index, None);
}

#[test]
fn the_picker_lists_only_this_cwds_sessions_newest_first() {
    let fx = fixture(true);
    simple(&fx, "a", "2026-01-01T00:00:00Z", Route::Claude);
    simple(&fx, "b", "2026-03-01T00:00:00Z", Route::Claude);
    let mut args = parse(&["clud", "-c"]);
    let mut seen = Vec::new();
    prepare(&mut args, &fx.env, |candidates| {
        seen = candidates
            .iter()
            .map(|c| c.entry.session_id.clone())
            .collect();
        Ok(PickOutcome::Selected {
            session_id: "a".into(),
            choice: RecoveryChoice::Full,
        })
    })
    .unwrap();
    assert_eq!(seen, ["b", "a"]);
    assert_eq!(args.resume, Some(Some("a".into())));
}

/// No provider flag: the session's recorded route becomes the launch's
/// provider. A Codex-via-Claude session needs bridge state, so auto recovers
/// portably with a fresh session id and a pending recovery file.
#[test]
fn a_codex_session_launches_on_codex_and_recovers_portably() {
    let _guard = pending_guard();
    let fx = fixture(true);
    simple(
        &fx,
        "cx",
        "2026-01-01T00:00:00Z",
        Route::ViaClaude("Codex".into()),
    );
    let mut args = parse(&["clud", "-c"]);
    let note = prepare(&mut args, &fx.env, |_| {
        Ok(PickOutcome::Selected {
            session_id: "cx".into(),
            choice: RecoveryChoice::Full,
        })
    })
    .unwrap()
    .unwrap();
    assert!(note.contains("recovering"), "{note}");
    assert_eq!(args.provider, Some(ModelProvider::Codex));
    assert_eq!(args.harness, Some(HarnessSelection::Claude));
    let at = args
        .passthrough
        .iter()
        .position(|a| a == "--session-id")
        .unwrap();
    assert_ne!(
        args.passthrough[at + 1],
        "cx",
        "recovery needs a fresh UUID"
    );
    let recovery = take_pending_recovery().expect("recovery file prepared");
    let file: RecoveryFile = serde_json::from_slice(&std::fs::read(&recovery).unwrap()).unwrap();
    assert!(file.context.starts_with(recover::RECOVERY_MARKER));
    assert_eq!(file.lineage.recovered_from, "cx");
    let _ = std::fs::remove_file(recovery);
}

#[test]
fn an_explicit_provider_switch_forks_when_compatible() {
    let fx = fixture(true);
    simple(&fx, "s", "2026-01-01T00:00:00Z", Route::Claude);
    let mut args = parse(&["clud", "-c", "--deepseek"]);
    prepare(&mut args, &fx.env, |_| {
        Ok(PickOutcome::Selected {
            session_id: "s".into(),
            choice: RecoveryChoice::Full,
        })
    })
    .unwrap();
    assert!(args.deepseek, "the explicit provider is kept");
    assert_eq!(args.resume, Some(Some("s".into())));
    assert!(args.passthrough.iter().any(|a| a == "--fork-session"));
}

#[test]
fn choosing_a_checkpoint_recovers_from_it() {
    let _guard = pending_guard();
    let fx = fixture(true);
    add_session(
        &fx,
        "k",
        "2026-01-01T00:00:00Z",
        Route::Claude,
        &[
            user("01", None, "prompt"),
            assistant("02", "01", "answer"),
            compact_summary("03", "02", "THE SUMMARY"),
            assistant("04", "03", "after"),
        ],
    );
    let mut args = parse(&["clud", "-c"]);
    prepare(&mut args, &fx.env, |candidates| {
        assert_eq!(candidates[0].checkpoints.len(), 1);
        Ok(PickOutcome::Selected {
            session_id: "k".into(),
            choice: RecoveryChoice::Checkpoint("03".into()),
        })
    })
    .unwrap();
    let recovery = take_pending_recovery().unwrap();
    let file: RecoveryFile = serde_json::from_slice(&std::fs::read(&recovery).unwrap()).unwrap();
    assert!(file.context.contains("THE SUMMARY"));
    assert_eq!(file.lineage.checkpoint.as_deref(), Some("03"));
    let _ = std::fs::remove_file(recovery);
}

#[test]
fn cancelling_the_picker_aborts_the_launch() {
    let fx = fixture(true);
    simple(&fx, "s", "2026-01-01T00:00:00Z", Route::Claude);
    let mut args = parse(&["clud", "-c"]);
    assert_eq!(
        prepare(&mut args, &fx.env, |_| Ok(PickOutcome::Cancelled)),
        Err("cancelled".to_string())
    );
}

#[test]
fn stale_entries_whose_transcript_is_gone_are_not_offered() {
    let fx = fixture(true);
    simple(&fx, "live", "2026-01-01T00:00:00Z", Route::Claude);
    simple(&fx, "gone", "2026-02-01T00:00:00Z", Route::Claude);
    std::fs::remove_file(fx.env.state_dir.join("gone.jsonl")).unwrap();
    let ids: Vec<String> = candidates(&fx.env.state_dir, &canonical_cwd(&fx.env.cwd))
        .into_iter()
        .map(|c| c.entry.session_id)
        .collect();
    assert_eq!(ids, ["live"]);
}

#[test]
fn native_mode_errors_actionably_for_a_bridge_session() {
    let fx = fixture(true);
    simple(
        &fx,
        "cx",
        "2026-01-01T00:00:00Z",
        Route::ViaClaude("Codex".into()),
    );
    let mut args = parse(&["clud", "-c", "--resume-mode", "native"]);
    let error = prepare(&mut args, &fx.env, |_| {
        Ok(PickOutcome::Selected {
            session_id: "cx".into(),
            choice: RecoveryChoice::Full,
        })
    })
    .unwrap_err();
    assert!(error.contains("--resume-mode portable"), "{error}");
}

#[test]
fn last_with_no_sessions_is_an_error_but_a_bare_continue_falls_back() {
    let fx = fixture(true);
    assert!(prepare(&mut parse(&["clud", "--last"]), &fx.env, never_pick).is_err());
    let mut args = parse(&["clud", "-c"]);
    assert_eq!(prepare(&mut args, &fx.env, never_pick), Ok(None));
    assert!(args.continue_session);
}

#[test]
fn recorded_antigravity_session_appears_in_continue_picker_and_resumes_natively() {
    let fx = fixture(true);
    simple(&fx, "claude-old", "2026-01-01T00:00:00Z", Route::Claude);
    crate::session_history::record_antigravity_session(
        &fx.env.state_dir,
        &fx.env.cwd,
        "agy-conv-1".to_string(),
        Some("Fix Antigravity parity".to_string()),
        Some("gemini-2.5-pro".to_string()),
        Some("2026-03-01T12:00:00Z".to_string()),
    )
    .unwrap();

    let found = candidates(&fx.env.state_dir, &canonical_cwd(&fx.env.cwd));
    let ids: Vec<&str> = found.iter().map(|c| c.entry.session_id.as_str()).collect();
    assert_eq!(ids, ["agy-conv-1", "claude-old"]);
    assert_eq!(found[0].entry.route, Route::Antigravity);

    // `clud --last` selects the newest session (Antigravity) and rewrites args to resume it.
    let mut last_args = parse(&["clud", "--last"]);
    let note = prepare(&mut last_args, &fx.env, never_pick)
        .unwrap()
        .unwrap();
    assert!(note.contains("Antigravity"), "{note}");
    assert!(last_args.antigravity);
    assert_eq!(last_args.harness, Some(HarnessSelection::Antigravity));
    assert_eq!(last_args.resume, Some(Some("agy-conv-1".into())));
    assert!(!last_args.last && !last_args.continue_session);

    // Explicit `--claude` filters out Antigravity entries so `--last` / `-c`
    // offers only Claude-harness sessions instead of failing on Antigravity.
    let mut cross = parse(&["clud", "-c", "--claude"]);
    let mut seen = Vec::new();
    prepare(&mut cross, &fx.env, |items| {
        seen = items.iter().map(|c| c.entry.session_id.clone()).collect();
        Ok(PickOutcome::Selected {
            session_id: "claude-old".into(),
            choice: RecoveryChoice::Full,
        })
    })
    .unwrap();
    assert_eq!(seen, ["claude-old"]);
    assert_eq!(cross.resume, Some(Some("claude-old".into())));
}

#[test]
fn codex_via_claude_enters_session_history_and_recovers_portably_3372() {
    let _guard = pending_guard();
    let fx = fixture(true);
    simple(
        &fx,
        "cx",
        "2026-01-01T00:00:00Z",
        Route::ViaClaude("Codex".into()),
    );

    for argv in [
        &["clud", "--codex", "--harness", "claude", "-c"][..],
        &["clud", "--codex", "--harness", "claude", "-c", "0"][..],
        &["clud", "--codex", "--harness", "claude", "--last"][..],
        &["clud", "--provider", "codex", "--harness", "claude", "-c"][..],
        &[
            "clud",
            "--provider",
            "codex",
            "--harness",
            "claude",
            "--last",
        ][..],
    ] {
        assert!(
            applies(&parse(argv), None),
            "{argv:?} must enter session history"
        );
    }

    let mut args = parse(&["clud", "--codex", "--harness", "claude", "-c"]);
    let note = prepare(&mut args, &fx.env, |candidates| {
        assert_eq!(candidates.len(), 1);
        Ok(PickOutcome::Selected {
            session_id: "cx".into(),
            choice: RecoveryChoice::Full,
        })
    })
    .unwrap()
    .unwrap();
    assert!(note.contains("Codex via Claude"), "{note}");
    assert!(args.codex);
    assert_eq!(args.harness, Some(HarnessSelection::Claude));
    assert!(!args.continue_session && !args.last);
    assert!(args.passthrough.iter().any(|a| a == "--session-id"));
    let recovery = take_pending_recovery().expect("recovery file prepared");
    let _ = std::fs::remove_file(recovery);
}

#[test]
fn codex_native_provider_and_model_inference_never_enter_claude_picker_3372() {
    for argv in [
        &["clud", "--codex", "-c"][..],
        &["clud", "--provider", "codex", "-c"][..],
        &["clud", "--provider", "codex", "--last"][..],
        &["clud", "--provider", "codex", "-c", "0"][..],
        &["clud", "--model", "gpt-5.6-sol", "-c"][..],
        &["clud", "--model", "gpt-5.6-sol", "--last"][..],
    ] {
        assert!(
            !applies(&parse(argv), None),
            "{argv:?} resolves to Codex harness and must not open Claude picker"
        );
    }
}

#[test]
fn model_inferred_codex_via_claude_recovers_portably_without_clobbering_provider_3372() {
    let _guard = pending_guard();
    let fx = fixture(true);
    simple(&fx, "s", "2026-01-01T00:00:00Z", Route::Claude);
    let mut args = parse(&[
        "clud",
        "--model",
        "gpt-5.6-sol",
        "--harness",
        "claude",
        "-c",
    ]);
    assert!(applies(&args, None));
    assert!(has_explicit_provider(&args));
    assert_eq!(
        requested_route(&args),
        Some(Route::ViaClaude("Codex".into()))
    );
    let note = prepare(&mut args, &fx.env, |_| {
        Ok(PickOutcome::Selected {
            session_id: "s".into(),
            choice: RecoveryChoice::Full,
        })
    })
    .unwrap()
    .unwrap();
    assert!(note.contains("recovering"), "{note}");
    assert!(note.contains("Codex via Claude"), "{note}");
    assert_eq!(args.provider, None);
    let recovery = take_pending_recovery().expect("recovery file prepared");
    let _ = std::fs::remove_file(recovery);
}

#[test]
fn saved_harness_and_unified_mode_follow_resolved_target_3372() {
    assert!(applies(
        &parse(&["clud", "--codex", "-c"]),
        Some(HarnessSelection::Claude)
    ));
    for argv in [
        &["clud", "--deepseek", "-c"][..],
        &["clud", "--kimi", "-c"][..],
        &["clud", "--openrouter", "-c"][..],
        &["clud", "--provider", "claude", "-c"][..],
        &["clud", "--unified", "-c"][..],
    ] {
        assert!(
            applies(&parse(argv), Some(HarnessSelection::Antigravity)),
            "{argv:?} ignores saved Antigravity harness"
        );
    }
    for saved in [
        HarnessSelection::Codex,
        HarnessSelection::DeepSeek,
        HarnessSelection::OpenCode,
        HarnessSelection::Antigravity,
    ] {
        assert!(
            applies(&parse(&["clud", "--unified", "-c"]), Some(saved)),
            "unified always targets Claude harness (saved={saved:?})"
        );
    }
    for saved in [HarnessSelection::OpenCode, HarnessSelection::DeepSeek] {
        assert!(
            !applies(&parse(&["clud", "--claude", "-c"]), Some(saved)),
            "saved {saved:?} harness applies to --claude"
        );
    }
}

#[test]
fn explicit_claude_harness_last_skips_antigravity_entries_3372() {
    let _guard = pending_guard();
    let fx = fixture(true);
    simple(
        &fx,
        "cx-older",
        "2026-01-01T00:00:00Z",
        Route::ViaClaude("Codex".into()),
    );
    crate::session_history::record_antigravity_session(
        &fx.env.state_dir,
        &fx.env.cwd,
        "agy-newer".to_string(),
        Some("Antigravity newer".to_string()),
        None,
        Some("2026-03-01T12:00:00Z".to_string()),
    )
    .unwrap();

    let mut args = parse(&["clud", "--codex", "--harness", "claude", "--last"]);
    let note = prepare(&mut args, &fx.env, never_pick).unwrap().unwrap();
    assert!(note.contains("cx-older"), "{note}");
    assert!(
        args.session_recovery_file.is_some(),
        "portable recovery must also populate args.session_recovery_file for daemon handoff (#3375)"
    );
    let recovery = take_pending_recovery().expect("recovery file prepared");
    assert_eq!(
        args.session_recovery_file.as_deref(),
        Some(recovery.as_path())
    );
    let _ = std::fs::remove_file(recovery);
}

#[test]
fn applies_for_preferences_respects_global_provider_profiles_and_env_policy_3372() {
    use crate::clud_settings::{
        GlobalLaunchPreferences, LaunchPreferencesSnapshot, ProviderProfile,
    };
    use crate::metered_policy::EnvPolicy;

    let default_env = EnvPolicy::default();

    // Saved global provider = Codex (no harness override) -> native Codex harness.
    let codex_default = LaunchPreferencesSnapshot {
        global: GlobalLaunchPreferences {
            model_provider: Some(ModelProvider::Codex),
            harness: None,
        },
        ..Default::default()
    };
    assert!(!applies_for_preferences(
        &parse(&["clud", "-c"]),
        &codex_default,
        &default_env
    ));
    assert!(!applies_for_preferences(
        &parse(&["clud", "--last"]),
        &codex_default,
        &default_env
    ));
    assert!(applies_for_preferences(
        &parse(&["clud", "--harness", "claude", "-c"]),
        &codex_default,
        &default_env
    ));

    // Per-provider profile harness overrides.
    let profiles = LaunchPreferencesSnapshot {
        global: GlobalLaunchPreferences::default(),
        provider_profiles: vec![
            ProviderProfile {
                provider: ModelProvider::Codex,
                model: None,
                harness: Some(HarnessSelection::Claude),
                effort: None,
                context_window: None,
            },
            ProviderProfile {
                provider: ModelProvider::Claude,
                model: None,
                harness: Some(HarnessSelection::OpenCode),
                effort: None,
                context_window: None,
            },
        ],
        ..Default::default()
    };
    assert!(
        applies_for_preferences(&parse(&["clud", "--codex", "-c"]), &profiles, &default_env),
        "providers.codex.harness = claude must enter session history"
    );
    assert!(
        !applies_for_preferences(&parse(&["clud", "--claude", "-c"]), &profiles, &default_env),
        "providers.claude.harness = opencode must NOT enter Claude session history"
    );

    // Env policy selecting Codex subscription default.
    let codex_env = EnvPolicy {
        subscription_default: ModelProvider::Codex,
        ..EnvPolicy::default()
    };
    assert!(!applies_for_preferences(
        &parse(&["clud", "-c"]),
        &LaunchPreferencesSnapshot::default(),
        &codex_env
    ));
    assert!(applies_for_preferences(
        &parse(&["clud", "--harness", "claude", "-c"]),
        &LaunchPreferencesSnapshot::default(),
        &codex_env
    ));
}

/// `clud --crush -c` continues the Crush session natively: the Claude history
/// picker must never open, whether Crush comes from the flag or a saved default.
#[test]
fn crush_continue_never_opens_the_claude_history_picker() {
    let env = crate::metered_policy::EnvPolicy::default();
    let saved_crush = crate::clud_settings::LaunchPreferencesSnapshot {
        global: crate::clud_settings::GlobalLaunchPreferences {
            model_provider: None,
            harness: Some(HarnessSelection::Crush),
        },
        ..Default::default()
    };
    for (raw, preferences) in [
        (&["clud", "--crush", "-c"][..], Default::default()),
        (&["clud", "--crush", "--last"][..], Default::default()),
        (&["clud", "-c"][..], saved_crush),
    ] {
        assert!(
            !applies_for_preferences(&parse(raw), &preferences, &env),
            "{raw:?} must not open the Claude picker"
        );
    }
}
