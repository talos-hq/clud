//! Bidirectional shrink-only ratchet for production `Result<_, String>` across
//! workspace crates (#3553, modeled on `soldr#5136` / `soldr#5549`).
//!
//! `crates/tap/src/**` and any unlisted module default to ceiling `0`.
//! Remaining modules carry exact zero-slack per-module ceilings: the guard
//! fails both when a module exceeds its ceiling (`actual > max`) AND when a
//! module drops below its ceiling without lowering `MAX_RESULT_STRING_PER_MODULE`.

use std::collections::BTreeMap;

use super::{
    cfg_test_strip, collect_workspace_production_files, evaluate_module_ratchet, RatchetOutcome,
};

/// Exact zero-slack per-module ceilings for production `Result<_, String>`
/// occurrences. Lower (or delete when `0`) whenever sites are migrated to typed
/// errors; never raise. Unlisted modules (including all of `crates/tap/src/**`)
/// have an implicit ceiling of `0`.
const MAX_RESULT_STRING_PER_MODULE: &[(&str, usize)] = &[
    ("clud-bin/src/antigravity_cli.rs", 6),
    ("clud-bin/src/antigravity_cli/history.rs", 5),
    ("clud-bin/src/antigravity_cli/installation.rs", 3),
    ("clud-bin/src/antigravity_cli/mcp.rs", 4),
    ("clud-bin/src/args.rs", 4),
    ("clud-bin/src/backend.rs", 1),
    ("clud-bin/src/backend_bootstrap.rs", 30),
    ("clud-bin/src/block_bad_cmd.rs", 7),
    ("clud-bin/src/block_bad_cmd_grind_caps.rs", 1),
    ("clud-bin/src/block_bad_cmd_grind_gate.rs", 6),
    ("clud-bin/src/block_bad_cmd_grind_gate_evidence.rs", 10),
    ("clud-bin/src/block_bad_cmd_rm_identity.rs", 1),
    ("clud-bin/src/ci_local.rs", 3),
    ("clud-bin/src/claude_js_fallback.rs", 17),
    ("clud-bin/src/claude_temp_home_install.rs", 2),
    ("clud-bin/src/claude_worktree_hook.rs", 6),
    ("clud-bin/src/clud_hooks.rs", 4),
    ("clud-bin/src/clud_hooks_compile.rs", 1),
    ("clud-bin/src/clud_hooks_run.rs", 1),
    ("clud-bin/src/codex_auth.rs", 18),
    ("clud-bin/src/codex_bridge/proxy.rs", 1),
    ("clud-bin/src/codex_runtime.rs", 11),
    ("clud-bin/src/command/builder.rs", 6),
    ("clud-bin/src/command/do_input.rs", 2),
    ("clud-bin/src/command/do_issue.rs", 3),
    ("clud-bin/src/command/do_kind.rs", 3),
    ("clud-bin/src/command/do_prompt.rs", 9),
    ("clud-bin/src/command/goal_compact.rs", 2),
    ("clud-bin/src/computer_use/catalog.rs", 7),
    ("clud-bin/src/computer_use/driver_client.rs", 2),
    ("clud-bin/src/computer_use/launch.rs", 1),
    ("clud-bin/src/computer_use/lazy_mcp.rs", 10),
    ("clud-bin/src/computer_use/provision.rs", 17),
    ("clud-bin/src/computer_use/serve.rs", 4),
    ("clud-bin/src/config.rs", 10),
    ("clud-bin/src/daemon/api_http_client.rs", 3),
    ("clud-bin/src/daemon/api_session_http.rs", 3),
    ("clud-bin/src/daemon/api_session_inject.rs", 3),
    ("clud-bin/src/daemon/entry.rs", 1),
    ("clud-bin/src/daemon/gc_service.rs", 3),
    ("clud-bin/src/daemon/gc_service/filesystem.rs", 8),
    ("clud-bin/src/daemon/gc_service/legacy_worktree_root.rs", 2),
    ("clud-bin/src/daemon/gc_service/repo_branch_exec.rs", 7),
    ("clud-bin/src/daemon/gc_service/repo_branch_probe.rs", 2),
    ("clud-bin/src/daemon/gc_service/repo_worktree_reclaim.rs", 2),
    (
        "clud-bin/src/daemon/gc_service/repo_worktree_reclaim_exec.rs",
        4,
    ),
    ("clud-bin/src/daemon/gc_service_disk_watchdog.rs", 2),
    ("clud-bin/src/daemon/headless_adapter.rs", 2),
    ("clud-bin/src/daemon/http_dashboard_state.rs", 2),
    ("clud-bin/src/daemon/inject_client.rs", 1),
    ("clud-bin/src/daemon/session_new_client.rs", 2),
    ("clud-bin/src/daemon/sessions.rs", 2),
    ("clud-bin/src/daemon/souls_http.rs", 2),
    ("clud-bin/src/daemon/top.rs", 1),
    ("clud-bin/src/daemon/worker.rs", 1),
    ("clud-bin/src/deletion_rules.rs", 4),
    ("clud-bin/src/dsh_harness.rs", 7),
    ("clud-bin/src/foreground_runtime.rs", 2),
    ("clud-bin/src/gc/cli.rs", 1),
    ("clud-bin/src/gc/target_prune.rs", 4),
    ("clud-bin/src/gc/target_sweep.rs", 5),
    ("clud-bin/src/gc/uv_cache.rs", 2),
    ("clud-bin/src/gc/worktree_registrations.rs", 1),
    ("clud-bin/src/gh_broker/ledger.rs", 5),
    ("clud-bin/src/gh_broker/service.rs", 3),
    ("clud-bin/src/gh_broker/store.rs", 17),
    ("clud-bin/src/gh_broker/upstream.rs", 5),
    ("clud-bin/src/grind.rs", 2),
    ("clud-bin/src/grind_facts.rs", 8),
    ("clud-bin/src/grind_reconcile.rs", 17),
    ("clud-bin/src/hook_health/prompts.rs", 1),
    ("clud-bin/src/hook_trust.rs", 3),
    ("clud-bin/src/http_client.rs", 1),
    ("clud-bin/src/install/command.rs", 1),
    ("clud-bin/src/install/configure.rs", 2),
    ("clud-bin/src/install/migration.rs", 2),
    ("clud-bin/src/kimi_auth.rs", 3),
    ("clud-bin/src/kitty_term.rs", 5),
    ("clud-bin/src/loop_interval.rs", 1),
    ("clud-bin/src/loop_spec.rs", 5),
    ("clud-bin/src/mcp_serve.rs", 3),
    ("clud-bin/src/meta_auth.rs", 3),
    ("clud-bin/src/opencode_harness.rs", 4),
    ("clud-bin/src/openrouter_catalog.rs", 4),
    ("clud-bin/src/openrouter_routing.rs", 2),
    ("clud-bin/src/optimize.rs", 8),
    ("clud-bin/src/optional_context.rs", 3),
    ("clud-bin/src/payload_query.rs", 4),
    ("clud-bin/src/payload_rules.rs", 10),
    ("clud-bin/src/platform/linux/config.rs", 1),
    ("clud-bin/src/platform/linux/rm_guard.rs", 1),
    ("clud-bin/src/platform/linux/rm_tool.rs", 1),
    ("clud-bin/src/platform/linux/voice/linux_capture.rs", 6),
    ("clud-bin/src/platform/linux/voice/mod.rs", 2),
    ("clud-bin/src/platform/macos/config.rs", 1),
    ("clud-bin/src/platform/macos/rm_guard.rs", 1),
    ("clud-bin/src/platform/macos/rm_tool.rs", 1),
    ("clud-bin/src/platform/unix/app_dialog.rs", 2),
    ("clud-bin/src/platform/unix/codex_auth.rs", 1),
    ("clud-bin/src/platform/unix/managed_codex.rs", 6),
    ("clud-bin/src/platform/unix/optimize.rs", 1),
    ("clud-bin/src/platform/unix/rm_guard.rs", 1),
    ("clud-bin/src/platform/unix/rm_tool.rs", 1),
    ("clud-bin/src/platform/unix/safe_mktemp.rs", 1),
    ("clud-bin/src/platform/unix/self_install.rs", 4),
    ("clud-bin/src/platform/unix/self_install_activation.rs", 16),
    ("clud-bin/src/platform/windows/app_dialog.rs", 2),
    ("clud-bin/src/platform/windows/codex_auth.rs", 1),
    ("clud-bin/src/platform/windows/config.rs", 1),
    ("clud-bin/src/platform/windows/managed_codex.rs", 1),
    ("clud-bin/src/platform/windows/optimize.rs", 1),
    ("clud-bin/src/platform/windows/rm_guard.rs", 2),
    ("clud-bin/src/platform/windows/rm_tool.rs", 2),
    ("clud-bin/src/platform/windows/self_install.rs", 3),
    (
        "clud-bin/src/platform/windows/self_install_activation.rs",
        8,
    ),
    ("clud-bin/src/platform/windows/voice.rs", 5),
    ("clud-bin/src/pr_checks.rs", 1),
    ("clud-bin/src/provider_catalog.rs", 2),
    ("clud-bin/src/remote_connect/bridge.rs", 6),
    ("clud-bin/src/remote_connect/connect.rs", 13),
    ("clud-bin/src/remote_connect/desktop.rs", 4),
    ("clud-bin/src/remote_connect/e2e.rs", 5),
    ("clud-bin/src/remote_connect/mod.rs", 25),
    ("clud-bin/src/remote_connect/proxy.rs", 9),
    ("clud-bin/src/remote_connect/startup_alias.rs", 1),
    ("clud-bin/src/remote_connect/terminal.rs", 6),
    ("clud-bin/src/remote_connect/transport.rs", 10),
    ("clud-bin/src/repo_clud_config.rs", 13),
    ("clud-bin/src/rm_guard.rs", 7),
    ("clud-bin/src/rm_tool.rs", 15),
    ("clud-bin/src/rm_tool_clone.rs", 2),
    ("clud-bin/src/rm_tool_extra_roots.rs", 2),
    ("clud-bin/src/rm_tool_home_files.rs", 1),
    ("clud-bin/src/rm_tool_ledger.rs", 5),
    ("clud-bin/src/rm_tool_session_grants.rs", 1),
    ("clud-bin/src/runner_execution.rs", 1),
    ("clud-bin/src/runner_loop_verification.rs", 6),
    ("clud-bin/src/safe_mktemp.rs", 2),
    ("clud-bin/src/secret_prompt.rs", 1),
    ("clud-bin/src/secret_prompt/sudo.rs", 1),
    ("clud-bin/src/secret_prompt/sudo_grant.rs", 1),
    ("clud-bin/src/secret_prompt/sudo_windows.rs", 1),
    ("clud-bin/src/self_install/activation.rs", 3),
    ("clud-bin/src/self_install/app_bundle.rs", 2),
    ("clud-bin/src/self_install/catalog.rs", 14),
    ("clud-bin/src/self_install/entry.rs", 15),
    ("clud-bin/src/self_install/setup.rs", 2),
    ("clud-bin/src/self_install/transaction.rs", 22),
    ("clud-bin/src/serve_client_token.rs", 7),
    ("clud-bin/src/serve_gateway.rs", 3),
    ("clud-bin/src/server_settings/json.rs", 2),
    ("clud-bin/src/server_settings/mod.rs", 7),
    ("clud-bin/src/server_settings/sections.rs", 6),
    ("clud-bin/src/server_settings/store.rs", 3),
    ("clud-bin/src/session_history/launch.rs", 3),
    ("clud-bin/src/session_history/mod.rs", 1),
    ("clud-bin/src/session_history/recover.rs", 2),
    ("clud-bin/src/setup_command.rs", 1),
    ("clud-bin/src/setup_command/hermes.rs", 2),
    ("clud-bin/src/shell/git_bash_resolver.rs", 1),
    ("clud-bin/src/shim_main.rs", 2),
    ("clud-bin/src/shim_main/admin_merge.rs", 7),
    ("clud-bin/src/soldr_activate.rs", 6),
    ("clud-bin/src/soul/cache.rs", 16),
    ("clud-bin/src/soul/config.rs", 7),
    ("clud-bin/src/soul/mod.rs", 5),
    ("clud-bin/src/soul/remote_org.rs", 1),
    ("clud-bin/src/sqlite_open.rs", 3),
    ("clud-bin/src/subprocess.rs", 9),
    ("clud-bin/src/symbols.rs", 1),
    ("clud-bin/src/temp_home_logs.rs", 1),
    ("clud-bin/src/video.rs", 9),
    ("clud-bin/src/voice/model.rs", 1),
    ("clud-bin/src/voice/recording.rs", 3),
    ("clud-bin/src/voice/transcriber.rs", 5),
    ("clud-bin/src/voice/worker.rs", 2),
    ("clud-bin/src/webterm.rs", 2),
    ("clud-bin/src/workflow/cli.rs", 4),
    ("clud-bin/src/workflow/engine.rs", 7),
    ("clud-bin/src/workflow/runner.rs", 3),
    ("clud-bin/src/workspace_trust.rs", 3),
    ("clud-bin/src/worktrees.rs", 14),
    ("clud-bin/src/worktrees_duration.rs", 1),
    ("clud-bin/src/xai_auth.rs", 13),
];

