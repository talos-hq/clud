use super::builder::{
    build_headless_turn_plan, build_launch_plan, build_launch_plan_at,
    build_launch_plan_for_target, continuation_launch_error, grind_launch_error,
    interactive_builtin_resume_error, next_run_at_millis, parse_repeat_interval,
    plan_mode_suppression_notice, repeat_implies_no_done_warning, video_launch_error,
};
use super::prompts::{
    build_claude_do_goal, build_do_prompt, build_fix_prompt, build_grind_prompt, build_up_prompt,
    is_github_url, CLAUDE_GOAL_CONDITION_LIMIT, FIX_PROMPT,
};
use super::types::{HeadlessSession, HeadlessTurnRequest, LaunchPlan};
use crate::args::Args;
use crate::backend::{
    Backend, HarnessSelection, LaunchMode, ModelProvider, PreferenceSource, ResolvedLaunchTarget,
    RoutingMode,
};
use crate::clud_settings::DEFAULT_CODEX_GITHUB_PLUGIN_CONFIG_OVERRIDE;

fn parse(raw: &[&str]) -> Args {
    let raw: Vec<String> = raw.iter().map(|s| s.to_string()).collect();
    let mut args = Args::parse_from_raw(raw);
    // Production resolves live facts in main before building a plan. Keep
    // these argv tests pure instead of querying this checkout or GitHub.
    if let Some(crate::args::Command::Do {
        target: Some(target),
    }) = &args.command
    {
        args.do_rendered_prompt = Some(super::do_prompt::render(
            target,
            &Ok(super::do_kind::DoKind::Single),
            &Ok(super::do_prompt::BranchFacts {
                branch: Some("main".into()),
                default_branch: "main".into(),
                ..Default::default()
            }),
        ));
    }
    args
}

fn plan(raw: &[&str]) -> LaunchPlan {
    let mut args = parse(raw);
    let backend = crate::backend::resolve_backend(args.claude, args.codex);
    if matches!(backend, Backend::Codex) {
        args.codex_config_overrides = vec![DEFAULT_CODEX_GITHUB_PLUGIN_CONFIG_OVERRIDE.to_string()];
    }
    build_launch_plan(&args, backend, backend.executable_name())
}

fn plan_at(raw: &[&str], cwd: &std::path::Path) -> LaunchPlan {
    let mut args = parse(raw);
    let backend = crate::backend::resolve_backend(args.claude, args.codex);
    if matches!(backend, Backend::Codex) {
        args.codex_config_overrides = vec![DEFAULT_CODEX_GITHUB_PLUGIN_CONFIG_OVERRIDE.to_string()];
    }
    build_launch_plan_at(&args, backend, backend.executable_name(), cwd)
}

fn prompt_from_plan(p: &LaunchPlan) -> &str {
    let idx = p.command.iter().position(|a| a == "-p").unwrap();
    &p.command[idx + 1]
}

/// Find the last positional (non-flag, non-subcommand) argument of the plan.
/// For codex we emit the prompt positionally, so this picks it up.
fn last_arg(p: &LaunchPlan) -> &str {
    p.command.last().map(String::as_str).unwrap_or("")
}

fn codex_prefix() -> Vec<String> {
    vec![
        "codex".to_string(),
        "-c".to_string(),
        DEFAULT_CODEX_GITHUB_PLUGIN_CONFIG_OVERRIDE.to_string(),
        "-c".to_string(),
        r#"approvals_reviewer="auto_review""#.to_string(),
    ]
}

fn codex_exec_index(p: &LaunchPlan) -> usize {
    p.command.iter().position(|arg| arg == "exec").unwrap()
}

fn codex_config_values(p: &LaunchPlan) -> Vec<&str> {
    p.command
        .windows(2)
        .filter_map(|pair| (pair[0] == "-c").then_some(pair[1].as_str()))
        .collect()
}

