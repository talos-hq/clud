"""Unit tests for `ci/render_test_summary.py` (JUnit + Rust libtest summary renderer)."""

from __future__ import annotations

from pathlib import Path

import pytest

from ci import render_test_summary


def test_renders_pytest_testsuites_counts_failures_ansi_and_top_slowest(tmp_path: Path) -> None:
    logs_dir = tmp_path / "logs"
    logs_dir.mkdir()
    long_trace = "\n".join(
        [f"\x1b[31mframe {i}: detail " + ("x" * 60) + "\x1b[0m" for i in range(12)]
    )
    (logs_dir / "pytest-unit.xml").write_text(
        '<?xml version="1.0" encoding="utf-8"?>\n'
        "<testsuites>\n"
        '  <testsuite name="pytest" tests="5" failures="1" errors="1" skipped="1" time="4.750">\n'
        '    <testcase classname="tests.test_b" name="test_tie" time="1.500"/>\n'
        '    <testcase classname="tests.test_a" name="test_tie" time="1.500"/>\n'
        '    <testcase classname="tests.test_fast" name="test_skip" time="0.001">'
        '<skipped message="skip me"/></testcase>\n'
        '    <testcase classname="tests.test_fail" name="test_boom" time="0.750">'
        f'<failure message="\x1b[31mAssertionError: bad\x1b[0m">{long_trace}</failure>'
        "</testcase>\n"
        '    <testcase classname="tests.test_err" name="test_setup" time="1.000">'
        '<error message="RuntimeError: setup failed">setup traceback line 1</error>'
        "</testcase>\n"
        "  </testsuite>\n"
        "</testsuites>\n",
        encoding="utf-8",
    )

    report = render_test_summary.build_report(
        logs_dir=logs_dir,
        junit_paths=[],
        rust_log_paths=[],
        title="Unit Test Summary",
        top_n=3,
        trace_lines=4,
    )
    md = render_test_summary.render_markdown(report, top_n=3)

    assert "## Unit Test Summary" in md
    assert "| pytest-unit | 2 | 1 | 1 | 1 | 4.75s |" in md
    assert "| **Total** | **2** | **1** | **1** | **1** | **4.75s** |" in md
    assert "### Failures" in md
    assert "AssertionError: bad" in md
    assert "RuntimeError: setup failed" in md
    assert "\x1b[" not in md

    # Failure trace excerpt is bounded by trace_lines and max chars.
    boom_failure = next(f for f in report.failures if "test_boom" in f.test_id)
    assert len(boom_failure.excerpt.splitlines()) <= 5
    assert len(boom_failure.excerpt) <= render_test_summary.MAX_EXCERPT_CHARS + 32

    # Deterministic tie-breaking: (-duration_seconds, classname, name).
    assert [(c.classname, c.name, c.duration_seconds) for c in report.slowest] == [
        ("tests.test_a", "test_tie", 1.5),
        ("tests.test_b", "test_tie", 1.5),
        ("tests.test_err", "test_setup", 1.0),
    ]
    assert "### Top 3 Slowest Tests" in md
    assert "tests.test_a::test_tie" in md


def test_renders_bare_namespaced_testsuite_and_attribute_only_fallback(tmp_path: Path) -> None:
    bare = tmp_path / "bare.xml"
    bare.write_text(
        '<ns:testsuite xmlns:ns="http://example.com/junit" name="custom-suite" '
        'tests="2" failures="0" errors="0" skipped="0" time="0.50">\n'
        '  <ns:testcase classname="pkg.mod" name="test_one" time="0.20"/>\n'
        '  <ns:testcase classname="pkg.mod" name="test_two" time="0.30"/>\n'
        "</ns:testsuite>\n",
        encoding="utf-8",
    )
    attrs_only = tmp_path / "attrs.xml"
    attrs_only.write_text(
        '<testsuite name="pytest" tests="5" failures="1" errors="0" skipped="2" time="1.25"/>\n',
        encoding="utf-8",
    )

    report = render_test_summary.build_report(
        logs_dir=None,
        junit_paths=[bare, attrs_only],
        rust_log_paths=[],
        title="Custom",
        top_n=25,
        trace_lines=6,
    )
    by_name = {s.name: s for s in report.suites}
    assert by_name["custom-suite"].passed == 2
    assert by_name["custom-suite"].failed == 0
    assert by_name["attrs"].passed == 2
    assert by_name["attrs"].failed == 1
    assert by_name["attrs"].skipped == 2
    assert [c.name for c in report.slowest] == ["test_two", "test_one"]