fn strip_line_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    for line in source.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("//") {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

fn is_ident_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Count production `Result<..., String>` type occurrences in `body`, ignoring
/// `#[cfg(test)]` items (item-aware) and line comments.
pub(super) fn count_result_string_occurrences(body: &str) -> usize {
    let prod = strip_line_comments(&cfg_test_strip::strip_cfg_test_items(body));
    let bytes = prod.as_bytes();
    let needle = b"Result<";
    let mut count = 0usize;
    let mut i = 0usize;

    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle && (i == 0 || !is_ident_char(bytes[i - 1])) {
            let start = i + needle.len();
            let mut angle_depth = 1usize;
            let mut paren_depth = 0usize;
            let mut bracket_depth = 0usize;
            let mut first_top_comma: Option<usize> = None;
            let mut second_top_comma: Option<usize> = None;
            let mut j = start;
            while j < bytes.len() && angle_depth > 0 {
                match bytes[j] {
                    b'<' => angle_depth += 1,
                    b'>' => {
                        angle_depth -= 1;
                        if angle_depth == 0 {
                            break;
                        }
                    }
                    b'(' => paren_depth += 1,
                    b')' => paren_depth = paren_depth.saturating_sub(1),
                    b'[' => bracket_depth += 1,
                    b']' => bracket_depth = bracket_depth.saturating_sub(1),
                    b',' if angle_depth == 1 && paren_depth == 0 && bracket_depth == 0 => {
                        if first_top_comma.is_none() {
                            first_top_comma = Some(j);
                        } else if second_top_comma.is_none() {
                            second_top_comma = Some(j);
                        }
                    }
                    b';' | b'{' | b'}' if angle_depth == 1 => break,
                    _ => {}
                }
                j += 1;
            }
            if angle_depth == 0 {
                if let Some(comma) = first_top_comma {
                    let end = second_top_comma.unwrap_or(j);
                    let err_ty = prod[comma + 1..end].trim();
                    if err_ty == "String" || err_ty == "std::string::String" {
                        count += 1;
                    }
                }
            }
            i += needle.len();
        } else {
            i += 1;
        }
    }
    count
}

