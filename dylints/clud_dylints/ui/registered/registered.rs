// Every lint of the library. `unknown_lints` rejects a name nothing registered.
#![deny(unknown_lints)]
#![allow(
    ban_dirs_home_dir,
    ban_discarded_wait_result,
    ban_live_tui_stderr,
    ban_manual_slash_normalize,
    ban_sqlite_open_in_loop,
    ban_untimed_blocking,
    enforce_lokr_boundary,
    enforce_platform_boundary
)]

fn main() {}
