//! Bidirectional shrink-only ratchet for production ad-hoc `serde_json::Value`
//! traversal operations across workspace crates (#3553).
//!
//! `crates/tap/src/**` and any unlisted module default to ceiling `0`.
//! Remaining modules carry exact zero-slack per-module ceilings: the guard
//! fails both when a module exceeds its ceiling (`actual > max`) AND when a
//! module drops below its ceiling without lowering `MAX_JSON_TRAVERSALS_PER_MODULE`.

use std::collections::BTreeMap;

use super::{
    cfg_test_strip, collect_workspace_production_files, evaluate_module_ratchet, RatchetOutcome,
};

const JSON_TRAVERSAL_NEEDLES: &[&str] = &[
    ".get(\"",
    ".as_str()",
    ".as_object()",
    ".as_array()",
    ".as_bool()",
    ".as_u64()",
    ".as_i64()",
    ".as_f64()",
    ".pointer(\"",
];

/// Exact zero-slack per-module ceilings for production ad-hoc
/// `serde_json::Value` traversal ops. Lower (or remove when `0`) whenever
/// modules migrate to typed serde structs; never raise. Unlisted modules
/// (including all of `crates/tap/src/**`) default to `0`.
const MAX_JSON_TRAVERSALS_PER_MODULE: &[(&str, usize)] = &[
    ("clud-bin/src/anthropic_usage.rs", 6),
    ("clud-bin/src/antigravity_cli.rs", 12),
    ("clud-bin/src/antigravity_cli/history.rs", 1),
    ("clud-bin/src/antigravity_cli/hooks.rs", 10),
    ("clud-bin/src/antigravity_cli/mcp.rs", 9),
    ("clud-bin/src/args.rs", 13),
    ("clud-bin/src/auth.rs", 9),
    ("clud-bin/src/backend.rs", 5),
    ("clud-bin/src/backend_bootstrap.rs", 3),
    ("clud-bin/src/bin/clud_bench_gate_replay.rs", 1),
    ("clud-bin/src/bin/clud_bench_proc_sampler.rs", 2),
    ("clud-bin/src/block_bad_cmd.rs", 71),
    ("clud-bin/src/block_bad_cmd_cd.rs", 9),
    ("clud-bin/src/block_bad_cmd_claude_worktrees.rs", 3),
    ("clud-bin/src/block_bad_cmd_cwd_changed.rs", 2),
    ("clud-bin/src/block_bad_cmd_dedup.rs", 3),
    ("clud-bin/src/block_bad_cmd_gate.rs", 4),
    ("clud-bin/src/block_bad_cmd_grind_caps.rs", 43),
    ("clud-bin/src/block_bad_cmd_grind_gate.rs", 13),
    ("clud-bin/src/block_bad_cmd_grind_gate_evidence.rs", 12),
    ("clud-bin/src/block_bad_cmd_grind_resume.rs", 9),
    ("clud-bin/src/block_bad_cmd_grind_resume_origin.rs", 34),
    ("clud-bin/src/block_bad_cmd_hook_notice.rs", 3),
    ("clud-bin/src/block_bad_cmd_imgview.rs", 1),
    ("clud-bin/src/block_bad_cmd_loop_stop.rs", 7),
    ("clud-bin/src/block_bad_cmd_mutation_chain.rs", 3),
    ("clud-bin/src/block_bad_cmd_persisted.rs", 1),
    ("clud-bin/src/block_bad_cmd_pr_checks.rs", 2),
    ("clud-bin/src/block_bad_cmd_repeat.rs", 10),
    ("clud-bin/src/block_bad_cmd_reread.rs", 3),
    ("clud-bin/src/block_bad_cmd_rm_override.rs", 5),
    ("clud-bin/src/block_bad_cmd_rm_redirect.rs", 11),
    ("clud-bin/src/block_bad_cmd_rollout.rs", 3),
    ("clud-bin/src/block_bad_cmd_self_kill.rs", 16),
    ("clud-bin/src/block_bad_cmd_stall_hint.rs", 21),
    ("clud-bin/src/block_bad_cmd_stomp.rs", 13),
    ("clud-bin/src/block_bad_cmd_strace_attach.rs", 2),
    ("clud-bin/src/block_bad_cmd_verify_python.rs", 6),
    ("clud-bin/src/block_bad_cmd_verify_ratio.rs", 3),
    ("clud-bin/src/block_bad_cmd_wait_loop.rs", 5),
    ("clud-bin/src/block_bad_cmd_wait_scan.rs", 7),
    ("clud-bin/src/board_cli.rs", 16),
    ("clud-bin/src/board_hooks.rs", 1),
    ("clud-bin/src/board_subagent.rs", 5),
    ("clud-bin/src/cache_heartbeat.rs", 2),
    ("clud-bin/src/ci_local.rs", 12),
    ("clud-bin/src/claude_js_fallback.rs", 1),
    ("clud-bin/src/claude_worktree_hook.rs", 7),
    ("clud-bin/src/cli_grammar.rs", 1),
    ("clud-bin/src/clud_hook_roots.rs", 3),
    ("clud-bin/src/clud_hooks.rs", 18),
    ("clud-bin/src/clud_hooks_compile.rs", 8),
    ("clud-bin/src/clud_hooks_run.rs", 5),
    ("clud-bin/src/clud_settings.rs", 86),
    ("clud-bin/src/clud_settings_document.rs", 8),
    ("clud-bin/src/codex_auth.rs", 2),
    ("clud-bin/src/codex_bridge.rs", 46),
    ("clud-bin/src/codex_bridge/cache_notices.rs", 1),
    ("clud-bin/src/codex_bridge/context_control.rs", 8),
    ("clud-bin/src/codex_bridge/proxy.rs", 12),
    ("clud-bin/src/codex_cmd_scan_install.rs", 31),
    ("clud-bin/src/codex_history.rs", 5),
    ("clud-bin/src/codex_hook_normalize.rs", 1),
    ("clud-bin/src/codex_pipeline.rs", 29),
    ("clud-bin/src/codex_runtime.rs", 26),
    ("clud-bin/src/codex_sse.rs", 32),
    ("clud-bin/src/codex_translate.rs", 13),
    ("clud-bin/src/codex_upstream.rs", 1),
    ("clud-bin/src/codex_upstream_credentials.rs", 7),
    ("clud-bin/src/command/builder.rs", 7),
    ("clud-bin/src/command/do_kind.rs", 2),
    ("clud-bin/src/command/do_prompt.rs", 7),
    ("clud-bin/src/command/mcp_config.rs", 2),
    ("clud-bin/src/command/types.rs", 5),
    ("clud-bin/src/completions_ingress.rs", 16),
    ("clud-bin/src/computer_use/catalog.rs", 19),
    ("clud-bin/src/computer_use/driver_client.rs", 3),
    ("clud-bin/src/computer_use/lazy_mcp.rs", 7),
    ("clud-bin/src/computer_use/mod.rs", 3),
    ("clud-bin/src/computer_use/provision.rs", 1),
    ("clud-bin/src/computer_use/serve.rs", 2),
    ("clud-bin/src/computer_use/session_env.rs", 1),
    ("clud-bin/src/config.rs", 1),
    ("clud-bin/src/crash_report.rs", 3),
    ("clud-bin/src/ctrl_c_track.rs", 1),
    ("clud-bin/src/daemon/api_session_http.rs", 2),
    ("clud-bin/src/daemon/api_turn_controller.rs", 4),
    ("clud-bin/src/daemon/board.rs", 1),
    ("clud-bin/src/daemon/board_agents.rs", 1),
    ("clud-bin/src/daemon/board_client.rs", 4),
    ("clud-bin/src/daemon/checkout_claims.rs", 2),
    ("clud-bin/src/daemon/commands.rs", 3),
    ("clud-bin/src/daemon/daemon_events.rs", 1),
    ("clud-bin/src/daemon/entry.rs", 17),
    ("clud-bin/src/daemon/gc_service.rs", 5),
    ("clud-bin/src/daemon/gc_service/act_containers.rs", 5),
    ("clud-bin/src/daemon/gc_service/repo_branch_exec.rs", 2),
    ("clud-bin/src/daemon/gc_service/repo_branch_probe.rs", 4),
    ("clud-bin/src/daemon/gc_service/repo_worktree_probe.rs", 1),
    ("clud-bin/src/daemon/gc_service/scan_queue.rs", 1),
    ("clud-bin/src/daemon/gc_service/shim_hints.rs", 2),
    ("clud-bin/src/daemon/gc_service/source_guard.rs", 5),
    (
        "clud-bin/src/daemon/gc_service/worktree_schedule_exec.rs",
        1,
    ),
    ("clud-bin/src/daemon/gc_service_purge.rs", 1),
    ("clud-bin/src/daemon/http.rs", 6),
    ("clud-bin/src/daemon/http_dashboard_state.rs", 2),
    ("clud-bin/src/daemon/inject_client.rs", 1),
    ("clud-bin/src/daemon/io_helpers.rs", 1),
    ("clud-bin/src/daemon/login_env.rs", 1),
    ("clud-bin/src/daemon/proc_sampler.rs", 3),
    ("clud-bin/src/daemon/server.rs", 1),
    ("clud-bin/src/daemon/top.rs", 1),
    ("clud-bin/src/daemon/wire_prost/mod.rs", 1),
    ("clud-bin/src/daemon/wire_prost/session.rs", 1),
    ("clud-bin/src/doctor.rs", 8),
    ("clud-bin/src/extern_root.rs", 1),
    ("clud-bin/src/failover.rs", 1),
    ("clud-bin/src/foreground_runtime.rs", 18),
    ("clud-bin/src/gate/mod.rs", 10),
    ("clud-bin/src/gate_replay.rs", 5),
    ("clud-bin/src/gc/branches.rs", 3),
    ("clud-bin/src/gc/registry.rs", 11),
    ("clud-bin/src/gc/session_state.rs", 1),
    ("clud-bin/src/gc/session_tmp.rs", 2),
    ("clud-bin/src/gc/session_tmp_live.rs", 4),
    ("clud-bin/src/gc/worktree_size_cache.rs", 1),
    ("clud-bin/src/gemini_client_ingress.rs", 89),
    ("clud-bin/src/gemini_ingress.rs", 81),
    ("clud-bin/src/gh_broker/classify.rs", 1),
    ("clud-bin/src/gh_broker/collection.rs", 2),
    ("clud-bin/src/gh_broker/service.rs", 3),
    ("clud-bin/src/gh_broker/store.rs", 6),
    ("clud-bin/src/gh_broker/upstream.rs", 3),
    ("clud-bin/src/grind_facts.rs", 13),
    ("clud-bin/src/grind_reconcile.rs", 56),
    ("clud-bin/src/harness_picker.rs", 1),
    ("clud-bin/src/hook_health/codex_trust.rs", 4),
    ("clud-bin/src/hook_health/inspect.rs", 13),
    ("clud-bin/src/hook_health/repairs.rs", 2),
    ("clud-bin/src/hook_health/warnings.rs", 5),
    ("clud-bin/src/hook_payload_guard.rs", 1),
    ("clud-bin/src/hook_trust.rs", 8),
    ("clud-bin/src/http_client.rs", 2),
    ("clud-bin/src/images_ingress.rs", 6),
    ("clud-bin/src/ingress_cache.rs", 5),
    ("clud-bin/src/install/configure.rs", 10),
    ("clud-bin/src/job_orphan_reaper.rs", 7),
    ("clud-bin/src/kimi_auth.rs", 11),
    ("clud-bin/src/large_file_guard.rs", 1),
    ("clud-bin/src/launch_context.rs", 1),
    ("clud-bin/src/loop_check.rs", 1),
    ("clud-bin/src/loop_console.rs", 1),
    ("clud-bin/src/loop_plan_mode.rs", 14),
    ("clud-bin/src/loop_spec.rs", 32),
    ("clud-bin/src/macho_compat.rs", 1),
    ("clud-bin/src/main.rs", 11),
    ("clud-bin/src/mcp_serve.rs", 1),
    ("clud-bin/src/meta_auth.rs", 3),
    ("clud-bin/src/metered_policy.rs", 7),
    ("clud-bin/src/openai_ingress.rs", 124),
    ("clud-bin/src/opencode_harness.rs", 7),
    ("clud-bin/src/openrouter_free.rs", 11),
    ("clud-bin/src/optional_context.rs", 1),
    ("clud-bin/src/orphan_reaper.rs", 2),
    ("clud-bin/src/payload_query.rs", 1),
    ("clud-bin/src/payload_rules.rs", 4),
    ("clud-bin/src/platform/linux/reaper_facts.rs", 2),
    ("clud-bin/src/platform/mod.rs", 2),
    ("clud-bin/src/platform/unix/self_install_activation.rs", 1),
    ("clud-bin/src/platform/unix/session_tmp_live.rs", 1),
    ("clud-bin/src/platform/windows/codex_auth.rs", 1),
    ("clud-bin/src/platform/windows/console_title.rs", 2),
    ("clud-bin/src/platform/windows/credential_file.rs", 1),
    (
        "clud-bin/src/platform/windows/dnd/console_drop_target.rs",
        2,
    ),
    ("clud-bin/src/platform/windows/job_orphan_reaper.rs", 2),
    ("clud-bin/src/pr_checks.rs", 3),
    ("clud-bin/src/process_scan.rs", 1),
    ("clud-bin/src/prompt_output.rs", 34),
    ("clud-bin/src/prompt_patch.rs", 10),
    ("clud-bin/src/provider_auth.rs", 6),
    ("clud-bin/src/provider_catalog.rs", 9),
    ("clud-bin/src/reap_log.rs", 2),
    ("clud-bin/src/remote_connect/bridge.rs", 4),
    ("clud-bin/src/remote_connect/connect.rs", 5),
    ("clud-bin/src/remote_connect/desktop.rs", 22),
    ("clud-bin/src/remote_connect/dns.rs", 1),
    ("clud-bin/src/remote_connect/e2e.rs", 2),
    ("clud-bin/src/remote_connect/http_stream.rs", 2),
    ("clud-bin/src/remote_connect/mod.rs", 33),
    ("clud-bin/src/remote_connect/open_url.rs", 1),
    ("clud-bin/src/remote_connect/proxy.rs", 2),
    ("clud-bin/src/remote_connect/resume.rs", 1),
    ("clud-bin/src/remote_connect/terminal.rs", 4),
    ("clud-bin/src/remote_connect/transport.rs", 9),
    ("clud-bin/src/repo_clud_config.rs", 40),
    ("clud-bin/src/responses_compact.rs", 1),
    ("clud-bin/src/responses_ingress.rs", 111),
    ("clud-bin/src/resurrect.rs", 16),
    ("clud-bin/src/rm_guard.rs", 4),
    ("clud-bin/src/rm_tool.rs", 1),
    ("clud-bin/src/rm_tool_ledger.rs", 2),
    ("clud-bin/src/rm_tool_own_trash.rs", 2),
    ("clud-bin/src/route_health.rs", 1),
    ("clud-bin/src/route_plan.rs", 3),
    ("clud-bin/src/runner_loop_verification.rs", 8),
    ("clud-bin/src/scanner_hook_migration.rs", 11),
    ("clud-bin/src/secret_prompt.rs", 1),
    ("clud-bin/src/secret_prompt/doctor_prompt.rs", 1),
    ("clud-bin/src/secret_prompt/lokr.rs", 3),
    ("clud-bin/src/secret_prompt/session.rs", 3),
    ("clud-bin/src/secret_prompt/sink.rs", 1),
    ("clud-bin/src/secret_prompt/sudo.rs", 1),
    ("clud-bin/src/secret_prompt/sudo_grant.rs", 5),
    ("clud-bin/src/secret_redaction/detect.rs", 2),
    ("clud-bin/src/secret_redaction/session.rs", 8),
    ("clud-bin/src/secret_redaction/stream.rs", 9),
    ("clud-bin/src/self_install/catalog.rs", 10),
    ("clud-bin/src/self_install/entry.rs", 2),
    ("clud-bin/src/self_install/setup.rs", 1),
    ("clud-bin/src/self_install/summary.rs", 4),
    ("clud-bin/src/self_install/transaction.rs", 1),
    ("clud-bin/src/serve_gateway.rs", 1),
    ("clud-bin/src/server_settings/mod.rs", 2),
    ("clud-bin/src/server_settings/sections.rs", 6),
    ("clud-bin/src/session_history/hook.rs", 1),
    ("clud-bin/src/session_history/launch.rs", 3),
    ("clud-bin/src/session_history/recover.rs", 2),
    ("clud-bin/src/session_history/transcript.rs", 8),
    ("clud-bin/src/session_index.rs", 1),
    ("clud-bin/src/settings_change.rs", 9),
    ("clud-bin/src/settings_tui.rs", 7),
    ("clud-bin/src/setup_command.rs", 5),
    ("clud-bin/src/setup_command/hermes.rs", 5),
    ("clud-bin/src/shell/cmd_gate.rs", 2),
    ("clud-bin/src/shell/completion_guard.rs", 1),
    ("clud-bin/src/shell/nounset.rs", 1),
    ("clud-bin/src/shell_ast/bash.rs", 2),
    ("clud-bin/src/shell_ast/cmd.rs", 1),
    ("clud-bin/src/shell_ast/powershell.rs", 1),
    ("clud-bin/src/shell_ast/words.rs", 3),
    ("clud-bin/src/shim_install.rs", 1),
    ("clud-bin/src/shim_main/admin_merge.rs", 1),
    ("clud-bin/src/shim_main/info.rs", 4),
    ("clud-bin/src/shim_resolve.rs", 1),
    ("clud-bin/src/shim_session.rs", 1),
    ("clud-bin/src/skills.rs", 1),
    ("clud-bin/src/soldr_activate.rs", 3),
    ("clud-bin/src/soul/mod.rs", 7),
    ("clud-bin/src/stop_repeat.rs", 8),
    ("clud-bin/src/stream_json.rs", 26),
    ("clud-bin/src/symbols.rs", 9),
    ("clud-bin/src/target_triple.rs", 3),
    ("clud-bin/src/test_runtime/store.rs", 1),
    ("clud-bin/src/toast/launch.rs", 1),
    ("clud-bin/src/toast/statusline.rs", 12),
    ("clud-bin/src/toast/tier.rs", 1),
    ("clud-bin/src/toast/usage_ledger.rs", 5),
    ("clud-bin/src/tool_cli.rs", 2),
    ("clud-bin/src/tool_info.rs", 2),
    ("clud-bin/src/tool_log.rs", 4),
    ("clud-bin/src/tool_query.rs", 29),
    ("clud-bin/src/tool_run.rs", 6),
    ("clud-bin/src/voice/config.rs", 1),
    ("clud-bin/src/voice/transcriber.rs", 2),
    ("clud-bin/src/workflow/cache.rs", 2),
    ("clud-bin/src/workflow/engine.rs", 3),
    ("clud-bin/src/workflow/runner.rs", 5),
    ("clud-bin/src/workspace_trust.rs", 3),
    ("clud-bin/src/worktree_consent.rs", 8),
    ("clud-bin/src/worktrees.rs", 2),
    ("clud-bin/src/worktrees_duration.rs", 1),
    ("clud-bin/src/xai_auth.rs", 1),
    ("clud-bin/src/yes_no.rs", 1),
];