#[test]
fn result_string_count_never_grows_and_ceilings_never_go_stale() {
    let Some(files) = collect_workspace_production_files() else {
        return;
    };
    assert!(
        files.len() >= 100,
        "walker found only {} production files; it is not reaching the workspace",
        files.len()
    );

    let ceilings: BTreeMap<&str, usize> = MAX_RESULT_STRING_PER_MODULE.iter().copied().collect();
    let mut actual_per_module = BTreeMap::new();
    for (module, path) in &files {
        let Ok(body) = std::fs::read_to_string(path) else {
            continue;
        };
        let actual = count_result_string_occurrences(&body);
        actual_per_module.insert(module.clone(), actual);
    }

    let tap_total: usize = actual_per_module
        .iter()
        .filter(|(module, _)| module.starts_with("tap/"))
        .map(|(_, &count)| count)
        .sum();
    assert_eq!(
        tap_total, 0,
        "crates/tap/src must remain at 0 Result<_, String>"
    );

    let outcome = evaluate_module_ratchet(
        &actual_per_module,
        &ceilings,
        "`Result<_, String>` sites",
        "MAX_RESULT_STRING_PER_MODULE",
    );
    assert!(
        outcome.exceeded.is_empty(),
        "`Result<_, String>` shrink-only ratchet exceeded (#3553):\n{}\n\n\
         Introduce or reuse a typed error enum instead of adding `Result<_, String>`.",
        outcome.exceeded.join("\n")
    );
    assert!(
        outcome.stale.is_empty(),
        "`Result<_, String>` bidirectional ratchet has stale ceilings (#3553):\n{}\n\n\
         Lower `MAX_RESULT_STRING_PER_MODULE` in \
         `crates/clud-bin/tests/integration/guards/result_string_ratchet.rs` \
         to the actual count (or remove `0` entries) so slack cannot accumulate.",
        outcome.stale.join("\n")
    );
}

