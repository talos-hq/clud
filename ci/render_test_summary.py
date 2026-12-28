# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error
"""Render a compact Markdown summary from pytest JUnit XML and Rust libtest logs.

Designed for `$GITHUB_STEP_SUMMARY` (`if: always() && !cancelled()`):
- Pure stdlib Python (zero third-party dependencies).
- Fail-soft: missing, empty, or truncated XML/log files never raise or exit
  non-zero; they append a bullet under `### Notes`.
- Strips ANSI escapes, bounds failure excerpts, rolls up `rust-pty-*.log` into
  one `rust-pty` row, and lists the deterministic Top-N slowest tests.
"""

from __future__ import annotations

import argparse
import math
import os
import re
import sys
import xml.etree.ElementTree as ET
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import cast

MAX_EXCERPT_CHARS = 400
MAX_MESSAGE_CHARS = 200
MAX_RENDERED_FAILURES = 50

_ANSI_ESCAPE_RE = re.compile(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])")
_LIBTEST_RESULT_RE = re.compile(
    r"test result:\s*\w+\.\s*"
    r"(?P<passed>\d+)\s+passed;\s*"
    r"(?P<failed>\d+)\s+failed;\s*"
    r"(?P<ignored>\d+)\s+ignored;"
    r"(?:[^;\n]*;\s*[^;\n]*;\s*finished in\s+(?P<duration>\d+(?:\.\d+)?)s)?"
)
_RUST_TEST_FAILED_RE = re.compile(r"^test (\S+) \.\.\. FAILED\s*$")
_RUST_STDOUT_HEADER_RE = re.compile(r"^---- (\S+) stdout ----\s*$")


class CaseOutcome(Enum):
    PASSED = "passed"
    FAILED = "failed"
    ERRORED = "errored"
    SKIPPED = "skipped"


@dataclass(frozen=True)
class TestCaseRecord:
    suite: str
    classname: str
    name: str
    duration_seconds: float
    outcome: CaseOutcome
    message: str = ""
    trace: str = ""

    @property
    def test_id(self) -> str:
        return f"{self.classname}::{self.name}" if self.classname else self.name


@dataclass(frozen=True)
class SuiteSummary:
    name: str
    passed: int
    failed: int
    errored: int
    skipped: int
    duration_seconds: float | None

    @property
    def total(self) -> int:
        return self.passed + self.failed + self.errored + self.skipped


@dataclass(frozen=True)
class FailureRecord:
    suite: str
    test_id: str
    kind: str
    message: str
    excerpt: str


@dataclass(frozen=True)
class SummaryReport:
    title: str
    suites: tuple[SuiteSummary, ...]
    failures: tuple[FailureRecord, ...]
    slowest: tuple[TestCaseRecord, ...]
    notes: tuple[str, ...]


@dataclass(frozen=True)
class _RustLogParsed:
    name: str
    is_pty: bool
    passed: int
    failed: int
    skipped: int
    duration_seconds: float | None
    has_summary: bool
    failures: tuple[FailureRecord, ...]
    notes: tuple[str, ...]


def strip_ansi(text: str) -> str:
    """Remove ANSI/VT escape sequences and normalize carriage returns."""
    cleaned = _ANSI_ESCAPE_RE.sub("", text)
    return cleaned.replace("\r\n", "\n").replace("\r", "\n")


def _local_tag(tag: str) -> str:
    return tag.rsplit("}", 1)[-1]


def _parse_nonneg_float(raw: str | None) -> float | None:
    if raw is None:
        return None
    try:
        value = float(raw.strip())
    except ValueError:
        return None
    return value if math.isfinite(value) and value >= 0.0 else None


def _parse_nonneg_int(raw: str | None) -> int:
    if raw is None:
        return 0
    try:
        value = int(raw.strip())
    except ValueError:
        return 0
    return max(0, value)


def _truncate_single_line(text: str, max_chars: int = MAX_MESSAGE_CHARS) -> str:
    compact = " ".join(strip_ansi(text).split())
    if len(compact) <= max_chars:
        return compact
    return compact[: max(0, max_chars - 1)].rstrip() + "…"


