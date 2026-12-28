use rustc_ast::token::LitKind;
use rustc_ast::{Expr, ExprKind, Item, ItemKind, Path, UseTree, UseTreeKind};
use rustc_errors::DiagDecorator;
use rustc_lint::{EarlyContext, EarlyLintPass, LintContext};
use rustc_span::{FileName, RemapPathScopeComponents, Span};

dylint_linting::declare_pre_expansion_lint! {
    /// ### What it does
    ///
    /// Enforces a single narrow `lokr` boundary (`crates/clud-bin/src/secret_prompt/`,
    /// `crates/clud-bin/src/secrets_catalog.rs`, and their host transport helpers under
    /// `crates/clud-bin/src/platform/{unix,windows,linux,macos}/{lokr_session,sudo_broker,sudo_cache}.rs`)
    /// for all privilege elevation (`sudo` / `gsudo` / `doas` / `pkexec`), OS keyring /
    /// ad-hoc secret-prompt crates (`keyring`, `secret_service`, `rpassword`, `rprompt`),
    /// and direct `lokr::*` crate calls (#3103).
    ///
    /// ### Why is this bad?
    ///
    /// Direct `sudo` spawning, ad-hoc password prompts, or scattered OS keyring calls
    /// bypass `lokr`'s zeroized masked UI, auditability, and fail-closed test guards.
    pub ENFORCE_LOKR_BOUNDARY,
    Deny,
    "route sudo elevation, OS keyring access, and secret prompts exclusively through clud's lokr boundary (#3103)"
}

/// Crates whose direct use is prohibited outside the lokr boundary.
const BANNED_CRATES: &[&str] = &["keyring", "secret_service", "rpassword", "rprompt", "lokr"];

/// Elevation executables that must never be spawned or resolved outside the lokr boundary.
const ELEVATION_BINARIES: &[&str] = &["sudo", "sudo.exe", "gsudo", "gsudo.exe", "doas", "pkexec"];

/// Callee method/function names that take an executable name as their first literal argument.
const SPAWN_CALLEES: &[&str] = &["new", "which", "which_in"];

fn repo_relative(filename: &str) -> Option<String> {
    let normalized = filename.replace('\\', "/");
    ["crates/", "testbins/"]
        .iter()
        .filter_map(|marker| {
            normalized
                .rfind(marker)
                .filter(|&i| i == 0 || normalized[..i].ends_with('/'))
                .map(|i| &normalized[i..])
        })
        .min_by_key(|path| path.len())
        .map(str::to_owned)
}

/// Whether `path` (repo-relative) is inside the narrow `lokr` boundary.
fn is_boundary(path: &str) -> bool {
    if path == "crates/clud-bin/src/secret_prompt.rs"
        || path.starts_with("crates/clud-bin/src/secret_prompt/")
        || path == "crates/clud-bin/src/secrets_catalog.rs"
        || path == "crates/clud-bin/src/tools/sudo/manifest.rs"
    {
        return true;
    }
    let parts: Vec<&str> = path.split('/').collect();
    matches!(
        parts.as_slice(),
        [
            "crates",
            "clud-bin",
            "src",
            "platform",
            "unix" | "windows" | "linux" | "macos",
            "lokr_session.rs" | "sudo_broker.rs" | "sudo_cache.rs"
        ]
    )
}

fn is_elevation_binary(literal: &str) -> bool {
    let basename = literal
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(literal)
        .to_ascii_lowercase();
    ELEVATION_BINARIES.contains(&basename.as_str())
}

fn source_filename(context: &EarlyContext<'_>, span: Span) -> String {
    match context.sess().source_map().span_to_filename(span) {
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
    }
}

fn outside_boundary(context: &EarlyContext<'_>, span: Span) -> bool {
    let filename = source_filename(context, span);
    let Some(rel) = repo_relative(&filename) else {
        return false;
    };
    !is_boundary(&rel)
}

fn emit(context: &EarlyContext<'_>, span: Span, detail: String) {
    if !outside_boundary(context, span) {
        return;
    }
    context.opt_span_lint(
        ENFORCE_LOKR_BOUNDARY,
        Some(span),
        DiagDecorator(|diag| {
            diag.primary_message(format!(
                "{detail}; route sudo, keyring, and secret prompts through `clud::secret_prompt` / `clud::secrets_catalog` (#3103)"
            ));
        }),
    );
}

fn banned_crate_root(path: &Path) -> Option<&'static str> {
    let mut segments = path.segments.iter();
    let first = segments.next()?;
    let root = if first.ident.name.as_str() == "{{root}}" {
        segments.next()?
    } else {
        first
    };
    // Only flag multi-segment paths (e.g. `keyring::Entry`, `::lokr::scan`)
    // so local variables named `lokr` or `keyring` are never false positives.
    segments.next()?;
    let name = root.ident.name.as_str();
    BANNED_CRATES.iter().copied().find(|&banned| banned == name)
}

