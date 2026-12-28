use rustc_errors::DiagDecorator;
use rustc_hir::def::Res;
use rustc_hir::{Expr, ExprField, ExprKind, QPath, StructTailExpr};
use rustc_lint::{LateContext, LateLintPass, LintContext};
use rustc_span::{symbol::Symbol, FileName, RemapPathScopeComponents, Span};

dylint_linting::declare_late_lint! {
    /// ### What it does
    ///
    /// Rejects production code that discards a child process's stdout or
    /// stderr by wiring it to a null sink (#3554):
    ///
    /// * `Command::stdout(Stdio::null())` / `Command::stderr(Stdio::null())`
    ///   on `std::process::Command` or `tokio::process::Command`;
    /// * `running_process::SpawnStdio { stdout: StdioSource::Null, .. }` (or
    ///   `stderr`), and the `DaemonStdio` / `DaemonStdioSource` equivalent.
    ///
    /// `stdin` is never matched: closing a child's input is not swallowing
    /// its diagnostics.
    ///
    /// ### Escape hatch
    ///
    /// A site that genuinely must suppress child output (e.g. secret hygiene)
    /// opts out explicitly with a `// reason:` comment immediately above:
    ///
    /// ```ignore
    /// // reason: <why discarding this output is required>
    /// #[cfg_attr(dylint_lib = "clud_dylints", allow(ban_swallowed_child_stdio))]
    /// ```
    pub BAN_SWALLOWED_CHILD_STDIO,
    Deny,
    "child stdout/stderr discarded to a null sink"
}

const COMMAND_TYPES: &[&[&str]] = &[
    &["std", "process", "Command"],
    &["tokio", "process", "Command"],
];

const SPAWN_STDIO_STRUCTS: &[&str] = &["SpawnStdio", "DaemonStdio"];
const NULL_SOURCES: &[&[&str]] = &[&["StdioSource", "Null"], &["DaemonStdioSource", "Null"]];
const OUTPUT_STREAMS: &[&str] = &["stdout", "stderr"];

impl<'tcx> LateLintPass<'tcx> for BanSwallowedChildStdio {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if !span_is_in_scope(cx, expr.span) {
            return;
        }
        match expr.kind {
            ExprKind::MethodCall(segment, _receiver, args, _) => {
                let stream = segment.ident.name.as_str();
                if !OUTPUT_STREAMS.contains(&stream) || args.len() != 1 {
                    return;
                }
                let Some(def_id) = cx.typeck_results().type_dependent_def_id(expr.hir_id) else {
                    return;
                };
                let path = cx.get_def_path(def_id);
                let is_command_method = COMMAND_TYPES.iter().any(|ty| {
                    let mut expected: Vec<&str> = ty.to_vec();
                    expected.push(stream);
                    path_ends_with(&path, &expected)
                });
                if is_command_method && is_stdio_null_call(cx, &args[0]) {
                    emit(
                        cx,
                        expr.span,
                        format!(
                            "`Command::{stream}(Stdio::null())` swallows the child's {stream}; \
                             capture or log it, or add \
                             `#[cfg_attr(dylint_lib = \"clud_dylints\", \
                             allow(ban_swallowed_child_stdio))]` with a `// reason:` comment"
                        ),
                    );
                }
            }
            ExprKind::Struct(qpath, fields, tail) => {
                check_spawn_stdio_struct(cx, expr, qpath, fields, tail);
            }
            _ => {}
        }
    }
}

fn check_spawn_stdio_struct<'tcx>(
    cx: &LateContext<'tcx>,
    expr: &'tcx Expr<'tcx>,
    qpath: &QPath<'tcx>,
    fields: &'tcx [ExprField<'tcx>],
    _tail: StructTailExpr<'tcx>,
) {
    let Res::Def(_, def_id) = cx.qpath_res(qpath, expr.hir_id) else {
        return;
    };
    let path = cx.get_def_path(def_id);
    let Some(last) = path.last() else {
        return;
    };
    if !SPAWN_STDIO_STRUCTS.contains(&last.as_str()) {
        return;
    }
    for field in fields {
        let name = field.ident.name.as_str();
        if !OUTPUT_STREAMS.contains(&name) {
            continue;
        }
        if is_null_source(cx, field.expr) {
            emit(
                cx,
                field.span,
                format!(
                    "`{}::{name}: Null` swallows the child's {name}; capture or log it, or add \
                     `#[cfg_attr(dylint_lib = \"clud_dylints\", \
                     allow(ban_swallowed_child_stdio))]` with a `// reason:` comment",
                    last.as_str()
                ),
            );
        }
    }
}

fn is_stdio_null_call(cx: &LateContext<'_>, arg: &Expr<'_>) -> bool {
    let ExprKind::Call(callee, call_args) = arg.kind else {
        return false;
    };
    if !call_args.is_empty() {
        return false;
    }
    let ExprKind::Path(qpath) = callee.kind else {
        return false;
    };
    let Res::Def(_, def_id) = cx.qpath_res(&qpath, callee.hir_id) else {
        return false;
    };
    path_ends_with(&cx.get_def_path(def_id), &["process", "Stdio", "null"])
}

fn is_null_source(cx: &LateContext<'_>, value: &Expr<'_>) -> bool {
    let ExprKind::Path(qpath) = value.kind else {
        return false;
    };
    let Res::Def(_, def_id) = cx.qpath_res(&qpath, value.hir_id) else {
        return false;
    };
    let path = cx.get_def_path(def_id);
    NULL_SOURCES
        .iter()
        .any(|expected| path_ends_with(&path, expected))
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

fn emit(cx: &LateContext<'_>, span: Span, message: String) {
    cx.opt_span_lint(
        BAN_SWALLOWED_CHILD_STDIO,
        Some(span),
        DiagDecorator(move |diag| {
            diag.primary_message(message);
        }),
    );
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
        || normalized.contains("/ui/ban_swallowed_child_stdio/")
    {
        return true;
    }
    if cx.sess().is_test_crate() {
        return false;
    }
    let is_crate_source = normalized.contains("/crates/") || normalized.starts_with("crates/");
    let in_src = normalized.contains("/src/");
    let is_test = normalized.contains("/tests/")
        || normalized.ends_with("/tests.rs")
        || normalized.ends_with("_tests.rs")
        || normalized.contains("/examples/");
    is_crate_source && in_src && !is_test
}
