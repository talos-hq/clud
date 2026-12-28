use rustc_ast::LitKind;
use rustc_errors::DiagDecorator;
use rustc_hir::def::Res;
use rustc_hir::{Expr, ExprKind};
use rustc_lint::{LateContext, LateLintPass, LintContext};

use crate::path_utils::{is_ui_or_production_src, normalized_filename};

dylint_linting::declare_late_lint! {
    /// ### What it does
    ///
    /// Rejects:
    /// 1. Direct `interprocess::local_socket::*::to_ns_name` / `to_fs_name`
    ///    calls in production code outside `running_process`'s canonical
    ///    `local_socket_name` adapter.
    /// 2. Raw `\\.\pipe\` string literals / `format!(r"\\.\pipe\...")` assembly
    ///    outside `crate::platform::WindowsPipeName` (#3553).
    ///
    /// ### Why is this bad?
    ///
    /// Ad-hoc named-pipe prefixing and direct `interprocess` name conversion
    /// can double-prefix `\\.\pipe\...` or normalize bind and dial paths
    /// differently on Windows.
    ///
    /// ### Known good pattern
    ///
    /// Route `interprocess` endpoints through
    /// `running_process::broker::server::local_socket_name`, and route raw
    /// Windows named-pipe leaf names through `crate::platform::WindowsPipeName`.
    pub BAN_RAW_LOCAL_SOCKET_NAME,
    Deny,
    "use canonical local_socket_name or WindowsPipeName instead of raw socket/pipe assembly"
}

const WINDOWS_PIPE_PREFIX: &str = r"\\.\pipe\";

/// The single validated boundary that owns `\\.\pipe\` prefix assembly.
const ALLOWED_PIPE_BOUNDARY_SUFFIXES: &[&str] = &["crates/clud-bin/src/platform/mod.rs"];

impl<'tcx> LateLintPass<'tcx> for BanRawLocalSocketName {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if cx.sess().is_test_crate() {
            return;
        }
        let callsite = expr.span.source_callsite();
        let file = normalized_filename(cx, callsite);
        if !is_ui_or_production_src(&file) {
            return;
        }

        // 1. Direct `interprocess` `to_ns_name` / `to_fs_name`.
        let def_id = match expr.kind {
            ExprKind::MethodCall(..) => cx.typeck_results().type_dependent_def_id(expr.hir_id),
            ExprKind::Path(qpath) => match cx.qpath_res(&qpath, expr.hir_id) {
                Res::Def(_, def_id) => Some(def_id),
                _ => None,
            },
            _ => None,
        };
        if let Some(def_id) = def_id {
            let path = cx.get_def_path(def_id);
            if let Some(method) = path.last().map(|sym| sym.as_str()) {
                if matches!(method, "to_ns_name" | "to_fs_name")
                    && path.iter().any(|part| part.as_str() == "interprocess")
                {
                    let message = format!(
                        "interprocess `{method}` can normalize an endpoint differently at bind \
                         and dial; use `running_process::broker::server::local_socket_name` (#3553)"
                    );
                    cx.opt_span_lint(
                        BAN_RAW_LOCAL_SOCKET_NAME,
                        Some(callsite),
                        DiagDecorator(move |diag| {
                            diag.primary_message(message);
                        }),
                    );
                    return;
                }
            }
        }

        // 2. Raw `\\.\pipe\` string or byte-string template literal (including
        //    inside `format!(r"\\.\pipe\...")`).
        if let ExprKind::Lit(lit) = expr.kind {
            let has_pipe_prefix = match &lit.node {
                LitKind::Str(sym, _) => sym.as_str().contains(WINDOWS_PIPE_PREFIX),
                LitKind::ByteStr(bytes, _) => bytes
                    .as_byte_str()
                    .windows(WINDOWS_PIPE_PREFIX.len())
                    .any(|w| w == WINDOWS_PIPE_PREFIX.as_bytes()),
                _ => false,
            };
            if has_pipe_prefix && !is_pipe_boundary(&file) {
                cx.opt_span_lint(
                    BAN_RAW_LOCAL_SOCKET_NAME,
                    Some(callsite),
                    DiagDecorator(|diag| {
                        diag.primary_message(
                            "raw `\\\\.\\pipe\\` assembly bypasses `WindowsPipeName` \
                             validation; construct `crate::platform::WindowsPipeName::parse` \
                             and call `.pipe_path()` (#3553)",
                        );
                    }),
                );
            }
        }
    }
}

fn is_pipe_boundary(normalized: &str) -> bool {
    ALLOWED_PIPE_BOUNDARY_SUFFIXES
        .iter()
        .any(|allowed| normalized == *allowed || normalized.ends_with(&format!("/{allowed}")))
}

#[cfg(test)]
mod tests {
    use super::is_pipe_boundary;

    #[test]
    fn only_windows_pipe_name_boundary_may_assemble_pipe_prefix() {
        assert!(is_pipe_boundary("crates/clud-bin/src/platform/mod.rs"));
        assert!(!is_pipe_boundary(
            "crates/clud-bin/src/platform/windows/sudo_broker.rs"
        ));
    }
}
