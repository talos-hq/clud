use rustc_errors::DiagDecorator;
use rustc_hir::{
    FnRetTy, FnSig, GenericArg, ImplItem, ImplItemImplKind, ImplItemKind, Item, ItemKind,
    LifetimeKind, OwnerId, PathSegment, QPath, TraitItem, TraitItemKind, Ty, TyKind, VariantData,
};
use rustc_lint::{LateContext, LateLintPass, LintContext};

use crate::path_utils::{is_ui_or_production_src, normalized_filename};

dylint_linting::declare_late_lint! {
    /// ### What it does
    ///
    /// Rejects `String`, `&str`, `Option<String>`, `Option<&str>`, and
    /// `Cow<'_, str>` (or `Option<Cow<'_, str>>`) fields of structs and
    /// struct-like enum variants, and parameters of functions and methods,
    /// whose names are, or end in `_` plus, a
    /// closed-set domain word (`mode`, `kind`, `state`, `status`, `outcome`,
    /// `format`, `backend`, `tier`, `verdict`, `triple`, `provider`, `harness`,
    /// `channel`, `role`, `phase`, `policy`, `action`) in production
    /// `crates/*/src/**` code (#3553). Functions and methods with such a name
    /// may not return `&'static str` or `Option<&'static str>` either: that is
    /// clud naming a member of the set in text for a caller to compare.
    ///
    /// Text has to be decoded somewhere, so functions named `parse_*` or
    /// `from_*` may take it as a parameter. Methods of a trait impl are skipped because the
    /// trait owns their signature, and closures because their caller does.
    ///
    /// ### Why is this bad?
    ///
    /// Carrying closed-set domain discriminants or target triples as untyped
    /// strings allows silent typo drift and defeats exhaustive
    /// `match` checks.
    ///
    /// ### Known good pattern
    ///
    /// Use a typed domain enum with `#[derive(Serialize, Deserialize)]`
    /// preserving the exact wire string, or `TargetTriple` for `triple`. Where
    /// an unknown value must stay readable, add a `#[serde(untagged)]
    /// Other(String)` variant that keeps its text.
    pub BAN_STRINGLY_CLOSED_SET_STRUCT_FIELD,
    Deny,
    "use a domain enum or TargetTriple instead of a stringly closed-set field, parameter or return value"
}

const CLOSED_SET_WORDS: &[&str] = &[
    "mode", "kind", "state", "status", "outcome", "format", "backend", "tier", "verdict", "triple",
    "provider", "harness", "channel", "role", "phase", "policy", "action",
];

impl<'tcx> LateLintPass<'tcx> for BanStringlyClosedSetStructField {
    fn check_item(&mut self, cx: &LateContext<'tcx>, item: &'tcx Item<'tcx>) {
        if cx.sess().is_test_crate() {
            return;
        }
        match item.kind {
            ItemKind::Struct(_, _, data) => check_fields(cx, item, "struct field", &data),
            ItemKind::Enum(_, _, def) => {
                for variant in def.variants {
                    check_fields(cx, item, "enum variant field", &variant.data);
                }
            }
            ItemKind::Fn { ident, sig, .. } => {
                check_signature(cx, ident.name.as_str(), &sig, item.owner_id)
            }
            _ => {}
        }
    }

    fn check_impl_item(&mut self, cx: &LateContext<'tcx>, item: &'tcx ImplItem<'tcx>) {
        if let (ImplItemKind::Fn(sig, _), ImplItemImplKind::Inherent { .. }) =
            (&item.kind, &item.impl_kind)
        {
            check_signature(cx, item.ident.name.as_str(), sig, item.owner_id);
        }
    }

    fn check_trait_item(&mut self, cx: &LateContext<'tcx>, item: &'tcx TraitItem<'tcx>) {
        if let TraitItemKind::Fn(sig, _) = &item.kind {
            check_signature(cx, item.ident.name.as_str(), sig, item.owner_id);
        }
    }
}

fn check_signature(cx: &LateContext<'_>, function: &str, sig: &FnSig<'_>, owner: OwnerId) {
    if cx.sess().is_test_crate() || !is_ui_or_production_src(&normalized_filename(cx, sig.span)) {
        return;
    }
    if let (Some(word), FnRetTy::Return(ty)) = (closed_set_word(function), sig.decl.output) {
        if is_static_str(ty) {
            emit(cx, ty.span, "return value of", function, word);
        }
    }
    if function.starts_with("parse_") || function.starts_with("from_") {
        return;
    }
    let names = cx.tcx.fn_arg_idents(owner.def_id);
    for (ident, ty) in names.iter().zip(sig.decl.inputs) {
        let Some(ident) = ident else {
            continue;
        };
        let Some(word) = closed_set_word(ident.name.as_str()) else {
            continue;
        };
        if is_stringly_type(ty) {
            let span = ident.span.to(ty.span);
            emit(cx, span, "function parameter", ident.name.as_str(), word);
        }
    }
}

fn check_fields(cx: &LateContext<'_>, item: &Item<'_>, owner: &str, data: &VariantData<'_>) {
    let VariantData::Struct { fields, .. } = data else {
        return;
    };
    if !is_ui_or_production_src(&normalized_filename(cx, item.span)) {
        return;
    }
    for field in *fields {
        let name = field.ident.name.as_str();
        let Some(word) = closed_set_word(name) else {
            continue;
        };
        if is_stringly_type(field.ty) {
            emit(cx, field.span, owner, name, word);
        }
    }
}

/// The closed-set word `name` is, or ends in after a `_`.
fn closed_set_word(name: &str) -> Option<&'static str> {
    let last = name.rsplit('_').next()?;
    CLOSED_SET_WORDS.iter().copied().find(|word| *word == last)
}

/// `&'static str`, bare or in an `Option`.
fn is_static_str(ty: &Ty<'_>) -> bool {
    match ty.kind {
        TyKind::Ref(lifetime, inner, _) => {
            lifetime.kind == LifetimeKind::Static && is_str_ty(inner)
        }
        TyKind::Path(QPath::Resolved(_, path)) => path
            .segments
            .last()
            .filter(|last| last.ident.name.as_str() == "Option")
            .and_then(first_type_arg)
            .is_some_and(is_static_str),
        _ => false,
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
                "Cow" => first_type_arg(last).is_some_and(is_str_ty),
                "Option" => first_type_arg(last).is_some_and(is_stringly_type),
                _ => false,
            }
        }
        _ => false,
    }
}

fn first_type_arg<'hir>(segment: &PathSegment<'hir>) -> Option<&'hir Ty<'hir>> {
    segment.args?.args.iter().find_map(|arg| match arg {
        GenericArg::Type(inner) => Some(inner.as_unambig_ty()),
        _ => None,
    })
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

fn emit(cx: &LateContext<'_>, span: rustc_span::Span, owner: &str, name: &str, word: &str) {
    let hint = if word == "triple" {
        "use `crate::target_triple::TargetTriple`"
    } else {
        "use a typed domain enum (with `Serialize`/`Deserialize` if persisted or serialized)"
    };
    let message = format!(
        "{owner} `{name}` names the closed set `{word}` with a stringly type; {hint} (#3553)"
    );
    cx.opt_span_lint(
        BAN_STRINGLY_CLOSED_SET_STRUCT_FIELD,
        Some(span),
        DiagDecorator(move |diag| {
            diag.primary_message(message);
        }),
    );
}
