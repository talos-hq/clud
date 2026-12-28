use rustc_errors::DiagDecorator;
use rustc_hir::def::{DefKind, Res};
use rustc_hir::def_id::DefId;
use rustc_hir::{Expr, ExprKind, LetStmt, MatchSource, PatKind};
use rustc_lint::{LateContext, LateLintPass, LintContext, LintPass, LintStore, LintVec};
use rustc_middle::ty::Ty;
use rustc_session::Session;
use rustc_span::{symbol::Symbol, FileName, RemapPathScopeComponents, Span};

pub fn register_lints(_sess: &Session, lint_store: &mut LintStore) {
    lint_store.register_lints(&[BAN_UNTIMED_BLOCKING, BAN_DISCARDED_WAIT_RESULT]);
    lint_store.register_late_lint_pass(Box::new(|_| Box::new(BanUntimedBlocking)));
}

dylint_linting::declare_lint! {
    /// Require a deadline for synchronization, subprocess and socket waits.
    pub BAN_UNTIMED_BLOCKING,
    Deny,
    "use a bounded wait through clud::sync"
}

dylint_linting::declare_lint! {
    /// Reject `let _ = clud::sync::*(...)` in production code (RUST-037)
    /// so bounded wait timeouts cannot be silently swallowed.
    pub BAN_DISCARDED_WAIT_RESULT,
    Deny,
    "do not discard bounded wait results with `let _ =`"
}

struct BanUntimedBlocking;

impl LintPass for BanUntimedBlocking {
    fn name(&self) -> &'static str {
        "BanUntimedBlocking"
    }

    fn get_lints(&self) -> LintVec {
        vec![BAN_UNTIMED_BLOCKING, BAN_DISCARDED_WAIT_RESULT]
    }
}

// Ported from soldr's ban_raw_sync_primitive and zccache's ban_unbounded_sync.
// Match the defining crate and the end of the resolved path so imports,
// type aliases, UFCS and function items share the same policy.
const BANNED: &[(&str, &str, &[&str])] = &[
    ("std", "Condvar", &["wait", "wait_while"]),
    ("std", "Receiver", &["recv"]),
    ("crossbeam_channel", "Receiver", &["recv"]),
    ("std", "JoinHandle", &["join"]),
    ("std", "Barrier", &["new", "wait"]),
    ("tokio", "Barrier", &["new", "wait"]),
    ("std", "TcpStream", &["connect"]),
    ("std", "UnixStream", &["connect"]),
    ("std", "Child", &["wait", "wait_with_output"]),
    ("std", "Mutex", &["new", "lock", "try_lock"]),
    (
        "std",
        "RwLock",
        &["new", "read", "write", "try_read", "try_write"],
    ),
    (
        "tokio",
        "Mutex",
        &[
            "new",
            "const_new",
            "lock",
            "lock_owned",
            "blocking_lock",
            "blocking_lock_owned",
            "try_lock",
            "try_lock_owned",
        ],
    ),
    (
        "tokio",
        "RwLock",
        &[
            "new",
            "const_new",
            "read",
            "write",
            "read_owned",
            "write_owned",
            "blocking_read",
            "blocking_write",
            "try_read",
            "try_write",
            "try_read_owned",
            "try_write_owned",
        ],
    ),
    (
        "lock_api",
        "Mutex",
        &[
            "new",
            "const_new",
            "lock",
            "lock_arc",
            "try_lock",
            "try_lock_arc",
        ],
    ),
    (
        "lock_api",
        "RwLock",
        &[
            "new",
            "const_new",
            "read",
            "write",
            "read_arc",
            "write_arc",
            "upgradable_read",
            "upgradable_read_arc",
            "try_read",
            "try_write",
        ],
    ),
    ("parking_lot", "Condvar", &["wait", "wait_while"]),
    ("tokio", "Receiver", &["blocking_recv"]),
];

const SOCKET_IO: &[&str] = &[
    "read",
    "read_vectored",
    "read_exact",
    "read_line",
    "read_until",
    "read_to_end",
    "read_to_string",
    "write",
    "write_vectored",
    "write_all",
    "peek",
    "send",
    "recv",
    "send_to",
    "recv_from",
    "peek_from",
];

