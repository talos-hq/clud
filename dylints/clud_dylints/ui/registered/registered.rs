// Every lint of the library. `unknown_lints` rejects a name nothing registered.
#![deny(unknown_lints)]
#![allow(
    ban_dirs_home_dir,
    ban_discarded_wait_result,
    ban_live_tui_stderr,
    ban_manual_slash_normalize,
    ban_raw_command_new,
    ban_raw_local_socket_name,
    ban_raw_pid_signal,
    ban_raw_std_env_consts_cmp,
    ban_raw_target_triple_string_ops,
    ban_sqlite_open_in_loop,
    ban_stringly_closed_set_struct_field,
    ban_swallowed_child_stdio,
    ban_tool_argv_outside_manifest,
    ban_untimed_blocking,
    enforce_lokr_boundary,
    enforce_platform_boundary
)]

fn main() {}
