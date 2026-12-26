use super::*;
use kernal_api::platform::fs::TemporaryDirectory;
use std::fs;

fn repo_fixture() -> TemporaryDirectory {
    let dir = TemporaryDirectory::new().unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    dir
}

fn write_lines(dir: &Path, name: &str, line_count: usize, line_len: usize) {
    let mut content = String::with_capacity(line_count * (line_len + 1));
    let line = "x".repeat(line_len);
    for _ in 0..line_count {
        content.push_str(&line);
        content.push('\n');
    }
    fs::write(dir.join(name), content).unwrap();
}

#[test]
fn issue_3521_under_threshold_is_silent() {
    let repo = repo_fixture();
    // 1 byte below the 16 KiB default warn threshold -> completely silent.
    fs::write(
        repo.path().join("AGENTS.md"),
        "a".repeat((DEFAULT_WARN_BYTES - 1) as usize),
    )
    .unwrap();
    let report = inspect_at(repo.path(), DEFAULT_WARN_BYTES);
    assert!(report.is_empty(), "expected silence: {report:?}");
    assert_eq!(format_report(&report, ColorMode::Plain), None);
    assert!(format_doctor_lines(&report).is_empty());
    assert_eq!(doctor_json_warnings(&report), json!([]));
}

#[test]
fn issue_3521_warn_vs_critical_thresholds_and_ansi_colors() {
    let warn_repo = repo_fixture();
    // Exactly at DEFAULT_WARN_BYTES (16 KiB) -> yellow Warn tier.
    let warn_payload = format!("{}\n", "w".repeat((DEFAULT_WARN_BYTES - 1) as usize));
    assert_eq!(warn_payload.len() as u64, DEFAULT_WARN_BYTES);
    fs::write(warn_repo.path().join("AGENTS.md"), &warn_payload).unwrap();

    let warn_report = inspect_at(warn_repo.path(), DEFAULT_WARN_BYTES);
    assert_eq!(warn_report.oversized.len(), 1);
    let w = &warn_report.oversized[0];
    assert_eq!(w.file, "AGENTS.md");
    assert_eq!(w.bytes, DEFAULT_WARN_BYTES);
    assert_eq!(w.lines, 1);
    assert_eq!(w.severity, Severity::Warn);
    assert!(warn_report.divergent_pair.is_none());

    let ansi_warn = format_report(&warn_report, ColorMode::Ansi).expect("warn output");
    assert!(
        ansi_warn.contains(ANSI_YELLOW) && !ansi_warn.contains(ANSI_RED),
        "16 KiB must be yellow: {ansi_warn:?}"
    );
    assert!(ansi_warn.contains("16.0 KiB (16384 bytes, 1 lines)"));
    assert!(ansi_warn.contains("Antigravity ~22 KB, Codex 32 KiB, Claude ~40 KB"));
    assert!(ansi_warn.contains(FIX_PROMPT));

    // One byte under critical (20 KiB - 1) is still yellow Warn.
    let below_crit_repo = repo_fixture();
    fs::write(
        below_crit_repo.path().join("CLAUDE.md"),
        "b".repeat((DEFAULT_CRITICAL_BYTES - 1) as usize),
    )
    .unwrap();
    let below_crit = inspect_at(below_crit_repo.path(), DEFAULT_WARN_BYTES);
    assert_eq!(below_crit.oversized[0].severity, Severity::Warn);

    // Exactly at DEFAULT_CRITICAL_BYTES (20 KiB) -> red Critical tier.
    let crit_repo = repo_fixture();
    write_lines(crit_repo.path(), "CLAUDE.md", 320, 63); // 320 * 64 = 20_480 bytes
    let crit_report = inspect_at(crit_repo.path(), DEFAULT_WARN_BYTES);
    assert_eq!(crit_report.oversized.len(), 1);
    let c = &crit_report.oversized[0];
    assert_eq!(c.file, "CLAUDE.md");
    assert_eq!(c.bytes, DEFAULT_CRITICAL_BYTES);
    assert_eq!(c.lines, 320);
    assert_eq!(c.severity, Severity::Critical);

    let ansi_crit = format_report(&crit_report, ColorMode::Ansi).expect("critical output");
    assert!(
        ansi_crit.contains(ANSI_RED),
        "20 KiB must be red: {ansi_crit:?}"
    );
    assert!(ansi_crit.contains("20.0 KiB (20480 bytes, 320 lines)"));
    assert!(ansi_crit.contains("will be silently truncated at turn 0"));

    // Plain mode emits zero ANSI escape bytes.
    let plain_crit = format_report(&crit_report, ColorMode::Plain).expect("plain output");
    assert!(!plain_crit.contains('\u{1b}'), "{plain_crit:?}");
    assert!(plain_crit.ends_with('\n'));
}

