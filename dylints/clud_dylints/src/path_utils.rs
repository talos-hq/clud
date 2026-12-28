//! Shared source-path and HIR def-path helpers for anti-stringly Dylint lints (#3553).

use rustc_lint::{LateContext, LintContext};
use rustc_span::symbol::Symbol;
use rustc_span::{FileName, RemapPathScopeComponents, Span};

/// The source filename of `span`, with `\` normalized to `/`.
pub(crate) fn normalized_filename(cx: &LateContext<'_>, span: Span) -> String {
    let filename = match cx.sess().source_map().span_to_filename(span) {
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
    filename.replace('\\', "/")
}

/// Whether `path` ends with the given segments (comparing symbol text).
pub(crate) fn path_ends_with(path: &[Symbol], expected: &[&str]) -> bool {
    path.len() >= expected.len()
        && path[path.len() - expected.len()..]
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual.as_str() == *expected)
}

/// Whether `normalized` is a UI test fixture or a production source file under
/// `crates/*/src/**` (excluding test modules/files).
pub(crate) fn is_ui_or_production_src(normalized: &str) -> bool {
    if normalized.starts_with("ui/") || normalized.contains("/ui/") {
        return true;
    }
    let in_crates_src = (normalized.contains("/crates/") || normalized.starts_with("crates/"))
        && normalized.contains("/src/");
    if !in_crates_src {
        return false;
    }
    let is_test_file = normalized.ends_with("_tests.rs")
        || normalized.ends_with("_test.rs")
        || normalized.ends_with("/tests.rs")
        || normalized.contains("/tests/");
    !is_test_file
}

/// Whether `normalized` is inside a crate's `src/platform/` boundary.
pub(crate) fn is_platform_file(normalized: &str) -> bool {
    normalized.contains("/src/platform/") || normalized.starts_with("src/platform/")
}
