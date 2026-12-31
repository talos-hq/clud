#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["running-process==4.10.1"]
# ///
# managed-by: clud
"""Read a failed GitHub Actions job with bounded output and a saved raw log.

  "$CLUD_EXE" tool run github/ci_failure_report.py -- --repo OWNER/REPO --run ID --job ID
  "$CLUD_EXE" tool run github/ci_failure_report.py -- --artifact PATH --start-line 1 --line-count 40

Exit 0 means the job log was retrieved, not that the job succeeded. Exit 1
means the observation is incomplete. When no private directory is usable the
report is still printed on stdout, with the reason the raw log was not saved.
"""

from __future__ import annotations

import argparse
import io
import json
import os
import re
import shlex
import stat
import sys
import tempfile
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import TypeAlias, TypedDict

from running_process import PIPE, RunningProcess, TimeoutExpired

MAX_OUTPUT_BYTES = 8192
MAX_OUTPUT_LINES = 80
MAX_SUMMARY_BYTES = 4096
MAX_LINE_CHARS = 500
PREFIX = re.compile(r"^(?:[^\t]*\t[^\t]*\t)?\d{4}-\d\d-\d\dT[\d:.]+Z\s?")
ANSI = re.compile(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))")
PANIC = re.compile(r"^thread '([^']+)'(?: \(\d+\))? panicked at")
PASS = re.compile(r"^test (\S+) \.\.\. ok\b")
NEXTEST_PASS = re.compile(r"^PASS\s+\[[^]]+\]\s+\S+\s+(\S+)")
NEXTEST_FAIL = re.compile(r"^FAIL\s+\[[^]]+\]\s+\S+\s+(\S+)")
ERROR = re.compile(
    r"^(?:error(?:\[E\d+\])?:|FAILED \S|FAIL\s+\[|E\s+\S|##\[error\]|Error:|Diff in )"
)
GENERIC = re.compile(r"^(?:error: could not compile|##\[error\]Process completed with exit code)")


# Text shown as is, never compared.
FreeText: TypeAlias = str


class HostPlatform(Enum):
    DARWIN = "darwin"
    WINDOWS = "windows"
    POSIX = "posix"


class JobWire(TypedDict, total=False):
    """GitHub's job record; unvalidated, so readers must tolerate missing fields."""

    run_id: int
    status: FreeText | None
    conclusion: FreeText | None


@dataclass(frozen=True)
class JobMetadata:
    run_id: int | None
    status_text: str
    completed: bool
    failed: bool


def parse_host_platform() -> HostPlatform:
    if sys.platform == "darwin":
        return HostPlatform.DARWIN
    if os.name == "nt":
        return HostPlatform.WINDOWS
    return HostPlatform.POSIX


def parse_job_metadata(raw: bytes) -> JobMetadata:
    job: JobWire = json.loads(raw)
    if not isinstance(job, dict):
        return JobMetadata(run_id=None, status_text="None", completed=False, failed=False)
    return JobMetadata(
        run_id=job.get("run_id"),
        status_text=str(job.get("status")),
        completed=job.get("status") == "completed",
        failed=job.get("conclusion") in ("failure", "cancelled", "timed_out", "startup_failure"),
    )


def clean(line: str) -> str:
    line = PREFIX.sub("", ANSI.sub("", line))
    return "".join(c if c.isprintable() or c == "\t" else "?" for c in line)


@dataclass(frozen=True)
class BoundedText:
    text: str
    shown: int


@dataclass(frozen=True)
class PanicScan:
    names: set[str]
    omitted: bool


@dataclass(frozen=True)
class PassedScan:
    passed: set[str]
    ambiguous: bool


@dataclass(frozen=True)
class DiagnosticScan:
    lines: list[str]
    omitted: bool


@dataclass(frozen=True)
class JobLogTarget:
    log_path: str
    host: str | None