/// Count production ad-hoc `serde_json::Value` traversal ops in `body`,
/// ignoring `#[cfg(test)]` items (item-aware) and line comments.
pub(super) fn count_json_traversal_ops(body: &str) -> usize {
    let prod = cfg_test_strip::strip_cfg_test_items(body);
    let mut total = 0usize;
    for line in prod.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") {
            continue;
        }
        for needle in JSON_TRAVERSAL_NEEDLES {
            total += line.matches(needle).count();
        }
    }
    total
}

#[test]
fn serde_json_value_traversals_never_grow_and_ceilings_never_go_stale() {
    let Some(files) = collect_workspace_production_files() else {
        return;
    };
    assert!(
        files.len() >= 100,
        "walker found only {} production files; it is not reaching the workspace",
        files.len()
    );

    let ceilings: BTreeMap<&str, usize> = MAX_JSON_TRAVERSALS_PER_MODULE.iter().copied().collect();
    let mut actual_per_module = BTreeMap::new();
    for (module, path) in &files {
        let Ok(body) = std::fs::read_to_string(path) else {
            continue;
        };
        let actual = count_json_traversal_ops(&body);
        actual_per_module.insert(module.clone(), actual);
    }

    let tap_total: usize = actual_per_module
        .iter()
        .filter(|(module, _)| module.starts_with("tap/"))
        .map(|(_, &count)| count)
        .sum();
    assert_eq!(
        tap_total, 0,
        "crates/tap/src must remain at 0 ad-hoc serde_json::Value traversals"
    );

    let outcome = evaluate_module_ratchet(
        &actual_per_module,
        &ceilings,
        "ad-hoc `serde_json::Value` traversal ops",
        "MAX_JSON_TRAVERSALS_PER_MODULE",
    );
    assert!(
        outcome.exceeded.is_empty(),
        "ad-hoc `serde_json::Value` traversal shrink-only ratchet exceeded (#3553):\n{}\n\n\
         Deserialize into typed serde structs instead of adding ad-hoc `serde_json::Value` traversals.",
        outcome.exceeded.join("\n")
    );
    assert!(
        outcome.stale.is_empty(),
        "ad-hoc `serde_json::Value` traversal bidirectional ratchet has stale ceilings (#3553):\n{}\n\n\
         Lower `MAX_JSON_TRAVERSALS_PER_MODULE` in \
         `crates/clud-bin/tests/integration/guards/serde_json_value_ratchet.rs` \
         to the actual count (or remove `0` entries) so slack cannot accumulate.",
        outcome.stale.join("\n")
    );
}

