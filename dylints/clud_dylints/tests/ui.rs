//! Runs each `ui/<lint>/` suite through the real Dylint driver.

use std::sync::Once;

/// Every lint this library registers.
const LINTS: &[&str] = &[
    "ban_dirs_home_dir",
    "ban_discarded_wait_result",
    "ban_live_tui_stderr",
    "ban_manual_slash_normalize",
    "ban_sqlite_open_in_loop",
    "ban_untimed_blocking",
    "enforce_lokr_boundary",
    "enforce_platform_boundary",
];

fn run(suite: &str, allowed: &[&str]) {
    static CLEAR_TARGET: Once = Once::new();
    // SAFETY: every test enters through this `Once` before it reads the
    // environment, so no peer test observes the removal in progress.
    CLEAR_TARGET.call_once(|| unsafe { std::env::remove_var("CARGO_BUILD_TARGET") });
    dylint_testing::ui::Test::src_base(env!("CARGO_PKG_NAME"), format!("ui/{suite}"))
        .rustc_flags(allowed.iter().map(|lint| format!("-A{lint}")))
        .run();
}

/// Checks a fixture suite against `lints` alone, as when each lint had its own library.
fn run_only(suite: &str, lints: &[&str]) {
    let others: Vec<&str> = LINTS
        .iter()
        .copied()
        .filter(|lint| !lints.contains(lint))
        .collect();
    run(suite, &others);
}

/// `ui/registered` names every lint under `deny(unknown_lints)`, so a lint
/// left out of `register_lints` fails here.
#[test]
fn every_lint_is_registered() {
    run("registered", &[]);
}

#[test]
fn ban_dirs_home_dir() {
    run_only("ban_dirs_home_dir", &["ban_dirs_home_dir"]);
}

#[test]
fn ban_live_tui_stderr() {
    run_only("ban_live_tui_stderr", &["ban_live_tui_stderr"]);
}

#[test]
fn ban_manual_slash_normalize() {
    run_only(
        "ban_manual_slash_normalize",
        &["ban_manual_slash_normalize"],
    );
}

#[test]
fn ban_sqlite_open_in_loop() {
    run_only("ban_sqlite_open_in_loop", &["ban_sqlite_open_in_loop"]);
}

#[test]
fn ban_untimed_blocking() {
    run_only(
        "ban_untimed_blocking",
        &["ban_untimed_blocking", "ban_discarded_wait_result"],
    );
}

#[test]
fn enforce_lokr_boundary() {
    run_only("enforce_lokr_boundary", &["enforce_lokr_boundary"]);
}

#[test]
fn enforce_platform_boundary() {
    run_only("enforce_platform_boundary", &["enforce_platform_boundary"]);
}
