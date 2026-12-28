//! Source-level shrink-only bidirectional guard ratchets (#3553).
//!
//! Lives inside the single `integration` test harness so `ci/harness_budget.py`
//! stays at one harness binary while running in its own `guards` category.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(super) mod cfg_test_strip;
mod error_text_matching_ratchet;
mod result_string_ratchet;
mod serde_json_value_ratchet;

pub(super) fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

pub(super) fn collect_production_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path
                .file_name()
                .is_some_and(|name| name == "target" || name == "tests")
            {
                continue;
            }
            collect_production_sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if file_name == "tests.rs"
                || file_name.ends_with("_tests.rs")
                || file_name.ends_with("_test.rs")
            {
                continue;
            }
            out.push(path);
        }
    }
}

/// Collect production `.rs` files across `crates/*/src/**`, keyed by normalized
/// path relative to `crates/` (e.g. `"clud-bin/src/backend_bootstrap.rs"`).
pub(super) fn collect_workspace_production_files() -> Option<BTreeMap<String, PathBuf>> {
    let crates_dir = workspace_root().join("crates");
    if !crates_dir.is_dir() {
        return None;
    }
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&crates_dir).ok()?.flatten() {
        let src_dir = entry.path().join("src");
        if src_dir.is_dir() {
            collect_production_sources(&src_dir, &mut files);
        }
    }
    let mut keyed = BTreeMap::new();
    for path in files {
        let rel = clud::path_norm::display_slash(path.strip_prefix(&crates_dir).unwrap_or(&path));
        keyed.insert(rel, path);
    }
    Some(keyed)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct RatchetOutcome {
    pub(super) exceeded: Vec<String>,
    pub(super) stale: Vec<String>,
}

/// Evaluate a bidirectional shrink-only per-module ratchet.
///
/// Unlisted modules default to ceiling `0` (so new modules and `tap` can never
/// silently accrue violations). Any listed module whose actual count drops
/// below its ceiling fails `stale` so slack cannot accumulate.
pub(super) fn evaluate_module_ratchet(
    actual_per_module: &BTreeMap<String, usize>,
    ceilings: &BTreeMap<&str, usize>,
    metric_label: &str,
    table_name: &str,
) -> RatchetOutcome {
    let mut outcome = RatchetOutcome::default();
    for (module, &actual) in actual_per_module {
        let max_allowed = ceilings.get(module.as_str()).copied().unwrap_or(0);
        if actual > max_allowed {
            outcome.exceeded.push(format!(
                "  {module}: found {actual} {metric_label} (ceiling: {max_allowed})"
            ));
        } else if actual < max_allowed {
            outcome.stale.push(format!(
                "  {module}: found {actual} {metric_label}, below ceiling {max_allowed} — \
                 lower `(\"{module}\", {max_allowed})` to `(\"{module}\", {actual})` in {table_name}"
            ));
        }
    }
    for (&module, &max_allowed) in ceilings {
        if !actual_per_module.contains_key(module) {
            outcome.stale.push(format!(
                "  {module}: listed in {table_name} (ceiling: {max_allowed}) but file was not \
                 found under crates/*/src/ — remove the stale entry"
            ));
        }
    }
    outcome
}