def _truncate_excerpt(
    text: str,
    max_lines: int,
    max_chars: int = MAX_EXCERPT_CHARS,
) -> str:
    if max_lines <= 0 or max_chars <= 0:
        return ""
    raw_lines = [line.rstrip() for line in strip_ansi(text).splitlines()]
    non_empty = [line for line in raw_lines if line.strip()]
    if not non_empty:
        return ""
    clipped = non_empty[:max_lines]
    truncated = len(non_empty) > max_lines
    joined = "\n".join(clipped)
    if len(joined) > max_chars:
        joined = joined[: max(0, max_chars - 1)].rstrip() + "…"
        truncated = True
    if truncated and not joined.endswith("…"):
        joined += "\n…"
    return joined


def _suite_label(path: Path, elem: ET.Element, total_suites: int) -> str:
    raw_name = strip_ansi(elem.get("name") or "").strip()
    if raw_name and raw_name.lower() != "pytest":
        return raw_name
    if total_suites == 1:
        return path.stem
    return f"{path.stem}:{raw_name or 'suite'}"


def _extract_case_outcome(
    case_elem: ET.Element,
    trace_lines: int,
) -> tuple[CaseOutcome, str, str]:
    for child in case_elem:
        tag = _local_tag(child.tag)
        if tag == "failure":
            msg = _truncate_single_line(child.get("message") or "")
            excerpt = _truncate_excerpt(child.text or "", trace_lines)
            return (CaseOutcome.FAILED, msg, excerpt)
        if tag == "error":
            msg = _truncate_single_line(child.get("message") or "")
            excerpt = _truncate_excerpt(child.text or "", trace_lines)
            return (CaseOutcome.ERRORED, msg, excerpt)
        if tag == "skipped":
            return (CaseOutcome.SKIPPED, "", "")
    return (CaseOutcome.PASSED, "", "")


def _parse_testsuite_element(
    elem: ET.Element,
    label: str,
    trace_lines: int,
) -> tuple[SuiteSummary, list[TestCaseRecord], list[FailureRecord]]:
    cases: list[TestCaseRecord] = []
    failures: list[FailureRecord] = []
    passed = failed = errored = skipped = 0
    case_duration_sum = 0.0

    for child in elem:
        if _local_tag(child.tag) != "testcase":
            continue
        classname = strip_ansi(child.get("classname") or "").strip()
        name = strip_ansi(child.get("name") or "<unnamed>").strip() or "<unnamed>"
        duration = _parse_nonneg_float(child.get("time")) or 0.0
        outcome, message, excerpt = _extract_case_outcome(child, trace_lines)
        record = TestCaseRecord(
            suite=label,
            classname=classname,
            name=name,
            duration_seconds=duration,
            outcome=outcome,
            message=message,
            trace=excerpt,
        )
        cases.append(record)
        case_duration_sum += duration
        match outcome:
            case CaseOutcome.PASSED:
                passed += 1
            case CaseOutcome.FAILED:
                failed += 1
                failures.append(FailureRecord(label, record.test_id, "FAILED", message, excerpt))
            case CaseOutcome.ERRORED:
                errored += 1
                failures.append(FailureRecord(label, record.test_id, "ERROR", message, excerpt))
            case CaseOutcome.SKIPPED:
                skipped += 1

    attr_time = _parse_nonneg_float(elem.get("time"))
    if cases:
        duration_out: float | None = attr_time if attr_time is not None else case_duration_sum
        summary = SuiteSummary(label, passed, failed, errored, skipped, duration_out)
        return (summary, cases, failures)

    total = _parse_nonneg_int(elem.get("tests"))
    attr_failed = _parse_nonneg_int(elem.get("failures"))
    attr_errored = _parse_nonneg_int(elem.get("errors"))
    attr_skipped = _parse_nonneg_int(elem.get("skipped"))
    attr_passed = max(0, total - attr_failed - attr_errored - attr_skipped)
    summary = SuiteSummary(label, attr_passed, attr_failed, attr_errored, attr_skipped, attr_time)
    return (summary, cases, failures)


