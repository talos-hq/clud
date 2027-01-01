#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
# managed-by: clud
"""telemetry.py — PostToolUse hook that ships one record to the clud daemon.

Hook contract (mirrors Claude Code PostToolUse payloads):
- Input: JSON object on stdin with `tool_name`, `tool_input`,
  `tool_response`, and (optionally) `cwd`, `session_id`.
- Output: nothing actionable. This hook NEVER blocks a tool call —
  it ALWAYS exits 0 regardless of what happens internally.

Invoked via `"$CLUD_EXE" tool run hooks/telemetry.py` so UV_CACHE_DIR is pinned
to ~/.clud/cache/uv per the three-layer enforcement (issue #408). clud
auto-installs this file to ~/.clud/tools/hooks/telemetry.py on every
startup; the `# managed-by: clud` marker above is what gates the
installer's overwrite behavior. Hand-edit at your own risk — drop the
marker if you want the installer to leave your copy alone.

Behavior:
- If `$CLUD_DAEMON_HTTP_SERVER` is unset/empty, exits 0 silently.
- Otherwise POSTs a JSON envelope to `<server>/telemetry/log` matching
  the daemon's `TelemetryIngest` schema (parent_pid, time_ms, cmd, cwd,
  env where every key starts with `CLUD_`).
- 2s HTTP timeout — hook callers must not hang on a dead daemon.
- Stdlib only (urllib.request); no third-party deps in the venv.

Recommended `~/.claude/settings.json` wiring (matcher "*", async):

    "PostToolUse": [{
      "matcher": "*",
      "hooks": [{
        "type": "command",
        "command": "\"$CLUD_EXE\" tool run hooks/telemetry.py",
        "async": true,
        "timeout": 30
      }]
    }]
"""

from __future__ import annotations

import enum
import json
import os
import queue
import sys
import threading
import time
import urllib.request
from typing import NamedTuple, TypedDict

# Tight cap — hook callers must never wait on a stuck daemon.
HTTP_TIMEOUT_SEC = 2.0
# Truncate the cmd summary so the dashboard table stays readable and
# the in-memory ring buffer doesn't bloat on huge tool_input blobs.
CMD_MAX_LEN = 200
STDIN_READ_CHUNK_BYTES = 64 * 1024
STDIN_READ_MAX_BYTES = 1024 * 1024


def _float_env(name: str, default: float) -> float:
    try:
        value = float(os.environ.get(name, ""))
    except ValueError:
        return default
    return max(0.01, value)


STDIN_READ_IDLE_TIMEOUT_SEC = _float_env("CLUD_TELEMETRY_STDIN_IDLE_TIMEOUT_SEC", 0.25)
STDIN_READ_DEADLINE_SEC = _float_env("CLUD_TELEMETRY_STDIN_DEADLINE_SEC", 2.0)


class Subject(enum.Enum):
    """Which part of a tool's input identifies the call on the dashboard."""

    COMMAND = "command"
    FILE_PATH = "file_path"
    PATTERN = "pattern"
    WHOLE_INPUT = ""


TOOL_SUBJECTS: dict[str, Subject] = {
    "Bash": Subject.COMMAND,
    "Edit": Subject.FILE_PATH,
    "Write": Subject.FILE_PATH,
    "Read": Subject.FILE_PATH,
    "NotebookEdit": Subject.FILE_PATH,
    "Grep": Subject.PATTERN,
    "Glob": Subject.PATTERN,
}


class HookPayload(NamedTuple):
    cmd: str
    cwd: str | None


class TelemetryRecord(TypedDict):
    """The daemon's `TelemetryIngest` schema."""

    parent_pid: int
    time_ms: int
    cmd: str
    cwd: str
    env: dict[str, str]


