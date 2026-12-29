mod activity;
mod api_http_client;
mod api_http_types;
mod api_session_http;
pub mod api_session_inject;
pub mod api_session_lifecycle;
#[cfg(test)]
mod api_session_origin_tests;
pub mod api_sessions;
pub mod api_turn_controller;
mod attach;
mod attach_input;
mod board;
mod board_agents;
mod board_client;
mod board_location;
mod checkout_claims;
mod client;
mod client_compat;
mod client_leases;
mod commands;
mod cpu_alert_publish;
mod daemon_events;
mod entry;
mod fd_watch;
mod foreground_handoff;
mod gc_service;
mod handover_registry;
mod headless_adapter;
mod http;
#[cfg(test)]
pub(crate) use http::spawn_test_gh_read_server;
pub mod inject_client;
pub(crate) mod io_helpers;
mod login_env;
mod paths;
mod proc_sampler;
mod process_utils;
mod registry_holder;
mod rp_broker;
mod runtime_config;
mod server;
mod session_admission;
mod session_flags;
pub mod session_new_client;
mod session_state_sweep;
mod session_tmp_sweep;
mod sessions;
mod souls_http;
mod startup_phases;
mod target_sweep;
mod top;
mod trash_cap;
mod types;
pub mod uv_cache_sweep;
mod watch_service;
mod wire_prost;
mod worker;
mod worker_registry;
mod worker_shared;
mod worker_wire_io;

pub(crate) use api_http_client::ApiClient;
pub(crate) use board::MAX_LEASE_TTL_MS as BOARD_MAX_LEASE_TTL_MS;
pub use board_agents::{AgentCardView as BoardAgentView, RepoOccupancy as BoardRepoOccupancy};
pub(crate) use board_client::{
    emit_conflict_notice as emit_board_conflict_notice, get_board_agents_for_worktree,
    post_board_agent, resolve_state_dir as resolve_board_state_dir,
    touch_foreground_board_lease_throttled,
};
pub use board_client::{
    start_foreground_board_presence, start_foreground_board_presence_for, ForegroundBoardPresence,
};
pub(crate) use board_location::resolve_cwd as resolve_board_location_for_cwd;
pub(crate) use checkout_claims::claimed_by_other;
pub use checkout_claims::{
    foreground_session_id, run_claim_command, start_foreground_presence, ForegroundCheckoutPresence,
};
pub(crate) use client::live_daemon_version;
pub use client::try_register_gc_watch;
pub use client::{
    acquire_foreground_client_lease, compare_versions_pair, daemon_client_metrics, ensure_daemon,
    gc_client_gc_terminal_sessions, gc_client_get_terminal_session, gc_client_insert,
    gc_client_insert_created, gc_client_list, gc_client_list_repo_visits,
    gc_client_list_terminal_sessions, gc_client_purge, gc_client_query_created,
    gc_client_reconcile, gc_client_record_repo_visit, gc_client_update_terminal_conversation,
    gc_client_update_terminal_hint, gc_client_update_terminal_hints_batch,
    gc_client_upsert_terminal_session, is_incompatible_daemon_error,
    print_incompatible_daemon_error, probe_live_daemon_binary, try_handoff_kill_to_daemon,
    try_request_orphan_reap, ForegroundClientLease, GcPurgeOutcome, LiveDaemonBinary,
    LEDGER_QUERY_TIMEOUT, RESURRECT_HOOK_IPC_TIMEOUT, RESURRECT_IPC_TIMEOUT,
};
pub(crate) use client_compat::compare_versions as compare_daemon_versions;
pub use entry::{
    experimental_enabled, handle_special_command, is_special_command, run_centralized_session,
};
pub use foreground_handoff::{handoff_foreground, FOREGROUND_HANDOFF_ENV};
/// Issue #1606: `--clean-worktrees` shares the daemon's repo-worktree
/// verdict, probe and reclaim executor through this one bridge.
pub(crate) use gc_service::repo_worktree_cli;
pub(crate) use gc_service::worktree_activity::record_worktree_session;
pub(crate) use gc_service::{repo_branch, repo_branch_exec, repo_branch_probe};
pub use http::{
    dashboard_url_from_info, fetch_state_json, read_api_info, read_dashboard_info,
    read_dashboard_port, ApiEndpoint, ApiInfo, DashboardInfo,
};
pub use session_flags::{session_flag_get, session_flag_set, session_loop_event};
/// `types` is private; re-export just the state-dir env-var name so
/// `gc::delete_audit` (#893) resolves the same variable without a second
/// definition of the string.
pub use types::ENV_STATE_DIR;
// Issue #469: re-exports for the telemetry integration test under
// `tests/integration/diagnostics/telemetry_endpoint.rs` which spawns the dashboard server
// directly and asserts the full HTTP round-trip.
#[cfg(test)]
pub use cpu_alert_publish::SAMPLE_INTERVAL as CPU_SAMPLE_INTERVAL_FOR_TEST;
pub use cpu_alert_publish::{metrics_snapshot_path, MetricsSnapshot};
pub use daemon_events::log_event as log_structured_event;
pub use http::{
    spawn_dashboard_telemetry_only, DashboardState, TelemetryEntry, TelemetryIngest,
    TelemetryPidDetail, TelemetryPidSummary, TelemetryStore,
};
pub(crate) use paths::state_dir as resolve_state_dir;
pub use paths::{default_state_dir, default_trash_dir};
pub use types::GcWatchRoot;
pub use types::{ListRow, RepoVisit, ENV_ALLOW_DAEMON_SPAWN};

mod orphan_census;
pub(crate) use api_turn_controller::BOARD_ID_ENV as API_SESSION_ENV;
pub(crate) use orphan_census::census;
