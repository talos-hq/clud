#![feature(rustc_private)]

extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_middle;
extern crate rustc_span;

use rustc_errors::DiagDecorator;
use rustc_hir::attrs::lang_items::LangItem;
use rustc_hir::def::Res;
use rustc_hir::{Expr, ExprKind, MatchSource, Node, PatKind, StmtKind};
use rustc_lint::{LateContext, LateLintPass, LintContext};
use rustc_middle::ty;
use rustc_span::{FileName, RemapPathScopeComponents, Span};

// Resolved-definition matching follows soldr's ban_raw_sync_primitive and
// zccache's ban_unbounded_sync. Surface syntax is irrelevant to the rule.
dylint_linting::declare_late_lint! {
    /// Require bounded blocking so a stuck peer cannot exhaust daemon workers.
    pub BAN_UNTIMED_BLOCKING,
    Deny,
    "blocking operation lacks a deadline"
}

impl<'tcx> LateLintPass<'tcx> for BanUntimedBlocking {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if let ExprKind::Match(scrutinee, _, MatchSource::AwaitDesugar) = expr.kind {
            check_await(cx, expr, scrutinee);
            return;
        }
        let def_id = match expr.kind {
            ExprKind::MethodCall(..) => cx.typeck_results().type_dependent_def_id(expr.hir_id),
            ExprKind::Path(ref path) => match cx.qpath_res(path, expr.hir_id) {
                Res::Def(_, id) => Some(id),
                _ => None,
            },
            _ => None,
        };
        let Some(def_id) = def_id else { return };
        let definition = cx.tcx.trait_item_of(def_id).unwrap_or(def_id);
        let path = cx.get_def_path(definition);
        let [krate, modules @ .., ty, method] = path.as_slice() else {
            return;
        };
        let family = (krate.as_str(), ty.as_str(), method.as_str());
        let banned = match family {
            ("std", "Receiver", "recv") => modules.iter().any(|part| part.as_str() == "mpsc"),
            ("std", "Condvar", "wait" | "wait_while")
            | ("std", "Barrier", "wait")
            | ("std", "JoinHandle", "join")
            | ("std", "TcpStream", "connect")
            | ("std", "Child", "wait" | "wait_with_output")
            | ("crossbeam_channel", "Receiver", "recv")
            | ("std" | "lock_api" | "parking_lot", "Mutex", "lock")
            | ("std" | "lock_api" | "parking_lot", "RwLock", "read" | "write") => true,
            (
                "std" | "alloc",
                "Read",
                "read" | "read_exact" | "read_vectored" | "read_to_end" | "read_to_string",
            )
            | (
                "std" | "alloc",
                "Write",
                "write" | "write_all" | "write_vectored" | "write_fmt" | "flush",
            ) => reads_or_writes_unconfigured_socket(cx, expr),
            ("running_process", _, "wait") => running_process_wait_is_unbounded(cx, expr),
            _ => false,
        };
        if banned && !in_boundary(cx, expr.span) {
            cx.opt_span_lint(
                BAN_UNTIMED_BLOCKING,
                Some(expr.span),
                DiagDecorator(|diag| {
                    diag.primary_message(format!(
                        "`{}::{}` can block indefinitely; pass a deadline to a bounded operation",
                        ty.as_str(),
                        method.as_str()
                    ));
                }),
            );
        }
    }
}

fn running_process_wait_is_unbounded(cx: &LateContext<'_>, expr: &Expr<'_>) -> bool {
    match expr.kind {
        ExprKind::MethodCall(_, _, [timeout], _) => is_none(cx, timeout),
        ExprKind::Path(_) => {
            let Node::Expr(parent) = cx.tcx.parent_hir_node(expr.hir_id) else {
                // A function item can be invoked later with no timeout.
                return true;
            };
            match parent.kind {
                ExprKind::Call(callee, [_, timeout]) if callee.hir_id == expr.hir_id => {
                    is_none(cx, timeout)
                }
                _ => true,
            }
        }
        _ => false,
    }
}

fn is_none(cx: &LateContext<'_>, expr: &Expr<'_>) -> bool {
    let ExprKind::Path(ref path) = expr.kind else {
        return false;
    };
    let Res::Def(_, id) = cx.qpath_res(path, expr.hir_id) else {
        return false;
    };
    cx.tcx
        .lang_items()
        .get(LangItem::OptionNone)
        .is_some_and(|variant| id == variant || cx.tcx.parent(id) == variant)
}

