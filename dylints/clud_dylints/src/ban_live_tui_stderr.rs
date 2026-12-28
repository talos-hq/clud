use rustc_ast::token::TokenKind;
use rustc_ast::tokenstream::{TokenStream, TokenTree};
use rustc_ast::{Expr, ExprKind, Item, ItemKind, MacCall, Path, UseTree, UseTreeKind};
use rustc_errors::DiagDecorator;
use rustc_lint::{EarlyContext, EarlyLintPass, LintContext};
use rustc_span::{FileName, RemapPathScopeComponents, Span};

dylint_linting::declare_pre_expansion_lint! {
    /// ### What it does
    ///
    /// Enforces two live-TUI terminal-ownership boundaries across `clud` (#3394):
    ///
    /// 1. Confines `enable_raw_mode` to `crates/clud-bin/src/loop_console.rs`
    ///    (`loop_console::RawModeGuard`), so every raw-mode entry pairs with
    ///    `StderrGuard` and restores cooked mode before flushing deferred stderr.
    /// 2. Bans raw `eprint!` / `eprintln!` and `io::stderr()` inside protected
    ///    live-TUI, PTY pump, provider bridge, voice, toast, and background
    ///    worker modules so background threads cannot scribble across an active
    ///    child TUI.
    ///
    /// ### Why is this bad?
    ///
    /// Writing raw bytes to `stderr` while an interactive child TUI owns the
    /// terminal paints directly at the child's cursor (e.g. inside Claude Code's
    /// prompt box) and leaves unrepainted corruption (#3384).
    pub BAN_LIVE_TUI_STDERR,
    Deny,
    "route live-TUI/background stderr through loop_console::diagnostic! or ToastSink, and confine enable_raw_mode to loop_console::RawModeGuard (#3394)"
}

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

/// The only production file permitted to invoke `enable_raw_mode` directly.
fn is_raw_mode_owner(path: &str) -> bool {
    path == "crates/clud-bin/src/loop_console.rs"
}

/// Live-TUI, PTY pump, bridge, toast, voice, and background modules where raw
/// `eprint!` / `eprintln!` / `io::stderr()` bypass `StderrGuard` and corrupt
/// active interactive TUIs.
fn is_live_tui_protected(path: &str) -> bool {
    if matches!(
        path,
        "crates/clud-bin/src/session.rs"
            | "crates/clud-bin/src/session_output.rs"
            | "crates/clud-bin/src/session_stdin.rs"
            | "crates/clud-bin/src/codex_bridge.rs"
            | "crates/clud-bin/src/codex_runtime.rs"
            | "crates/clud-bin/src/codex_upstream.rs"
            | "crates/clud-bin/src/codex_pipeline.rs"
            | "crates/clud-bin/src/codex_history.rs"
            | "crates/clud-bin/src/codex_sse.rs"
            | "crates/clud-bin/src/codex_translate.rs"
            | "crates/clud-bin/src/cpu_banner.rs"
            | "crates/clud-bin/src/wedge_watchdog.rs"
            | "crates/clud-bin/src/cache_heartbeat.rs"
            | "crates/clud-bin/src/sync/watchdog.rs"
    ) {
        return true;
    }
    if path.starts_with("crates/clud-bin/src/codex_bridge/")
        || path.starts_with("crates/clud-bin/src/voice/")
        || path.starts_with("crates/clud-bin/src/toast/")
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
            "voice.rs" | "console_input.rs" | "runner_execution.rs" | "attach_input.rs"
        ] | [
            "crates",
            "clud-bin",
            "src",
            "platform",
            "unix" | "windows" | "linux" | "macos",
            "dnd",
            ..
        ]
    )
}

/// Modules where panicking `eprint!` / `eprintln!` is banned (#3394, #3583).
/// `loop_console.rs` keeps `io::stderr()` permitted for crossterm and its
/// fallible `writeln!` helper, but must never invoke raw `eprint!`/`eprintln!`.
fn is_raw_eprint_banned(path: &str) -> bool {
    is_live_tui_protected(path) || is_raw_mode_owner(path)
}

