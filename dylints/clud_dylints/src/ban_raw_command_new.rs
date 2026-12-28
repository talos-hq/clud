use rustc_errors::DiagDecorator;
use rustc_hir::def::Res;
use rustc_hir::{Expr, ExprKind};
use rustc_lint::{LateContext, LateLintPass, LintContext};
use rustc_span::{symbol::Symbol, FileName, RemapPathScopeComponents, Span};

dylint_linting::declare_late_lint! {
    /// ### What it does
    ///
    /// Rejects raw `std::process::Command::new` and `tokio::process::Command::new`
    /// calls in production code under `crates/*/src/` outside the shrink-only
    /// legacy/boundary allowlist (#3554).
    ///
    /// ### Why is this bad?
    ///
    /// Raw `Command::new` bypasses `running_process::NativeProcess` containment,
    /// streaming capture, Windows console-window suppression, and typed
    /// `ToolManifest` boundaries.
    pub BAN_RAW_COMMAND_NEW,
    Deny,
    "use running_process::NativeProcess or a typed ToolManifest instead of raw Command::new"
}

const BANNED_COMMAND_NEWS: &[&[&str]] = &[
    &["std", "process", "Command", "new"],
    &["tokio", "process", "Command", "new"],
];

/// Shrink-only allowlist of production files that legitimately build a
/// `std::process::Command` (either as a relay/trampoline boundary or as a
/// configuration builder handed to `running_process::spawn*`). Never add new
/// files here; remove entries as files migrate.
const ALLOWLIST: &[&str] = &[
    // Relay / exec boundaries (#333, #406, #409, #1551) that cannot run under
    // running-process Job Object containment.
    "crates/clud-bin/src/shim_main.rs",
    "crates/clud-bin/src/trampoline.rs",
    // Configuration-only `running-process: command-builder` sites handed to
    // `running_process::spawn*` / `spawn_daemon_*` / `spawn_with_env_policy`.
    "crates/clud-bin/src/daemon/client.rs",
    "crates/clud-bin/src/daemon/foreground_handoff.rs",
    "crates/clud-bin/src/platform/unix/lokr_session.rs",
    "crates/clud-bin/src/platform/unix/remote_shell.rs",
    "crates/clud-bin/src/platform/unix/sudo_cache.rs",
    "crates/clud-bin/src/platform/windows/self_install_activation.rs",
    "crates/clud-bin/src/platform/windows/start_terminal.rs",
    "crates/clud-bin/src/platform/windows/subprocess.rs",
    "crates/clud-bin/src/platform/windows/sudo_broker.rs",
];

impl<'tcx> LateLintPass<'tcx> for BanRawCommandNew {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if !span_is_in_scope(cx, expr.span) {
            return;
        }
        let ExprKind::Path(ref qpath) = expr.kind else {
            return;
        };
        let Res::Def(_, def_id) = cx.qpath_res(qpath, expr.hir_id) else {
            return;
        };
        let path = cx.get_def_path(def_id);
        if BANNED_COMMAND_NEWS
            .iter()
            .any(|banned| path_ends_with(&path, banned))
        {
            cx.opt_span_lint(
                BAN_RAW_COMMAND_NEW,
                Some(expr.span),
                DiagDecorator(|diag| {
                    diag.primary_message(
                        "raw `Command::new` bypasses running-process containment and ToolManifest \
                         boundaries; use `running_process::NativeProcess` or a typed tool client (#3554)",
                    );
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

fn span_is_in_scope(cx: &LateContext<'_>, span: Span) -> bool {
    let normalized = normalized_filename(cx, span);
    if normalized.trim_start_matches("./").starts_with("ui/")
        || normalized.contains("/ui/ban_raw_command_new/")
    {
        return true;
    }
    if cx.sess().is_test_crate() {
        return false;
    }
    let is_crate_src = (normalized.contains("/crates/") || normalized.starts_with("crates/"))
        && normalized.contains("/src/");
    if !is_crate_src {
        return false;
    }
    let is_test = normalized.contains("/tests/")
        || normalized.ends_with("/tests.rs")
        || normalized.ends_with("_tests.rs");
    if is_test {
        return false;
    }
    !ALLOWLIST
        .iter()
        .any(|allowed| normalized == *allowed || normalized.ends_with(&format!("/{allowed}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_has_no_stale_entries() {
        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("repo root");
        for entry in ALLOWLIST {
            let full = repo_root.join(entry);
            let text = std::fs::read_to_string(&full)
                .unwrap_or_else(|e| panic!("allowlist entry `{entry}` missing: {e}"));
            assert!(
                text.contains("Command::new("),
                "stale allowlist entry `{entry}` no longer uses Command::new; remove it"
            );
        }
    }
}
