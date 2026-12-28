//! clud's custom Dylint library: one module per lint (#3484).
//!
//! Dylint builds and links the `rustc_private` closure once for this cdylib,
//! not once per lint. A new lint needs its module, a `register_lints` call
//! below, its name in `ui/registered/registered.rs`, and its name in
//! `DYLINT_LINTS` in `ci/attest.py`.

#![feature(default_field_values, rustc_private)]

extern crate rustc_ast;
extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_lint;
extern crate rustc_middle;
extern crate rustc_session;
extern crate rustc_span;

mod ban_dirs_home_dir;
mod ban_live_tui_stderr;
mod ban_manual_slash_normalize;
mod ban_raw_command_new;
mod ban_raw_local_socket_name;
mod ban_raw_pid_signal;
mod ban_raw_std_env_consts_cmp;
mod ban_raw_target_triple_string_ops;
mod ban_sqlite_open_in_loop;
mod ban_stringly_closed_set_struct_field;
mod ban_swallowed_child_stdio;
mod ban_tool_argv_outside_manifest;
mod ban_untimed_blocking;
mod enforce_lokr_boundary;
mod enforce_platform_boundary;
mod path_utils;

dylint_linting::dylint_library!();

#[no_mangle]
#[allow(clippy::no_mangle_with_rust_abi)]
pub fn register_lints(sess: &rustc_session::Session, lint_store: &mut rustc_lint::LintStore) {
    ban_dirs_home_dir::register_lints(sess, lint_store);
    ban_live_tui_stderr::register_lints(sess, lint_store);
    ban_manual_slash_normalize::register_lints(sess, lint_store);
    ban_raw_command_new::register_lints(sess, lint_store);
    ban_raw_local_socket_name::register_lints(sess, lint_store);
    ban_raw_pid_signal::register_lints(sess, lint_store);
    ban_raw_std_env_consts_cmp::register_lints(sess, lint_store);
    ban_raw_target_triple_string_ops::register_lints(sess, lint_store);
    ban_sqlite_open_in_loop::register_lints(sess, lint_store);
    ban_stringly_closed_set_struct_field::register_lints(sess, lint_store);
    ban_swallowed_child_stdio::register_lints(sess, lint_store);
    ban_tool_argv_outside_manifest::register_lints(sess, lint_store);
    ban_untimed_blocking::register_lints(sess, lint_store);
    enforce_lokr_boundary::register_lints(sess, lint_store);
    enforce_platform_boundary::register_lints(sess, lint_store);
}