#[test]
fn json_counter_ignores_comments_and_early_cfg_test_items() {
    let snippet = r#"
        #[cfg(test)]
        fn helper(v: &serde_json::Value) -> Option<&str> {
            v.get("ignored").and_then(|x| x.as_str())
        }

        // v.pointer("/commented").and_then(|x| x.as_u64())
        fn prod(v: &serde_json::Value) -> Option<&str> {
            v.get("model").and_then(|x| x.as_str())
        }

        #[cfg(test)]
        mod tests {
            fn t(v: &serde_json::Value) {
                let _ = v.as_object();
            }
        }
    "#;
    assert_eq!(count_json_traversal_ops(snippet), 2);
}

#[test]
fn json_ratchet_fails_on_both_exceeded_and_stale_ceilings() {
    let ceilings: BTreeMap<&str, usize> = [
        ("clud-bin/src/openai_ingress.rs", 10),
        ("clud-bin/src/removed.rs", 3),
    ]
    .into_iter()
    .collect();

    let exact: BTreeMap<String, usize> = [
        ("clud-bin/src/openai_ingress.rs".into(), 10),
        ("clud-bin/src/removed.rs".into(), 3),
        ("tap/src/lib.rs".into(), 0),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        evaluate_module_ratchet(&exact, &ceilings, "ops", "TABLE"),
        RatchetOutcome::default()
    );

    let grown: BTreeMap<String, usize> = [
        ("clud-bin/src/openai_ingress.rs".into(), 11),
        ("clud-bin/src/removed.rs".into(), 3),
        ("clud-bin/src/brand_new.rs".into(), 2),
    ]
    .into_iter()
    .collect();
    let grown_outcome = evaluate_module_ratchet(&grown, &ceilings, "ops", "TABLE");
    assert_eq!(grown_outcome.exceeded.len(), 2);
    assert!(grown_outcome.stale.is_empty());

    let shrunk: BTreeMap<String, usize> = [("clud-bin/src/openai_ingress.rs".into(), 7)]
        .into_iter()
        .collect();
    let shrunk_outcome = evaluate_module_ratchet(&shrunk, &ceilings, "ops", "TABLE");
    assert!(shrunk_outcome.exceeded.is_empty());
    assert_eq!(shrunk_outcome.stale.len(), 2);
}
