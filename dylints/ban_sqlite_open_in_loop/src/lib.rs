//! `ban_sqlite_open_in_loop` (RUST-039, talos-hq/clud#3412): a SQLite
//! connection is opened once per owner and reused, never once per loop
//! iteration or iterator closure.
//!
//! Ported from `forge-ci/soldr`'s `ban_sqlite_open_in_loop` (soldr#5148).
//! Recognises three shapes:
//! 1. **Opener shape** -- a call whose peeled return type owns a
//!    `rusqlite::Connection` while none of its inputs already owns one.
//! 2. **Wrapper shape** -- a call to free function `f` whose module also
//!    defines `f_in` taking a connection handle.
//! 3. **Local helper shape** -- a call to a function of the crate being
//!    checked whose body makes an opener or wrapper call (transitively),
//!    excluding `&mut self` methods (lazy owners).

#![feature(default_field_values, rustc_private)]

extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_middle;
extern crate rustc_span;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use rustc_errors::DiagDecorator;
use rustc_hir::def::{DefKind, Res};
use rustc_hir::def_id::{DefId, LocalDefId};
use rustc_hir::intravisit::{self, Visitor};
use rustc_hir::{Expr, ExprKind, Node};
use rustc_lint::{LateContext, LateLintPass, LintContext};
use rustc_middle::hir::nested_filter;
use rustc_middle::ty::{self, Ty, TypeckResults};
use rustc_span::{symbol::Symbol, FileName, RemapPathScopeComponents, Span};

dylint_linting::declare_late_lint! {
    /// Rejects opening a SQLite connection inside a loop body or an iterator
    /// closure (RUST-039, talos-hq/clud#3412).
    pub BAN_SQLITE_OPEN_IN_LOOP,
    Deny,
    "open a SQLite connection once outside the loop and reuse it (RUST-039, #3412)"
}

/// How deep the ownership walk follows fields and generic arguments.
/// Deep enough to see through lazy-owner containers such as
/// `GhBroker -> Mutex<Option<Arc<Store>>> -> Mutex<WalReadWriteConn> -> Connection`.
const MAX_OWNERSHIP_DEPTH: usize = 10;

thread_local! {
    /// Functions of the crate being checked that open a connection on every
    /// call, with the opener call that makes them do so. Filled by
    /// `check_crate` before any expression is checked.
    static OPENS_PER_CALL: RefCell<HashMap<LocalDefId, String>> = RefCell::new(HashMap::new());
}

impl<'tcx> LateLintPass<'tcx> for BanSqliteOpenInLoop {
    fn check_crate(&mut self, cx: &LateContext<'tcx>) {
        collect_crate_openers(cx);
    }

    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if !matches!(expr.kind, ExprKind::Call(..) | ExprKind::MethodCall(..)) {
            return;
        }
        let is_test_crate = cx.sess().opts.test;
        let file = span_filename(cx, expr.span);
        if !is_in_scope(&file, is_test_crate) {
            return;
        }
        let typeck = cx.typeck_results();
        let Some(context) = repeating_context(cx, typeck, expr) else {
            return;
        };
        let Some(callee) = call_def_id(typeck, expr) else {
            return;
        };
        let reason = direct_open_reason(cx, typeck, expr, callee).or_else(|| {
            let local = callee.as_local()?;
            OPENS_PER_CALL.with(|cell| {
                cell.borrow()
                    .get(&local)
                    .map(|via| format!("opens a SQLite connection on every call ({via})"))
            })
        });
        let Some(reason) = reason else {
            return;
        };
        let callee_name = cx.tcx.def_path_str(callee);
        cx.opt_span_lint(
            BAN_SQLITE_OPEN_IN_LOOP,
            Some(expr.span),
            DiagDecorator(move |diag| {
                diag.primary_message(format!(
                    "`{callee_name}` {reason}, inside {context}; open the SQLite handle once \
                     outside the loop and reuse it (RUST-039, #3412)"
                ));
            }),
        );
    }
}