#[test]
fn counter_ignores_comments_and_early_cfg_test_items() {
    let snippet = r#"
        #[cfg(test)]
        fn helper() -> Result<(), String> {
            Err("ignored helper".into())
        }

        // fn commented() -> Result<(), String>
        fn prod_one() -> Result<Vec<(u32, String)>, String> {
            Ok(Vec::new())
        }

        fn prod_multiline() -> Result<
            Option<usize>,
            std::string::String,
        > {
            Ok(None)
        }

        fn prod_typed() -> Result<(), std::io::Error> {
            Ok(())
        }

        #[cfg(test)]
        mod tests {
            fn t() -> Result<(), String> {
                Ok(())
            }
        }
    "#;
    assert_eq!(count_result_string_occurrences(snippet), 2);
}

#[test]
fn ratchet_fails_on_both_exceeded_and_stale_ceilings() {
    let ceilings: BTreeMap<&str, usize> = [
        ("clud-bin/src/a.rs", 2),
        ("clud-bin/src/b.rs", 5),
        ("clud-bin/src/deleted.rs", 1),
    ]
    .into_iter()
    .collect();

    let exact: BTreeMap<String, usize> = [
        ("clud-bin/src/a.rs".into(), 2),
        ("clud-bin/src/b.rs".into(), 5),
        ("clud-bin/src/deleted.rs".into(), 1),
        ("tap/src/lib.rs".into(), 0),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        evaluate_module_ratchet(&exact, &ceilings, "sites", "TABLE"),
        RatchetOutcome::default()
    );

    let grown: BTreeMap<String, usize> = [
        ("clud-bin/src/a.rs".into(), 3),
        ("clud-bin/src/b.rs".into(), 5),
        ("clud-bin/src/deleted.rs".into(), 1),
        ("clud-bin/src/new_module.rs".into(), 1),
    ]
    .into_iter()
    .collect();
    let grown_outcome = evaluate_module_ratchet(&grown, &ceilings, "sites", "TABLE");
    assert_eq!(grown_outcome.exceeded.len(), 2);
    assert!(grown_outcome.stale.is_empty());

    let shrunk: BTreeMap<String, usize> = [
        ("clud-bin/src/a.rs".into(), 2),
        ("clud-bin/src/b.rs".into(), 3),
    ]
    .into_iter()
    .collect();
    let shrunk_outcome = evaluate_module_ratchet(&shrunk, &ceilings, "sites", "TABLE");
    assert!(shrunk_outcome.exceeded.is_empty());
    assert_eq!(shrunk_outcome.stale.len(), 2);
}