def _parse_junit_file(
    path: Path,
    trace_lines: int,
) -> tuple[list[SuiteSummary], list[TestCaseRecord], list[FailureRecord], list[str]]:
    if not path.is_file():
        return ([], [], [], [f"Missing JUnit XML: `{path.name}`"])
    try:
        raw = path.read_text(encoding="utf-8", errors="replace")
    except OSError as exc:
        return ([], [], [], [f"Unreadable JUnit XML `{path.name}`: {exc}"])
    if not raw.strip():
        return ([], [], [], [f"Empty JUnit XML: `{path.name}`"])
    try:
        root = ET.fromstring(strip_ansi(raw))
    except ET.ParseError as exc:
        return ([], [], [], [f"Malformed JUnit XML `{path.name}`: {exc}"])

    root_tag = _local_tag(root.tag)
    if root_tag == "testsuites":
        suite_elems = [child for child in root if _local_tag(child.tag) == "testsuite"]
        if not suite_elems:
            return ([], [], [], [f"JUnit XML `{path.name}` has no `<testsuite>` entries"])
    elif root_tag == "testsuite":
        suite_elems = [root]
    else:
        return ([], [], [], [f"Unexpected JUnit root `<{root_tag}>` in `{path.name}`"])

    summaries: list[SuiteSummary] = []
    cases: list[TestCaseRecord] = []
    failures: list[FailureRecord] = []
    for elem in suite_elems:
        label = _suite_label(path, elem, len(suite_elems))
        summary, suite_cases, suite_failures = _parse_testsuite_element(elem, label, trace_lines)
        summaries.append(summary)
        cases.extend(suite_cases)
        failures.extend(suite_failures)
    return (summaries, cases, failures, [])


def _extract_rust_stdout_blocks(text: str) -> dict[str, str]:
    blocks: dict[str, list[str]] = {}
    current: str | None = None
    for line in text.splitlines():
        header = _RUST_STDOUT_HEADER_RE.match(line)
        if header is not None:
            name = header.group(1)
            current = name
            blocks.setdefault(name, [])
            continue
        if current is None:
            continue
        if line == "failures:" or line.startswith("test result:"):
            current = None
            continue
        blocks[current].append(line)
    return {name: "\n".join(lines) for name, lines in blocks.items()}


def _extract_failed_rust_names(text: str) -> list[str]:
    failed: dict[str, None] = {}
    in_failures_list = False
    for line in text.splitlines():
        match = _RUST_TEST_FAILED_RE.match(line)
        if match is not None:
            failed.setdefault(match.group(1), None)
            continue
        if line == "failures:":
            in_failures_list = True
            continue
        if not in_failures_list:
            continue
        if not line.strip() or line.startswith("test result:"):
            in_failures_list = False
        elif line.startswith("    ") and not line.startswith("    ---- "):
            candidate = line.strip()
            if candidate and " " not in candidate:
                failed.setdefault(candidate, None)
    return list(failed)


