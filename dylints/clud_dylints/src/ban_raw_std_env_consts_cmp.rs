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
    /// Rejects direct uses of `std::env::consts::OS`, `std::env::consts::ARCH`,
    /// or `std::env::consts::FAMILY` in production code outside `src/platform/`
    /// (#3553).
    ///
    /// ### Why is this bad?
    ///
    /// String comparisons and ad-hoc formatting against `"windows"`, `"macos"`,
    /// `"linux"`, `"x86_64"`, or `"aarch64"` bypass exhaustiveness checking and
    /// duplicate the typed host facade in `crate::platform::host`.
    ///
    /// ### Known good pattern
    ///
    /// Use `crate::platform::host::{host_os, host_arch, HostOs, HostArch}` or
    /// `crate::target_triple::TargetTriple::host()`.
    pub BAN_RAW_STD_ENV_CONSTS_CMP,
    Deny,
    "use crate::platform::host::{HostOs, HostArch} instead of std::env::consts::{OS, ARCH, FAMILY}"
}

impl<'tcx> LateLintPass<'tcx> for BanRawStdEnvConstsCmp {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if cx.sess().is_test_crate() {
            return;
        }
        let ExprKind::Path(qpath) = expr.kind else {
            return;
        };
        let Res::Def(_, def_id) = cx.qpath_res(&qpath, expr.hir_id) else {
            return;
        };
        let path = cx.get_def_path(def_id);
        let which = if path_ends_with(&path, &["env", "consts", "OS"]) {
            "std::env::consts::OS"
        } else if path_ends_with(&path, &["env", "consts", "ARCH"]) {
            "std::env::consts::ARCH"
        } else if path_ends_with(&path, &["env", "consts", "FAMILY"]) {
            "std::env::consts::FAMILY"
        } else {
            return;
        };
        let file = normalized_filename(cx, expr.span);
        if !filename_is_in_scope(&file) {
            return;
        }
        let message = format!(
            "raw `{which}` bypasses typed host facts; use \
             `crate::platform::host::{{host_os, host_arch, HostOs, HostArch}}` (#3553)"
        );
        cx.opt_span_lint(
            BAN_RAW_STD_ENV_CONSTS_CMP,
            Some(expr.span),
            DiagDecorator(move |diag| {
                diag.primary_message(message);
            }),
        );
    }
}

fn filename_is_in_scope(normalized: &str) -> bool {
    is_ui_or_production_src(normalized) && !is_platform_file(normalized)
}

#[cfg(test)]
mod tests {
    use super::filename_is_in_scope;

    #[test]
    fn platform_files_are_excluded_from_scope() {
        assert!(filename_is_in_scope("crates/clud-bin/src/video.rs"));
        assert!(!filename_is_in_scope(
            "crates/clud-bin/src/platform/unix/host.rs"
        ));
        assert!(!filename_is_in_scope(
            "crates/clud-bin/src/platform/windows/host.rs"
        ));
        assert!(!filename_is_in_scope("crates/clud-bin/src/video_tests.rs"));
        assert!(filename_is_in_scope(
            "ui/ban_raw_std_env_consts_cmp/disallowed_std_env_consts_cmp.rs"
        ));
    }
}
