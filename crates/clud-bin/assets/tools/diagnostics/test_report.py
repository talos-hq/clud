#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["running-process==4.10.19"]
# ///
# managed-by: clud
"""Run a local test command and inspect bounded failure-first output (#2230)."""

from __future__ import annotations

import argparse
import enum
import json
import os
import re
import shlex
import signal
import stat
import sys
from collections import Counter
from collections.abc import Iterator
from dataclasses import dataclass, field
from pathlib import Path
from typing import BinaryIO, NewType, NoReturn, TypedDict

from running_process import RunningProcess, TimeoutExpired


class OsFamily(enum.Enum):
    WINDOWS = "nt"
    POSIX = "posix"


class Platform(enum.Enum):
    MACOS = "darwin"
    OTHER = "other"


class Verdict(enum.Enum):
    PASSED = "passed"
    FAILED = "failed"
    ANOMALOUS = "anomalous"
    UNKNOWN = "unknown"
    INCOMPLETE = "incomplete"


class DiagnosticState(enum.Enum):
    RECOGNIZED = "recognized"
    NOT_NEEDED = "not_needed"
    UNKNOWN = "unknown"


class CaptureState(enum.Enum):
    COMPLETE = "complete"
    TIMEOUT = "timeout"
    OUTPUT_LIMIT = "output_limit"
    READ_ERROR = "read_error"
    WRITE_ERROR = "write_error"
    WAIT_ERROR = "wait_error"
    ARTIFACT_METADATA_ERROR = "artifact_metadata_error"
    ARTIFACT_READ_ERROR = "artifact_read_error"  # set here, never by the helper


class ArtifactState(enum.Enum):
    UNREADABLE = "unreadable"


class TreeCleanup(enum.Enum):
    UNVERIFIED = "unverified"


# A serialized enum member of the report.
WireTag = NewType("WireTag", str)


def wire_tag(
    member: Verdict | DiagnosticState | CaptureState | ArtifactState | TreeCleanup,
) -> WireTag:
    return WireTag(member.value)


def is_windows() -> bool:
    return OsFamily(os.name) is OsFamily.WINDOWS


def parse_platform(raw: str) -> Platform:
    return Platform.MACOS if raw == Platform.MACOS.value else Platform.OTHER


def safe_display_path(path: Path) -> None:
    text = str(path)
    if len(os.fsencode(text)) > 300 or not all(c.isprintable() for c in text):
        raise ValueError("artifact path is too long or contains control characters")


def quote_path(path: Path, windows: bool | None = None) -> str:
    value = str(path)
    safe_display_path(path)
    if windows is None:
        windows = is_windows()
    if windows:
        if any(c in value for c in '%!"&|<>^$`'):
            raise ValueError("artifact path contains unsupported Windows shell characters")
        return f'"{value}"'
    return shlex.quote(value)


def check_ancestor(info: os.stat_result) -> None:
    if not hasattr(os, "getuid"):
        return
    if info.st_uid not in (0, os.getuid()):
        raise ValueError("artifact directory has an untrusted ancestor owner")
    if info.st_mode & 0o022 and not info.st_mode & stat.S_ISVTX:
        raise ValueError("artifact directory has a writable non-sticky ancestor")


def artifact_root() -> Path:
    if parse_platform(sys.platform) is Platform.MACOS:
        raise ValueError("macOS artifact ACL verification is not available yet")
    if is_windows():
        raise ValueError("Windows artifact privacy verification is not available yet")
    root = Path(os.environ.get("CLUD_TOOL_OUTPUT_DIR") or Path.home() / ".clud/tmp/tool-output")
    safe_display_path(root)
    if len(os.fsencode(root)) > 200:
        raise ValueError("artifact directory path is too long")
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    base = root.resolve(strict=True)
    for directory in (base, *base.parents):
        check_ancestor(directory.stat())
    private = base / "local-test-private"
    private.mkdir(mode=0o700, exist_ok=True)
    if private.is_symlink():
        raise ValueError("artifact directory must not be a symlink")
    resolved = private.resolve(strict=True)
    safe_display_path(resolved)
    info = resolved.stat()
    if hasattr(os, "getuid") and (info.st_uid != os.getuid() or info.st_mode & 0o077):
        raise ValueError("artifact directory must be private and owned by the current user")
    return resolved