def _parse_rust_log_file(path: Path, trace_lines: int) -> _RustLogParsed:
    is_pty = path.name.startswith("rust-pty-") and path.suffix == ".log"
    suite_name = "rust-pty" if is_pty else path.stem
    if not path.is_file():
        return _RustLogParsed(
            suite_name, is_pty, 0, 0, 0, None, False, (), (f"Missing Rust log: `{path.name}`",)
        )
    try:
        raw = path.read_text(encoding="utf-8", errors="replace")
    except OSError as exc:
        return _RustLogParsed(
            suite_name,
            is_pty,
            0,
            0,
            0,
            None,
            False,
            (),
            (f"Unreadable Rust log `{path.name}`: {exc}",),
        )
    cleaned = strip_ansi(raw)
    if not cleaned.strip():
        return _RustLogParsed(
            suite_name, is_pty, 0, 0, 0, None, False, (), (f"Empty Rust log: `{path.name}`",)
        )

    matches = list(_LIBTEST_RESULT_RE.finditer(cleaned))
    passed = sum(int(m.group("passed")) for m in matches)
    failed = sum(int(m.group("failed")) for m in matches)
    skipped = sum(int(m.group("ignored")) for m in matches)
    durations = [float(m.group("duration")) for m in matches if m.group("duration") is not None]
    duration_total: float | None = sum(durations) if durations else None

    failed_names = _extract_failed_rust_names(cleaned)
    stdout_blocks = _extract_rust_stdout_blocks(cleaned)
    failures = tuple(
        FailureRecord(
            suite=suite_name,
            test_id=name,
            kind="FAILED",
            message="",
            excerpt=_truncate_excerpt(stdout_blocks.get(name, ""), trace_lines),
        )
        for name in failed_names
    )

    notes: list[str] = []
    if not matches:
        failed = max(failed, len(failed_names))
        notes.append(f"No libtest `test result:` summary line in `{path.name}`")
    return _RustLogParsed(
        suite_name,
        is_pty,
        passed,
        failed,
        skipped,
        duration_total,
        bool(matches),
        failures,
        tuple(notes),
    )


def _discover_inputs(
    logs_dir: Path | None,
    junit_paths: list[Path],
    rust_log_paths: list[Path],
) -> tuple[list[Path], list[Path], list[str]]:
    discovered_junit: list[Path] = list(junit_paths)
    discovered_rust: list[Path] = list(rust_log_paths)
    notes: list[str] = []

    if logs_dir is not None:
        if not logs_dir.is_dir():
            notes.append(f"Logs directory does not exist: `{logs_dir}`")
        else:
            seen_junit = {p.resolve() for p in discovered_junit if p.exists()}
            for path in sorted(logs_dir.glob("pytest-*.xml")):
                if path.resolve() not in seen_junit:
                    discovered_junit.append(path)
            seen_rust = {p.resolve() for p in discovered_rust if p.exists()}
            rust_candidates = sorted(logs_dir.glob("rust-*.log"))
            if not rust_candidates:
                legacy = logs_dir / "cargo-test-unit.log"
                if legacy.is_file():
                    rust_candidates = [legacy]
            for path in rust_candidates:
                if path.resolve() not in seen_rust:
                    discovered_rust.append(path)

    return (discovered_junit, discovered_rust, notes)


def _rollup_rust_logs(
    parsed_logs: list[_RustLogParsed],
) -> tuple[list[SuiteSummary], list[FailureRecord], list[str]]:
    suites: list[SuiteSummary] = []
    failures: list[FailureRecord] = []
    notes: list[str] = []

    pty_logs: list[_RustLogParsed] = []
    for entry in parsed_logs:
        notes.extend(entry.notes)
        failures.extend(entry.failures)
        if entry.is_pty:
            pty_logs.append(entry)
        elif entry.has_summary or entry.failed > 0:
            suites.append(
                SuiteSummary(
                    entry.name,
                    entry.passed,
                    entry.failed,
                    0,
                    entry.skipped,
                    entry.duration_seconds,
                )
            )

    if pty_logs:
        pty_passed = sum(e.passed for e in pty_logs)
        pty_failed = sum(e.failed for e in pty_logs)
        pty_skipped = sum(e.skipped for e in pty_logs)
        pty_durs = [e.duration_seconds for e in pty_logs if e.duration_seconds is not None]
        pty_dur: float | None = sum(pty_durs) if pty_durs else None
        if any(e.has_summary or e.failed > 0 for e in pty_logs):
            suites.append(SuiteSummary("rust-pty", pty_passed, pty_failed, 0, pty_skipped, pty_dur))

    return (suites, failures, notes)