#[test]
fn issue_3521_codex_md_is_inspected() {
    let repo = repo_fixture();
    write_lines(repo.path(), "CODEX.md", 400, 63); // 25_600 bytes
    let report = inspect_at(repo.path(), DEFAULT_WARN_BYTES);
    assert_eq!(report.oversized.len(), 1);
    assert_eq!(report.oversized[0].file, "CODEX.md");
    assert_eq!(report.oversized[0].lines, 400);
    assert_eq!(report.oversized[0].severity, Severity::Critical);
}

#[test]
fn issue_3521_symlink_agents_to_claude_deduplicates_and_warns_once() {
    let repo = repo_fixture();
    let claude = repo.path().join("CLAUDE.md");
    write_lines(repo.path(), "CLAUDE.md", 661, 114); // ~74.2 KiB
    let agents = repo.path().join("AGENTS.md");
    if crate::platform::alias_link::symlink(&claude, &agents).is_err() {
        // Windows hosts without symlink privilege cannot create file symlinks.
        return;
    }

    let report = inspect_at(repo.path(), DEFAULT_WARN_BYTES);
    assert_eq!(
        report.oversized.len(),
        1,
        "symlink pair must warn once: {report:?}"
    );
    assert_eq!(report.oversized[0].file, "CLAUDE.md");
    assert_eq!(
        report.oversized[0].symlinked_from,
        vec!["AGENTS.md".to_string()]
    );
    assert_eq!(
        report.oversized[0].display_name(),
        "CLAUDE.md (symlinked from AGENTS.md)"
    );
    assert!(
        report.divergent_pair.is_none(),
        "symlink pair must not be flagged as divergent"
    );

    let text = format_report(&report, ColorMode::Plain).expect("report");
    assert!(text.contains("CLAUDE.md (symlinked from AGENTS.md)"));
    assert_eq!(text.matches("[clud]   Fix prompt:").count(), 1);
}

#[test]
fn issue_3521_symlink_claude_to_agents_deduplicates_with_agents_primary() {
    let repo = repo_fixture();
    let agents = repo.path().join("AGENTS.md");
    write_lines(repo.path(), "AGENTS.md", 400, 63);
    let claude = repo.path().join("CLAUDE.md");
    if crate::platform::alias_link::symlink(&agents, &claude).is_err() {
        return;
    }

    let report = inspect_at(repo.path(), DEFAULT_WARN_BYTES);
    assert_eq!(report.oversized.len(), 1);
    assert_eq!(report.oversized[0].file, "AGENTS.md");
    assert_eq!(
        report.oversized[0].symlinked_from,
        vec!["CLAUDE.md".to_string()]
    );
    assert!(report.divergent_pair.is_none());
}

#[test]
fn issue_3521_dangling_symlink_is_ignored_safely() {
    let repo = repo_fixture();
    let missing = repo.path().join("MISSING.md");
    let agents = repo.path().join("AGENTS.md");
    if crate::platform::alias_link::symlink(&missing, &agents).is_err() {
        return;
    }

    let report = inspect_at(repo.path(), DEFAULT_WARN_BYTES);
    assert!(report.is_empty());
}

#[test]
fn issue_3521_pointer_pairs_do_not_trigger_divergent_warning() {
    // Pattern 1: GEN-044 — CLAUDE.md points to @AGENTS.md.
    let gen044 = repo_fixture();
    fs::write(gen044.path().join("AGENTS.md"), "# Agents\nShort rules.\n").unwrap();
    fs::write(gen044.path().join("CLAUDE.md"), "@AGENTS.md\n").unwrap();
    let report = inspect_at(gen044.path(), DEFAULT_WARN_BYTES);
    assert!(
        report.is_empty(),
        "GEN-044 pointer must be silent: {report:?}"
    );

    // Pattern 2: clud's own AGENTS.md pointer redirecting to CLAUDE.md.
    let clud_style = repo_fixture();
    fs::write(
        clud_style.path().join("AGENTS.md"),
        "# AGENTS.md\n\nAgent guidance for this repository lives in [`CLAUDE.md`](CLAUDE.md).\n",
    )
    .unwrap();
    fs::write(
        clud_style.path().join("CLAUDE.md"),
        "# CLAUDE.md\nShort guide.\n",
    )
    .unwrap();
    let report = inspect_at(clud_style.path(), DEFAULT_WARN_BYTES);
    assert!(
        report.is_empty(),
        "short AGENTS.md pointer to CLAUDE.md must not flag drift: {report:?}"
    );
}

