use rustc_errors::DiagDecorator;
use rustc_hir::def::Res;
use rustc_hir::{Expr, ExprKind};
use rustc_lint::{LateContext, LateLintPass, LintContext};
use rustc_span::{symbol::Symbol, FileName, RemapPathScopeComponents, Span};

dylint_linting::declare_late_lint! {
    /// ### What it does
    ///
    /// Rejects compiler-resolved process constructors and argv-mutation calls
    /// (`Command::new`, `Command::arg`, `Command::args`, `NativeProcess::new`,
    /// `CommandSpec::Argv`, `CommandSpec::Shell`, `ManagedSubprocess::start*`,
    /// `capture_separate*`) inside `crates/clud-bin/src/tools/<tool>/` outside
    /// `manifest.rs` and `*_manifest.rs` (#3554).
    ///
    /// ### Why is this bad?
    ///
    /// Typed tool clients must express operations through typed request enums
    /// rendered exclusively by each tool's compiled `ToolManifest`. Allowing
    /// `.arg(...)` / `.args(...)` or direct process construction inside client
    /// methods re-introduces ad-hoc stringly CLI protocols and bypasses
    /// manifest golden argv tests.
    pub BAN_TOOL_ARGV_OUTSIDE_MANIFEST,
    Deny,
    "keep process construction and argv assembly strictly inside tool manifest.rs / *_manifest.rs (#3554)"
}

const BANNED_PATHS: &[&[&str]] = &[
    &["std", "process", "Command", "new"],
    &["std", "process", "Command", "arg"],
    &["std", "process", "Command", "args"],
    &["tokio", "process", "Command", "new"],
    &["tokio", "process", "Command", "arg"],
    &["tokio", "process", "Command", "args"],
    &["NativeProcess", "new"],
    &["CommandSpec", "Argv"],
    &["CommandSpec", "Shell"],
    &["ManagedSubprocess", "start"],
    &["ManagedSubprocess", "start_separate"],
    &["subprocess", "capture_separate"],
    &["subprocess", "capture_separate_with_env"],
];

impl<'tcx> LateLintPass<'tcx> for BanToolArgvOutsideManifest {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        let filename = normalized_filename(cx, expr.span);
        if !filename_is_in_scope(&filename) {
            return;
        }
        let def_id = match expr.kind {
            ExprKind::MethodCall(..) => cx.typeck_results().type_dependent_def_id(expr.hir_id),
            ExprKind::Path(ref qpath) => match cx.qpath_res(qpath, expr.hir_id) {
                Res::Def(_, id) => Some(id),
                _ => None,
            },
            _ => None,
        };
        let Some(def_id) = def_id else {
            return;
        };
        let path = cx.get_def_path(def_id);
        if let Some(banned) = BANNED_PATHS
            .iter()
            .find(|banned| path_ends_with(&path, banned))
        {
            let api = banned.join("::");
            cx.opt_span_lint(
                BAN_TOOL_ARGV_OUTSIDE_MANIFEST,
                Some(expr.span),
                DiagDecorator(move |diag| {
                    diag.primary_message(format!(
                        "`{api}` is forbidden inside `crates/clud-bin/src/tools/<tool>/` outside \
                         `manifest.rs` / `*_manifest.rs`; render argv inside `ToolManifest::render` \
                         (#3554)"
                    ));
                }),
            );
        }
    }
}

fn path_ends_with(path: &[Symbol], suffix: &[&str]) -> bool {
    if path.len() < suffix.len() {
        return false;
    }
    path[path.len() - suffix.len()..]
        .iter()
        .zip(suffix.iter())
        .all(|(sym, expected)| sym.as_str() == *expected)
}

fn normalized_filename(cx: &LateContext<'_>, span: Span) -> String {
    let filename = match cx.sess().source_map().span_to_filename(span) {
        FileName::Real(real) => real
            .local_path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                real.path(RemapPathScopeComponents::DIAGNOSTICS)
                    .to_string_lossy()
                    .into_owned()
            }),
        other => other
            .display(RemapPathScopeComponents::DIAGNOSTICS)
            .to_string(),
    };
    filename.replace('\\', "/")
}

fn is_allowed_manifest_filename(normalized: &str) -> bool {
    let base = normalized.rsplit('/').next().unwrap_or(normalized);
    base == "manifest.rs"
        || base.ends_with("_manifest.rs")
        || base == "manifest_tests.rs"
        || base.ends_with("_manifest_tests.rs")
}

fn filename_is_in_scope(normalized: &str) -> bool {
    if is_allowed_manifest_filename(normalized) {
        return false;
    }
    if normalized.trim_start_matches("./").starts_with("ui/")
        || normalized.contains("/ui/ban_tool_argv_outside_manifest/")
    {
        return true;
    }
    const PREFIX: &str = "crates/clud-bin/src/tools/";
    let Some(pos) = normalized.find(PREFIX) else {
        return false;
    };
    let tail = &normalized[pos + PREFIX.len()..];
    tail.contains('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_rules_allow_manifests_and_tools_root_but_lint_client_modules() {
        assert!(!filename_is_in_scope("crates/clud-bin/src/tools/mod.rs"));
        assert!(!filename_is_in_scope(
            "crates/clud-bin/src/tools/bundled.rs"
        ));
        assert!(!filename_is_in_scope(
            "crates/clud-bin/src/tools/git/manifest.rs"
        ));
        assert!(!filename_is_in_scope(
            "crates/clud-bin/src/tools/git/fixture_manifest.rs"
        ));
        assert!(!filename_is_in_scope("crates/clud-bin/src/other.rs"));
        assert!(filename_is_in_scope("crates/clud-bin/src/tools/git/mod.rs"));
        assert!(filename_is_in_scope(
            "crates/clud-bin/src/tools/gh/client.rs"
        ));
    }
}