def test_renders_rust_logs_and_rolls_up_pty_logs_into_single_row(tmp_path: Path) -> None:
    logs_dir = tmp_path / "logs"
    logs_dir.mkdir()
    (logs_dir / "rust-clud-bin.log").write_text(
        "running 3 tests\n"
        "test alpha ... ok\n"
        "test beta ... FAILED\n"
        "test gamma ... ignored\n"
        "\n"
        "failures:\n"
        "\n"
        "---- beta stdout ----\n"
        "\x1b[31mthread 'beta' panicked at src/lib.rs:10: assertion failed\x1b[0m\n"
        "\n"
        "failures:\n"
        "    beta\n"
        "\n"
        "test result: \x1b[31mFAILED\x1b[0m. 1 passed; 1 failed; 1 ignored; 0 measured; "
        "0 filtered out; finished in 2.50s\n",
        encoding="utf-8",
    )
    (logs_dir / "rust-pty-pty__first.log").write_text(
        "running 1 test\n"
        "test pty::first ... \x1b[32mok\x1b[0m\n"
        "test result: \x1b[32mok\x1b[0m. 1 passed; 0 failed; 0 ignored; 0 measured; "
        "0 filtered out; finished in 0.40s\n",
        encoding="utf-8",
    )
    (logs_dir / "rust-pty-pty__second.log").write_text(
        "running 1 test\n"
        "test pty::second ... FAILED\n"
        "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; "
        "0 filtered out; finished in 0.60s\n",
        encoding="utf-8",
    )

    report = render_test_summary.build_report(
        logs_dir=logs_dir,
        junit_paths=[],
        rust_log_paths=[],
        title="Rust Summary",
        top_n=25,
        trace_lines=6,
    )
    md = render_test_summary.render_markdown(report, top_n=25)

    # Individual rust-pty-*.log files must roll up into one `rust-pty` row.
    suite_names = [s.name for s in report.suites]
    assert suite_names == ["rust-clud-bin", "rust-pty"]
    pty_row = next(s for s in report.suites if s.name == "rust-pty")
    assert (pty_row.passed, pty_row.failed, pty_row.skipped) == (1, 1, 0)
    assert pty_row.duration_seconds == pytest.approx(1.0)

    failure_ids = [f.test_id for f in report.failures]
    assert "beta" in failure_ids
    assert "pty::second" in failure_ids
    assert "assertion failed" in md
    assert "\x1b[" not in md


def test_fail_soft_on_missing_empty_and_malformed_inputs(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    logs_dir = tmp_path / "logs"
    logs_dir.mkdir()
    (logs_dir / "pytest-truncated.xml").write_text("<testsuites><testsuite", encoding="utf-8")
    (logs_dir / "pytest-empty.xml").write_text("", encoding="utf-8")
    (logs_dir / "rust-empty.log").write_text("", encoding="utf-8")

    rc = render_test_summary.main(
        [
            "--logs-dir",
            str(logs_dir),
            "--junit",
            str(tmp_path / "does-not-exist.xml"),
            "--rust-log",
            str(tmp_path / "missing-rust.log"),
            "--title",
            "Broken Artifacts",
        ]
    )
    assert rc == 0
    out = capsys.readouterr().out
    assert "## Broken Artifacts" in out
    assert "### Notes" in out
    assert "pytest-truncated.xml" in out
    assert "does-not-exist.xml" in out
    assert "missing-rust.log" in out


def test_fail_soft_when_logs_dir_does_not_exist(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    rc = render_test_summary.main(
        ["--logs-dir", str(tmp_path / "no-such-dir"), "--title", "Missing Dir"]
    )
    assert rc == 0
    out = capsys.readouterr().out
    assert "## Missing Dir" in out
    assert "### Notes" in out


def test_writes_summary_file_append_and_github_step_summary(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    logs_dir = tmp_path / "logs"
    logs_dir.mkdir()
    (logs_dir / "pytest-unit.xml").write_text(
        '<testsuites><testsuite name="pytest" tests="1" failures="0" errors="0" skipped="0" '
        'time="0.12"><testcase classname="t" name="test_ok" time="0.12"/></testsuite></testsuites>',
        encoding="utf-8",
    )

    summary_file = tmp_path / "out" / "summary.md"
    assert (
        render_test_summary.main(
            [
                "--logs-dir",
                str(logs_dir),
                "--title",
                "First",
                "--summary-file",
                str(summary_file),
            ]
        )
        == 0
    )
    assert "## First" in summary_file.read_text(encoding="utf-8")

    assert (
        render_test_summary.main(
            [
                "--logs-dir",
                str(logs_dir),
                "--title",
                "Second",
                "--summary-file",
                str(summary_file),
                "--append",
            ]
        )
        == 0
    )
    combined = summary_file.read_text(encoding="utf-8")
    assert "## First" in combined
    assert "## Second" in combined

    gh_summary = tmp_path / "gh_step_summary.md"
    gh_summary.write_text("existing header\n", encoding="utf-8")
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(gh_summary))
    assert (
        render_test_summary.main(
            [
                "--logs-dir",
                str(logs_dir),
                "--title",
                "GH Summary",
                "--github-summary",
            ]
        )
        == 0
    )
    gh_text = gh_summary.read_text(encoding="utf-8")
    assert "existing header" in gh_text
    assert "## GH Summary" in gh_text
    assert "| pytest-unit | 1 | 0 | 0 | 0 | 0.12s |" in gh_text
