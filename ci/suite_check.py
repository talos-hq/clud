"""Verify non-zero executed tests for CI suites (TEST-001 / TEST-002, #3402).

Reads the real test-run outputs emitted by `ci.run_bundle`:
- `logs/rust-*.log` (or `logs/cargo-test-unit.log`) libtest summary lines for Rust unit shards
- `logs/pytest-<suite>.xml` (pytest JUnit XML) for Python test shards

Fails closed when a required report is missing, malformed, executed zero tests
(TEST-002), or skipped every collected test (wholly-skipped TEST-001).
"""

from __future__ import annotations

import argparse
import re
import sys
import xml.etree.ElementTree as ET
from dataclasses import dataclass
from pathlib import Path
from typing import NewType

from ci.run_bundle import parse_shard
from ci.run_tests_plan import TestSuite, parse_test_suite

LIBTEST_RESULT_RE = re.compile(
    r"test result:\s*\w+\.\s*"
    r"(?P<passed>\d+)\s+passed;\s*"
    r"(?P<failed>\d+)\s+failed;\s*"
    r"(?P<ignored>\d+)\s+ignored;"
)


#: Free text naming the logs a count came from, for messages.
LogSource = NewType("LogSource", str)


@dataclass(frozen=True)
class SuiteCounts:
    source: LogSource
    passed: int
    failed: int
    skipped: int

    @property
    def executed(self) -> int:
        return self.passed + self.failed


def parse_cargo_test_log(path: Path) -> SuiteCounts:
    """Sum all libtest `test result:` summary lines in `path`."""
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError as exc:
        raise ValueError(f"cannot read cargo test log {path}: {exc}") from exc
    matches = list(LIBTEST_RESULT_RE.finditer(text))
    if not matches:
        raise ValueError(f"{path}: no libtest 'test result:' summary lines found")
    passed = sum(int(m.group("passed")) for m in matches)
    failed = sum(int(m.group("failed")) for m in matches)
    ignored = sum(int(m.group("ignored")) for m in matches)
    return SuiteCounts(source=LogSource(str(path)), passed=passed, failed=failed, skipped=ignored)


def _int_attr(elem: ET.Element, name: str) -> int:
    raw = elem.get(name)
    if raw is None:
        return 0
    try:
        return int(raw)
    except ValueError as exc:
        raise ValueError(f"invalid integer attribute {name}={raw!r}") from exc


def parse_pytest_junit(path: Path) -> SuiteCounts:
    """Parse pytest's JUnit XML report into executed/skipped counts."""
    try:
        root = ET.parse(path).getroot()
    except (OSError, ET.ParseError) as exc:
        raise ValueError(f"cannot parse pytest JUnit report {path}: {exc}") from exc

    if root.tag == "testsuites":
        suites = list(root.findall("testsuite"))
        if not suites:
            raise ValueError(f"{path}: <testsuites> has no <testsuite> children")
    elif root.tag == "testsuite":
        suites = [root]
    else:
        raise ValueError(f"{path}: unexpected root element <{root.tag}>")

    tests = failures = errors = skipped = 0
    for elem in suites:
        tests += _int_attr(elem, "tests")
        failures += _int_attr(elem, "failures")
        errors += _int_attr(elem, "errors")
        skipped += _int_attr(elem, "skipped")

    failed = failures + errors
    passed = tests - failed - skipped
    if passed < 0:
        raise ValueError(
            f"{path}: malformed JUnit totals (tests={tests}, failed={failed}, skipped={skipped})"
        )
    return SuiteCounts(source=LogSource(str(path)), passed=passed, failed=failed, skipped=skipped)


def parse_rust_logs(logs_dir: Path) -> SuiteCounts:
    """Sum libtest summary lines across `logs/rust-*.log` (or `cargo-test-unit.log`)."""
    candidates = sorted(logs_dir.glob("rust-*.log"))
    if not candidates:
        legacy = logs_dir / "cargo-test-unit.log"
        if legacy.is_file():
            candidates = [legacy]
    if not candidates:
        raise ValueError(f"no Rust harness logs (rust-*.log) found in {logs_dir}")

    passed = failed = ignored = 0
    matched_files = 0
    for path in candidates:
        try:
            text = path.read_text(encoding="utf-8", errors="replace")
        except OSError as exc:
            raise ValueError(f"cannot read cargo test log {path}: {exc}") from exc
        matches = list(LIBTEST_RESULT_RE.finditer(text))
        if not matches:
            continue
        matched_files += 1
        passed += sum(int(m.group("passed")) for m in matches)
        failed += sum(int(m.group("failed")) for m in matches)
        ignored += sum(int(m.group("ignored")) for m in matches)

    if matched_files == 0:
        raise ValueError(
            f"{logs_dir}: no libtest 'test result:' summary lines found in "
            f"{len(candidates)} Rust log(s)"
        )
    return SuiteCounts(
        source=LogSource(f"{logs_dir}/rust-*.log ({matched_files} file(s))"),
        passed=passed,
        failed=failed,
        skipped=ignored,
    )


def check_suite(suite: str, shard_name: str, logs_dir: Path) -> list[str]:
    """Return a list of violation messages; empty list means the suite passed."""
    shard = parse_shard(shard_name)
    is_unit = parse_test_suite(suite) is TestSuite.UNIT
    violations: list[str] = []

    if is_unit and shard.rust:
        try:
            counts = parse_rust_logs(logs_dir)
        except ValueError as exc:
            violations.append(f"TEST-002 (Rust unit): {exc}")
        else:
            print(
                f"suite check [{suite}/{shard_name} rust]: "
                f"{counts.passed} passed, {counts.failed} failed, "
                f"{counts.skipped} ignored (executed={counts.executed})",
                flush=True,
            )
            if counts.executed == 0:
                violations.append(
                    f"TEST-002 (Rust unit): executed 0 tests "
                    f"({counts.skipped} ignored) in {counts.source}"
                )

    if not is_unit or shard.python:
        junit_path = logs_dir / f"pytest-{suite}.xml"
        try:
            counts = parse_pytest_junit(junit_path)
        except ValueError as exc:
            violations.append(f"TEST-002 (pytest {suite}): {exc}")
        else:
            print(
                f"suite check [{suite}/{shard_name} pytest]: "
                f"{counts.passed} passed, {counts.failed} failed, "
                f"{counts.skipped} skipped (executed={counts.executed})",
                flush=True,
            )
            if counts.executed == 0:
                rule = "TEST-001" if counts.skipped > 0 else "TEST-002"
                violations.append(
                    f"{rule} (pytest {suite}): executed 0 tests "
                    f"({counts.skipped} skipped) in {junit_path}"
                )

    return violations


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--suite", choices=("unit", "integration", "harness"), required=True)
    parser.add_argument("--shard", default="all")
    parser.add_argument("--logs-dir", type=Path, default=Path("logs"))
    args = parser.parse_args(argv)

    violations = check_suite(args.suite, args.shard, args.logs_dir)
    for message in violations:
        print(f"::error::{message}", file=sys.stderr)
    return 1 if violations else 0


if __name__ == "__main__":
    sys.exit(main())