fn collect_crate_openers(cx: &LateContext<'_>) {
    let tcx = cx.tcx;
    let mut opens: HashMap<LocalDefId, String> = HashMap::new();
    let mut callers_of: HashMap<LocalDefId, Vec<LocalDefId>> = HashMap::new();
    for owner in tcx.hir_body_owners() {
        if !matches!(tcx.def_kind(owner), DefKind::Fn | DefKind::AssocFn)
            || is_owner_method(cx, owner)
        {
            continue;
        }
        let mut collector = CallCollector {
            cx,
            typeck: tcx.typeck(owner),
            direct: None,
            local_callees: Vec::new(),
        };
        collector.visit_body(tcx.hir_body_owned_by(owner));
        for callee in collector.local_callees {
            callers_of.entry(callee).or_default().push(owner);
        }
        if let Some(reason) = collector.direct {
            opens.insert(owner, reason);
        }
    }
    let mut work: Vec<LocalDefId> = opens.keys().copied().collect();
    let mut seen: HashSet<LocalDefId> = work.iter().copied().collect();
    while let Some(callee) = work.pop() {
        let via = format!("via `{}`", tcx.def_path_str(callee.to_def_id()));
        for caller in callers_of.get(&callee).into_iter().flatten() {
            if seen.insert(*caller) && !is_owner_method(cx, *caller) {
                opens.entry(*caller).or_insert_with(|| via.clone());
                work.push(*caller);
            }
        }
    }
    OPENS_PER_CALL.with(|cell| *cell.borrow_mut() = opens);
}

/// A method whose receiver is `&mut self`, or `&self` on a type that already
/// transitively owns a SQLite connection (e.g. interior-mutability lazy owner
/// like `GhBroker`'s `Mutex<Option<Arc<Store>>>`), reuses the handle it owns.
fn is_owner_method(cx: &LateContext<'_>, def_id: LocalDefId) -> bool {
    let tcx = cx.tcx;
    if tcx.def_kind(def_id) != DefKind::AssocFn
        || !tcx.associated_item(def_id.to_def_id()).is_method()
    {
        return false;
    }
    let sig = tcx.fn_sig(def_id).skip_binder().skip_binder();
    let Some(receiver) = sig.inputs().first() else {
        return false;
    };
    match receiver.kind() {
        ty::Ref(_, _, mutbl) if mutbl.is_mut() => true,
        ty::Ref(_, inner, _) => owns_connection(cx, *inner, 0),
        _ => false,
    }
}

struct CallCollector<'a, 'tcx> {
    cx: &'a LateContext<'tcx>,
    typeck: &'tcx TypeckResults<'tcx>,
    direct: Option<String>,
    local_callees: Vec<LocalDefId>,
}

impl<'tcx> Visitor<'tcx> for CallCollector<'_, 'tcx> {
    type NestedFilter = nested_filter::OnlyBodies;

    fn maybe_tcx(&mut self) -> Self::MaybeTyCtxt {
        self.cx.tcx
    }

    fn visit_expr(&mut self, expr: &'tcx Expr<'tcx>) {
        if let Some(callee) = call_def_id(self.typeck, expr) {
            if self.direct.is_none() {
                self.direct = direct_open_reason(self.cx, self.typeck, expr, callee)
                    .map(|_| format!("via `{}`", self.cx.tcx.def_path_str(callee)));
            }
            if let Some(local) = callee.as_local() {
                self.local_callees.push(local);
            }
        }
        intravisit::walk_expr(self, expr);
    }
}

fn direct_open_reason<'tcx>(
    cx: &LateContext<'tcx>,
    typeck: &'tcx TypeckResults<'tcx>,
    expr: &'tcx Expr<'tcx>,
    callee: DefId,
) -> Option<String> {
    if let Some(reuse) = reuse_sibling(cx, callee) {
        return Some(format!(
            "opens a connection per call; call `{reuse}` with a handle opened once"
        ));
    }
    is_opener(cx, typeck, expr).then(|| "returns a freshly opened SQLite connection".to_string())
}