fn raw_eprint_message(name: &str, rel: &str) -> String {
    if is_raw_mode_owner(rel) {
        format!(
            "raw `{name}!` in `loop_console.rs` panics on EIO/EPIPE during Drop; use the fallible `writeln!(io::stderr().lock(), ...)` helper instead (#3583)"
        )
    } else {
        format!(
            "raw `{name}!` in live-TUI/background module `{rel}`; use `crate::loop_console::diagnostic!` or `ToastSink` (#3394)"
        )
    }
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

fn rel_path(context: &EarlyContext<'_>, span: Span) -> Option<String> {
    repo_relative(&source_filename(context, span))
}

fn emit(context: &EarlyContext<'_>, span: Span, message: String) {
    context.opt_span_lint(
        BAN_LIVE_TUI_STDERR,
        Some(span),
        DiagDecorator(|diag| {
            diag.primary_message(message);
        }),
    );
}

fn path_ends_with(path: &Path, tail: &str) -> bool {
    path.segments
        .last()
        .is_some_and(|seg| seg.ident.name.as_str() == tail)
}

fn is_io_stderr_path(path: &Path) -> bool {
    let names: Vec<&str> = path
        .segments
        .iter()
        .map(|seg| seg.ident.name.as_str())
        .collect();
    matches!(names.as_slice(), [.., "io", "stderr"])
}

fn check_use_tree(context: &EarlyContext<'_>, tree: &UseTree, rel: &str, under_io: bool) {
    if !is_raw_mode_owner(rel) && path_ends_with(&tree.prefix, "enable_raw_mode") {
        emit(
            context,
            tree.span(),
            "direct `enable_raw_mode` import outside `loop_console.rs`; use `crate::loop_console::RawModeGuard::enter()` (#3394)".to_string(),
        );
        return;
    }
    let imports_stderr =
        is_io_stderr_path(&tree.prefix) || (under_io && path_ends_with(&tree.prefix, "stderr"));
    if is_live_tui_protected(rel) && imports_stderr {
        emit(
            context,
            tree.span(),
            format!(
                "direct `io::stderr` import in live-TUI/background module `{rel}`; use `crate::loop_console::diagnostic!` or `ToastSink` (#3394)"
            ),
        );
        return;
    }
    let next_under_io = under_io || path_ends_with(&tree.prefix, "io");
    if let UseTreeKind::Nested { items, .. } = &tree.kind {
        for child in items {
            check_use_tree(context, &child.inner, rel, next_under_io);
        }
    }
}

fn check_macro_tokens(context: &EarlyContext<'_>, span: Span, tokens: &TokenStream, rel: &str) {
    let trees: Vec<&TokenTree> = tokens.iter().collect();
    for (index, tree) in trees.iter().enumerate() {
        let token = match tree {
            TokenTree::Token(token, _) => token,
            TokenTree::Delimited(_, _, _, inner) => {
                check_macro_tokens(context, span, inner, rel);
                continue;
            }
        };
        let TokenKind::Ident(name, _) = token.kind else {
            continue;
        };
        let name = name.as_str();
        if !is_raw_mode_owner(rel) && name == "enable_raw_mode" {
            emit(
                context,
                span,
                "direct `enable_raw_mode` call outside `loop_console.rs`; use `crate::loop_console::RawModeGuard::enter()` (#3394)".to_string(),
            );
            return;
        }
        let next_is_bang = matches!(
            trees.get(index + 1),
            Some(TokenTree::Token(t, _)) if t.kind == TokenKind::Bang
        );
        if is_raw_eprint_banned(rel) && matches!(name, "eprint" | "eprintln") && next_is_bang {
            emit(context, span, raw_eprint_message(name, rel));
            return;
        }
        let next_is_sep = matches!(
            trees.get(index + 1),
            Some(TokenTree::Token(t, _)) if t.kind == TokenKind::PathSep
        );
        let next_next_is_stderr = matches!(
            trees.get(index + 2),
            Some(TokenTree::Token(t, _))
                if matches!(t.kind, TokenKind::Ident(sym, _) if sym.as_str() == "stderr")
        );
        if is_live_tui_protected(rel) && name == "io" && next_is_sep && next_next_is_stderr {
            emit(
                context,
                span,
                format!(
                    "direct `io::stderr` access in live-TUI/background module `{rel}`; use `crate::loop_console::diagnostic!` or `ToastSink` (#3394)"
                ),
            );
            return;
        }
    }
}

impl EarlyLintPass for BanLiveTuiStderr {
    fn check_item(&mut self, context: &EarlyContext<'_>, item: &Item) {
        if let ItemKind::Use(ref tree) = item.kind {
            if let Some(rel) = rel_path(context, item.span) {
                check_use_tree(context, tree, &rel, false);
            }
        }
    }

    fn check_mac(&mut self, context: &EarlyContext<'_>, mac: &MacCall) {
        let Some(rel) = rel_path(context, mac.span()) else {
            return;
        };
        if let Some(tail) = mac.path.segments.last().map(|s| s.ident.name.as_str()) {
            if matches!(tail, "eprint" | "eprintln") && is_raw_eprint_banned(&rel) {
                emit(context, mac.span(), raw_eprint_message(tail, &rel));
                return;
            }
        }
        check_macro_tokens(context, mac.span(), &mac.args.tokens, &rel);
    }

    fn check_expr(&mut self, context: &EarlyContext<'_>, expr: &Expr) {
        let ExprKind::Path(_, path) = &expr.kind else {
            return;
        };
        let Some(rel) = rel_path(context, expr.span) else {
            return;
        };
        if !is_raw_mode_owner(&rel) && path_ends_with(path, "enable_raw_mode") {
            emit(
                context,
                expr.span,
                "direct `enable_raw_mode` call outside `loop_console.rs`; use `crate::loop_console::RawModeGuard::enter()` (#3394)".to_string(),
            );
            return;
        }
        if is_live_tui_protected(&rel) && is_io_stderr_path(path) {
            emit(
                context,
                expr.span,
                format!(
                    "direct `io::stderr` access in live-TUI/background module `{rel}`; use `crate::loop_console::diagnostic!` or `ToastSink` (#3394)"
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{is_live_tui_protected, is_raw_eprint_banned, is_raw_mode_owner, repo_relative};

    #[test]
    fn raw_mode_is_confined_to_loop_console() {
        assert!(is_raw_mode_owner("crates/clud-bin/src/loop_console.rs"));
        assert!(!is_raw_mode_owner("crates/clud-bin/src/session.rs"));
        assert!(!is_raw_mode_owner("crates/clud-bin/src/selector.rs"));
        assert!(!is_raw_mode_owner("crates/clud-bin/src/daemon/entry.rs"));
    }

    #[test]
    fn live_tui_protected_modules_match_expected_boundaries() {
        for path in [
            "crates/clud-bin/src/session.rs",
            "crates/clud-bin/src/codex_bridge.rs",
            "crates/clud-bin/src/codex_bridge/codex_chat.rs",
            "crates/clud-bin/src/voice/mode.rs",
            "crates/clud-bin/src/toast/text_tier.rs",
            "crates/clud-bin/src/wedge_watchdog.rs",
            "crates/clud-bin/src/sync/watchdog.rs",
            "crates/clud-bin/src/platform/windows/voice.rs",
            "crates/clud-bin/src/platform/windows/console_input.rs",
            "crates/clud-bin/src/platform/windows/dnd/console_drop_target.rs",
        ] {
            assert!(is_live_tui_protected(path), "{path} should be protected");
            assert!(
                is_raw_eprint_banned(path),
                "{path} should ban raw eprint!/eprintln!"
            );
        }
        assert!(
            !is_live_tui_protected("crates/clud-bin/src/loop_console.rs"),
            "loop_console.rs must keep io::stderr() permitted for crossterm and fallible writeln!"
        );
        assert!(
            is_raw_eprint_banned("crates/clud-bin/src/loop_console.rs"),
            "loop_console.rs must ban panicking eprint!/eprintln! (#3583)"
        );
        for path in [
            "crates/clud-bin/src/main.rs",
            "crates/clud-bin/src/daemon/entry.rs",
            "crates/clud-bin/src/codex_auth.rs",
        ] {
            assert!(
                !is_live_tui_protected(path),
                "{path} should not be in live-TUI stderr ban"
            );
            assert!(
                !is_raw_eprint_banned(path),
                "{path} should not ban raw eprint!/eprintln!"
            );
        }
    }

    #[test]
    fn repo_relative_normalizes_separators() {
        assert_eq!(
            repo_relative(r"C:\repo\crates\clud-bin\src\session.rs").as_deref(),
            Some("crates/clud-bin/src/session.rs")
        );
    }
}
