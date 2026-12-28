use rustc_errors::DiagDecorator;
use rustc_hir::def::Res;
use rustc_hir::{Expr, ExprKind};
use rustc_lint::{LateContext, LateLintPass, LintContext};

use crate::path_utils::{
    is_platform_file, is_ui_or_production_src, normalized_filename, path_ends_with,
};

dylint_linting::declare_late_lint! {
    /// ### What it does
    ///
    /// Rejects direct calls to raw-PID process-tree signaling/killing helpers
    /// (`signal_process_tree(u32, _)`, `kill_tree(u32)`,
    /// `kill_tree_filtered(u32, _)`) in production code outside verified
    /// process-termination boundary modules (#3553).
    ///
    /// ### Why is this bad?
    ///
    /// Raw `u32` PIDs can be stale or recycled onto an unrelated process
    /// between observation and termination. Signaling or tree-killing without
    /// a `VerifiedKillableProcess` proof risks terminating an innocent process
    /// tree.
    ///
    /// ### Known good pattern
    ///
    /// Verify the live process identity into a `VerifiedKillableProcess`
    /// (`ProcessIdentity::verify_killable`, `TopologySnapshot::verify_killable`,
    /// or `ProcessIdentity::observe_killable`) and call
    /// `process_tree::kill_verified_tree`,
    /// `TopologySnapshot::kill_verified_tree_filtered`, or
    /// `daemon::process_utils::signal_verified_tree`.
    pub BAN_RAW_PID_SIGNAL,
    Deny,
    "require VerifiedKillableProcess instead of calling raw-PID kill_tree/signal_process_tree"
}

const BANNED_SIGNAL_FNS: &[&[&str]] = &[
    &["process_tree", "kill_tree"],
    &["process_tree", "kill_tree_filtered"],
    &["TopologySnapshot", "kill_tree_filtered"],
    &["process_utils", "signal_process_tree"],
];

/// Explicit verified process-termination boundary files permitted to define or
/// wrap raw tree-kill helpers (#3553).
const ALLOWED_BOUNDARY_SUFFIXES: &[&str] = &[
    "crates/clud-bin/src/process_tree.rs",
    "crates/clud-bin/src/daemon/process_utils.rs",
];

impl<'tcx> LateLintPass<'tcx> for BanRawPidSignal {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if cx.sess().is_test_crate() {
            return;
        }
        let def_id = match expr.kind {
            ExprKind::MethodCall(..) => cx.typeck_results().type_dependent_def_id(expr.hir_id),
            ExprKind::Path(qpath) => match cx.qpath_res(&qpath, expr.hir_id) {
                Res::Def(_, def_id) => Some(def_id),
                _ => None,
            },
            _ => return,
        };
        let Some(def_id) = def_id else {
            return;
        };
        let path = cx.get_def_path(def_id);
        if !BANNED_SIGNAL_FNS
            .iter()
            .any(|suffix| path_ends_with(&path, suffix))
        {
            return;
        }
        let file = normalized_filename(cx, expr.span);
        if !filename_is_in_scope(&file) {
            return;
        }
        cx.opt_span_lint(
            BAN_RAW_PID_SIGNAL,
            Some(expr.span),
            DiagDecorator(|diag| {
                diag.primary_message(
                    "direct raw-PID signaling bypasses verified process identity; verify into \
                     `VerifiedKillableProcess` and call `kill_verified_tree` / \
                     `kill_verified_tree_filtered` / `signal_verified_tree` (#3553)",
                );
            }),
        );
    }
}

fn filename_is_in_scope(raw: &str) -> bool {
    let normalized = raw.replace('\\', "/");
    if !is_ui_or_production_src(&normalized) || is_platform_file(&normalized) {
        return false;
    }
    !ALLOWED_BOUNDARY_SUFFIXES
        .iter()
        .any(|allowed| normalized == *allowed || normalized.ends_with(&format!("/{allowed}")))
}

#[cfg(test)]
mod tests {
    use super::filename_is_in_scope;

    #[test]
    fn scope_excludes_verified_boundaries_and_platform() {
        assert!(filename_is_in_scope("crates/clud-bin/src/runner.rs"));
        assert!(filename_is_in_scope("crates/clud-bin/src/orphan_reaper.rs"));
        assert!(!filename_is_in_scope("crates/clud-bin/src/process_tree.rs"));
        assert!(!filename_is_in_scope(
            "crates/clud-bin/src/daemon/process_utils.rs"
        ));
        assert!(!filename_is_in_scope(
            "crates/clud-bin/src/platform/unix/remote_shell.rs"
        ));
        assert!(!filename_is_in_scope(
            "crates/clud-bin/src/orphan_reaper_tests.rs"
        ));
        assert!(filename_is_in_scope(
            "ui/ban_raw_pid_signal/disallowed_raw_pid_signal.rs"
        ));
    }
}