fn span_filename(cx: &LateContext<'_>, span: Span) -> String {
    let raw = match cx.sess().source_map().span_to_filename(span) {
        FileName::Real(real_filename) => real_filename
            .local_path()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                real_filename
                    .path(RemapPathScopeComponents::DIAGNOSTICS)
                    .to_string_lossy()
                    .into_owned()
            }),
        filename => filename
            .display(RemapPathScopeComponents::DIAGNOSTICS)
            .to_string(),
    };
    raw.chars()
        .map(|ch| if ch == '\\' { '/' } else { ch })
        .collect()
}

fn is_in_scope(filename: &str, is_test_crate: bool) -> bool {
    if filename.starts_with("ui/") || filename.contains("/ui/") {
        return true;
    }
    if is_test_crate {
        return false;
    }
    let in_crate_src = filename.contains("crates/") && filename.contains("/src/");
    let is_test_only = filename.contains("/tests/")
        || filename.ends_with("_tests.rs")
        || filename.ends_with("/tests.rs");
    in_crate_src && !is_test_only
}

fn repeating_context<'tcx>(
    cx: &LateContext<'tcx>,
    typeck: &'tcx TypeckResults<'tcx>,
    expr: &'tcx Expr<'tcx>,
) -> Option<&'static str> {
    let mut child = expr.hir_id;
    for (parent_id, node) in cx.tcx.hir_parent_iter(expr.hir_id) {
        match node {
            Node::Item(_) | Node::ImplItem(_) | Node::TraitItem(_) | Node::ForeignItem(_) => {
                return None;
            }
            Node::Expr(parent) => match parent.kind {
                ExprKind::Loop(..) => return Some("a loop body"),
                ExprKind::MethodCall(_, _, args, _)
                    if args.iter().any(|arg| {
                        arg.hir_id == child && matches!(arg.kind, ExprKind::Closure(..))
                    }) && is_iterator_adaptor(cx, typeck, parent) =>
                {
                    return Some("an iterator closure");
                }
                _ => {}
            },
            _ => {}
        }
        child = parent_id;
    }
    None
}

fn is_iterator_adaptor<'tcx>(
    cx: &LateContext<'tcx>,
    typeck: &'tcx TypeckResults<'tcx>,
    call: &'tcx Expr<'tcx>,
) -> bool {
    let Some(def_id) = typeck.type_dependent_def_id(call.hir_id) else {
        return false;
    };
    let path = cx.get_def_path(def_id);
    let first = path.first().map(Symbol::as_str);
    matches!(first, Some("core" | "std" | "rayon"))
        && path.iter().any(|segment| {
            matches!(
                segment.as_str(),
                "Iterator" | "ParallelIterator" | "IndexedParallelIterator"
            )
        })
}