def bounded_parts(lines: list[str]) -> BoundedText:
    """Return bounded text and the count of source lines actually shown."""
    output: list[str] = []
    size = 0
    omitted = False
    for line in lines:
        if len(line) > MAX_LINE_CHARS:
            line = line[:MAX_LINE_CHARS] + " [line truncated]"
            omitted = True
        encoded = line.encode("utf-8")
        if len(output) >= MAX_OUTPUT_LINES - 3 or size + len(encoded) + 1 > MAX_SUMMARY_BYTES - 80:
            omitted = True
            break
        output.append(line)
        size += len(encoded) + 1
    if omitted:
        output.append("[truncated; inspect the saved artifact for more]")
    return BoundedText("\n".join(output), min(len(output) - int(omitted), len(lines)))


def bounded(lines: list[str]) -> str:
    return bounded_parts(lines).text


def log_lines(stream):
    """Yield capped lines with byte offsets while consuming even huge lines."""
    stream.seek(0)
    while True:
        position = stream.tell()
        raw = stream.readline(4096)
        if not raw:
            return
        truncated = len(raw) == 4096 and not raw.endswith(b"\n")
        if truncated:
            while True:
                tail = stream.readline(4096)
                if not tail or tail.endswith(b"\n"):
                    break
        line = raw.decode("utf-8", "replace").rstrip("\r\n")
        yield position, clean(line) + (" [line truncated]" if truncated else "")


def panic_names(stream) -> PanicScan:
    names: set[str] = set()
    omitted = False
    for _, line in log_lines(stream):
        match = PANIC.match(line.strip())
        if match:
            name = match.group(1)
            if len(names) < 256 and len(name) <= 256:
                names.add(name)
            else:
                omitted = True
    return PanicScan(names, omitted)


def passed_names(stream, candidates: set[str]) -> PassedScan:
    passed: set[str] = set()
    failed: set[str] = set()
    for _, line in log_lines(stream):
        text = line.strip()
        match = PASS.match(text) or NEXTEST_PASS.match(text)
        if match and match.group(1) in candidates:
            passed.add(match.group(1))
        failure = NEXTEST_FAIL.match(text)
        if failure and failure.group(1) in candidates:
            failed.add(failure.group(1))
    return PassedScan(passed, bool(passed & failed))


def diagnostic_lines(stream, candidates: set[str], passed: set[str]) -> DiagnosticScan:
    selected: list[str] = []
    generic: list[str] = []
    remaining = 0
    omitted = False
    for _, line in log_lines(stream):
        text = line.strip()
        panic = PANIC.match(text)
        candidate = bool(panic and panic.group(1) in candidates and panic.group(1) not in passed)
        candidate = candidate or bool(ERROR.match(text) and not GENERIC.match(text))
        if GENERIC.match(text):
            if not generic:
                generic.append(line)
            remaining = 0
            continue
        if panic and not candidate:
            remaining = 0
            continue
        if PASS.match(text) or NEXTEST_PASS.match(text):
            remaining = 0
            continue
        if candidate:
            remaining = 6
        elif remaining:
            remaining -= 1
        else:
            continue
        if len(selected) < MAX_OUTPUT_LINES * 2:
            selected.append(line)
        else:
            omitted = True
    return DiagnosticScan(selected or generic, omitted)


def summarize_stream(stream) -> str:
    panic_scan = panic_names(stream)
    passed_scan = passed_names(stream, panic_scan.names)
    diag_scan = diagnostic_lines(stream, panic_scan.names, passed_scan.passed)
    lines = diag_scan.lines
    if passed_scan.ambiguous:
        lines.append("[panic attribution is ambiguous across test binaries; inspect the artifact]")
    if not lines:
        lines = ["No actionable diagnostic recognized; inspect the saved raw log."]
    if panic_scan.omitted or diag_scan.omitted:
        lines.append("[truncated: additional possible diagnostics are in the saved artifact]")
    return bounded(lines)


def summarize(raw: str) -> str:
    return summarize_stream(io.BytesIO(raw.encode("utf-8", "replace")))