impl<'tcx> LateLintPass<'tcx> for BanUntimedBlocking {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if !span_is_in_scope(cx, expr.span) {
            return;
        }
        check_await(cx, expr);
        match expr.kind {
            ExprKind::MethodCall(_, recv, args, _) => {
                if let Some(id) = resolved(cx, expr) {
                    check_call(cx, expr.span, id, Some(recv), args);
                }
            }
            ExprKind::Path(_) => {
                let Some(id) = resolved(cx, expr) else { return };
                if let Some(args) = call_args(cx, expr) {
                    check_call(
                        cx,
                        expr.span,
                        id,
                        args.first(),
                        args.get(1..).unwrap_or_default(),
                    );
                } else {
                    check_call(cx, expr.span, id, None, &[]);
                    check_socket_function(cx, expr, id);
                }
            }
            _ => {}
        }
    }

    fn check_local(&mut self, cx: &LateContext<'tcx>, local: &'tcx LetStmt<'tcx>) {
        if !span_is_in_scope(cx, local.span) {
            return;
        }
        if !matches!(local.pat.kind, PatKind::Wild) {
            return;
        }
        let Some(init) = local.init else {
            return;
        };
        let Some(id) = call_def_id(cx, init) else {
            return;
        };
        let path = cx.get_def_path(id);
        let first = path.first().map(Symbol::as_str);
        let last = path.last().map(Symbol::as_str);
        let crate_matches = first == Some("clud") || span_is_ui_fixture(cx, local.span);
        let is_sync_wait = crate_matches
            && path.iter().any(|part| part.as_str() == "sync")
            && matches!(
                last,
                Some(
                    "recv"
                        | "join"
                        | "wait_until"
                        | "lock_for"
                        | "read_for"
                        | "write_for"
                        | "lock_external_mutex"
                )
            );
        let is_file_lock_wait = crate_matches
            && path.iter().any(|part| part.as_str() == "file_lock")
            && matches!(last, Some("lock_exclusive_until" | "lock_shared_until"));
        let is_process_wait = (first == Some("running_process")
            && path.iter().any(|part| part.as_str() == "NativeProcess")
            && matches!(last, Some("wait" | "wait_impl")))
            || (crate_matches
                && path.iter().any(|part| part.as_str() == "ManagedSubprocess")
                && last == Some("wait"))
            || (span_is_ui_fixture(cx, local.span)
                && path
                    .iter()
                    .any(|part| matches!(part.as_str(), "NativeProcess" | "ManagedSubprocess"))
                && last == Some("wait"));
        if is_sync_wait || is_file_lock_wait || is_process_wait {
            cx.opt_span_lint(
                BAN_DISCARDED_WAIT_RESULT,
                Some(local.span),
                DiagDecorator(|diag| {
                    diag.primary_message(
                        "bounded wait result discarded with `let _ =`; handle or log timeouts explicitly (RUST-037)",
                    );
                }),
            );
        }
    }
}

fn call_def_id(cx: &LateContext<'_>, expr: &Expr<'_>) -> Option<DefId> {
    match expr.kind {
        ExprKind::Call(callee, _) => resolved(cx, callee),
        ExprKind::MethodCall(..) => resolved(cx, expr),
        _ => None,
    }
}