fn call_def_id<'tcx>(typeck: &'tcx TypeckResults<'tcx>, expr: &'tcx Expr<'tcx>) -> Option<DefId> {
    match expr.kind {
        ExprKind::MethodCall(..) => typeck.type_dependent_def_id(expr.hir_id),
        ExprKind::Call(callee, _) => match callee.kind {
            ExprKind::Path(qpath) => match typeck.qpath_res(&qpath, callee.hir_id) {
                Res::Def(DefKind::Fn | DefKind::AssocFn, def_id) => Some(def_id),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

fn reuse_sibling(cx: &LateContext<'_>, callee: DefId) -> Option<String> {
    if cx.tcx.def_kind(callee) != DefKind::Fn {
        return None;
    }
    let name = cx.tcx.item_name(callee);
    if name.as_str().ends_with("_in") {
        return None;
    }
    let module = cx.tcx.parent(callee);
    if cx.tcx.def_kind(module) != DefKind::Mod {
        return None;
    }
    let wanted = format!("{}_in", name.as_str());
    let children = match module.as_local() {
        Some(local) => cx.tcx.module_children_local(local),
        None => cx.tcx.module_children(module),
    };
    let sibling = children
        .iter()
        .find(|child| child.ident.name.as_str() == wanted)?
        .res
        .opt_def_id()
        .filter(|def_id| cx.tcx.def_kind(*def_id) == DefKind::Fn)?;
    let takes_handle = cx
        .tcx
        .fn_sig(sibling)
        .skip_binder()
        .skip_binder()
        .inputs()
        .iter()
        .any(|input| owns_connection(cx, input.peel_refs(), 0));
    takes_handle.then(|| format!("{}_in", cx.tcx.def_path_str(callee)))
}

fn is_opener<'tcx>(
    cx: &LateContext<'tcx>,
    typeck: &'tcx TypeckResults<'tcx>,
    expr: &'tcx Expr<'tcx>,
) -> bool {
    let returned = peel_result_option(cx, typeck.expr_ty(expr));
    if !owns_connection(cx, returned, 0) {
        return false;
    }
    let inputs: Vec<&Expr<'_>> = match expr.kind {
        ExprKind::Call(_, args) => args.iter().collect(),
        ExprKind::MethodCall(_, receiver, args, _) => {
            std::iter::once(receiver).chain(args.iter()).collect()
        }
        _ => return false,
    };
    !inputs
        .iter()
        .any(|input| owns_connection(cx, typeck.expr_ty(input).peel_refs(), 0))
}

fn peel_result_option<'tcx>(cx: &LateContext<'tcx>, mut ty: Ty<'tcx>) -> Ty<'tcx> {
    loop {
        let ty::Adt(adt, args) = ty.kind() else {
            return ty;
        };
        let path = cx.get_def_path(adt.did());
        let is_wrapper = matches!(path.first().map(Symbol::as_str), Some("core" | "std"))
            && matches!(path.last().map(Symbol::as_str), Some("Result" | "Option"));
        let Some(inner) = args.types().next().filter(|_| is_wrapper) else {
            return ty;
        };
        ty = inner;
    }
}

fn owns_connection<'tcx>(cx: &LateContext<'tcx>, ty: Ty<'tcx>, depth: usize) -> bool {
    if depth > MAX_OWNERSHIP_DEPTH {
        return false;
    }
    match ty.kind() {
        ty::Adt(adt, args) => {
            let path = cx.get_def_path(adt.did());
            if path.first().map(Symbol::as_str) == Some("rusqlite")
                && path.last().map(Symbol::as_str) == Some("Connection")
            {
                return true;
            }
            if args.types().any(|arg| owns_connection(cx, arg, depth + 1)) {
                return true;
            }
            if matches!(
                path.first().map(Symbol::as_str),
                Some("core" | "std" | "alloc")
            ) {
                return false;
            }
            adt.all_fields().any(|field| {
                owns_connection(cx, field.ty(cx.tcx, *args).skip_normalization(), depth + 1)
            })
        }
        ty::Tuple(items) => items
            .iter()
            .any(|item| owns_connection(cx, item, depth + 1)),
        ty::Array(item, _) | ty::Slice(item) => owns_connection(cx, *item, depth + 1),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_is_production_sources_and_fixtures() {
        assert!(is_in_scope(
            "/repo/crates/clud-bin/src/gc/registry.rs",
            false
        ));
        assert!(is_in_scope("ui/ban_sqlite_open_in_loop/loops.rs", true));
        assert!(!is_in_scope("/repo/crates/clud-bin/src/gc_tests.rs", false));
        assert!(!is_in_scope(
            "/repo/crates/clud-bin/src/daemon/http/tests.rs",
            false
        ));
        assert!(!is_in_scope(
            "/repo/crates/clud-bin/tests/integration/main.rs",
            false
        ));
        assert!(!is_in_scope(
            "/repo/crates/clud-bin/src/gc/registry.rs",
            true
        ));
    }
}
