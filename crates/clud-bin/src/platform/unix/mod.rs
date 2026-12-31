//! Shared POSIX implementations of `crate::platform` areas common to Linux
//! and macOS, with no per-OS `target_os` branching.

pub mod alias_link;
pub mod app_dialog;
pub mod attach_input;
pub mod block_bad_cmd_io;
pub mod block_bad_cmd_repeat;
pub mod codex_auth;
pub mod console_echo;
pub mod console_input;
pub mod console_setup;
pub mod console_title;
pub mod credential_file;
pub mod ctrl_c_track;
pub mod dnd;
pub mod file_identity;
pub mod fs_private;
#[cfg(test)]
pub mod gc_test_fs;
#[cfg(test)]
mod gh_broker;
pub mod grind_scripts;
pub mod host;
pub mod job_orphan_reaper;
#[cfg(test)]
pub mod large_file_guard;
pub mod log_event;
pub mod login_env;
pub mod lokr_session;
pub mod managed_codex;
#[cfg(test)]
mod nounset;
pub mod optimize;
pub mod path_norm;
pub mod process_identity;
pub mod process_tree;
pub mod provider_auth;
pub mod reaper_facts;
pub mod remote_proxy;
pub mod remote_shell;
pub mod repo_worktree_reclaim_exec;
pub mod rm_guard;
pub mod rm_tool;
pub mod runner;
pub mod runner_execution;
pub mod runtime_cache;
pub mod safe_mktemp;
pub mod script_exec;
pub mod secret_prompt;
pub mod self_install;
pub mod self_install_activation;
pub mod session;
pub mod session_registry;
pub mod session_tmp_continuation;
pub mod session_tmp_live;
pub mod shim_fs;
pub mod shim_main;
pub mod start_terminal;
pub mod startup;
pub mod stdio;
pub mod subprocess;
pub mod sudo_broker;
pub mod sudo_cache;
pub mod terminal_probe;
pub mod test_capture;
pub mod trampoline;
pub mod usage_ledger;
pub mod video;
pub mod wedge_watchdog;
#[cfg(test)]
mod win_creation_flags_tests;
pub mod worker_shared;

#[path = "sync/local_socket.rs"]
pub(in crate::platform) mod local_socket;
