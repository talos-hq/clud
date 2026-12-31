use rustc_errors::DiagDecorator;
use rustc_hir::{GenericArg, Item, ItemKind, QPath, Ty, TyKind, VariantData};
use rustc_lint::{LateContext, LateLintPass, LintContext};

use crate::path_utils::{is_ui_or_production_src, normalized_filename};

dylint_linting::declare_late_lint! {
    /// ### What it does
    ///
    /// Rejects `String`, `&str`, `Option<String>`, `Option<&str>`, and
    /// `Cow<'_, str>` (or `Option<Cow<'_, str>>`) fields of structs and
    /// struct-like enum variants whose names are, or end in `_` plus, a
    /// closed-set domain word (`mode`, `kind`, `state`, `status`, `outcome`,
    /// `format`, `backend`, `tier`, `verdict`, `triple`, `provider`, `harness`,
    /// `channel`, `role`, `phase`, `policy`) in production `crates/*/src/**`
    /// code (#3553).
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
    "use a domain enum or TargetTriple instead of a stringly closed-set struct field"
}

const CLOSED_SET_WORDS: &[&str] = &[
    "mode", "kind", "state", "status", "outcome", "format", "backend", "tier", "verdict", "triple",
    "provider", "harness", "channel", "role", "phase", "policy",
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
            _ => {}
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

fn emit(cx: &LateContext<'_>, span: rustc_span::Span, owner: &str, field_name: &str, word: &str) {
    let hint = if word == "triple" {
        "use `crate::target_triple::TargetTriple`"
    } else {
        "use a typed domain enum (with `Serialize`/`Deserialize` if persisted or serialized)"
    };
    let message = format!(
        "{owner} `{field_name}` names the closed set `{word}` with a stringly type; {hint} (#3553)"
    );
    cx.opt_span_lint(
        BAN_STRINGLY_CLOSED_SET_STRUCT_FIELD,
        Some(span),
        DiagDecorator(move |diag| {
            diag.primary_message(message);
        }),
    );
}