def build_report(
    *,
    logs_dir: Path | None,
    junit_paths: list[Path],
    rust_log_paths: list[Path],
    title: str,
    top_n: int,
    trace_lines: int,
) -> SummaryReport:
    """Parse discovered JUnit XMLs and Rust logs into an immutable `SummaryReport`."""
    all_junit, all_rust, notes = _discover_inputs(logs_dir, junit_paths, rust_log_paths)
    suites: list[SuiteSummary] = []
    all_cases: list[TestCaseRecord] = []
    failures: list[FailureRecord] = []

    for path in all_junit:
        file_suites, file_cases, file_failures, file_notes = _parse_junit_file(path, trace_lines)
        suites.extend(file_suites)
        all_cases.extend(file_cases)
        failures.extend(file_failures)
        notes.extend(file_notes)

    parsed_rust = [_parse_rust_log_file(path, trace_lines) for path in all_rust]
    rust_suites, rust_failures, rust_notes = _rollup_rust_logs(parsed_rust)
    suites.extend(rust_suites)
    failures.extend(rust_failures)
    notes.extend(rust_notes)

    executed_cases = [case for case in all_cases if case.outcome is not CaseOutcome.SKIPPED]
    executed_cases.sort(key=lambda c: (-c.duration_seconds, c.classname, c.name, c.suite))
    slowest = tuple(executed_cases[: max(0, top_n)])

    if not suites and not failures and not notes:
        notes.append("No JUnit XML or Rust test logs found.")

    return SummaryReport(
        title=title,
        suites=tuple(suites),
        failures=tuple(failures),
        slowest=slowest,
        notes=tuple(notes),
    )


def _md_cell(value: str) -> str:
    return value.replace("|", "\\|").replace("\n", " ")


def _format_duration(seconds: float | None) -> str:
    return "—" if seconds is None else f"{seconds:.2f}s"


def _render_suite_table(suites: tuple[SuiteSummary, ...]) -> list[str]:
    if not suites:
        return []
    lines = [
        "### Suite Summary",
        "",
        "| Suite | Passed | Failed | Errors | Skipped | Duration |",
        "| --- | ---: | ---: | ---: | ---: | ---: |",
    ]
    for suite in suites:
        lines.append(
            f"| {_md_cell(suite.name)} | {suite.passed} | {suite.failed} "
            f"| {suite.errored} | {suite.skipped} | {_format_duration(suite.duration_seconds)} |"
        )
    total_passed = sum(s.passed for s in suites)
    total_failed = sum(s.failed for s in suites)
    total_errored = sum(s.errored for s in suites)
    total_skipped = sum(s.skipped for s in suites)
    known_durs = [s.duration_seconds for s in suites if s.duration_seconds is not None]
    total_dur: float | None = sum(known_durs) if known_durs else None
    lines.append(
        f"| **Total** | **{total_passed}** | **{total_failed}** "
        f"| **{total_errored}** | **{total_skipped}** | **{_format_duration(total_dur)}** |"
    )
    lines.append("")
    return lines


def _render_failures(failures: tuple[FailureRecord, ...]) -> list[str]:
    if not failures:
        return []
    lines = ["### Failures", ""]
    shown = failures[:MAX_RENDERED_FAILURES]
    for item in shown:
        header = f"- **`[{item.kind}]` `{_md_cell(item.test_id)}`** ({_md_cell(item.suite)})"
        if item.message:
            header += f" — {item.message}"
        lines.append(header)
        if item.excerpt:
            fence = "````" if "```" in item.excerpt else "```"
            lines.append(f"  {fence}text")
            for excerpt_line in item.excerpt.splitlines():
                lines.append(f"  {excerpt_line}")
            lines.append(f"  {fence}")
    if len(failures) > MAX_RENDERED_FAILURES:
        omitted = len(failures) - MAX_RENDERED_FAILURES
        lines.append(f"- … and {omitted} more failure(s) (see uploaded `logs/*` artifact).")
    lines.append("")
    return lines


