use rustc_errors::DiagDecorator;
use rustc_hir::{GenericArg, Item, ItemKind, QPath, Ty, TyKind, VariantData};
use rustc_lint::{LateContext, LateLintPass, LintContext};

use crate::path_utils::{is_ui_or_production_src, normalized_filename};

dylint_linting::declare_late_lint! {
    /// ### What it does
    ///
    /// Rejects `String`, `&str`, `Option<String>`, `Option<&str>`, and
    /// `Cow<'_, str>` (or `Option<Cow<'_, str>>`) struct fields whose names end
    /// in closed-set domain suffixes (`_mode`, `_kind`, `_state`, `_status`,
    /// `_outcome`, `_format`, `_backend`, `_tier`, `_verdict`, `_triple`,
    /// `_provider`, `_harness`, `_channel`, `_role`, `_phase`, `_policy`) in
    /// production `crates/*/src/**` code (#3553).
    ///
    /// ### Why is this bad?
    ///
    /// Carrying closed-set domain discriminants or target triples as untyped
    /// strings inside structs allows silent typo drift and defeats exhaustive
    /// `match` checks.
    ///
    /// ### Known good pattern
    ///
    /// Use a typed domain enum with `#[derive(Serialize, Deserialize)]`
    /// preserving the exact wire string, or `TargetTriple` for `_triple`.
    pub BAN_STRINGLY_CLOSED_SET_STRUCT_FIELD,
    Deny,
    "use a domain enum or TargetTriple instead of a stringly closed-set struct field"
}

const CLOSED_SET_SUFFIXES: &[&str] = &[
    "_mode",
    "_kind",
    "_state",
    "_status",
    "_outcome",
    "_format",
    "_backend",
    "_tier",
    "_verdict",
    "_triple",
    "_provider",
    "_harness",
    "_channel",
    "_role",
    "_phase",
    "_policy",
];

impl<'tcx> LateLintPass<'tcx> for BanStringlyClosedSetStructField {
    fn check_item(&mut self, cx: &LateContext<'tcx>, item: &'tcx Item<'tcx>) {
        if cx.sess().is_test_crate() {
            return;
        }
        let ItemKind::Struct(_, _, VariantData::Struct { fields, .. }) = item.kind else {
            return;
        };
        let file = normalized_filename(cx, item.span);
        if !is_ui_or_production_src(&file) {
            return;
        }
        for field in fields {
            let name = field.ident.name.as_str();
            let Some(suffix) = CLOSED_SET_SUFFIXES
                .iter()
                .copied()
                .find(|suffix| name.ends_with(suffix))
            else {
                continue;
            };
            if is_stringly_type(field.ty) {
                emit(cx, field.span, name, suffix);
            }
        }
    }
}

fn is_stringly_type(ty: &Ty<'_>) -> bool {
    match ty.kind {
        TyKind::Ref(_, inner, _) => is_str_ty(inner),
        TyKind::Path(QPath::Resolved(_, path)) => {
            let Some(last) = path.segments.last() else {
                return false;
            };
            match last.ident.name.as_str() {
                "String" => true,
                "Cow" => last
                    .args
                    .and_then(|args| {
                        args.args.iter().find_map(|arg| match arg {
                            GenericArg::Type(inner) => Some(inner.as_unambig_ty()),
                            _ => None,
                        })
                    })
                    .is_some_and(is_str_ty),
                "Option" => last
                    .args
                    .and_then(|args| {
                        args.args.iter().find_map(|arg| match arg {
                            GenericArg::Type(inner) => Some(inner.as_unambig_ty()),
                            _ => None,
                        })
                    })
                    .is_some_and(is_stringly_type),
                _ => false,
            }
        }
        _ => false,
    }
}

fn is_str_ty(ty: &Ty<'_>) -> bool {
    match ty.kind {
        TyKind::Path(QPath::Resolved(_, path)) => path
            .segments
            .last()
            .is_some_and(|seg| seg.ident.name.as_str() == "str"),
        _ => false,
    }
}

fn emit(cx: &LateContext<'_>, span: rustc_span::Span, field_name: &str, suffix: &str) {
    let hint = if suffix == "_triple" {
        "use `crate::target_triple::TargetTriple`"
    } else {
        "use a typed domain enum (with `Serialize`/`Deserialize` if persisted or serialized)"
    };
    let message = format!(
        "struct field `{field_name}` has closed-set suffix `{suffix}` with a stringly type; \
         {hint} (#3553)"
    );
    cx.opt_span_lint(
        BAN_STRINGLY_CLOSED_SET_STRUCT_FIELD,
        Some(span),
        DiagDecorator(move |diag| {
            diag.primary_message(message);
        }),
    );
}