MAX_OUTPUT = 8192
MAX_LINE = 2048
MAX_DIAGNOSTICS = 16
PASS = re.compile(r"^(?:test\s+\S+\s+\.\.\.\s+ok\b|PASS\s+\[|\S+\s+PASSED\b)")
SKIP = re.compile(r"^(?:test\s+\S+\s+\.\.\.\s+(?:ignored|skipped)\b|SKIP(?:PED)?\b)")
UNITTEST_FAIL = re.compile(r"^(?:FAIL|ERROR):\s+(.+?)(?:\s+\([^()]*=[^()]*\))?$")
RUST_FAIL = re.compile(r"^test\s+(\S+)\s+\.\.\.\s+FAILED\b")
NEXTEST_FAIL = re.compile(r"^FAIL\s+\[[^]]+\]\s+(.+)$")
PYTEST_FAIL = re.compile(r"^FAILED\s+(\S+)(?:\s+-\s+.*)?$")
PYTEST_VERBOSE_FAIL = re.compile(r"^(\S+::\S+)\s+FAILED(?:\s|$)")
GO_FAIL = re.compile(r"^--- FAIL:\s+(\S+)")
PANIC = re.compile(r"^thread .* panicked at")
# The last alternative is pytest's source-prefixed warnings-summary entry,
# `path.py:9: UserWarning: text`, for any `*Warning` category (#2297).
WARNING = re.compile(
    r"^(?:warning(?:\[.*?\])?:|WARN(?:ING)?\b|.*DeprecationWarning:|\s*\S.*?:\d+:\s+\w*Warning:)",
    re.I,
)
ERROR = re.compile(
    r"^(?:FAIL(?:ED)?\b|error(?:\[[^]]+\])?:|##\[error\]|thread .* panicked at|AssertionError\b|"
    r"E\s+\S|Traceback \(most recent call last\):|\s*File \".*\", line \d+|\s*-->\s+\S)"
)
SUCCESS_SUMMARY = re.compile(r"^(?:OK(?:\s|$)|test result: ok\b|=+\s+\d+ passed\b)")
SUMMARY_FAILURE = re.compile(r"\b[1-9]\d*\s+(?:failed|errors?)\b", re.I)
STAMP = re.compile(r"^\s*\d+\.\d{1,3}\s+")
ANSI = re.compile(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))")


def lines(stream: BinaryIO) -> Iterator[str]:
    """Read capped byte lines, consuming the remainder of oversized lines."""
    while True:
        raw = stream.readline(MAX_LINE + 1)
        if not raw:
            break
        long = len(raw) > MAX_LINE
        if long and not raw.endswith(b"\n"):
            while True:
                rest = stream.readline(MAX_LINE + 1)
                if not rest or rest.endswith(b"\n"):
                    break
        text = raw[:MAX_LINE].decode("utf-8", "replace").rstrip("\r\n")
        text = ANSI.sub("", text)
        text = "".join(c if c.isprintable() or c == "\t" else "?" for c in text)
        truncated = long or len(text) > 384
        yield text[:384] + (" [line truncated]" if truncated else "")


def failure_name(line: str) -> str | None:
    for regex in (
        UNITTEST_FAIL,
        RUST_FAIL,
        NEXTEST_FAIL,
        PYTEST_FAIL,
        PYTEST_VERBOSE_FAIL,
        GO_FAIL,
    ):
        match = regex.match(line)
        if match:
            return match.group(1)[:300]
    return None


def add_group(groups: Counter[str], name: str) -> int:
    if name in groups:
        groups[name] += 1
    elif len(groups) < MAX_DIAGNOSTICS:
        groups[name] = 1
    else:
        return 1
    return 0


def add_excerpt(target: list[str], line: str) -> int:
    if len(target) >= MAX_DIAGNOSTICS:
        return 1
    target.append(line)
    return 0


@dataclass
class Collected:
    groups: Counter[str] = field(default_factory=Counter)
    warnings: list[str] = field(default_factory=list)
    errors: list[str] = field(default_factory=list)
    omitted_groups: int = 0
    omitted_warnings: int = 0
    omitted_errors: int = 0
    passed: int = 0
    skipped: int = 0
    success_summary: bool = False
    input_truncated: bool = False

    @property
    def failed(self) -> bool:
        return bool(self.groups or self.errors or self.omitted_groups or self.omitted_errors)