/// The tools a Claude launch drops as policy, in emitted order (#2233). Derived
/// from the builder's own tables so the argv literals below cannot drift.
fn dropped_tools(p: &LaunchPlan) -> Vec<String> {
    p.command
        .iter()
        .find(|arg| arg.starts_with("--disallowedTools="))
        .map(|arg| {
            arg.trim_start_matches("--disallowedTools=")
                .split(',')
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// One `--disallowedTools` token holding `policy` followed by every
/// unconditionally dropped tool, in the order the builder emits them.
fn disallowed(policy: &[&str]) -> String {
    let mut parts: Vec<&str> = policy.to_vec();
    parts.extend_from_slice(super::builder::CLAUDE_ARTIFACT_TOOLS);
    parts.extend_from_slice(super::builder::CLAUDE_PRODUCT_TOOLS);
    format!("--disallowedTools={}", parts.join(","))
}

/// The same token for a headless one-shot turn, which also drops the tools only
/// a harness-driven loop can use.
/// True for the dropped-tools token a launch with no plan-mode/bridge policy
/// emits: the artifact family leads it.
fn is_dropped_tools_only_token(arg: &str) -> bool {
    arg.starts_with("--disallowedTools=Artifact")
}

fn disallowed_headless(policy: &[&str]) -> String {
    let mut parts: Vec<&str> = policy.to_vec();
    parts.extend_from_slice(super::builder::CLAUDE_ARTIFACT_TOOLS);
    parts.extend_from_slice(super::builder::CLAUDE_PRODUCT_TOOLS);
    parts.extend_from_slice(super::builder::CLAUDE_HEADLESS_UNUSED_TOOLS);
    format!("--disallowedTools={}", parts.join(","))
}

/// Preserve the historical argv assertions while checking that the deletion
/// policy is present exactly once and precedes any positional prompt.
fn command_without_deletion_policy(p: &LaunchPlan) -> Vec<String> {
    let mut command = p.command.clone();
    if command[0] == "claude" {
        let index = command
            .iter()
            .position(|arg| arg == "--append-system-prompt")
            .unwrap();
        assert_eq!(index, 1);
        assert!(command[index + 1].contains(&crate::deletion_rules::generated().instructions));
        command.drain(index..index + 2);
        // Every Claude launch also carries the dropped-tool policy (#2233); it
        // is policy, not part of the prompt argv these tests pin. Drop the
        // token that carries no plan-mode/bridge name; a combined policy token
        // stays visible to tests that assert the whole `--disallowedTools`
        // value.
        command.retain(|arg| !is_dropped_tools_only_token(arg));
        // clud also declares the bounded `general-purpose` subagent, which is
        // policy argv rather than prompt argv (#2233). `--agents` is pinned by
        // `every_claude_launch_bounds_the_general_purpose_subagent`.
        command.retain(|arg| !arg.starts_with("--agents="));
    } else if command[0] == "codex" {
        let mut hook_override_count = 0usize;
        for prefix in ["hooks.PreToolUse=", "hooks.state="] {
            let indexes: Vec<_> = command
                .iter()
                .enumerate()
                .filter_map(|(i, arg)| arg.starts_with(prefix).then_some(i))
                .collect();
            assert!(indexes.len() <= 1, "duplicate {prefix}: {indexes:?}");
            if let Some(&index) = indexes.first() {
                hook_override_count += 1;
                assert_eq!(command[index - 1], "-c");
                if let Some(exec_index) = command
                    .iter()
                    .position(|arg| arg == "exec" || arg == "resume")
                {
                    assert!(index > exec_index, "hook config must follow subcommand");
                }
                command.drain(index - 1..index + 1);
            }
        }
        assert!(
            hook_override_count == 0 || hook_override_count == 2,
            "hooks.PreToolUse and hooks.state must be injected or skipped together"
        );
        let indexes: Vec<_> = command
            .iter()
            .enumerate()
            .filter_map(|(i, arg)| arg.starts_with("developer_instructions=").then_some(i))
            .collect();
        assert_eq!(
            indexes.len(),
            1,
            "missing or duplicate developer_instructions="
        );
        let index = indexes[0];
        assert_eq!(command[index - 1], "-c");
        if let Some(exec_index) = command
            .iter()
            .position(|arg| arg == "exec" || arg == "resume")
        {
            assert!(index > exec_index, "hook config must follow subcommand");
        }
        command.drain(index - 1..index + 1);
    }
    command
}

#[test]
fn test_prompt_with_yolo() {
    let p = plan(&["clud", "-p", "hello"]);
    assert_eq!(
        command_without_deletion_policy(&p),
        vec![
            "claude",
            "--dangerously-skip-permissions",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "-p",
            "hello"
        ]
    );
    assert_eq!(p.iterations, 1);
    assert_eq!(p.launch_mode, LaunchMode::Subprocess);
}

#[test]
fn explicit_run_is_the_same_launch_as_bare_clud() {
    for (bare_argv, run_argv) in [
        (vec!["clud"], vec!["clud", "run"]),
        (
            vec!["clud", "--prompt", "hello"],
            vec!["clud", "--prompt", "hello", "run"],
        ),
        (
            vec!["clud", "--message", "hello"],
            vec!["clud", "--message", "hello", "run"],
        ),
        (
            vec!["clud", "--continue"],
            vec!["clud", "--continue", "run"],
        ),
        (
            vec!["clud", "--resume=session-id"],
            vec!["clud", "--resume=session-id", "run"],
        ),
    ] {
        let bare = plan(&bare_argv);
        let explicit = plan(&run_argv);
        assert_eq!(explicit.command, bare.command, "{run_argv:?}");
        assert_eq!(explicit.iterations, bare.iterations, "{run_argv:?}");
        assert_eq!(explicit.routing_mode, bare.routing_mode, "{run_argv:?}");
    }
}

#[test]
fn test_loop_automatically_disallows_interactive_tools() {
    let p = plan(&["clud", "loop", "fix the build"]);
    assert!(p
        .command
        .iter()
        .any(|a| a == &disallowed(&["EnterPlanMode", "AskUserQuestion"])));
}

#[test]
fn test_repeat_loop_automatically_disallows_interactive_tools() {
    let p = plan(&["clud", "loop", "fix the build", "--repeat", "1m"]);
    assert!(p
        .command
        .iter()
        .any(|a| a == &disallowed(&["EnterPlanMode", "AskUserQuestion"])));
    assert_eq!(
        p.repeat_schedule.as_ref().map(|s| s.interval_secs),
        Some(60)
    );
}

#[test]
fn test_loop_under_codex_provider_claude_harness_disallows_interactive_tools() {
    let args = parse(&["clud", "loop", "fix the build"]);
    let target = ResolvedLaunchTarget {
        routing_mode: RoutingMode::Direct,
        model_provider: ModelProvider::Codex,
        requested_harness: HarnessSelection::Claude,
        effective_harness: Backend::Claude,
        provider_source: PreferenceSource::Cli,
        harness_source: PreferenceSource::Cli,
    };
    let p = build_launch_plan_for_target(&args, target, "claude");
    assert!(p
        .command
        .iter()
        .any(|a| a == &disallowed(&["EnterPlanMode", "Task", "Agent", "AskUserQuestion"])));
}

/// Issue #955 acceptance path: Sol stays selected when `loop` turns the
/// Claude harness launch into a subprocess/repeat plan.
#[test]
fn sol_through_claude_loop_keeps_the_discovery_model_and_wire_selection() {
    let args = parse(&[
        "clud",
        "--model",
        "codex-sol",
        "--effort",
        "low",
        "loop",
        "--loop-count",
        "1",
        "--no-done",
        "reply once",
    ]);
    let plan = build_launch_plan_for_target(&args, bridge_target(), "claude");
    assert_eq!(plan.iterations, 1);
    assert!(plan
        .command
        .windows(2)
        .any(|pair| pair == ["--model", "clud-claude-codex-sol"]));
    assert!(plan
        .command
        .windows(2)
        .any(|pair| pair == ["--effort", "low"]));
    assert_eq!(
        plan.model_selection
            .as_ref()
            .and_then(|selection| selection.wire_model.as_deref()),
        Some("gpt-6-sol")
    );
}

/// `clud --codex --harness claude`, interactive, no `--unattended`.
fn bridge_target() -> ResolvedLaunchTarget {
    ResolvedLaunchTarget {
        routing_mode: RoutingMode::Direct,
        model_provider: ModelProvider::Codex,
        requested_harness: HarnessSelection::Claude,
        effective_harness: Backend::Claude,
        provider_source: PreferenceSource::Cli,
        harness_source: PreferenceSource::Cli,
    }
}

fn deepseek_bridge_target() -> ResolvedLaunchTarget {
    ResolvedLaunchTarget {
        routing_mode: RoutingMode::Direct,
        model_provider: ModelProvider::DeepSeek,
        requested_harness: HarnessSelection::Claude,
        effective_harness: Backend::Claude,
        provider_source: PreferenceSource::Cli,
        harness_source: PreferenceSource::Cli,
    }
}

fn args_with_codex_catalog_default() -> Args {
    let mut args = parse(&["clud", "--codex"]);
    args.resolved_model_selection = crate::provider_catalog::resolve_for_launch(
        ModelProvider::Codex,
        None,
        None,
        None,
        None,
        true,
    )
    .unwrap();
    args
}

#[test]
fn native_codex_catalog_default_is_astra_at_medium_effort() {
    let args = args_with_codex_catalog_default();
    let target =
        crate::backend::resolve_launch_target(false, true, false, None, None, None).unwrap();
    let plan = build_launch_plan_for_target(&args, target, "codex");
    assert_eq!(
        plan.command
            .windows(2)
            .filter(|pair| pair == &["-m", "gpt-6.3-astra"])
            .count(),
        1,
        "{}",
        plan.command.join(" ")
    );
    assert_eq!(
        plan.command
            .windows(2)
            .filter(|pair| pair == &["-c", "model_reasoning_effort=\"medium\""])
            .count(),
        1,
        "{}",
        plan.command.join(" ")
    );
    assert!(!plan
        .command
        .iter()
        .any(|arg| arg.contains("terra") || arg == "low"));
}

#[test]
fn codex_through_claude_catalog_default_is_astra_at_medium_effort() {
    let args = args_with_codex_catalog_default();
    let plan = build_launch_plan_for_target(&args, bridge_target(), "claude");
    assert_eq!(
        plan.command
            .windows(2)
            .filter(|pair| pair == &["--model", "clud-claude-codex-astra"])
            .count(),
        1,
        "{}",
        plan.command.join(" ")
    );
    assert_eq!(
        plan.command
            .windows(2)
            .filter(|pair| pair == &["--effort", "medium"])
            .count(),
        1,
        "{}",
        plan.command.join(" ")
    );
    assert!(!plan
        .command
        .iter()
        .any(|arg| arg.contains("terra") || arg == "low"));
}

fn deepseek_harness_target() -> ResolvedLaunchTarget {
    ResolvedLaunchTarget {
        routing_mode: RoutingMode::Direct,
        model_provider: ModelProvider::DeepSeek,
        requested_harness: HarnessSelection::DeepSeek,
        effective_harness: Backend::DeepSeek,
        provider_source: PreferenceSource::Cli,
        harness_source: PreferenceSource::Cli,
    }
}

#[test]
fn deepseek_harness_bare_launch_uses_web_profile() {
    let args = parse(&["clud", "--harness", "deepseek"]);
    let plan = build_launch_plan_for_target(&args, deepseek_harness_target(), "dsh");
    assert_eq!(plan.command, vec!["dsh", "web"]);
    assert_eq!(plan.effective_harness(), Backend::DeepSeek);
}

#[test]
fn deepseek_harness_prompt_uses_headless_profile_without_yolo_flags() {
    let args = parse(&["clud", "--harness", "deepseek", "-p", "hello"]);
    let plan = build_launch_plan_for_target(&args, deepseek_harness_target(), "dsh");
    assert_eq!(plan.command, vec!["dsh", "--profile", "headless", "hello"]);
}

#[test]
fn deepseek_harness_one_shot_builtins_keep_headless_profile() {
    for argv in [
        vec!["clud", "--harness", "deepseek", "up"],
        vec!["clud", "--harness", "deepseek", "rebase"],
        vec!["clud", "--harness", "deepseek", "fix"],
        vec![
            "clud",
            "--harness",
            "deepseek",
            "do",
            "https://github.com/zackees/clud/issues/1036",
        ],
    ] {
        let args = parse(&argv);
        let plan = build_launch_plan_for_target(&args, deepseek_harness_target(), "dsh");
        assert_eq!(
            &plan.command[..3],
            ["dsh", "--profile", "headless"],
            "argv={argv:?}, cmd={:?}",
            plan.command
        );
        assert_eq!(plan.launch_mode, LaunchMode::Subprocess);
    }
}

#[test]
fn deepseek_harness_native_passthrough_does_not_inject_web() {
    let args = parse(&[
        "clud",
        "--harness",
        "deepseek",
        "--",
        "--profile",
        "headless",
        "hello",
    ]);
    let plan = build_launch_plan_for_target(&args, deepseek_harness_target(), "dsh");
    assert_eq!(plan.command, ["dsh", "--profile", "headless", "hello"]);
}

fn kimi_bridge_target() -> ResolvedLaunchTarget {
    ResolvedLaunchTarget {
        routing_mode: RoutingMode::Direct,
        model_provider: ModelProvider::Kimi,
        requested_harness: HarnessSelection::Claude,
        effective_harness: Backend::Claude,
        provider_source: PreferenceSource::Cli,
        harness_source: PreferenceSource::Cli,
    }
}

fn unified_target(provider: ModelProvider) -> ResolvedLaunchTarget {
    ResolvedLaunchTarget {
        routing_mode: RoutingMode::Unified,
        model_provider: provider,
        requested_harness: HarnessSelection::Claude,
        effective_harness: Backend::Claude,
        provider_source: PreferenceSource::Cli,
        harness_source: PreferenceSource::Cli,
    }
}

#[test]
fn test_bridge_disallows_plan_mode_even_when_interactive() {
    // The reported bug: an ordinary interactive question on this bridge turned
    // into an unprompted planning session. Suppression must not be gated on
    // `--unattended`.
    let args = parse(&["clud"]);
    let p = build_launch_plan_for_target(&args, bridge_target(), "claude");
    assert!(p
        .command
        .iter()
        .any(|a| a == &disallowed(&["EnterPlanMode"])));
}

#[test]
fn test_headless_bridge_still_blocks_subagents_with_plan_mode_allowed() {
    let args = parse(&["clud", "--allow-plan-mode", "-p", "hi"]);
    let p = build_launch_plan_for_target(&args, bridge_target(), "claude");
    assert!(p
        .command
        .iter()
        .any(|a| a == &disallowed_headless(&["Task", "Agent"])));
    assert!(
        !p.command.iter().any(|a| a.starts_with("--agents")),
        "headless bridge launch must not emit --agents: {:?}",
        p.command
    );

    // Passthrough `-p` / `--print` on the Codex->Claude bridge is also headless.
    for argv in [
        vec!["clud", "--codex", "--", "--print", "hi"],
        vec!["clud", "--codex", "--", "-p", "hi"],
    ] {
        let pt_args = parse(&argv);
        let pt_plan = build_launch_plan_for_target(&pt_args, bridge_target(), "claude");
        let dropped = dropped_tools(&pt_plan);
        assert!(
            dropped.iter().any(|t| t == "Task") && dropped.iter().any(|t| t == "Agent"),
            "{argv:?}: passthrough print must block Task and Agent; dropped={dropped:?}"
        );
        assert!(
            !pt_plan.command.iter().any(|a| a.starts_with("--agents")),
            "{argv:?}: passthrough print must not emit --agents: {:?}",
            pt_plan.command
        );
    }
}

#[test]
fn test_bridge_leaves_ask_user_question_alone() {
    // Only plan mode is the complaint; multiple-choice questions stay usable
    // in an interactive session.
    let args = parse(&["clud"]);
    let p = build_launch_plan_for_target(&args, bridge_target(), "claude");
    assert!(!p.command.iter().any(|a| a.contains("AskUserQuestion")));
}

#[test]
fn test_allow_plan_mode_restores_plan_mode_on_the_bridge() {
    let args = parse(&["clud", "--allow-plan-mode"]);
    let p = build_launch_plan_for_target(&args, bridge_target(), "claude");
    assert!(p.allow_plan_mode);
    assert!(p.command.iter().any(|a| a == &disallowed(&[])));
    // And the flag itself must not leak to the backend as passthrough.
    assert!(!p.command.iter().any(|a| a == "--allow-plan-mode"));
}

#[test]
fn test_allow_plan_mode_does_not_re_enable_it_for_unattended_runs() {
    // `--unattended` has its own, older reason to strip plan mode (a loop that
    // parks on a human never finishes). Opting into plan mode must not defeat
    // that; the bridge rule is the only thing `--allow-plan-mode` turns off.
    let args = parse(&["clud", "--allow-plan-mode", "--unattended", "-p", "hi"]);
    let p = build_launch_plan_for_target(&args, bridge_target(), "claude");
    assert!(p.command.iter().any(|a| {
        a == &disallowed_headless(&["EnterPlanMode", "Task", "Agent", "AskUserQuestion"])
    }));
}

#[test]
fn test_plain_claude_keeps_plan_mode_interactively() {
    // Narrow rule: only non-Claude providers routing through the Claude harness
    // (Codex, DeepSeek) are affected. The Artifact strip is not a plan-mode
    // rule and reaches every Claude launch.
    let p = plan(&["clud"]);
    assert!(!p
        .command
        .iter()
        .any(|a| a.starts_with("--disallowedTools") && a.contains("EnterPlanMode")));
    assert!(p.command.iter().any(|a| *a == disallowed(&[])));
}

/// #2233: Claude Code's `Artifact` family carried 58.7 KiB of the 122.8 KiB
/// tool payload (21.6 KiB description + a schema that repeats it) on every
/// request, and the model called it six times in seven days. Pin the strip so
/// a future plan change cannot quietly restore the schema.
#[test]
fn every_claude_launch_drops_the_artifact_family() {
    for raw in [
        vec!["clud"],
        vec!["clud", "-p", "hi"],
        vec!["clud", "loop", "fix the build"],
        vec!["clud", "--unattended", "-p", "hi"],
        vec!["clud", "--allow-plan-mode"],
    ] {
        let p = plan(&raw);
        let dropped = dropped_tools(&p);
        for tool in super::builder::CLAUDE_ARTIFACT_TOOLS {
            assert!(
                dropped.iter().any(|d| d == tool),
                "{raw:?} kept the {tool} tool: {dropped:?}"
            );
        }
    }
}

/// The escape hatches stay narrow: each flag restores exactly its own family
/// and leaves the other strip in place.
#[test]
fn the_artifact_tool_flag_restores_only_the_artifact_family() {
    // `--artifact-tool` is a global flag: it goes before any subcommand.
    let p = plan(&["clud", "--artifact-tool"]);
    let dropped = dropped_tools(&p);
    for tool in super::builder::CLAUDE_ARTIFACT_TOOLS {
        assert!(!dropped.iter().any(|d| d == tool), "{tool} still dropped");
    }
    for tool in super::builder::CLAUDE_PRODUCT_TOOLS {
        assert!(dropped.iter().any(|d| d == tool), "{tool} was restored too");
    }
    assert!(!p
        .command
        .iter()
        .any(|a| a.starts_with("--disallowedTools") && a.contains("EnterPlanMode")));

    let looped = plan(&["clud", "--artifact-tool", "loop", "fix the build"]);
    // The loop still strips plan mode and the product surface; only the
    // artifact family comes back.
    let mut expected: Vec<&str> = vec!["EnterPlanMode", "AskUserQuestion"];
    expected.extend_from_slice(super::builder::CLAUDE_PRODUCT_TOOLS);
    assert!(looped
        .command
        .iter()
        .any(|a| *a == format!("--disallowedTools={}", expected.join(","))));
}

/// #2233: Claude Code builds a subagent's tool list from its agent definition,
/// not from the parent's `--disallowedTools` strip, so an Artifact-free parent
/// still paid 58,413 B per subagent request. clud declares the definition.
#[test]
fn every_claude_launch_bounds_the_general_purpose_subagent() {
    for raw in [
        vec!["clud"],
        vec!["clud", "-p", "hi"],
        vec!["clud", "loop", "fix the build"],
        vec![
            "clud",
            "grind",
            "https://github.com/talos-hq/clud/issues/2233",
        ],
    ] {
        let p = plan(&raw);
        assert!(
            !p.command.iter().any(|a| a == "--agents"),
            "{raw:?} used the variadic spelling, which eats the next argv token"
        );
        let token = p
            .command
            .iter()
            .find(|a| a.starts_with("--agents="))
            .unwrap_or_else(|| panic!("{raw:?} emitted no --agents token"));
        let json: serde_json::Value =
            serde_json::from_str(token.trim_start_matches("--agents=")).expect("valid json");
        let def = &json["general-purpose"];
        let tools: Vec<&str> = def["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|v| v.as_str().expect("tool name"))
            .collect();
        // `Agent` is the whole 19 KiB prize: a subagent called it 19 times in
        // 7 days across 702 sidechains.
        assert!(!tools.contains(&"Agent"), "{raw:?} kept Agent: {tools:?}");
        // `ToolSearch` is what keeps deferred WebFetch/WebSearch reachable;
        // dropping it would cut another 2.6 KiB and break those subagents. The
        // two web tools are declared so `ToolSearch` is emitted at all — Claude
        // Code defers them, exactly as it does for the built-in agent.
        for tool in [
            "Read",
            "Bash",
            "Edit",
            "Write",
            "Skill",
            "ToolSearch",
            "WebFetch",
            "WebSearch",
            // `Bash` can start background tasks; this is what stops them (#3704).
            "TaskStop",
        ] {
            assert!(tools.contains(&tool), "{raw:?} dropped {tool}: {tools:?}");
        }
        // Every agent-board tool the bridge exports, read from the bridge
        // itself so a new `board_*` tool cannot be left out. Without them a
        // subagent never sees the board: an explicit `tools` list also bounds
        // what `ToolSearch` finds (#3123).
        for name in bridge_board_tools() {
            let tool = format!("mcp__clud__{name}");
            assert!(
                tools.contains(&tool.as_str()),
                "{raw:?} lacks {tool}: {tools:?}"
            );
        }
        // `ListAgents` names peers for `SendMessage`, which a subagent does not
        // get: in a subagent the pair is unusable, so it is not restored.
        assert!(
            !tools.contains(&"ListAgents"),
            "{raw:?} kept ListAgents: {tools:?}"
        );
        assert!(!def["description"].as_str().expect("description").is_empty());
        assert!(
            !def["prompt"].as_str().expect("prompt").is_empty(),
            "empty prompt would leave the subagent unbriefed"
        );
        // `model` is deliberately absent so the subagent inherits the parent's.
        assert!(def.get("model").is_none(), "{raw:?} pinned a model");
    }
}

/// The escape hatch: a session that wants nested subagents keeps Claude Code's
/// own definition, and clud emits no `--agents` token at all.
#[test]
fn the_builtin_subagents_flag_restores_the_built_in_definition() {
    let p = plan(&["clud", "--builtin-subagents"]);
    assert!(
        !p.command.iter().any(|a| a.starts_with("--agents")),
        "the escape hatch still emitted --agents: {:?}",
        p.command
    );
}

#[test]
fn the_interactive_codex_bridge_bounds_the_general_purpose_subagent() {
    let args = parse(&["clud", "--codex"]);
    let p = build_launch_plan_for_target(&args, bridge_target(), "claude");
    assert!(p.command.iter().any(|a| a.starts_with("--agents=")));
}

#[test]
fn the_unattended_codex_bridge_does_not_ship_an_agent_definition() {
    let args = parse(&["clud", "--codex", "--unattended"]);
    let p = build_launch_plan_for_target(&args, bridge_target(), "claude");
    assert!(
        !p.command.iter().any(|a| a.starts_with("--agents")),
        "bridge launch emitted --agents: {:?}",
        p.command
    );
}

/// #2233: the product-surface tools (`SendFeedback`, `ReportFindings`,
/// `DesignSync`, `PushNotification`, `RemoteTrigger`) are full tool definitions
/// on every request and measured zero calls across 603 local sessions / 7 days
/// of transcripts. Pin the strip, and pin what must NOT be stripped: `Workflow`
/// and `ScheduleWakeup` drive `clud grind` / `clud loop`, and `ListAgents` names
/// the peers `SendMessage` addresses.
#[test]
fn every_claude_launch_drops_the_product_surface_tools() {
    for raw in [
        vec!["clud"],
        vec!["clud", "-p", "hi"],
        vec!["clud", "loop", "fix the build"],
        vec!["clud", "--unattended", "-p", "hi"],
        vec!["clud", "--allow-plan-mode"],
    ] {
        let p = plan(&raw);
        let dropped = dropped_tools(&p);
        for tool in super::builder::CLAUDE_PRODUCT_TOOLS {
            assert!(
                dropped.iter().any(|d| d == tool),
                "{raw:?} kept the {tool} tool: {dropped:?}"
            );
        }
        // `Workflow` / `ScheduleWakeup` are dropped only for a headless
        // one-shot turn; see `headless_one_shot_drops_the_loop_only_tools`.
        let headless = raw.contains(&"-p");
        let mut kept = vec!["ListAgents", "SendMessage", "Bash", "Read", "Edit", "Write"];
        if !headless {
            kept.extend_from_slice(super::builder::CLAUDE_HEADLESS_UNUSED_TOOLS);
        }
        for kept in kept {
            assert!(
                !dropped.iter().any(|d| d == kept),
                "{raw:?} dropped {kept}, which clud itself drives"
            );
        }
    }
}

/// #2233: a headless one-shot turn has no `/loop` to pace and no user to opt
/// into orchestration, so `Workflow` (18.5 KiB with schema) and `ScheduleWakeup`
/// are unreachable there. Pin that they are dropped only in that shape: the
/// interactive, `clud loop` and `clud grind` launches that drive `/loop` keep
/// both.
#[test]
fn headless_one_shot_drops_the_loop_only_tools() {
    let p = plan(&["clud", "-p", "hi"]);
    let dropped = dropped_tools(&p);
    for tool in super::builder::CLAUDE_HEADLESS_UNUSED_TOOLS {
        assert!(
            dropped.iter().any(|d| d == tool),
            "{tool} kept: {dropped:?}"
        );
    }

    // Interactive, and the two harness-driven loop shapes, keep them.
    for raw in [
        vec!["clud"],
        vec!["clud", "loop", "fix the build"],
        vec![
            "clud",
            "grind",
            "https://github.com/talos-hq/clud/issues/2233",
        ],
    ] {
        let p = plan(&raw);
        let dropped = dropped_tools(&p);
        for tool in super::builder::CLAUDE_HEADLESS_UNUSED_TOOLS {
            assert!(
                !dropped.iter().any(|d| d == tool),
                "{raw:?} dropped {tool}, which clud itself drives: {dropped:?}"
            );
        }
    }
}

/// #2233: the git-state probe is the fleet's most repeated tool call and the
/// bundled `git/state.py` answered it in one bounded page, but only the
/// `/grind` docs named it, so one-shot and `loop` agents chained raw git
/// instead. Pin that the routing reaches exactly those agent launches and
/// never an interactive one, which keeps the shorter prompt.
#[test]
fn agent_launches_route_git_probes_through_the_state_tool() {
    let prompt = |p: &LaunchPlan| -> String {
        let index = p
            .command
            .iter()
            .position(|arg| arg == "--append-system-prompt")
            .expect("claude launch carries an appended prompt");
        p.command[index + 1].clone()
    };

    for raw in [
        vec!["clud", "-p", "hi"],
        vec!["clud", "loop", "fix the build"],
        vec![
            "clud",
            "grind",
            "https://github.com/talos-hq/clud/issues/2233",
        ],
    ] {
        let text = prompt(&plan(&raw));
        assert!(
            text.contains("tool run git/state.py"),
            "{raw:?} does not route git state: {}",
            &text[..text.len().min(200)]
        );
        assert!(
            text.contains("git fetch -q"),
            "{raw:?} must send the fetch to git, not ask state.py to do it"
        );
    }

    let interactive = prompt(&plan(&["clud"]));
    assert!(
        !interactive.contains("tool run git/state.py"),
        "an interactive launch must keep the shorter prompt"
    );
    assert!(
        !interactive.contains("tool run code/outline.py"),
        "the rest of the agent routing stays out of the interactive prompt"
    );
}

#[test]
fn the_product_tools_flag_restores_them() {
    let p = plan(&["clud", "--product-tools"]);
    let dropped = dropped_tools(&p);
    for tool in super::builder::CLAUDE_PRODUCT_TOOLS {
        assert!(!dropped.iter().any(|d| d == tool), "{tool} still dropped");
    }
    // Narrow: the artifact family stays stripped.
    for tool in super::builder::CLAUDE_ARTIFACT_TOOLS {
        assert!(dropped.iter().any(|d| d == tool), "{tool} was restored too");
    }
}

#[test]
fn test_deepseek_bridge_disallows_plan_mode() {
    // DeepSeek models driving the Claude harness self-invoke EnterPlanMode
    // the same way Codex models do (zackees/clud#841 follow-up).
    // DeepSeek keeps `Task` — only `EnterPlanMode` is stripped.
    let args = parse(&["clud"]);
    let p = build_launch_plan_for_target(&args, deepseek_bridge_target(), "claude");
    let disallowed = p
        .command
        .iter()
        .find(|a| a.starts_with("--disallowedTools"))
        .map(|a| a.as_str())
        .unwrap_or("");
    assert!(
        disallowed.contains("EnterPlanMode"),
        "expected EnterPlanMode disallowed, got: {disallowed:?}"
    );
    assert!(
        !disallowed.contains("Task"),
        "Task should not be disallowed for DeepSeek, got: {disallowed:?}"
    );
}

#[test]
fn test_allow_plan_mode_restores_plan_mode_on_deepseek_bridge() {
    let args = parse(&["clud", "--allow-plan-mode"]);
    let p = build_launch_plan_for_target(&args, deepseek_bridge_target(), "claude");
    assert!(!p
        .command
        .iter()
        .any(|a| a.contains("EnterPlanMode") && a.starts_with("--disallowedTools")));
}

/// #937 Phase 3 / #936 "Decisions": "Do not copy DeepSeek-specific plan-mode
/// suppression without Kimi-specific failing evidence." `is_non_claude_
/// claude_harness_bridge`'s `matches!` is not compiler-exhaustive, so the
/// absence of a `ModelProvider::Kimi` arm there is a silent, deliberate
/// choice rather than something the compiler forces a reviewer to notice.
/// This test makes that choice visible: an interactive Kimi-via-Claude
/// launch (exercised through a real interactive `parse`, not `--unattended`
/// or `loop`, which strip plan mode for an unrelated reason) must keep
/// `EnterPlanMode` available.
#[test]
fn test_kimi_bridge_does_not_suppress_plan_mode() {
    let args = parse(&["clud"]);
    let p = build_launch_plan_for_target(&args, kimi_bridge_target(), "claude");
    assert!(
        !p.command
            .iter()
            .any(|a| a.starts_with("--disallowedTools") && a.contains("EnterPlanMode")),
        "Kimi must not suppress EnterPlanMode without Kimi-specific evidence (#936): {:?}",
        p.command
    );
}

#[test]
fn test_plain_codex_harness_keeps_getting_no_claude_only_flag() {
    // Codex harness has no EnterPlanMode surface and rejects the flag.
    let p = plan(&["clud", "--codex"]);
    assert!(!p.command.iter().any(|a| a.starts_with("--disallowedTools")));
}

/// The Claude harness receives the registered discovery ID while the plan
/// retains the provider wire selection for bridge/default compatibility.
#[test]
fn test_bridge_uses_a_discovery_id_and_separate_effort() {
    let args = parse(&["clud", "--model", "terra@high"]);
    let p = build_launch_plan_for_target(&args, bridge_target(), "claude");
    let model_index = p.command.iter().position(|a| a == "--model").unwrap();
    assert_eq!(p.command[model_index + 1], "clud-claude-codex-terra");
    assert_eq!(p.codex_model.as_deref(), Some("gpt-5.6-terra@high"));
    assert!(p
        .command
        .windows(2)
        .any(|pair| pair == ["--effort", "high"]));
}

/// DD-059: a plain `clud --deepseek` launch carries the catalog default
/// effort on the harness's own `--effort` session flag (an initial value, so
/// `/effort` stays the live session control) instead of a pinned
/// `CLAUDE_CODE_EFFORT_LEVEL` env var. `main` populates
/// `resolved_model_selection` from `resolve_for_launch` with the catalog
/// default enabled for direct launches; the test mirrors that seam.
#[test]
fn test_deepseek_bridge_catalog_default_effort_rides_the_session_flag() {
    let mut args = parse(&["clud", "--deepseek"]);
    args.resolved_model_selection = crate::provider_catalog::resolve_for_launch(
        ModelProvider::DeepSeek,
        None,
        None,
        None,
        None,
        true,
    )
    .unwrap();
    let p = build_launch_plan_for_target(&args, deepseek_bridge_target(), "claude");
    assert!(
        p.command.windows(2).any(|pair| pair == ["--effort", "low"]),
        "expected --effort low from the catalog default, got: {}",
        p.command.join(" ")
    );
}

/// Issue #955: the shared catalog is the extension seam for both the native
/// Codex harness and Claude's discovery namespace. This deliberately iterates
/// rows instead of restating Sol/Terra/Luna in the adapter test.
#[test]
fn every_registered_codex_model_has_native_and_claude_harness_addresses() {
    for model in crate::provider_catalog::models_for_provider(ModelProvider::Codex) {
        let args = parse(&["clud", "--model", model.cli_id, "--effort", "high"]);
        let claude = build_launch_plan_for_target(&args, bridge_target(), "claude");
        let discovery_id = model.discovery_id.expect("Codex discovery id");
        assert!(
            claude
                .command
                .windows(2)
                .any(|pair| pair == ["--model", discovery_id]),
            "{}",
            claude.command.join(" ")
        );
        assert!(claude
            .command
            .windows(2)
            .any(|pair| pair == ["--effort", "high"]));

        let native_target =
            crate::backend::resolve_launch_target(false, true, false, None, None, None).unwrap();
        let native = build_launch_plan_for_target(&args, native_target, "codex");
        assert!(
            native
                .command
                .windows(2)
                .any(|pair| pair == ["-m", model.wire_id]),
            "{}",
            native.command.join(" ")
        );
    }
}

#[test]
fn unified_initial_routes_use_discovery_ids_and_keep_plan_mode() {
    for (provider, model, discovery_id) in [
        (ModelProvider::Codex, "codex-luna", "clud-claude-codex-luna"),
        (
            ModelProvider::DeepSeek,
            "deepseek-v4-pro",
            "clud-claude-deepseek-v4-pro-0813",
        ),
    ] {
        let args = parse(&["clud", "--model", model, "--effort", "high"]);
        let plan = build_launch_plan_for_target(&args, unified_target(provider), "claude");
        assert!(
            plan.command
                .windows(2)
                .any(|pair| pair == ["--model", discovery_id]),
            "{}",
            plan.command.join(" ")
        );
        assert!(
            plan.command
                .windows(2)
                .any(|pair| pair == ["--effort", "high"]),
            "{}",
            plan.command.join(" ")
        );
        assert!(!plan
            .command
            .iter()
            .any(|arg| arg == &disallowed(&["EnterPlanMode"])));
        assert_eq!(plan.codex_model, None);
    }
}

#[test]
fn model_less_bridge_effort_pins_the_reviewed_default_model() {
    let args = parse(&["clud", "--effort", "high"]);
    let plan = build_launch_plan_for_target(&args, bridge_target(), "claude");
    assert!(plan
        .command
        .windows(2)
        .any(|pair| pair == ["--model", "clud-claude-codex-astra"]));
    assert!(plan
        .command
        .windows(2)
        .any(|pair| pair == ["--effort", "high"]));
    assert_eq!(plan.codex_model.as_deref(), Some("gpt-6.3-astra@high"));
}

#[test]
fn bridge_keeps_none_effort_on_the_discovery_id() {
    let args = parse(&["clud", "--model", "luna", "--effort", "none"]);
    let plan = build_launch_plan_for_target(&args, bridge_target(), "claude");
    assert!(plan
        .command
        .windows(2)
        .any(|pair| pair == ["--model", "clud-claude-codex-luna@none"]));
    assert!(!plan.command.iter().any(|arg| arg == "--effort"));
}

#[test]
fn native_codex_receives_normalized_model_and_effort_as_separate_settings() {
    let args = parse(&[
        "clud",
        "--codex",
        "--model",
        "terra@high",
        "--effort",
        "high",
    ]);
    let target =
        crate::backend::resolve_launch_target(false, true, false, None, None, None).unwrap();
    let plan = build_launch_plan_for_target(&args, target, "codex");
    assert!(plan
        .command
        .windows(2)
        .any(|pair| pair == ["-m", "gpt-5.6-terra"]));
    assert!(plan
        .command
        .windows(2)
        .any(|pair| pair == ["-c", "model_reasoning_effort=\"high\""]));
}

#[test]
fn native_claude_receives_effort_as_a_session_flag() {
    let args = parse(&["clud", "--claude", "--model", "opus", "--effort", "high"]);
    let target =
        crate::backend::resolve_launch_target(true, false, false, None, None, None).unwrap();
    let plan = build_launch_plan_for_target(&args, target, "claude");
    assert!(plan
        .command
        .windows(2)
        .any(|pair| pair == ["--model", "opus"]));
    assert!(plan
        .command
        .windows(2)
        .any(|pair| pair == ["--effort", "high"]));
}

/// An id we do not know is forwarded untouched — the alias table gives short
/// names, it does not gate which models are reachable.
#[test]
fn test_bridge_forwards_an_unknown_full_model_id_untouched() {
    let args = parse(&["clud", "--model", "gpt-5.7-nova"]);
    let p = build_launch_plan_for_target(&args, bridge_target(), "claude");
    let model_index = p.command.iter().position(|a| a == "--model").unwrap();
    assert_eq!(p.command[model_index + 1], "gpt-5.7-nova");
    assert_eq!(p.codex_model.as_deref(), Some("gpt-5.7-nova"));
}

/// A typo is left alone here and rejected by the bridge, which owns the
/// message. What must not happen is a silent substitution of the default.
#[test]
fn test_bridge_does_not_substitute_a_default_for_an_unknown_alias() {
    let args = parse(&["clud", "--model", "tera"]);
    let p = build_launch_plan_for_target(&args, bridge_target(), "claude");
    let model_index = p.command.iter().position(|a| a == "--model").unwrap();
    assert_eq!(p.command[model_index + 1], "tera");
    assert_eq!(p.codex_model, None);
}

/// Off the bridge, `--model` is the harness's own flag and must not be
/// rewritten: `clud --model sonnet` selects a Claude model, not a Codex one.
#[test]
fn test_native_routes_never_rewrite_the_model_flag() {
    let p = plan(&["clud", "--model", "sonnet"]);
    let model_index = p.command.iter().position(|a| a == "--model").unwrap();
    assert_eq!(p.command[model_index + 1], "sonnet");
    assert_eq!(p.codex_model, None);
}

#[test]
fn test_plan_mode_suppression_notice_is_green_and_tty_only() {
    let args = parse(&["clud"]);
    let notice = plan_mode_suppression_notice(&args, bridge_target(), true, false).unwrap();
    assert!(notice.starts_with("\x1b[32m"));
    assert!(notice.ends_with("\x1b[0m"));
    assert!(notice.contains("--allow-plan-mode"));

    // Not a terminal, or structured output wanted: stay silent.
    assert_eq!(
        plan_mode_suppression_notice(&args, bridge_target(), false, false),
        None
    );
    assert_eq!(
        plan_mode_suppression_notice(&args, bridge_target(), true, true),
        None
    );

    // Nothing suppressed => nothing announced.
    let allowed = parse(&["clud", "--allow-plan-mode"]);
    assert_eq!(
        plan_mode_suppression_notice(&allowed, bridge_target(), true, false),
        None
    );
}

#[test]
fn test_unattended_disallows_interactive_tools() {
    let p = plan(&["clud", "--unattended", "-p", "hello"]);
    assert_eq!(
        command_without_deletion_policy(&p),
        vec![
            "claude",
            "--dangerously-skip-permissions",
            disallowed_headless(&["EnterPlanMode", "AskUserQuestion"]).as_str(),
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "-p",
            "hello"
        ]
    );
}

#[test]
fn test_unattended_emits_a_single_argv_token() {
    // `claude` declares `--disallowedTools <tools...>` as variadic: the
    // space-separated spelling swallows the following token, so a later
    // `-p <prompt>` silently vanishes and claude exits 0 producing nothing.
    // Keeping this one `=`-bound token is what makes the flag order-safe.
    let p = plan(&["clud", "--unattended", "-p", "hello"]);
    assert!(!p.command.iter().any(|a| a == "--disallowedTools"));
    assert!(p
        .command
        .iter()
        .any(|a| a == &disallowed_headless(&["EnterPlanMode", "AskUserQuestion"])));
    // The prompt must survive intact directly after its own flag.
    let idx = p.command.iter().position(|a| a == "-p").unwrap();
    assert_eq!(p.command[idx + 1], "hello");
}

#[test]
fn test_unattended_is_a_noop_for_codex_harness() {
    // Codex has no EnterPlanMode/AskUserQuestion surface, and it would reject
    // a claude-only flag.
    let p = plan(&["clud", "--codex", "--unattended", "-p", "hello"]);
    assert!(!p.command.iter().any(|a| a.starts_with("--disallowedTools")));
}

#[test]
fn test_unattended_is_not_forwarded_as_passthrough() {
    // `--unattended` must be in `bool_flags` in `split_known_unknown`, or the
    // splitter routes it to the backend, which errors on an unknown flag.
    let p = plan(&["clud", "--unattended", "-p", "hello"]);
    assert!(!p.command.iter().any(|a| a == "--unattended"));
}

/// #1317: Claude attribution is hidden by default and opt-in with
/// `--coauthor[=TAG]`. The choice rides on the plan, so the argv is unchanged
/// and the flag is never forwarded to the backend as passthrough.
#[test]
fn test_coauthor_is_hidden_by_default() {
    if std::env::var_os(crate::attribution::COAUTHOR_ENV).is_some() {
        return;
    }
    let p = plan(&["clud", "-p", "hello"]);
    assert_eq!(p.coauthor, crate::attribution::Coauthor::Hidden);
    assert!(!p.command.iter().any(|a| a == "--settings"));
}

#[test]
fn test_coauthor_flag_opts_in_to_the_harness_attribution() {
    let p = plan(&["clud", "--coauthor", "-p", "hello"]);
    assert_eq!(p.coauthor, crate::attribution::Coauthor::Harness);
    assert!(!p.command.iter().any(|a| a.starts_with("--coauthor")));
    assert_eq!(p.command.last().map(String::as_str), Some("hello"));
}

#[test]
fn test_coauthor_flag_carries_a_tag() {
    let p = plan(&[
        "clud",
        "--coauthor=Co-Authored-By: Bot <b@x>",
        "-p",
        "hello",
    ]);
    assert_eq!(
        p.coauthor,
        crate::attribution::Coauthor::Tag("Co-Authored-By: Bot <b@x>".to_string())
    );
    assert!(!p.command.iter().any(|a| a.starts_with("--coauthor")));
}

/// A bare `--coauthor` must not swallow the next word as its tag: the value
/// is `=`-joined only.
#[test]
fn test_bare_coauthor_does_not_eat_the_next_argument() {
    let args = parse(&["clud", "--coauthor", "loop", "task"]);
    assert_eq!(args.coauthor.as_deref(), Some(""));
    assert!(matches!(args.command, Some(crate::args::Command::Loop(_))));
}

#[test]
fn test_safe_mode_no_yolo() {
    let p = plan(&["clud", "--safe", "-p", "hello"]);
    assert_eq!(
        command_without_deletion_policy(&p),
        vec![
            "claude",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "-p",
            "hello"
        ]
    );
}

#[test]
fn unsafe_launch_omits_clud_deletion_instructions_for_both_harnesses() {
    let claude = plan(&["clud", "--unsafe", "-p", "hello"]);
    assert!(claude.unsafe_mode);
    assert!(claude.command.iter().all(|arg| !arg.contains("safe-rm")));
    assert!(claude
        .command
        .iter()
        .any(|arg| arg == "--dangerously-skip-permissions"));

    let codex = plan(&["clud", "--codex", "--unsafe", "-p", "hello"]);
    assert!(codex.unsafe_mode);
    assert!(codex_config_values(&codex)
        .iter()
        .all(|value| !value.contains("safe-rm")));
    assert!(codex
        .command
        .iter()
        .any(|arg| arg == "--dangerously-bypass-approvals-and-sandbox"));

    let user_instructions = plan(&[
        "clud",
        "--codex",
        "--unsafe",
        "--",
        "-c",
        "developer_instructions=\"keep my instructions\"",
    ]);
    assert!(codex_config_values(&user_instructions)
        .iter()
        .any(|value| value.contains("keep my instructions")));
}

#[test]
fn codex_config_long_form_developer_instructions_are_merged() {
    for passthrough in [
        &["--config", "developer_instructions=\"be terse\""][..],
        &["--config=developer_instructions=\"be terse\""][..],
    ] {
        let mut raw = vec!["clud", "--codex", "--"];
        raw.extend_from_slice(passthrough);
        let p = plan(&raw);
        let overrides: Vec<&String> = p
            .command
            .iter()
            .filter(|arg| arg.contains("developer_instructions"))
            .collect();
        assert_eq!(overrides.len(), 1, "{passthrough:?}: {overrides:?}");
        let merged = codex_config_values(&p)
            .into_iter()
            .find(|value| value.starts_with("developer_instructions="))
            .expect("clud's developer_instructions override");
        assert!(merged.contains("be terse"), "{merged}");
        assert!(merged.len() > "developer_instructions=\"be terse\"".len() + 40);
    }
}

/// (DD-086). `cargo test` may or may not have a terminal, so ask.
fn console_launch_mode() -> LaunchMode {
    if crate::session::terminals_are_interactive() {
        LaunchMode::Pty
    } else {
        LaunchMode::Subprocess
    }
}

// -----------------------------------------------------------------
// Issue #61: --repeat scheduling tests
// -----------------------------------------------------------------
//
// These cover three areas:
//   1. parse_repeat_interval: every accepted form + the rejection
//      cases the issue calls out (negative, fractional, unknown
//      unit, overflow, empty, zero, missing unit, missing value).
//   2. repeat_implies_no_done_warning: the precedence ladder
//      (--repeat alone fires; explicit --no-done suppresses;
//      --done <path> suppresses + restores contract).
//   3. next_run_at_millis: the no-overlap invariant. The next run
//      time is always derived from *completion*, so a long-running
//      iteration pushes the schedule out instead of overlapping.

#[path = "tests/builtin_prompts.rs"]
mod builtin_prompts;

#[path = "tests/codex_native_routes.rs"]
mod codex_native_routes;

#[path = "tests/grind_launch.rs"]
mod grind_launch;

#[path = "tests/video_launch.rs"]
mod video_launch;

#[path = "tests/computer_use_launch.rs"]
mod computer_use_launch;

#[path = "tests/loop_contract.rs"]
mod loop_contract;

#[path = "tests/repeat_schedule.rs"]
mod repeat_schedule;

#[path = "tests/repeat_execution.rs"]
mod repeat_execution;

#[test]
fn landing_instructions_cover_both_backends_and_no_land() {
    for backend in ["--claude", "--codex"] {
        let default = plan(&["clud", backend, "-p", "hello"]);
        assert!(default
            .command
            .iter()
            .any(|arg| arg.contains("load the bundled clud-git skill")
                && !arg.contains(['\r', '\n'])));
        let off = plan(&["clud", backend, "--no-land", "-p", "hello"]);
        assert!(off
            .command
            .iter()
            .all(|arg| !arg.contains("load the bundled clud-git skill")));
    }
}

#[test]
fn tool_call_rules_reach_both_backends_even_without_landing() {
    for (backend, expected) in [
        ("--claude", super::builder::TOOL_CALL_RULES),
        ("--codex", super::builder::CODEX_TOOL_CALL_RULES),
    ] {
        for extra in [None, Some("--no-land")] {
            let mut argv = vec!["clud", backend];
            argv.extend(extra);
            argv.extend(["-p", "hello"]);
            let p = plan(&argv);
            assert!(
                p.command.iter().any(|arg| arg.contains(expected)),
                "{backend} {extra:?} is missing the tool-call rules"
            );
        }
    }
    assert!(!super::builder::CODEX_TOOL_CALL_RULES.contains("Monitor"));
    assert!(!super::builder::CODEX_TOOL_CALL_RULES.contains("run_in_background"));
    assert!(super::builder::CODEX_TOOL_CALL_RULES.contains("exec_command"));
    assert!(super::builder::CODEX_TOOL_CALL_RULES.contains("write_stdin"));
}

#[test]
fn password_rule_reaches_every_backend_launch() {
    let rules = super::builder::TOOL_CALL_RULES;
    let rule = &rules[rules.find("Passwords:").expect("password sentence")..];
    assert!(rule.contains("`clud sudo -- <cmd>`"), "{rule}");
    assert!(rule.contains("`clud secret`"), "{rule}");
    assert!(rule.contains("Never ask for a password in chat"), "{rule}");
    assert!(
        rule.contains("tell the user to run the command themselves"),
        "{rule}"
    );
    assert!(!rule.contains(['\r', '\n']), "argv-safe single line");
    assert!(rule.len() < 300, "terse: it costs tokens on every launch");
    for backend in ["--claude", "--codex"] {
        for argv in [
            vec!["clud", backend],
            vec!["clud", backend, "-p", "hello"],
            vec!["clud", backend, "--no-land", "-p", "hello"],
            vec!["clud", backend, "--unsafe", "-p", "hello"],
        ] {
            let p = plan(&argv);
            assert!(
                p.command.iter().any(|arg| arg.contains(rule)),
                "{argv:?} is missing the password rule"
            );
        }
    }
}

#[test]
fn print_turns_use_compact_protocol_but_explicit_native_output_is_preserved() {
    for backend in ["--claude", "--codex"] {
        let p = plan(&["clud", backend, "-p", "hello"]);
        assert!(p.prompt_summary, "{:?}", p.command);
        assert_eq!(last_arg(&p), "hello");
        let raw = if backend == "--claude" {
            vec!["clud", backend, "-p", "hello", "--", "--output-format=json"]
        } else {
            vec!["clud", backend, "-p", "hello", "--", "--json"]
        };
        let p = plan(&raw);
        assert!(!p.prompt_summary, "{:?}", p.command);
    }
    let p = plan(&["clud", "--claude", "--pty", "-p", "hello"]);
    assert!(!p.prompt_summary);
    let p = plan(&["clud", "--claude"]);
    assert!(!p.prompt_summary);
}

#[test]
fn flag_shaped_literal_prompts_are_not_native_output_requests() {
    for backend in ["--claude", "--codex"] {
        let p = plan(&["clud", backend, "--prompt=--json"]);
        assert!(p.prompt_summary, "{:?}", p.command);
    }
}

#[test]
fn managed_print_sessions_keep_their_native_log_protocol() {
    for backend in ["--claude", "--codex"] {
        for managed in [
            "--detach",
            "--detachable",
            "--experimental-daemon-centralized",
        ] {
            let p = plan(&["clud", backend, managed, "-p", "hello"]);
            assert!(!p.prompt_summary, "{:?}", p.command);
            assert!(
                !p.command
                    .iter()
                    .any(|arg| arg == "--json" || arg == "stream-json"),
                "{:?}",
                p.command
            );
        }
    }
}

#[test]
fn optional_personality_reference_is_additive_for_both_harnesses() {
    for (backend, extra) in [
        (
            Backend::Claude,
            vec!["--append-system-prompt", "existing instruction"],
        ),
        (
            Backend::Codex,
            vec!["-c", "developer_instructions=\"existing instruction\""],
        ),
    ] {
        let mut args = parse(&["clud", "-p", "do the task"]);
        args.passthrough = extra.into_iter().map(str::to_string).collect();
        let reference = "Optional personality context: read /example/SOUL.md when useful.";
        args.optional_context = Some(reference.into());
        let plan = build_launch_plan(&args, backend, backend.executable_name());
        let instructions = match backend {
            Backend::Claude => {
                assert!(!plan.command.iter().any(|s| s == "--system-prompt"));
                let n = plan
                    .command
                    .iter()
                    .position(|s| s == "--append-system-prompt")
                    .unwrap();
                plan.command[n + 1].clone()
            }
            Backend::Codex => {
                assert!(!plan
                    .command
                    .iter()
                    .any(|s| s.starts_with("model_instructions_file=")));
                let value = plan
                    .command
                    .iter()
                    .find_map(|s| s.strip_prefix("developer_instructions="))
                    .unwrap();
                crate::toml_value::as_str(&crate::toml_value::parse_value(value).unwrap())
                    .unwrap()
                    .into()
            }
            _ => unreachable!(),
        };
        assert_eq!(instructions.matches(reference).count(), 1);
        assert!(instructions.contains("existing instruction"));
        assert!(instructions.contains(&crate::deletion_rules::generated().instructions));
        assert!(plan.command.iter().any(|s| s.contains("do the task")));
    }
}

#[test]
fn antigravity_launch_plan_builds_canonical_argv_and_metadata() {
    let target = ResolvedLaunchTarget {
        routing_mode: RoutingMode::Direct,
        model_provider: ModelProvider::Claude,
        requested_harness: HarnessSelection::Antigravity,
        effective_harness: Backend::Antigravity,
        provider_source: PreferenceSource::BuiltInDefault,
        harness_source: PreferenceSource::Cli,
    };

    let default_args = parse(&["clud", "--antigravity"]);
    let default_plan = build_launch_plan_for_target(&default_args, target, "agy");
    assert_eq!(default_plan.backend, Backend::Antigravity);
    assert_eq!(default_plan.effective_harness, Some(Backend::Antigravity));
    assert_eq!(
        default_plan.requested_harness,
        Some(HarnessSelection::Antigravity)
    );
    assert_eq!(default_plan.iterations, 1);
    assert_eq!(
        default_plan.command,
        ["agy", "--dangerously-skip-permissions"]
    );
    assert!(default_plan.model_selection.is_none());
    assert!(default_plan.route.is_some());

    let prompted_args = parse(&[
        "clud",
        "--harness",
        "agy",
        "--safe",
        "--model",
        "gemini-2.5-pro",
        "--effort",
        "high",
        "-p",
        "check parity",
        "--mode",
        "plan",
    ]);
    let prompted_plan = build_launch_plan_for_target(&prompted_args, target, "/opt/agy");
    assert_eq!(prompted_plan.launch_mode, LaunchMode::Subprocess);
    assert_eq!(
        prompted_plan.command,
        [
            "/opt/agy",
            "--model",
            "gemini-2.5-pro",
            "--effort",
            "high",
            "--print",
            "check parity",
            "--output-format",
            "stream-json",
            "--mode",
            "plan",
        ]
    );

    let doctor_args = parse(&["clud", "--antigravity", "doctor"]);
    let doctor_plan = build_launch_plan_for_target(&doctor_args, target, "agy");
    assert_eq!(doctor_plan.launch_mode, LaunchMode::Subprocess);
    assert_eq!(doctor_plan.command, ["agy", "--version"]);

    let forced_pty = parse(&["clud", "--antigravity", "--pty"]);
    let pty_plan = build_launch_plan_for_target(&forced_pty, target, "agy");
    assert_eq!(pty_plan.launch_mode, LaunchMode::Pty);

    let forced_sub = parse(&["clud", "--antigravity", "--subprocess"]);
    let sub_plan = build_launch_plan_for_target(&forced_sub, target, "agy");
    assert_eq!(sub_plan.launch_mode, LaunchMode::Subprocess);
}

/// The `board_*` tool names the `clud` MCP bridge defines (#3123).
fn bridge_board_tools() -> Vec<String> {
    // Embedded at compile time: native test runners execute a prebuilt
    // bundle with no source tree, so a runtime read fails there.
    let src = include_str!("../../../../src/clud/mcp_server.py");
    let names: Vec<String> = src
        .lines()
        .filter_map(|line| line.strip_prefix("async def board_"))
        .filter_map(|rest| rest.split('(').next())
        .map(|name| format!("board_{name}"))
        .collect();
    assert!(names.len() >= 6, "found too few board tools: {names:?}");
    names
}

#[test]
fn antigravity_workflow_subcommands_build_valid_launch_plans() {
    let target = ResolvedLaunchTarget {
        routing_mode: RoutingMode::Direct,
        model_provider: ModelProvider::Claude,
        requested_harness: HarnessSelection::Antigravity,
        effective_harness: Backend::Antigravity,
        provider_source: PreferenceSource::BuiltInDefault,
        harness_source: PreferenceSource::Cli,
    };

    // `clud --antigravity do`
    let mut do_args = parse(&["clud", "--antigravity", "do", "fix #42"]);
    do_args.do_rendered_prompt = Some("Complete issue #42.".to_string());
    let do_plan = build_launch_plan_for_target(&do_args, target, "agy");
    assert_eq!(do_plan.backend, Backend::Antigravity);
    assert!(do_plan
        .command
        .windows(2)
        .any(|w| w[0] == "--prompt-interactive" && w[1].contains("/goal Complete issue #42.")));

    // `clud --harness agy loop`
    let loop_args = parse(&[
        "clud",
        "--harness",
        "agy",
        "loop",
        "--loop-count",
        "3",
        "run tests",
    ]);
    let loop_plan = build_launch_plan_for_target(&loop_args, target, "agy");
    assert_eq!(loop_plan.iterations, 3);
    assert_eq!(loop_plan.launch_mode, LaunchMode::Subprocess);
    assert!(loop_plan.command.iter().any(|a| a == "--print"));
    assert!(loop_plan.command.iter().any(|a| a == "stream-json"));
    let verification = loop_plan
        .loop_markers
        .as_ref()
        .and_then(|m| m.verification.as_ref())
        .expect("loop verification");
    assert!(loop_plan.command[verification.worker_prompt_index].contains("run tests"));
    assert_eq!(verification.command.last().map(String::as_str), Some(""));

    // `clud --agy grind`
    let grind_args = parse(&[
        "clud",
        "--agy",
        "grind",
        "https://github.com/talos-hq/clud/issues",
    ]);
    assert_eq!(grind_launch_error(&grind_args, target), None);
    let grind_plan = build_launch_plan_for_target(&grind_args, target, "agy");
    assert_eq!(grind_plan.iterations, 1);
    assert!(grind_plan.loop_markers.is_none());
    assert!(grind_plan.command.windows(2).any(|w| {
        w == [
            "--prompt-interactive",
            "/grind https://github.com/talos-hq/clud/issues",
        ]
    }));
    let grind_sub = parse(&[
        "clud",
        "--agy",
        "--subprocess",
        "grind",
        "https://github.com/talos-hq/clud/issues",
    ]);
    assert!(grind_launch_error(&grind_sub, target).is_some());

    // `clud --antigravity fix`
    let fix_args = parse(&["clud", "--antigravity", "fix"]);
    let fix_plan = build_launch_plan_for_target(&fix_args, target, "agy");
    assert_eq!(fix_plan.launch_mode, LaunchMode::Subprocess);
    assert!(fix_plan.command.iter().any(|a| a == "--print"));
    assert!(fix_plan.command.iter().any(|a| a == "stream-json"));

    // `clud --antigravity video`
    let video_args = parse(&["clud", "--antigravity", "video"]);
    assert_eq!(video_launch_error(&video_args, target), None);
    let video_plan = build_launch_plan_for_target(&video_args, target, "agy");
    assert_eq!(video_plan.task_summary.as_deref(), Some("video"));
    assert!(video_plan
        .antigravity_overlay
        .as_ref()
        .is_some_and(|o| o.video_session));
    assert!(video_plan
        .command
        .windows(2)
        .any(|w| w[0] == "--prompt-interactive" && w[1].contains("/video-use")));
    let video_sub = parse(&["clud", "--antigravity", "--subprocess", "video"]);
    assert!(video_launch_error(&video_sub, target).is_some());
}