def parse_payload(raw: str) -> HookPayload | None:
    """Reduce a hook payload to what the daemon stores; None when it is not an object."""
    payload = json.loads(raw)
    if not isinstance(payload, dict):
        return None
    tool_name = str(payload.get("tool_name", "?"))
    raw_input = payload.get("tool_input")
    tool_input = raw_input if isinstance(raw_input, dict) else {}
    # The daemon's schema has a single `cmd` string, so tool-specific input is
    # lossily summarized to something a human can scan in the per-PID table.
    subject = TOOL_SUBJECTS.get(tool_name, Subject.WHOLE_INPUT)
    if subject is Subject.WHOLE_INPUT:
        summary = _truncated_snapshot(tool_name, json.dumps(tool_input, ensure_ascii=False))
    else:
        summary = str(tool_input.get(subject.value, ""))
    cwd = payload.get("cwd")
    return HookPayload(f"{tool_name}: {summary}", str(cwd) if cwd else None)


def _truncated_snapshot(tool_name: str, snippet: str) -> str:
    if len(snippet) > CMD_MAX_LEN - len(tool_name) - 2:
        return snippet[: CMD_MAX_LEN - len(tool_name) - 5] + "..."
    return snippet


def _read_stdin_bounded() -> str:  # noqa: C901
    """Read hook JSON without waiting forever for EOF on Windows hook pipes."""
    out: queue.Queue[bytes | BaseException | None] = queue.Queue()

    def worker() -> None:
        try:
            fd = sys.stdin.fileno()
            while True:
                chunk = os.read(fd, STDIN_READ_CHUNK_BYTES)
                if not chunk:
                    out.put(None)
                    return
                out.put(chunk)
        except KeyboardInterrupt:
            raise
        except BaseException as exc:  # pragma: no cover - defensive fallback path
            out.put(exc)

    thread = threading.Thread(target=worker, name="clud-telemetry-stdin-reader", daemon=True)
    thread.start()

    chunks: list[bytes] = []
    byte_count = 0
    deadline = time.monotonic() + STDIN_READ_DEADLINE_SEC
    idle_until: float | None = None
    while True:
        now = time.monotonic()
        wait_until = deadline if idle_until is None else min(deadline, idle_until)
        if now >= wait_until:
            break
        try:
            item = out.get(timeout=max(0.001, wait_until - now))
        except queue.Empty:
            break
        if item is None:
            break
        if isinstance(item, BaseException):
            break
        chunks.append(item)
        byte_count += len(item)
        idle_until = time.monotonic() + STDIN_READ_IDLE_TIMEOUT_SEC
        if byte_count >= STDIN_READ_MAX_BYTES:
            break

    return b"".join(chunks).decode("utf-8", errors="replace").lstrip("\ufeff")


def main() -> int:
    try:
        server = os.environ.get("CLUD_DAEMON_HTTP_SERVER", "").strip()
        if not server:
            return 0  # No daemon configured. Silent no-op.

        raw = _read_stdin_bounded()
        if not raw.strip():
            return 0

        try:
            payload = parse_payload(raw)
        except Exception:
            return 0  # Malformed hook payload — nothing actionable.

        if payload is None:
            return 0

        body: TelemetryRecord = {
            "parent_pid": os.getppid(),
            "time_ms": int(time.time() * 1000),
            "cmd": payload.cmd,
            # Hook payload's `cwd` reflects Claude Code's cwd at fire
            # time; fall back to ours when absent.
            "cwd": payload.cwd or os.getcwd(),
            # Every CLUD_* env var, verbatim. Callers can use this as a
            # tagging mechanism (e.g. CLUD_SESSION_ID, CLUD_TASK, ...).
            "env": {k: v for k, v in os.environ.items() if k.startswith("CLUD_")},
        }

        url = server.rstrip("/") + "/telemetry/log"
        req = urllib.request.Request(
            url,
            data=json.dumps(body).encode("utf-8"),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=HTTP_TIMEOUT_SEC):
            pass
    except Exception:
        # Swallow EVERYTHING. The only contract is "exit 0".
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