def collect(stream: BinaryIO) -> Collected:
    seen = Collected()
    for line in lines(stream):
        seen.input_truncated |= line.endswith(" [line truncated]")
        line = STAMP.sub("", line)
        name = failure_name(line)
        if name:
            seen.omitted_groups += add_group(seen.groups, name)
        elif PASS.match(line):
            seen.passed += 1
        elif SKIP.match(line):
            seen.skipped += 1
        elif WARNING.match(line):
            seen.omitted_warnings += add_excerpt(seen.warnings, line)
        elif ERROR.match(line) or SUMMARY_FAILURE.search(line):
            seen.omitted_errors += add_excerpt(seen.errors, line)
        elif SUCCESS_SUMMARY.match(line):
            seen.success_summary = True
    return seen


class FailureGroupWire(TypedDict):
    name: str
    count: int


class OmittedWire(TypedDict):
    failure_observations: int
    warnings: int
    diagnostics: int


class SummaryWire(TypedDict):
    verdict: WireTag
    diagnostic_state: WireTag
    exit_code: int
    input_truncated: bool
    passed_lines: int
    skipped_lines: int
    failure_groups: list[FailureGroupWire]
    warnings: list[str]
    diagnostics: list[str]
    omitted: OmittedWire


class CaptureWire(TypedDict, total=False):
    """A capture report: the full summary, or whatever part of it fits the limit."""

    verdict: WireTag
    diagnostic_state: WireTag
    exit_code: int | None
    input_truncated: bool
    passed_lines: int
    skipped_lines: int
    failure_groups: list[FailureGroupWire]
    warnings: list[str]
    diagnostics: list[str]
    omitted: OmittedWire
    truncated: bool
    artifact_state: WireTag
    evidence_state: WireTag
    capture_state: WireTag
    tree_cleanup: WireTag
    termination_requested: bool
    artifact_reference_omitted: bool


def judge(seen: Collected, exit_code: int) -> Verdict:
    if exit_code != 0:
        return Verdict.FAILED
    if not seen.groups and seen.errors and all(PANIC.match(x) for x in seen.errors):
        return Verdict.UNKNOWN
    if seen.failed:
        return Verdict.ANOMALOUS
    if seen.input_truncated or not seen.success_summary:
        return Verdict.UNKNOWN
    return Verdict.PASSED


def build_summary(stream: BinaryIO, exit_code: int, limit: int = MAX_OUTPUT) -> SummaryWire:
    if not 128 <= limit <= MAX_OUTPUT:
        raise ValueError("insufficient report budget")
    seen = collect(stream)
    verdict = judge(seen, exit_code)
    diagnostic = DiagnosticState.UNKNOWN
    if seen.failed:
        diagnostic = DiagnosticState.RECOGNIZED
    elif verdict is Verdict.PASSED:
        diagnostic = DiagnosticState.NOT_NEEDED
    value: SummaryWire = {
        "verdict": wire_tag(verdict),
        "diagnostic_state": wire_tag(diagnostic),
        "exit_code": exit_code,
        "input_truncated": seen.input_truncated,
        "passed_lines": seen.passed,
        "skipped_lines": seen.skipped,
        "failure_groups": [{"name": k, "count": v} for k, v in seen.groups.items()],
        "warnings": seen.warnings,
        "diagnostics": seen.errors,
        "omitted": {
            "failure_observations": seen.omitted_groups,
            "warnings": seen.omitted_warnings,
            "diagnostics": seen.omitted_errors,
        },
    }
    while len(encode(value).encode()) + 1 > limit:
        shrink(value)
    return value


def summarize(stream: BinaryIO, exit_code: int, limit: int = MAX_OUTPUT) -> str:
    return encode(build_summary(stream, exit_code, limit))


def encode(value: SummaryWire | CaptureWire) -> str:
    return json.dumps(value, ensure_ascii=True, separators=(",", ":"))