def github_get(path: str, hostname: str | None = None) -> bytes:
    try:
        args = ["gh", "api", path, "--allow-escape-sequences"]
        if hostname:
            args += ["--hostname", hostname]
        result = RunningProcess.run(
            args,
            capture_output=True,
            stderr=PIPE,
            text=False,
            timeout=60,
        )
    except (OSError, TimeoutError, TimeoutExpired) as exc:
        raise RuntimeError(f"GitHub request failed: {exc}") from exc
    stderr: bytes = result.stderr or b""
    if b"clud: gh read broker: rate-limit reserve" in stderr:
        raise RuntimeError("GitHub broker returned stale data; retry later")
    if result.returncode != 0:
        message = stderr.decode("utf-8", "replace").strip()
        raise RuntimeError(f"GitHub request failed: {message[:500]}")
    return result.stdout or b""


def github_download(path: str, destination: Path, hostname: str | None) -> None:
    """Invoke ``gh api`` directly and write its raw stdout bytes to a private file."""
    command = ["gh", "api", path, "--allow-escape-sequences"]
    if hostname:
        command.extend(["--hostname", hostname])
    try:
        result = RunningProcess.run(
            command,
            capture_output=True,
            stderr=PIPE,
            text=False,
            timeout=60,
        )
    except (OSError, TimeoutError, TimeoutExpired) as exc:
        raise RuntimeError(f"GitHub log request failed: {exc}") from exc
    stderr: bytes = result.stderr or b""
    if b"clud: gh read broker: rate-limit reserve" in stderr:
        raise RuntimeError("GitHub broker returned stale data; retry later")
    if result.returncode != 0:
        message = stderr.decode("utf-8", "replace").strip()
        raise RuntimeError(f"GitHub log request failed (exit {result.returncode}): {message[:500]}")
    destination.write_bytes(result.stdout or b"")


def safe_display_path(path: Path) -> None:
    text = str(path)
    if len(os.fsencode(text)) > 300 or not all(c.isprintable() for c in text):
        raise ValueError("artifact path is too long or contains control characters")


def quote_path(path: Path, windows: bool | None = None) -> str:
    value = str(path)
    safe_display_path(path)
    if windows is None:
        windows = parse_host_platform() is HostPlatform.WINDOWS
    if windows:
        if any(c in value for c in '%!"&|<>^$`'):
            raise ValueError("artifact path contains unsupported Windows shell characters")
        return f'"{value}"'
    return shlex.quote(value)


def check_ancestor(info) -> None:
    if not hasattr(os, "getuid"):
        return
    if info.st_uid not in (0, os.getuid()):
        raise ValueError("artifact directory has an untrusted ancestor owner")
    if info.st_mode & 0o022 and not info.st_mode & stat.S_ISVTX:
        raise ValueError("artifact directory has a writable non-sticky ancestor")


def platform_check() -> None:
    platform = parse_host_platform()
    if platform is HostPlatform.DARWIN:
        raise ValueError("macOS artifact ACL verification is not available yet")
    if platform is HostPlatform.WINDOWS:
        raise ValueError("Windows artifact privacy verification is not available yet")


def shared_tmp_roots() -> list[Path]:
    """Sticky shared temp directories, as a last on-disk resort (#3333)."""
    if not hasattr(os, "getuid"):
        return []
    name = f"clud-tool-output-{os.getuid()}"
    return [Path(tempfile.gettempdir()) / name, Path("/tmp") / name]


def candidate_roots() -> list[Path]:
    """Where artifacts may go, in order of preference.

    An explicit CLUD_TOOL_OUTPUT_DIR is the only candidate. Otherwise the
    session tool-output directory comes first; when one of its ancestors is
    unsafe (a world-writable, non-sticky ~/.clud/tmp, #3333), the per-user
    runtime directory and then a private child of the sticky shared temp
    directory are tried.
    """
    explicit = os.environ.get("CLUD_TOOL_OUTPUT_DIR")
    if explicit:
        return [Path(explicit)]
    roots = [Path.home() / ".clud/tmp/tool-output"]
    runtime = os.environ.get("XDG_RUNTIME_DIR")
    if runtime and os.path.isabs(runtime):
        roots.append(Path(runtime) / "clud-tool-output")
    roots.extend(shared_tmp_roots())
    unique: list[Path] = []
    for root in roots:
        if root not in unique:
            unique.append(root)
    return unique


