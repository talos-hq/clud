"""Unit tests for `ci/suite_check.py` (TEST-001 / TEST-002 non-zero suite verification)."""

from __future__ import annotations

from pathlib import Path

from ci import suite_check


def test_suite_check_passes_when_rust_and_pytest_executed_tests(tmp_path: Path) -> None:
    (tmp_path / "rust-clud-bin.log").write_text(
        "running 3 tests\n"
        "test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out\n",
        encoding="utf-8",
    )
    (tmp_path / "rust-tap.log").write_text(
        "running 2 tests\n"
        "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
        encoding="utf-8",
    )
    (tmp_path / "pytest-unit.xml").write_text(
        '<testsuites><testsuite tests="5" failures="0" errors="0" skipped="1"/></testsuites>',
        encoding="utf-8",
    )
    assert suite_check.main(["--suite", "unit", "--shard", "all", "--logs-dir", str(tmp_path)]) == 0


def test_suite_check_rejects_zero_executed_pytest_suite(tmp_path: Path) -> None:
    (tmp_path / "pytest-integration.xml").write_text(
        '<testsuites><testsuite tests="0" failures="0" errors="0" skipped="0"/></testsuites>',
        encoding="utf-8",
    )
    assert (
        suite_check.main(["--suite", "integration", "--shard", "all", "--logs-dir", str(tmp_path)])
        == 1
    )


def test_suite_check_rejects_wholly_skipped_pytest_suite(tmp_path: Path) -> None:
    (tmp_path / "pytest-harness.xml").write_text(
        '<testsuites><testsuite tests="4" failures="0" errors="0" skipped="4"/></testsuites>',
        encoding="utf-8",
    )
    assert (
        suite_check.main(["--suite", "harness", "--shard", "all", "--logs-dir", str(tmp_path)])
        == 1
    )


def test_suite_check_rejects_zero_executed_rust_harness(tmp_path: Path) -> None:
    (tmp_path / "cargo-test-unit.log").write_text(
        "running 0 tests\n"
        "test result: ok. 0 passed; 0 failed; 2 ignored; 0 measured; 0 filtered out\n",
        encoding="utf-8",
    )
    assert (
        suite_check.main(["--suite", "unit", "--shard", "rust", "--logs-dir", str(tmp_path)]) == 1
    )


def test_suite_check_rejects_missing_report_files(tmp_path: Path) -> None:
    assert (
        suite_check.main(["--suite", "unit", "--shard", "py1of3", "--logs-dir", str(tmp_path)])
        == 1
    )
    assert (
        suite_check.main(["--suite", "unit", "--shard", "rust", "--logs-dir", str(tmp_path)]) == 1
    )