def _render_slowest(slowest: tuple[TestCaseRecord, ...], top_n: int) -> list[str]:
    if not slowest or top_n <= 0:
        return []
    lines = [
        f"### Top {top_n} Slowest Tests",
        "",
        "| # | Duration | Test | Suite |",
        "| ---: | ---: | --- | --- |",
    ]
    for idx, case in enumerate(slowest, start=1):
        lines.append(
            f"| {idx} | {case.duration_seconds:.2f}s | `{_md_cell(case.test_id)}` "
            f"| {_md_cell(case.suite)} |"
        )
    lines.append("")
    return lines


def _render_notes(notes: tuple[str, ...]) -> list[str]:
    if not notes:
        return []
    lines = ["### Notes", ""]
    for note in notes:
        lines.append(f"- {note}")
    lines.append("")
    return lines


def render_markdown(report: SummaryReport, *, top_n: int = 25) -> str:
    """Format a `SummaryReport` as GitHub-flavored Markdown."""
    lines: list[str] = [f"## {report.title}", ""]
    lines.extend(_render_suite_table(report.suites))
    lines.extend(_render_failures(report.failures))
    lines.extend(_render_slowest(report.slowest, top_n))
    lines.extend(_render_notes(report.notes))
    return "\n".join(lines).rstrip() + "\n"


def _write_output(path: Path, markdown: str, *, append: bool) -> None:
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        if append and path.exists() and path.stat().st_size > 0:
            with path.open("a", encoding="utf-8") as handle:
                handle.write("\n" + markdown)
        else:
            path.write_text(markdown, encoding="utf-8")
    except OSError as exc:
        print(f"::warning::render_test_summary could not write {path}: {exc}", file=sys.stderr)


@dataclass(frozen=True)
class _CliArgs:
    logs_dir: Path | None
    junit: list[Path]
    rust_log: list[Path]
    title: str
    top_n: int
    trace_lines: int
    summary_file: Path | None
    github_summary: bool
    append: bool


def _parse_args(argv: list[str] | None) -> _CliArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--logs-dir", type=Path, default=None)
    parser.add_argument("--junit", type=Path, action="append", default=[])
    parser.add_argument("--rust-log", type=Path, action="append", default=[])
    parser.add_argument("--title", default="Test Summary")
    parser.add_argument("--top-n", type=int, default=25)
    parser.add_argument("--trace-lines", type=int, default=6)
    parser.add_argument("--summary-file", type=Path, default=None)
    parser.add_argument("--github-summary", action="store_true")
    parser.add_argument("--append", action="store_true")
    ns = parser.parse_args(argv)
    return _CliArgs(
        logs_dir=cast(Path | None, ns.logs_dir),
        junit=list(cast(list[Path], ns.junit)),
        rust_log=list(cast(list[Path], ns.rust_log)),
        title=str(cast(str, ns.title)),
        top_n=max(0, int(cast(int, ns.top_n))),
        trace_lines=max(0, int(cast(int, ns.trace_lines))),
        summary_file=cast(Path | None, ns.summary_file),
        github_summary=bool(cast(bool, ns.github_summary)),
        append=bool(cast(bool, ns.append)),
    )


def main(argv: list[str] | None = None) -> int:
    """CLI entrypoint; always exits 0 (fail-soft) for safe `if: always()` usage."""
    args = _parse_args(argv)
    report = build_report(
        logs_dir=args.logs_dir,
        junit_paths=args.junit,
        rust_log_paths=args.rust_log,
        title=args.title,
        top_n=args.top_n,
        trace_lines=args.trace_lines,
    )
    markdown = render_markdown(report, top_n=args.top_n)

    wrote_target = False
    if args.summary_file is not None:
        _write_output(args.summary_file, markdown, append=args.append)
        wrote_target = True
    if args.github_summary:
        gh_path = os.environ.get("GITHUB_STEP_SUMMARY", "").strip()
        if gh_path:
            _write_output(Path(gh_path), markdown, append=True)
        wrote_target = True
    if not wrote_target:
        sys.stdout.write(markdown)
        sys.stdout.flush()
    return 0


if __name__ == "__main__":
    sys.exit(main())