def private_root(root: Path) -> Path:
    """The private 0700 `ci-failure-private` child of `root`, or raise why not."""
    safe_display_path(root)
    if len(os.fsencode(root)) > 200:
        raise ValueError("artifact directory path is too long")
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    base = root.resolve(strict=True)
    for directory in (base, *base.parents):
        check_ancestor(directory.stat())
    private = base / "ci-failure-private"
    private.mkdir(mode=0o700, exist_ok=True)
    if private.is_symlink():
        raise ValueError("artifact directory must not be a symlink")
    resolved = private.resolve(strict=True)
    safe_display_path(resolved)
    info = resolved.stat()
    if hasattr(os, "getuid") and (info.st_uid != os.getuid() or info.st_mode & 0o077):
        raise ValueError("artifact directory must be private and owned by the current user")
    return resolved


def artifact_root() -> Path:
    """The first candidate root that is private and safe; raise every reason if none is."""
    platform_check()
    reasons = []
    for root in candidate_roots():
        try:
            return private_root(root)
        except (ValueError, OSError) as exc:
            reasons.append(f"{root}: {exc}")
    raise ValueError("no safe artifact directory (" + "; ".join(reasons) + ")")


def is_artifact_root(directory: Path) -> bool:
    for root in candidate_roots():
        try:
            if private_root(root) == directory:
                return True
        except (ValueError, OSError):
            continue
    return False


def save_artifact(raw: bytes) -> Path:
    root = artifact_root()
    fd, name = tempfile.mkstemp(prefix="ci-failure-", suffix=".log", dir=root)
    with os.fdopen(fd, "wb") as stream:
        stream.write(raw)
    return Path(name)