fn check_call<'tcx>(
    cx: &LateContext<'tcx>,
    span: Span,
    id: DefId,
    receiver: Option<&Expr<'tcx>>,
    args: &[Expr<'tcx>],
) {
    let path = cx.get_def_path(id);
    let Some((&crate_name, tail)) = path.split_first() else {
        return;
    };
    let &[owner, method] = &tail[tail.len().saturating_sub(2)..] else {
        return;
    };
    let method = method.as_str();
    let banned = BANNED.iter().any(|(krate, ty, methods)| {
        *krate == crate_name.as_str() && *ty == owner.as_str() && methods.contains(&method)
    });
    let optional_child = crate_name.as_str() == "running_process"
        && matches!(method, "wait" | "wait_impl")
        && has_optional_budget(cx, id)
        && !args.first().is_some_and(|arg| explicit_some(cx, arg));
    let raw_socket = is_socket_io(&path)
        && receiver.is_some_and(|recv| is_socket(cx, cx.typeck_results().expr_ty(recv)));
    if raw_socket {
        emit(
            cx,
            span,
            "raw socket I/O requires a deadline through clud::sync",
        );
    } else if banned || optional_child {
        emit(
            cx,
            span,
            &format!(
                "raw `{crate_name}::..::{owner}::{method}` requires a bounded clud::sync operation"
            ),
        );
    }
}

// The running-process package exposes optional waits for both children and
// PTYs. Match the resolved signature as in zccache's optional-budget check.
fn has_optional_budget(cx: &LateContext<'_>, id: DefId) -> bool {
    if !matches!(cx.tcx.def_kind(id), DefKind::AssocFn | DefKind::Fn) {
        return false;
    }
    let signature = cx.tcx.fn_sig(id).instantiate_identity().skip_binder();
    signature.inputs().last().is_some_and(|ty| {
        ty.ty_adt_def().is_some_and(|def| {
            cx.tcx
                .is_diagnostic_item(Symbol::intern("Option"), def.did())
        })
    })
}

fn explicit_some(cx: &LateContext<'_>, expr: &Expr<'_>) -> bool {
    let ExprKind::Call(callee, _) = expr.kind else {
        return false;
    };
    resolved(cx, callee).is_some_and(|id| {
        cx.get_def_path(id)
            .ends_with(&[Symbol::intern("Option"), Symbol::intern("Some")])
            && cx.tcx.crate_name(id.krate).as_str() == "core"
    })
}

fn is_socket_io(path: &[Symbol]) -> bool {
    matches!(
        path.first().map(Symbol::as_str),
        Some("std" | "alloc" | "core")
    ) && path
        .iter()
        .any(|part| matches!(part.as_str(), "io" | "net"))
        && path
            .last()
            .is_some_and(|name| SOCKET_IO.contains(&name.as_str()))
}

fn is_socket(cx: &LateContext<'_>, ty: Ty<'_>) -> bool {
    let rustc_middle::ty::Adt(def, args) = ty.peel_refs().kind() else {
        return false;
    };
    let path = cx.get_def_path(def.did());
    let krate = path.first().map(Symbol::as_str);
    let typ = path.last().map(Symbol::as_str);
    match (krate, typ) {
        (Some("std"), Some("TcpStream" | "UnixStream" | "UdpSocket")) => true,
        (Some("std" | "alloc"), Some("BufReader" | "BufWriter" | "Take")) => args
            .types()
            .next()
            .is_some_and(|inner| is_socket(cx, inner)),
        _ => false,
    }
}

fn check_socket_function(cx: &LateContext<'_>, expr: &Expr<'_>, id: DefId) {
    let path = cx.get_def_path(id);
    if !is_socket_io(&path) {
        return;
    }
    let ty = cx.typeck_results().expr_ty(expr);
    if !matches!(ty.kind(), rustc_middle::ty::FnDef(..)) {
        return;
    }
    // The instantiated signature includes Self for trait function items.
    let signature = ty.fn_sig(cx.tcx).skip_binder();
    if signature
        .inputs()
        .first()
        .is_some_and(|&ty| is_socket(cx, ty))
    {
        emit(
            cx,
            expr.span,
            "raw socket I/O requires a deadline through clud::sync",
        );
    }
}

