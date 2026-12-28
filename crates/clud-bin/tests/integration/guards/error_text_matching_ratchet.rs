//! Zero-ceiling guard pinning production error/reason text-matching at 0
//! across all workspace crates (#3553).

use super::{collect_production_sources, workspace_root};

const FORBIDDEN_PATTERNS: &[(&str, &str)] = &[
    (
        ".to_string().contains(",
        "match on a typed error enum instead of `.to_string().contains(...)`",
    ),
    (
        "stderr.contains(",
        "classify structured exit/error codes instead of `stderr.contains(...)`",
    ),
    (
        "error.starts_with(",
        "return a typed error enum instead of `error.starts_with(...)`",
    ),
    (
        "reason.contains(",
        "carry a typed refusal/error enum variant instead of `reason.contains(...)`",
    ),
    (
        "reason.starts_with(",
        "carry a typed refusal/error enum variant instead of `reason.starts_with(...)`",
    ),
    (
        "reason.to_ascii_lowercase().contains(",
        "carry a typed error kind enum instead of `reason.to_ascii_lowercase().contains(...)`",
    ),
    (
        "failure.kind.as_str()",
        "match `ProviderFailureKind` variants directly instead of `failure.kind.as_str()`",
    ),
];

fn find_violations(body: &str) -> Vec<(usize, &'static str, &'static str)> {
    let prod = super::cfg_test_strip::strip_cfg_test_items(body);
    let mut hits = Vec::new();
    for (idx, line) in prod.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") {
            continue;
        }
        for &(needle, advice) in FORBIDDEN_PATTERNS {
            if line.contains(needle) {
                hits.push((idx + 1, needle, advice));
            }
        }
    }
    hits
}

#[test]
fn production_error_text_matching_stays_at_zero() {
    let crates_dir = workspace_root().join("crates");
    if !crates_dir.is_dir() {
        return;
    }
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&crates_dir)
        .into_iter()
        .flatten()
        .flatten()
    {
        let src = entry.path().join("src");
        if src.is_dir() {
            collect_production_sources(&src, &mut files);
        }
    }
    assert!(
        files.len() >= 100,
        "walker found only {} production source files; it is not reaching the workspace",
        files.len()
    );
    let mut violations = Vec::new();
    for path in files {
        let Ok(body) = std::fs::read_to_string(&path) else {
            continue;
        };
        let rel = clud::path_norm::display_slash(path.strip_prefix(&crates_dir).unwrap_or(&path));
        for (line, needle, advice) in find_violations(&body) {
            violations.push(format!(
                "  crates/{rel}:{line}: found `{needle}` — {advice}"
            ));
        }
    }
    assert!(
        violations.is_empty(),
        "production error/reason text-matching ratchet (ceiling: 0) violated (#3553):\n{}",
        violations.join("\n")
    );
}

#[test]
fn error_text_matching_detector_catches_prod_and_ignores_cfg_test() {
    let snippet = r#"
        #[cfg(test)]
        fn test_helper(reason: &str) -> bool {
            reason.contains("grace period")
        }

        // reason.starts_with("origin mismatch")
        fn prod_bad(reason: &str) -> bool {
            reason.contains("grace period")
        }

        #[cfg(test)]
        mod tests {
            fn t(err: std::io::Error) {
                assert!(err.to_string().contains("boom"));
            }
        }
    "#;
    let hits = find_violations(snippet);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].1, "reason.contains(");
}