def open_artifact(path: Path):
    """Open only an owned regular report inside the configured artifact root."""
    safe_display_path(path)
    platform_check()
    if not is_artifact_root(path.parent.resolve(strict=True)):
        raise ValueError("artifact is outside the tool output directory")
    if not re.fullmatch(r"ci-failure-[a-zA-Z0-9_-]{8}\.log", path.name):
        raise ValueError("artifact is not a CI failure report")
    if path.is_symlink():
        raise ValueError("artifact symlinks are not allowed")
    fd = os.open(path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            raise ValueError("artifact is not a regular file")
        if hasattr(os, "getuid") and (info.st_uid != os.getuid() or info.st_mode & 0o077):
            raise ValueError("artifact is not private and owned by the current user")
        return os.fdopen(fd, "rb")
    except BaseException:
        os.close(fd)
        raise


def print_range(path: Path, start: int, count: int) -> None:
    if start < 1 or count < 1 or count > 60:
        raise ValueError("start-line must be positive and line-count must be 1..60")
    lines = []
    with open_artifact(path) as stream:
        for number, (position, line) in enumerate(log_lines(stream), 1):
            if number >= start + count:
                break
            if number >= start:
                lines.append(f"{number} [byte {position}]: {line}")
    if not lines:
        raise ValueError("requested range is beyond the artifact")
    part = bounded_parts(lines)
    print(part.text)
    next_line = start + part.shown
    print(f"Continue at line {next_line}: --artifact {quote_path(path)} --start-line {next_line}")
    print("For a truncated line, use its byte offset with --byte-offset.")


def print_bytes(path: Path, offset: int, count: int) -> None:
    if offset < 0 or count < 1 or count > 80:
        raise ValueError("byte-offset must be nonnegative and byte-count must be 1..80")
    with open_artifact(path) as stream:
        stream.seek(offset)
        data = stream.read(count)
    if not data:
        raise ValueError("requested byte offset is beyond the artifact")
    print(json.dumps(data.decode("utf-8", "replace"), ensure_ascii=True))
    print(f"hex: {data.hex()}")
    print(
        f"Continue at byte {offset + len(data)}: --artifact {quote_path(path)} "
        f"--byte-offset {offset + len(data)}"
    )


def read_job(repo: str, run: int, job: int) -> JobLogTarget:
    parts = repo.split("/")
    if len(parts) not in (2, 3) or not all(
        re.fullmatch(r"[A-Za-z0-9_.:-]+", part) for part in parts
    ):
        raise ValueError("repository must be OWNER/REPO or HOST/OWNER/REPO")
    host = parts[0] if len(parts) == 3 else None
    owner_repo = "/".join(parts[-2:])
    if run < 1 or job < 1:
        raise ValueError("run and job IDs must be positive")
    path = f"repos/{owner_repo}/actions/jobs/{job}"
    metadata = parse_job_metadata(github_get(path, host) if host else github_get(path))
    if metadata.run_id != run:
        raise ValueError("job does not belong to the requested run")
    if not metadata.completed:
        raise ValueError(f"job status is {metadata.status_text}; log may be incomplete")
    if not metadata.failed:
        raise ValueError("job is not a completed failed job")
    return JobLogTarget(path + "/logs", host)


def nonempty_log(stream) -> bool:
    while chunk := stream.read(65536):
        if chunk.strip():
            return True
    return False


def print_unsaved(log_path: str, host: str | None, reason: FreeText) -> int:
    """No safe directory for the raw log: print the report on stdout (#3333).

    A chaperone whose role caps refuse `gh api` has no other way to read a
    failed job, so the bounded summary is printed without an artifact rather
    than nothing at all.
    """
    raw = github_get(log_path, host) if host else github_get(log_path)
    if not raw.strip():
        raise ValueError("job log is empty or still uploading; retry later")
    print(summarize_stream(io.BytesIO(raw)))
    print(
        f"Full raw log: not saved ({reason}). The summary above is the whole report; "
        "set CLUD_TOOL_OUTPUT_DIR to a private 0700 directory to save the raw log."
    )
    print(f"ci_failure_report: artifact not saved: {reason}", file=sys.stderr)
    return 0


class BoundedParser(argparse.ArgumentParser):
    def error(self, message: str) -> None:
        raise ValueError(clean(message)[:700])


def main(argv: list[str] | None = None) -> int:
    parser = BoundedParser(prog="ci_failure_report", description=__doc__)
    parser.add_argument("--repo")
    parser.add_argument("--run", type=int)
    parser.add_argument("--job", type=int)
    parser.add_argument("--artifact", type=Path)
    parser.add_argument("--start-line", type=int, default=1)
    parser.add_argument("--line-count", type=int, default=40)
    parser.add_argument("--byte-offset", type=int)
    parser.add_argument("--byte-count", type=int, default=80)
    try:
        args = parser.parse_args(argv)
        if args.artifact:
            if args.repo or args.run or args.job:
                raise ValueError("artifact continuation cannot be combined with GitHub selectors")
            if args.byte_offset is not None:
                print_bytes(args.artifact, args.byte_offset, args.byte_count)
            else:
                print_range(args.artifact, args.start_line, args.line_count)
            return 0
        if not args.repo or args.run is None or args.job is None:
            raise ValueError("provide --repo, --run, and --job")
        platform_check()
        try:
            artifact_root()
            unsaved = None
        except (ValueError, OSError) as exc:
            unsaved = clean(str(exc))[:500]
        target = read_job(args.repo, args.run, args.job)
        log_path, host = target.log_path, target.host
        if unsaved is not None:
            return print_unsaved(log_path, host, unsaved)
        try:
            artifact = save_artifact(b"")
            github_download(log_path, artifact, host)
            with open_artifact(artifact) as stream:
                if not nonempty_log(stream):
                    raise ValueError("job log is empty or still uploading; retry later")
                summary = summarize_stream(stream)
        except OSError as exc:
            raise ValueError(f"could not save full log artifact: {exc}") from exc
        print(summary)
        print(f"Full raw log: {artifact}")
        print(f"Continue with --artifact {quote_path(artifact)} --start-line 1 --line-count 40")
        return 0
    except (RuntimeError, ValueError, OSError) as exc:
        print(f"ci_failure_report: {clean(str(exc))[:700]}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