def shrink(value: SummaryWire) -> None:
    """Drop one entry or cut one excerpt, whichever costs the least evidence."""
    omitted = value["omitted"]
    if len(value["failure_groups"]) > 1:
        omitted["failure_observations"] += value["failure_groups"].pop()["count"]
    elif len(value["warnings"]) > 1:
        value["warnings"].pop()
        omitted["warnings"] += 1
    elif len(value["diagnostics"]) > 1:
        value["diagnostics"].pop()
        omitted["diagnostics"] += 1
    # Preserve the first actionable excerpt, but make truncation explicit.
    elif cut_first(value["diagnostics"]):
        omitted["diagnostics"] += 1
    elif cut_first(value["warnings"]):
        omitted["warnings"] += 1
    elif value["failure_groups"] and len(value["failure_groups"][0]["name"]) > 16:
        name = value["failure_groups"][0]["name"]
        value["failure_groups"][0]["name"] = (
            name[: max(4, (len(name) - 12) // 2)] + " [truncated]"
        )
    else:
        raise ValueError("report metadata exceeds output limit")


def cut_first(excerpts: list[str]) -> bool:
    if not excerpts or len(excerpts[0]) <= 80:
        return False
    text = excerpts[0]
    excerpts[0] = text[: max(64, (len(text) - 20) // 2)] + " [truncated]"
    return True


ARTIFACT_NAME = re.compile(r"local-test-[A-Za-z0-9_-]{6,32}\.log\Z")


def open_artifact(path: str | Path) -> BinaryIO:
    path = Path(path)
    safe_display_path(path)
    root = artifact_root()
    if path.parent.resolve(strict=True) != root or not ARTIFACT_NAME.fullmatch(path.name):
        raise ValueError("artifact is outside the private test report directory")
    fd = os.open(path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
            raise ValueError("artifact is not a private owned regular file")
        return os.fdopen(fd, "rb")
    except BaseException:
        os.close(fd)
        raise


@dataclass(frozen=True)
class Capture:
    """What `clud test capture` reported about one finished command."""

    artifact: Path
    state: CaptureState | None  # None: not a state this tool knows
    evidence_state: CaptureState | None
    evidence_known: bool
    exit_code: int | None
    exit_code_valid: bool
    size: int | None
    pipe_eof: bool
    child_exited: bool
    termination_requested: bool


_EVIDENCE_STATES = frozenset({CaptureState.OUTPUT_LIMIT, CaptureState.WRITE_ERROR})


def parse_capture_state(raw: object) -> CaptureState | None:
    try:
        state = CaptureState(raw)
    except ValueError:
        return None
    return None if state is CaptureState.ARTIFACT_READ_ERROR else state


def parse_capture(raw: bytes) -> Capture:
    try:
        value = json.loads(raw)
    except (ValueError, UnicodeDecodeError) as error:
        raise ValueError("test capture helper returned malformed metadata") from error
    if not isinstance(value, dict) or value.get("schema_version") != 1:
        raise ValueError("test capture helper returned invalid metadata")
    evidence = parse_capture_state(value.get("evidence_state"))
    exit_code = value.get("exit_code")
    exit_code_valid = exit_code is None or (type(exit_code) is int and valid_exit_code(exit_code))
    size = value.get("bytes")
    return Capture(
        artifact=Path(value.get("artifact", "")),
        state=parse_capture_state(value.get("state")),
        evidence_state=evidence,
        evidence_known=value.get("evidence_state") is None or evidence in _EVIDENCE_STATES,
        exit_code=exit_code if exit_code_valid else None,
        exit_code_valid=exit_code_valid,
        size=size if type(size) is int else None,
        pipe_eof=value.get("pipe_eof") is True,
        child_exited=value.get("child_exited") is True,
        termination_requested=value.get("termination_requested") is True,
    )


def run_command(root: Path, timeout: int | None, command: list[str]) -> Capture:
    exe = os.environ.get("CLUD_TEST_BINARY") or os.environ.get("CLUD_EXE") or "clud"
    argv = [exe, "test", "capture", "--output-dir", str(root)]
    if timeout is not None:
        argv.extend(["--timeout-secs", str(timeout)])
    argv.extend(["--", *command])
    outer_timeout = None if timeout is None else timeout + 30
    try:
        result = RunningProcess.run(argv, capture_output=True, text=False, timeout=outer_timeout)
    except (OSError, TimeoutError, TimeoutExpired) as error:
        raise RuntimeError("test capture helper failed or timed out") from error
    if result.returncode != 0 or len(result.stdout or b"") > 4096:
        raise RuntimeError("test capture helper failed")
    return parse_capture(result.stdout or b"")


class ContinuationWire(TypedDict):
    offset: int
    hex: str
    text: str
    next_offset: int | None


def continuation(path: str | Path, offset: int, count: int) -> str:
    if offset < 0 or not 1 <= count <= 1024:
        raise ValueError("invalid byte range")
    with open_artifact(path) as stream:
        size = os.fstat(stream.fileno()).st_size
        if offset > size:
            raise ValueError("byte offset is past the artifact")
        stream.seek(offset)
        data = stream.read(count)
    text = data.decode("utf-8", "replace")
    text = "".join(c if c.isprintable() else "?" for c in text)
    value: ContinuationWire = {
        "offset": offset,
        "hex": data.hex(),
        "text": text,
        "next_offset": offset + len(data) if offset + len(data) < size else None,
    }
    return json.dumps(value, ensure_ascii=True, separators=(",", ":"))


class BoundedParser(argparse.ArgumentParser):
    def error(self, message: str) -> NoReturn:
        raise ValueError("invalid command arguments; use --help for usage")


def compact_capture(complete: bool, exit_code: int | None) -> CaptureWire:
    if not complete:
        return {}
    return {
        "verdict": wire_tag(Verdict.FAILED if exit_code else Verdict.UNKNOWN),
        "exit_code": exit_code,
        "diagnostic_state": wire_tag(DiagnosticState.UNKNOWN),
        "truncated": True,
    }


def capture_status(state: CaptureState, exit_code: int | None) -> int:
    if state is CaptureState.TIMEOUT:
        return 124
    if exit_code:
        return exit_code
    return 0 if state is CaptureState.COMPLETE and exit_code is not None else 1


def valid_exit_code(exit_code: int) -> bool:
    return exit_code <= 255 and (
        exit_code >= 0 or (not is_windows() and -exit_code in signal.valid_signals())
    )


def capture_summary(capture: Capture, limit: int, suffix: str) -> CaptureWire:
    complete = capture.state is CaptureState.COMPLETE
    exit_code = capture.exit_code
    with open_artifact(capture.artifact) as stream:
        size = os.fstat(stream.fileno()).st_size
        if complete and capture.size != size:
            raise ValueError("capture artifact size does not match completion metadata")
        budget = limit - len(suffix.encode()) - 1 - (0 if complete else 256)
        try:
            if budget < 384:
                raise ValueError("insufficient detailed report budget")
            summary = build_summary(stream, 1 if exit_code is None else exit_code, budget)
        except ValueError:
            return compact_capture(complete, exit_code)
    return {**summary}


def trim_capture(summary: CaptureWire) -> CaptureWire:
    """Only the fields that say how the run ended, in report order."""
    trimmed: CaptureWire = {"exit_code": summary.get("exit_code")}
    if (verdict := summary.get("verdict")) is not None:
        trimmed = {"verdict": verdict, **trimmed}
    if (capture := summary.get("capture_state")) is not None:
        trimmed["capture_state"] = capture
    if (evidence := summary.get("evidence_state")) is not None:
        trimmed["evidence_state"] = evidence
    if (cut := summary.get("input_truncated")) is not None:
        trimmed["input_truncated"] = cut
    if (cleanup := summary.get("tree_cleanup")) is not None:
        trimmed["tree_cleanup"] = cleanup
    if (requested := summary.get("termination_requested")) is not None:
        trimmed["termination_requested"] = requested
    if (artifact := summary.get("artifact_state")) is not None:
        trimmed["artifact_state"] = artifact
    trimmed["truncated"] = True
    return trimmed


def encode_capture(summary: CaptureWire, suffix: str, limit: int) -> str:
    encoded = encode(summary)
    if len((encoded + suffix).encode()) + 1 > limit:
        summary = trim_capture(summary)
        encoded = encode(summary)
    if len((encoded + suffix).encode()) + 1 > limit:
        summary["artifact_reference_omitted"] = True
        suffix = ""
        encoded = encode(summary)
    if len((encoded + suffix).encode()) + 1 > limit:
        raise ValueError("report metadata exceeds output limit")
    return encoded + suffix


@dataclass(frozen=True)
class Rendered:
    text: str
    exit_status: int


def check_capture(capture: Capture) -> CaptureState:
    if capture.state is None:
        raise ValueError("capture returned an unknown state")
    if not capture.evidence_known:
        raise ValueError("capture returned an unknown evidence state")
    if not capture.exit_code_valid:
        raise ValueError("capture returned an invalid exit status")
    if capture.state is CaptureState.COMPLETE and (
        capture.exit_code is None or not capture.pipe_eof or not capture.child_exited
    ):
        raise ValueError("capture reported incomplete completion metadata")
    return capture.state


def render_capture(capture: Capture, limit: int) -> Rendered:
    state = check_capture(capture)
    suffix = f"\nartifact: {quote_path(capture.artifact)}"
    summary: CaptureWire
    try:
        summary = capture_summary(capture, limit, suffix)
    except OSError:
        summary = {"artifact_state": wire_tag(ArtifactState.UNREADABLE)}
        suffix = f"\nartifact unavailable: {quote_path(capture.artifact)}"
        state = CaptureState.ARTIFACT_READ_ERROR if state is CaptureState.COMPLETE else state
    if state is not CaptureState.COMPLETE:
        incomplete: CaptureWire = {
            "verdict": wire_tag(Verdict.INCOMPLETE),
            "exit_code": capture.exit_code,
            "input_truncated": True,
            "evidence_state": wire_tag(capture.evidence_state or state),
            "capture_state": wire_tag(state),
            "tree_cleanup": wire_tag(TreeCleanup.UNVERIFIED),
            "termination_requested": capture.termination_requested,
        }
        summary = {**summary, **incomplete}
    return Rendered(
        encode_capture(summary, suffix, limit), capture_status(state, capture.exit_code)
    )


def main(argv: list[str] | None = None) -> int:
    parser = BoundedParser(description=__doc__)
    parser.add_argument("--artifact")
    parser.add_argument("--offset", type=int, default=0)
    parser.add_argument("--count", type=int, default=80)
    parser.add_argument("--timeout", type=int, help="explicit deadline in seconds (default: none)")
    parser.add_argument("--limit", type=int, default=MAX_OUTPUT)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    try:
        args = parser.parse_args(argv)
        if not 512 <= args.limit <= MAX_OUTPUT:
            raise ValueError("limit must be 512..8192 bytes")
        if args.artifact:
            if args.command:
                raise ValueError("artifact continuation cannot execute a command")
            text = continuation(args.artifact, args.offset, args.count)
            if len(text.encode()) + 1 > args.limit:
                raise ValueError("byte range does not fit the requested limit")
            print(text)
            return 0
        command = args.command[1:] if args.command and args.command[0] == "--" else args.command
        if not command or (args.timeout is not None and not 1 <= args.timeout <= 86_400):
            raise ValueError("provide a command; an explicit timeout must be 1..86400 seconds")
        root = artifact_root()
        # Reject paths that could make even the compact result impossible before
        # starting a command; shell quoting can expand an otherwise short path.
        max_name = "local-test-" + "x" * 32 + ".log"
        projected_suffix = f"\nartifact: {quote_path(root / max_name)}"
        if len(projected_suffix.encode()) + 160 > args.limit:
            raise ValueError("artifact path does not fit the requested report limit")
        result = run_command(root, args.timeout, command)
        rendered = render_capture(result, args.limit)
        print(rendered.text)
        return rendered.exit_status
    except OSError:
        print("test_report: private artifact I/O failed", file=sys.stderr)
        return 1
    except ValueError as error:
        message = (
            "macOS artifact ACL verification is not available yet"
            if str(error) == "macOS artifact ACL verification is not available yet"
            else "unable to produce a complete safe report"
        )
        print(f"test_report: {message}", file=sys.stderr)
        return 1
    except (RuntimeError, KeyError, TypeError):
        print("test_report: unable to produce a complete safe report", file=sys.stderr)
        return 1


if __name__ == "__main__":
    code = main()
    if code < 0 and not is_windows():
        signum = -code
        if signum not in (signal.SIGKILL, signal.SIGSTOP):
            signal.signal(signum, signal.SIG_DFL)
        os.kill(os.getpid(), signum)
    sys.exit(code)