#[test]
fn issue_3521_divergent_full_pair_emits_drift_warning_and_single_fix_prompt() {
    // Under-threshold divergent non-pointer pair.
    let small = repo_fixture();
    write_lines(small.path(), "AGENTS.md", 60, 40);
    write_lines(small.path(), "CLAUDE.md", 75, 40);
    let small_report = inspect_at(small.path(), DEFAULT_WARN_BYTES);
    assert!(small_report.oversized.is_empty());
    let pair = small_report
        .divergent_pair
        .as_ref()
        .expect("divergent pair must be flagged");
    assert_eq!(pair.agents_lines, 60);
    assert_eq!(pair.claude_lines, 75);
    assert_eq!(small_report.fix_prompt.as_deref(), Some(FIX_PROMPT));

    let small_text = format_report(&small_report, ColorMode::Plain).expect("text");
    assert!(small_text.contains("separate non-pointer instruction files"));
    assert!(small_text.contains("@AGENTS.md"));
    assert_eq!(small_text.matches("[clud]   Fix prompt:").count(), 1);

    // Oversized + divergent pair: both size warnings AND drift warning, still ONE fix prompt.
    let big = repo_fixture();
    write_lines(big.path(), "AGENTS.md", 300, 63); // 19_200 bytes (Warn)
    write_lines(big.path(), "CLAUDE.md", 400, 63); // 25_600 bytes (Critical)
    let big_report = inspect_at(big.path(), DEFAULT_WARN_BYTES);
    assert_eq!(big_report.oversized.len(), 2);
    assert!(big_report.divergent_pair.is_some());

    let big_text = format_report(&big_report, ColorMode::Plain).expect("text");
    assert_eq!(big_text.matches("[clud] warning:").count(), 3);
    assert_eq!(big_text.matches("[clud]   Fix prompt:").count(), 1);
}

#[test]
fn issue_3521_warn_bytes_zero_opts_out_completely() {
    let repo = repo_fixture();
    write_lines(repo.path(), "AGENTS.md", 500, 80);
    write_lines(repo.path(), "CLAUDE.md", 500, 80);

    // Direct opt-out.
    let disabled = inspect_at(repo.path(), 0);
    assert!(disabled.is_empty(), "warn_bytes=0 must disable guard");
    assert_eq!(format_report(&disabled, ColorMode::Plain), None);

    // Settings-driven opt-out via ~/.clud/settings.json.
    let home = TemporaryDirectory::new().unwrap();
    fs::create_dir_all(home.path().join(".clud")).unwrap();
    fs::write(
        home.path().join(".clud/settings.json"),
        r#"{"repo_docs":{"warn_bytes":0}}"#,
    )
    .unwrap();
    let from_home = inspect_for_home(repo.path(), Some(home.path()));
    assert!(
        from_home.is_empty(),
        "settings repo_docs.warn_bytes=0 must silence guard"
    );

    // Custom higher threshold above file size also silences oversized check.
    fs::write(
        home.path().join(".clud/settings.json"),
        r#"{"repo_docs":{"warn_bytes":100000}}"#,
    )
    .unwrap();
    let custom = inspect_for_home(repo.path(), Some(home.path()));
    assert!(custom.oversized.is_empty());
    assert!(custom.divergent_pair.is_some());
}

#[test]
fn issue_3521_fix_prompt_is_single_line_and_references_gen_044() {
    assert!(!FIX_PROMPT.contains('\n'), "fix prompt must be one line");
    assert!(FIX_PROMPT.contains("16 KiB"));
    assert!(FIX_PROMPT.contains("GEN-044"));
    assert!(FIX_PROMPT.contains("@AGENTS.md"));
    assert!(FIX_PROMPT.contains("docs/"));
    assert!(FIX_PROMPT.contains("docs/knowledge/"));
    assert!(FIX_PROMPT.contains("docs/knowledge/index.md"));
}

#[test]
fn issue_3521_doctor_human_and_json_formats() {
    let repo = repo_fixture();
    write_lines(repo.path(), "CLAUDE.md", 350, 63); // 22_400 bytes -> Critical
    let report = inspect_at(repo.path(), DEFAULT_WARN_BYTES);

    let human = format_doctor_lines(&report);
    assert_eq!(human.len(), 2, "{human:?}");
    assert!(human[0].starts_with("repo doc warning: CLAUDE.md is "));
    assert!(!human[0].contains('\u{1b}'));
    assert!(human[1].contains(FIX_PROMPT));

    let json_items = doctor_json_warnings(&report);
    let arr = json_items.as_array().expect("array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["kind"], "oversized");
    assert_eq!(arr[0]["severity"], "critical");
    assert_eq!(arr[0]["file"], "CLAUDE.md");
    assert_eq!(arr[0]["bytes"], 22_400);
    assert_eq!(arr[0]["lines"], 350);
    assert_eq!(arr[0]["fix_prompt"], FIX_PROMPT);
}

#[test]
fn count_lines_handles_empty_trailing_and_non_trailing_newlines() {
    assert_eq!(count_lines(b""), 0);
    assert_eq!(count_lines(b"one"), 1);
    assert_eq!(count_lines(b"one\n"), 1);
    assert_eq!(count_lines(b"one\ntwo"), 2);
    assert_eq!(count_lines(b"one\ntwo\n"), 2);
}
