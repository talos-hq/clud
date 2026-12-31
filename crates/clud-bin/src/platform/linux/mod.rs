//! Linux implementations of `crate::platform` areas.
//!
//! Shared OS-neutral POSIX modules are re-exported from `super::unix`; modules
//! with Linux-specific behavior or tests live directly under `linux/`.

#[cfg(test)]
mod backend_bootstrap;
#[cfg(test)]
mod build_id;
pub mod config;
pub mod crash_report;
pub mod host;
#[cfg(test)]
mod process_identity_zombie_tests;
#[cfg(test)]
mod process_scan;
pub mod reaper_facts;
pub mod remote_shell;
pub mod rm_guard;
pub mod rm_tool;
pub mod self_install;
pub mod shim_telemetry;
pub mod startup;
pub mod sudo_cache;
pub mod test_capture;
pub mod voice;

pub use super::unix::{
    alias_link, app_dialog, attach_input, block_bad_cmd_io, block_bad_cmd_repeat, codex_auth,
    console_echo, console_input, console_setup, console_title, credential_file, ctrl_c_track, dnd,
    file_identity, fs_private, grind_scripts, job_orphan_reaper, log_event, login_env,
    lokr_session, managed_codex, optimize, path_norm, process_identity, process_tree,
    provider_auth, remote_proxy, repo_worktree_reclaim_exec, runner, runner_execution,
    runtime_cache, safe_mktemp, script_exec, secret_prompt, self_install_activation, session,
    session_registry, session_tmp_continuation, session_tmp_live, shim_fs, shim_main,
    start_terminal, stdio, subprocess, sudo_broker, terminal_probe, trampoline, usage_ledger,
    video, wedge_watchdog, worker_shared,
};
#[cfg(test)]
pub use super::unix::{gc_test_fs, large_file_guard};