fn check_await(cx: &LateContext<'_>, expr: &Expr<'_>) {
    // rustc lowers await to a match on IntoFuture::into_future(operand).
    let ExprKind::Match(scrutinee, _, MatchSource::AwaitDesugar) = expr.kind else {
        return;
    };
    let ExprKind::Call(_, [future]) = scrutinee.kind else {
        return;
    };
    let callee = match future.kind {
        ExprKind::Call(callee, _) => callee,
        _ => future,
    };
    let Some(id) = resolved(cx, callee) else {
        return;
    };
    let path = cx.get_def_path(id);
    let crate_name = path.first().map(Symbol::as_str);
    let method = path.last().map(Symbol::as_str);
    let network = match crate_name {
        Some("tokio") => {
            path.iter().any(|p| matches!(p.as_str(), "net" | "process"))
                || path.iter().any(|p| {
                    matches!(
                        p.as_str(),
                        "AsyncReadExt" | "AsyncWriteExt" | "AsyncBufReadExt"
                    )
                })
        }
        Some("reqwest") => matches!(
            method,
            Some("send" | "execute" | "text" | "bytes" | "json" | "chunk" | "get")
        ),
        Some("interprocess" | "running_process") => matches!(
            method,
            Some("connect" | "accept" | "wait" | "wait_with_output")
        ),
        _ => false,
    };
    if network {
        emit(
            cx,
            expr.span,
            "await this network, IPC or child future through tokio::time::timeout",
        );
    }
}

fn resolved(cx: &LateContext<'_>, expr: &Expr<'_>) -> Option<DefId> {
    match expr.kind {
        ExprKind::MethodCall(..) => cx.typeck_results().type_dependent_def_id(expr.hir_id),
        ExprKind::Path(qpath) => match cx.qpath_res(&qpath, expr.hir_id) {
            Res::Def(_, id) => Some(id),
            _ => None,
        },
        _ => None,
    }
}

fn call_args<'tcx>(cx: &LateContext<'tcx>, callee: &Expr<'tcx>) -> Option<&'tcx [Expr<'tcx>]> {
    match cx.tcx.parent_hir_node(callee.hir_id) {
        rustc_hir::Node::Expr(parent) => match parent.kind {
            ExprKind::Call(func, args) if func.hir_id == callee.hir_id => Some(args),
            _ => None,
        },
        _ => None,
    }
}

fn emit(cx: &LateContext<'_>, span: Span, message: &str) {
    cx.opt_span_lint(
        BAN_UNTIMED_BLOCKING,
        Some(span),
        DiagDecorator(|diag| {
            diag.primary_message(message.to_owned());
        }),
    );
}

fn span_is_ui_fixture(cx: &LateContext<'_>, span: Span) -> bool {
    let filename = normalized_span_filename(cx, span);
    filename.trim_start_matches("./").starts_with("ui/")
        || filename.contains("/ui/ban_untimed_blocking/")
}

fn normalized_span_filename(cx: &LateContext<'_>, span: Span) -> String {
    let filename = cx.sess().source_map().span_to_filename(span);
    let filename = match &filename {
        FileName::Real(real) => real
            .local_path()
            .map(|p| p.to_string_lossy())
            .unwrap_or_else(|| {
                real.path(RemapPathScopeComponents::DIAGNOSTICS)
                    .to_string_lossy()
            }),
        other => other
            .display(RemapPathScopeComponents::DIAGNOSTICS)
            .to_string()
            .into(),
    };
    filename.replace('\\', "/")
}

fn span_is_in_scope(cx: &LateContext<'_>, span: Span) -> bool {
    let filename = normalized_span_filename(cx, span);
    if filename.trim_start_matches("./").starts_with("ui/")
        || filename.contains("/ui/ban_untimed_blocking/")
    {
        return true;
    }
    // Soldr lints the non-test build and exempts test harnesses and test files.
    if cx.sess().is_test_crate()
        || filename.contains("/tests/")
        || filename.ends_with("/tests.rs")
        || filename.ends_with("_tests.rs")
    {
        return false;
    }
    // The Unix socket adapter implements the same boundary with OS-specific I/O.
    let Some((_, source)) = filename.rsplit_once("crates/") else {
        return false;
    };
    source.contains("/src/")
        && source != "clud-bin/src/sync.rs"
        && !source.starts_with("clud-bin/src/sync/")
        && !source.starts_with("clud-bin/src/platform/unix/sync/")
        && !source.starts_with("clud-bin/src/platform/windows/sync/")
}