/// A socket read or write immediately after constructing the socket cannot
/// have configured a timeout. Leave sockets obtained through another helper
/// or a mutable local to the runtime boundary because their state can differ
/// by path. Match the actual I/O traits so an unrelated method is unaffected.
fn reads_or_writes_unconfigured_socket<'tcx>(
    cx: &LateContext<'tcx>,
    expr: &'tcx Expr<'tcx>,
) -> bool {
    let ExprKind::MethodCall(_, receiver, _, _) = expr.kind else {
        return false;
    };
    let receiver_type = cx.typeck_results().expr_ty(receiver).peel_refs();
    let ty::Adt(socket, _) = receiver_type.kind() else {
        return false;
    };
    if !matches!(
        cx.tcx.item_name(socket.did()).as_str(),
        "TcpStream" | "UnixStream"
    ) || cx.tcx.crate_name(socket.did().krate).as_str() != "std"
    {
        return false;
    }
    let socket = local_socket_initializer(cx, expr, receiver).unwrap_or(receiver);
    let result = match socket.kind {
        ExprKind::MethodCall(_, result, _, _) => {
            let Some(extractor) = cx.typeck_results().type_dependent_def_id(socket.hir_id) else {
                return false;
            };
            if !matches!(cx.tcx.item_name(extractor).as_str(), "unwrap" | "expect") {
                return false;
            }
            result
        }
        ExprKind::Match(scrutinee, _, MatchSource::TryDesugar(_)) => {
            let ExprKind::Call(_, [result]) = scrutinee.kind else {
                return false;
            };
            result
        }
        _ => return false,
    };
    let ExprKind::Call(callee, _) = result.kind else {
        return false;
    };
    let ExprKind::Path(ref path) = callee.kind else {
        return false;
    };
    let Res::Def(_, constructor) = cx.qpath_res(path, callee.hir_id) else {
        return false;
    };
    let path = cx.get_def_path(constructor);
    matches!(path.as_slice(), [krate, .., socket, method]
        if krate.as_str() == "std"
            && matches!(socket.as_str(), "TcpStream" | "UnixStream")
            && matches!(method.as_str(), "connect" | "connect_timeout"))
}

/// The adjacent declaration case proves a fresh socket has not escaped or
/// been configured. Other local bindings would require tracking aliases and
/// mutations through control flow.
fn local_socket_initializer<'tcx>(
    cx: &LateContext<'tcx>,
    io: &Expr<'_>,
    receiver: &'tcx Expr<'tcx>,
) -> Option<&'tcx Expr<'tcx>> {
    let ExprKind::Path(ref path) = receiver.kind else {
        return None;
    };
    let Res::Local(binding) = cx.qpath_res(path, receiver.hir_id) else {
        return None;
    };
    let block = cx
        .tcx
        .hir_parent_iter(io.hir_id)
        .find_map(|(_, node)| match node {
            Node::Block(block) => Some(block),
            _ => None,
        })?;
    let prior = if block.expr.is_some_and(|tail| tail.hir_id == io.hir_id) {
        block.stmts.last()
    } else {
        let index = block.stmts.iter().position(|stmt| {
            let usage = match stmt.kind {
                StmtKind::Expr(expr) | StmtKind::Semi(expr) => Some(expr),
                StmtKind::Let(binding) => binding.init,
                _ => None,
            };
            usage.is_some_and(|usage| usage.hir_id == io.hir_id)
        })?;
        block.stmts.get(index.checked_sub(1)?)
    }?;
    let StmtKind::Let(local) = prior.kind else {
        return None;
    };
    match local.pat.kind {
        PatKind::Binding(_, id, _, None) if id == binding => local.init,
        _ => None,
    }
}

/// Check directly awaited inherent Tokio operations. Futures hidden behind a
/// local binding or returned by an arbitrary helper require dataflow analysis.
fn check_await(cx: &LateContext<'_>, expr: &Expr<'_>, scrutinee: &Expr<'_>) {
    let ExprKind::Call(_, [future]) = scrutinee.kind else {
        return;
    };
    let id = match future.kind {
        ExprKind::MethodCall(..) => cx.typeck_results().type_dependent_def_id(future.hir_id),
        ExprKind::Call(callee, _) => match callee.kind {
            ExprKind::Path(ref path) => match cx.qpath_res(path, callee.hir_id) {
                Res::Def(_, id) => Some(id),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    };
    let Some(id) = id else { return };
    let path = cx.get_def_path(id);
    let [krate, modules @ .., ty, method] = path.as_slice() else {
        return;
    };
    let blocking_io = match (krate.as_str(), ty.as_str(), method.as_str()) {
        ("tokio", "Child", "wait" | "wait_with_output")
        | ("tokio", "Command", "status" | "output")
        | ("tokio", "TcpStream" | "UnixStream" | "NamedPipeClient", "connect")
        | ("tokio", "TcpListener" | "UnixListener", "accept")
        | ("tokio", "NamedPipeServer", "connect")
        | ("tokio", "UdpSocket" | "UnixDatagram", "recv" | "recv_from" | "send" | "send_to") => {
            true
        }
        ("tokio", "Receiver" | "UnboundedReceiver", "recv") => modules
            .iter()
            .any(|part| matches!(part.as_str(), "mpsc" | "oneshot" | "broadcast")),
        _ => false,
    };
    if blocking_io && !in_boundary(cx, expr.span) {
        cx.opt_span_lint(
            BAN_UNTIMED_BLOCKING,
            Some(expr.span),
            DiagDecorator(|diag| {
                diag.primary_message(
                    "bound the I/O future with tokio::time::timeout before awaiting it",
                );
            }),
        );
    }
}

fn in_boundary(cx: &LateContext<'_>, span: Span) -> bool {
    let FileName::Real(filename) = cx.sess().source_map().span_to_filename(span) else {
        return false;
    };
    let path = filename.path(RemapPathScopeComponents::DIAGNOSTICS);
    let mut components = path.iter().rev();
    match components.next().and_then(|name| name.to_str()) {
        Some("lib.rs" | "watchdog.rs") => {}
        _ => return false,
    }
    ["src", "clud-sync", "crates"]
        .iter()
        .all(|component| components.next().is_some_and(|actual| actual == *component))
}