fn check_use_tree(context: &EarlyContext<'_>, tree: &UseTree) {
    if let Some(root) = banned_crate_root(&tree.prefix) {
        emit(
            context,
            tree.span(),
            format!("direct import from `{root}` is outside the lokr boundary"),
        );
        return;
    }
    if let UseTreeKind::Nested { items, .. } = &tree.kind {
        // Also catch `use keyring::{Entry};` where prefix has 1 segment.
        if let Some(first) = tree.prefix.segments.first() {
            let name = first.ident.name.as_str();
            if let Some(&banned) = BANNED_CRATES.iter().find(|&&b| b == name) {
                emit(
                    context,
                    tree.span(),
                    format!("direct import from `{banned}` is outside the lokr boundary"),
                );
                return;
            }
        }
        for child in items {
            check_use_tree(context, &child.inner);
        }
    }
}

fn first_string_literal(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::Lit(lit) if lit.kind == LitKind::Str => Some(lit.symbol.as_str().to_owned()),
        _ => None,
    }
}

fn callee_tail(expr: &Expr) -> Option<&str> {
    match &expr.kind {
        ExprKind::Path(_, path) => path.segments.last().map(|seg| seg.ident.name.as_str()),
        _ => None,
    }
}

impl EarlyLintPass for EnforceLokrBoundary {
    fn check_item(&mut self, context: &EarlyContext<'_>, item: &Item) {
        if let ItemKind::Use(ref tree) = item.kind {
            check_use_tree(context, tree);
        }
    }

    fn check_expr(&mut self, context: &EarlyContext<'_>, expr: &Expr) {
        match &expr.kind {
            ExprKind::Path(_, path) => {
                if let Some(banned) = banned_crate_root(path) {
                    emit(
                        context,
                        expr.span,
                        format!("direct `{banned}::...` access is outside the lokr boundary"),
                    );
                }
            }
            ExprKind::Call(callee, args) => {
                if let Some(tail) = callee_tail(callee) {
                    if SPAWN_CALLEES.contains(&tail) {
                        if let Some(arg) = args.first() {
                            if let Some(lit) = first_string_literal(arg) {
                                if is_elevation_binary(&lit) {
                                    emit(
                                        context,
                                        expr.span,
                                        format!(
                                            "direct elevation executable `{lit}` is outside the lokr boundary"
                                        ),
                                    );
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{is_boundary, is_elevation_binary, repo_relative};

    #[test]
    fn narrow_lokr_boundary_paths_are_allowed() {
        assert!(is_boundary("crates/clud-bin/src/secret_prompt.rs"));
        assert!(is_boundary("crates/clud-bin/src/secret_prompt/lokr.rs"));
        assert!(is_boundary("crates/clud-bin/src/secret_prompt/sudo.rs"));
        assert!(is_boundary("crates/clud-bin/src/secrets_catalog.rs"));
        assert!(is_boundary("crates/clud-bin/src/tools/sudo/manifest.rs"));
        assert!(is_boundary(
            "crates/clud-bin/src/platform/unix/lokr_session.rs"
        ));
        assert!(is_boundary(
            "crates/clud-bin/src/platform/windows/sudo_broker.rs"
        ));
        assert!(is_boundary(
            "crates/clud-bin/src/platform/unix/sudo_cache.rs"
        ));
    }

    #[test]
    fn everything_outside_the_boundary_is_rejected() {
        assert!(!is_boundary("crates/clud-bin/src/main.rs"));
        assert!(!is_boundary("crates/clud-bin/src/provider_auth.rs"));
        assert!(!is_boundary(
            "crates/clud-bin/src/platform/unix/provider_auth.rs"
        ));
        assert!(!is_boundary("crates/clud-bin/src/daemon/mod.rs"));
        assert!(!is_boundary("crates/clud-bin/src/tools/sudo/mod.rs"));
        assert!(!is_boundary("crates/tap/src/lib.rs"));
    }

    #[test]
    fn elevation_binaries_are_recognized_across_paths_and_case() {
        assert!(is_elevation_binary("sudo"));
        assert!(is_elevation_binary("/usr/bin/sudo"));
        assert!(is_elevation_binary("C:\\Windows\\System32\\sudo.exe"));
        assert!(is_elevation_binary("GSUDO"));
        assert!(is_elevation_binary("pkexec"));
        assert!(is_elevation_binary("doas"));
        assert!(!is_elevation_binary("git"));
        assert!(!is_elevation_binary("clud"));
    }

    #[test]
    fn repo_relative_normalizes_separators() {
        assert_eq!(
            repo_relative(r"C:\repo\crates\clud-bin\src\main.rs").as_deref(),
            Some("crates/clud-bin/src/main.rs")
        );
        assert_eq!(repo_relative("/repo/dylints/x/src/lib.rs"), None);
    }
}
