#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
# managed-by: clud
"""transcript_report.py — privacy-preserving report on a Claude session transcript.

Usage:
  transcript_report.py <transcript.jsonl> [--json] [--burst-threshold N]
                       [--jump-threshold TOKENS] [--context-floor TOKENS]
                       [--state-dir DIR]

Reads one Claude Code session transcript (JSONL) and reports what drove its
context usage (issue #1276):

* responses: rows collapsed by assistant ``message.id``. Claude Code repeats
  a response's ``usage`` on every row it splits that response into, so the
  output tokens are counted once per message id, not once per row.
* repeated tool-call bursts: identical tool calls (same tool name and the
  same input) inside one response, with the total copy count and the
  longest consecutive streak.
* compaction boundaries (``compact_boundary`` system rows), context jumps
  between consecutive responses, and terminal context errors.
* the history premium: how many responses held a context above
  ``--context-floor`` (default 100k) and how many tokens those responses
  re-sent above that floor. A tool result is paid for once, but the history
  behind it is re-sent on every later request; on 2026-11-07 five long-lived
  manager sessions held half of the fleet's 1.33B cache-read tokens while
  their tool output was under 1 MB each. The premium is derived from usage
  integers only and is the number to look at before blaming a tool.
* tool-result byte totals and the largest single result.
* the effective max-context setting, which a transcript does not record. It
  comes from clud's per-session launch-context record (#1675), joined by a
  hashed session id (see ``launch_context_key``) from
  ``<state>/launch-context/<key>.json``; ``<state>`` is ``--state-dir``, else
  ``$CLUD_DAEMON_STATE_DIR``, else ``~/.clud/state``. Without a record the
  field is reported as unavailable instead of being guessed. Per-response
  token and compaction numbers always come from the transcript.

Privacy: the report never contains prompts, commands, tool inputs, tool
output or the session id. Tool calls are identified by tool name plus a
fingerprint keyed with a random per-invocation salt, so a fingerprint can
only be compared within one report. The tool writes no files.

Run through clud's `tool run` subcommand:
  "$CLUD_EXE" tool run diagnostics/transcript_report.py ~/.claude/projects/<p>/<id>.jsonl

Exit codes:
  0  report printed
  1  usage error, or the transcript could not be read
"""

from __future__ import annotations

import argparse
import enum
import hashlib
import hmac
import json
import os
import re
import secrets
import sys
import time
from collections.abc import Iterable, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import NewType, TypedDict

# Bounded stdout (#1676, docs/architecture/bounded-output.md): a result over
# STDOUT_CAP_BYTES prints its head, a truncation notice, and the path of an
# artifact under the clud tmp dir that holds the full text.
STDOUT_CAP_BYTES = 32 * 1024


def _tool_output_dir() -> Path | None:
    override = os.environ.get("CLUD_TOOL_OUTPUT_DIR")
    if override:
        return Path(override)
    home = os.environ.get("USERPROFILE") or os.environ.get("HOME")
    return Path(home) / ".clud" / "tmp" / "tool-output" if home else None


def emit_bounded(text: str, name: str, cap: int = STDOUT_CAP_BYTES) -> None:
    data = text.encode("utf-8")
    if len(data) <= cap:
        print(text)
        return
    try:
        out_dir = _tool_output_dir()
        if out_dir is None:
            raise OSError("no home directory")
        out_dir.mkdir(parents=True, exist_ok=True)
        stamp = time.strftime("%Y%m%dT%H%M%S")
        artifact = out_dir / f"{name}-{stamp}-{os.getpid()}.txt"
        artifact.write_bytes(data)
        where = f"full output: {artifact}"
    except OSError as exc:
        where = f"full output could not be saved ({exc})"
    print(data[:cap].decode("utf-8", "ignore"))
    print(f"[TRUNCATED: showed {cap} of {len(data)} bytes; {where}]")


DEFAULT_BURST_THRESHOLD = 20
DEFAULT_JUMP_THRESHOLD = 50_000
#: Context at or above which a response is charged for its history. 100k is
#: well under every window the fleet launches with (200k..786k), so a session
#: that stays below it is not paying a measurable premium, and one that lives
#: above it is.
DEFAULT_CONTEXT_FLOOR = 100_000
#: Premium at which the text report names the compaction lever. Below this the
#: summary line is information; above it the session is the problem.
PREMIUM_HINT_TOKENS = 5_000_000

# Must match `launch_context::HASH_DOMAIN` in crates/clud-bin/src/launch_context.rs.
LAUNCH_CONTEXT_HASH_DOMAIN = "clud-launch-context-v1\0"
UNAVAILABLE = "unavailable: a transcript does not record the child environment"
_WORD = re.compile(r"[a-z0-9_-]{1,32}")
_MODEL = re.compile(r"[A-Za-z0-9._/:@\[\]~+-]{1,128}")
_VERSION = re.compile(r"[A-Za-z0-9._+-]{1,40}")

# A serialized enum member, a `source` explanation, or the provider's own
# stop word, passed through to the report unchanged.
WireTag = NewType("WireTag", str)
StopWord = NewType("StopWord", str)


class SettingSource(enum.Enum):
    AMBIENT = "ambient"
    CATALOG = "catalog"
    SERVED = "served"
    UNSET = "unset"
    UNKNOWN = "unknown"

    def to_wire(self) -> WireTag:
        return WireTag(self.value)


class Route(enum.Enum):
    DIRECT = "direct"
    UNIFIED_GATEWAY = "unified_gateway"
    CODEX_BRIDGE = "codex_bridge"
    NATIVE = "native"

    def to_wire(self) -> str:
        return self.value


class ContextError(enum.Enum):
    AUTOCOMPACT_THRASHING = "autocompact_thrashing"
    CONTEXT_LIMIT_REACHED = "context_limit_reached"
    PROMPT_TOO_LONG = "prompt_too_long"
    CONTEXT_WINDOW_EXCEEDED = "context_window_exceeded"

    def to_wire(self) -> WireTag:
        return WireTag(self.value)


# Lower-cased markers of a terminal context failure. Only the marker name is
# reported, never the surrounding text.
CONTEXT_ERROR_MARKERS = (
    ("autocompact is thrashing", ContextError.AUTOCOMPACT_THRASHING),
    ("context limit reached", ContextError.CONTEXT_LIMIT_REACHED),
    ("prompt is too long", ContextError.PROMPT_TOO_LONG),
    ("context window exceeded", ContextError.CONTEXT_WINDOW_EXCEEDED),
)


class SettingWire(TypedDict):
    value: int | None
    source: WireTag


class LaunchWire(TypedDict):
    clud_version: str | None
    harness: str | None
    harness_version: str | None
    route: str
    provider: str | None
    wire_model: str | None
    max_context_tokens: SettingWire
    auto_compact_window: SettingWire | None
    autocompact_pct_override: int | None


class SustainedWire(TypedDict):
    floor_tokens: int
    responses: int
    responses_over_floor: int
    median_context_tokens: int
    p90_context_tokens: int
    peak_context_tokens: int
    premium_tokens: int


class BurstWire(TypedDict):
    response: str
    tool: str
    call_fingerprint: str
    copies: int
    longest_streak: int
    output_tokens: int
    first_timestamp: str | None
    last_timestamp: str | None


class CompactionWire(TypedDict):
    timestamp: str | None
    trigger: str | None
    pre_tokens: int | None


# Functional form because `from` is a keyword.
JumpWire = TypedDict(
    "JumpWire", {"response": str, "timestamp": str | None, "from": int, "to": int}
)


class ContextErrorWire(TypedDict):
    timestamp: str | None
    kind: WireTag


class ToolResultsWire(TypedDict):
    count: int
    total_bytes: int
    max_bytes: int


class ResponseWire(TypedDict):
    response: str
    first_timestamp: str | None
    output_tokens: int
    context_tokens: int
    stop_reason: StopWord | None
    tool_calls: int


class TranscriptReport(TypedDict):
    rows: int
    malformed_rows: int
    responses: int
    output_tokens_total: int
    max_output_tokens_single_response: int
    tool_calls_total: int
    repeated_call_bursts: list[BurstWire]
    compactions: list[CompactionWire]
    context_jumps: list[JumpWire]
    context_errors: list[ContextErrorWire]
    sustained_context: SustainedWire
    tool_results: ToolResultsWire
    max_context_tokens: SettingWire
    launch_context: LaunchWire | None
    per_response: list[ResponseWire]


@dataclass(frozen=True)
class Setting:
    value: int | None
    source: SettingSource

    def to_wire(self) -> SettingWire:
        return {"value": self.value, "source": self.source.to_wire()}


@dataclass(frozen=True)
class LaunchContext:
    clud_version: str | None
    harness: str | None
    harness_version: str | None
    route: Route
    provider: str | None
    wire_model: str | None
    max_context_tokens: Setting
    auto_compact_window: Setting | None
    autocompact_pct_override: int | None

    def to_wire(self) -> LaunchWire:
        window = self.auto_compact_window
        return {
            "clud_version": self.clud_version,
            "harness": self.harness,
            "harness_version": self.harness_version,
            "route": self.route.to_wire(),
            "provider": self.provider,
            "wire_model": self.wire_model,
            "max_context_tokens": self.max_context_tokens.to_wire(),
            "auto_compact_window": None if window is None else window.to_wire(),
            "autocompact_pct_override": self.autocompact_pct_override,
        }


@dataclass(frozen=True)
class ToolUse:
    """One tool call; `canonical_input` is its input as key-sorted JSON."""

    tool: str
    canonical_input: str


@dataclass(frozen=True)
class CompactionRow:
    trigger: str | None
    pre_tokens: int | None


@dataclass(frozen=True)
class AssistantRow:
    message_id: str | None
    output_tokens: int
    input_tokens: int
    cache_read_tokens: int
    cache_creation_tokens: int
    finish_cause: StopWord | None
    calls: tuple[ToolUse, ...]


@dataclass(frozen=True)
class ToolResultsRow:
    sizes: tuple[int, ...]


@dataclass(frozen=True)
class Row:
    session_id: str | None
    timestamp: str | None
    errors: tuple[ContextError, ...]
    body: CompactionRow | AssistantRow | ToolResultsRow | None


@dataclass(frozen=True)
class ToolCall:
    tool: str
    fingerprint: str


@dataclass
class Response:
    message_id_fp: str
    first_ts: str | None
    last_ts: str | None
    output_tokens: int = 0
    input_tokens: int = 0
    cache_read_tokens: int = 0
    cache_creation_tokens: int = 0
    finish_cause: StopWord | None = None
    calls: list[ToolCall] = field(default_factory=list)

    @property
    def context_tokens(self) -> int:
        return self.input_tokens + self.cache_read_tokens + self.cache_creation_tokens

    def absorb(self, row: AssistantRow, ts: str | None, salt: bytes) -> None:
        self.last_ts = ts or self.last_ts
        # Usage repeats on every row of one response: keep the maximum,
        # never the sum.
        self.output_tokens = max(self.output_tokens, row.output_tokens)
        self.input_tokens = max(self.input_tokens, row.input_tokens)
        self.cache_read_tokens = max(self.cache_read_tokens, row.cache_read_tokens)
        self.cache_creation_tokens = max(self.cache_creation_tokens, row.cache_creation_tokens)
        if row.finish_cause is not None:
            self.finish_cause = row.finish_cause
        for call in row.calls:
            fp = _fingerprint(salt, call.tool + "\0" + call.canonical_input)
            self.calls.append(ToolCall(call.tool, fp))

    def to_wire(self) -> ResponseWire:
        return {
            "response": self.message_id_fp,
            "first_timestamp": self.first_ts,
            "output_tokens": self.output_tokens,
            "context_tokens": self.context_tokens,
            "stop_reason": self.finish_cause,
            "tool_calls": len(self.calls),
        }


def _fingerprint(salt: bytes, value: str) -> str:
    return hmac.new(salt, value.encode("utf-8"), hashlib.sha256).hexdigest()[:12]


def launch_context_key(session_id: str) -> str:
    """The join key clud's writer files the record under.

    First 16 hex chars of ``sha256("clud-launch-context-v1\\0" + session_id)``,
    the same bytes as ``launch_context::session_hash`` in Rust.
    """
    data = (LAUNCH_CONTEXT_HASH_DOMAIN + session_id).encode("utf-8")
    return hashlib.sha256(data).hexdigest()[:16]


def parse_setting(v: object) -> Setting | None:
    if not isinstance(v, dict):
        return None
    try:
        source = SettingSource(v.get("source"))
    except ValueError:
        return None
    value = v.get("value")
    if value is not None and (not isinstance(value, int) or isinstance(value, bool)):
        return None
    return Setting(value, source)


def parse_allowed(pattern: re.Pattern[str], v: object) -> str | None:
    return v if isinstance(v, str) and pattern.fullmatch(v) else None


def parse_launch_context(text: str, key: str) -> LaunchContext | None:
    """Allowlist one launch-context record; None when it is bad or not ``key``'s."""
    try:
        raw = json.loads(text)
    except ValueError:
        return None
    if not isinstance(raw, dict) or raw.get("session") != key:
        return None
    max_ctx = parse_setting(raw.get("max_context_tokens"))
    try:
        route = Route(raw.get("route"))
    except ValueError:
        return None
    if max_ctx is None:
        return None
    pct = raw.get("autocompact_pct_override")
    return LaunchContext(
        clud_version=parse_allowed(_VERSION, raw.get("clud_version")),
        harness=parse_allowed(_WORD, raw.get("harness")),
        harness_version=parse_allowed(_VERSION, raw.get("harness_version")),
        route=route,
        provider=parse_allowed(_WORD, raw.get("provider")),
        wire_model=parse_allowed(_MODEL, raw.get("wire_model")),
        max_context_tokens=max_ctx,
        auto_compact_window=parse_setting(raw.get("auto_compact_window")),
        autocompact_pct_override=pct
        if isinstance(pct, int) and not isinstance(pct, bool)
        else None,
    )


def load_launch_context(state_dir: Path, session_id: str) -> LaunchContext | None:
    """Read and allowlist the record for ``session_id``; None when absent or bad."""
    key = launch_context_key(session_id)
    path = state_dir / "launch-context" / (key + ".json")
    try:
        text = path.read_text(encoding="utf-8")
    except (OSError, ValueError):
        return None
    return parse_launch_context(text, key)


def default_state_dir() -> Path | None:
    """Mirror ``daemon::default_state_dir``: env override, else ~/.clud/state."""
    override = os.environ.get("CLUD_DAEMON_STATE_DIR")
    if override:
        return Path(override)
    home = os.environ.get("USERPROFILE") or os.environ.get("HOME")
    return Path(home) / ".clud" / "state" if home else None


def parse_count(v: object) -> int:
    return v if isinstance(v, int) and not isinstance(v, bool) else 0


def parse_text(obj: object) -> str:
    """Flatten the text in a row's message content (for marker matching only)."""
    if isinstance(obj, str):
        return obj
    if isinstance(obj, list):
        return " ".join(parse_text(x) for x in obj)
    if isinstance(obj, dict):
        return " ".join(parse_text(obj[k]) for k in ("text", "content", "message") if k in obj)
    return ""


def parse_result_size(content: object) -> int:
    if isinstance(content, str):
        return len(content.encode("utf-8"))
    if isinstance(content, list):
        return sum(len(parse_text(c).encode("utf-8")) for c in content)
    return 0


def parse_tool_uses(content: object) -> tuple[ToolUse, ...]:
    return tuple(
        ToolUse(
            block["name"] if isinstance(block.get("name"), str) else "?",
            json.dumps(block.get("input"), sort_keys=True, default=str),
        )
        for block in (content if isinstance(content, list) else [])
        if isinstance(block, dict) and block.get("type") == "tool_use"
    )


def parse_result_sizes(content: object) -> tuple[int, ...]:
    return tuple(
        parse_result_size(block.get("content"))
        for block in (content if isinstance(content, list) else [])
        if isinstance(block, dict) and block.get("type") == "tool_result"
    )


def parse_compaction(meta: object) -> CompactionRow:
    if not isinstance(meta, dict):
        return CompactionRow(None, None)
    trigger = meta.get("trigger")
    return CompactionRow(
        trigger=trigger if isinstance(trigger, str) else None,
        pre_tokens=parse_count(meta.get("preTokens")) or None,
    )


def parse_assistant(raw: object) -> AssistantRow:
    msg = raw if isinstance(raw, dict) else {}
    mid, stop = msg.get("id"), msg.get("stop_reason")
    raw_usage = msg.get("usage")
    usage = raw_usage if isinstance(raw_usage, dict) else {}
    return AssistantRow(
        message_id=mid if isinstance(mid, str) and mid else None,
        output_tokens=parse_count(usage.get("output_tokens")),
        input_tokens=parse_count(usage.get("input_tokens")),
        cache_read_tokens=parse_count(usage.get("cache_read_input_tokens")),
        cache_creation_tokens=parse_count(usage.get("cache_creation_input_tokens")),
        finish_cause=StopWord(stop) if isinstance(stop, str) else None,
        calls=parse_tool_uses(msg.get("content")),
    )


def parse_row(raw: object) -> Row | None:
    """One transcript row; None when it is not a JSON object."""
    if not isinstance(raw, dict):
        return None
    sid, ts, rtype = raw.get("sessionId"), raw.get("timestamp"), raw.get("type")
    session_id = sid if isinstance(sid, str) and sid else None
    timestamp = ts if isinstance(ts, str) else None
    if rtype == "system" and raw.get("subtype") == "compact_boundary":
        return Row(session_id, timestamp, (), parse_compaction(raw.get("compactMetadata")))
    raw_msg = raw.get("message")
    msg = raw_msg if isinstance(raw_msg, dict) else {}
    if rtype == "user":
        sizes = ToolResultsRow(parse_result_sizes(msg.get("content")))
        return Row(session_id, timestamp, (), sizes)
    haystack = (parse_text(raw.get("content")) + " " + parse_text(msg.get("content"))).lower()
    errors = tuple(error for needle, error in CONTEXT_ERROR_MARKERS if needle in haystack)
    body = parse_assistant(msg) if rtype == "assistant" else None
    return Row(session_id, timestamp, errors, body)


def _percentile(values: list[int], pct: int) -> int:
    """Nearest-rank percentile of ``values``; ``0`` for an empty list.

    Integer arithmetic only: the report must not depend on float formatting.
    """
    ordered = sorted(values)
    if not ordered:
        return 0
    rank = (pct * len(ordered) + 99) // 100
    return ordered[min(max(rank, 1), len(ordered)) - 1]


def sustained_context(contexts: list[int], floor: int) -> SustainedWire:
    """The tokens one session re-sent above ``floor`` (#2233).

    ``premium_tokens`` is ``sum(context - floor)`` over every response that
    held at least ``floor`` tokens. It is a lower bound on what the session
    cost: the same history is sent again on every request, and cache reads
    are billed, not free. Only usage integers go in, so nothing is leaked.
    """
    held = [c for c in contexts if c > 0]
    over = [c for c in held if c >= floor]
    return {
        "floor_tokens": floor,
        "responses": len(held),
        "responses_over_floor": len(over),
        "median_context_tokens": _percentile(held, 50),
        "p90_context_tokens": _percentile(held, 90),
        "peak_context_tokens": max(held, default=0),
        "premium_tokens": sum(c - floor for c in over),
    }


@dataclass
class _Tally:
    """What the rows of one transcript add up to."""

    salt: bytes
    session_id: str | None = None
    responses: dict[str, Response] = field(default_factory=dict)
    compactions: list[CompactionWire] = field(default_factory=list)
    errors: list[ContextErrorWire] = field(default_factory=list)
    result_sizes: list[int] = field(default_factory=list)
    malformed: int = 0

    def add(self, row: Row | None) -> None:
        if row is None:
            self.malformed += 1
            return
        if self.session_id is None:
            self.session_id = row.session_id
        ts, body = row.timestamp, row.body
        for error in row.errors:
            self.errors.append({"timestamp": ts, "kind": error.to_wire()})
        if isinstance(body, CompactionRow):
            self.compactions.append(
                {"timestamp": ts, "trigger": body.trigger, "pre_tokens": body.pre_tokens}
            )
        elif isinstance(body, ToolResultsRow):
            self.result_sizes.extend(body.sizes)
        elif isinstance(body, AssistantRow):
            self.add_assistant(body, ts)

    def add_assistant(self, row: AssistantRow, ts: str | None) -> None:
        mid = row.message_id
        if mid is None:
            self.malformed += 1
            return
        if mid not in self.responses:
            self.responses[mid] = Response(_fingerprint(self.salt, "msg:" + mid), ts, ts)
        self.responses[mid].absorb(row, ts, self.salt)


def _bursts(r: Response, threshold: int) -> list[BurstWire]:
    """Identical calls repeated at least ``threshold`` times, most copies first."""
    counts: dict[ToolCall, int] = {}
    longest: dict[ToolCall, int] = {}
    run_key: ToolCall | None = None
    run_len = 0
    for call in r.calls:
        counts[call] = counts.get(call, 0) + 1
        run_len = run_len + 1 if call == run_key else 1
        run_key = call
        longest[call] = max(longest.get(call, 0), run_len)
    return [
        {
            "response": r.message_id_fp,
            "tool": call.tool,
            "call_fingerprint": call.fingerprint,
            "copies": n,
            "longest_streak": longest[call],
            "output_tokens": r.output_tokens,
            "first_timestamp": r.first_ts,
            "last_timestamp": r.last_ts,
        }
        for call, n in sorted(counts.items(), key=lambda kv: -kv[1])
        if n >= threshold
    ]


def _context_jumps(responses: Iterable[Response], threshold: int) -> list[JumpWire]:
    jumps: list[JumpWire] = []
    prev: int | None = None
    for r in responses:
        ctx = r.context_tokens
        if prev is not None and ctx - prev >= threshold:
            jumps.append(
                {"response": r.message_id_fp, "timestamp": r.first_ts, "from": prev, "to": ctx}
            )
        if ctx:
            prev = ctx
    return jumps


def analyze(
    rows: Sequence[Row | None],
    *,
    burst_threshold: int = DEFAULT_BURST_THRESHOLD,
    jump_threshold: int = DEFAULT_JUMP_THRESHOLD,
    context_floor: int = DEFAULT_CONTEXT_FLOOR,
    salt: bytes | None = None,
    state_dir: Path | None = None,
) -> TranscriptReport:
    tally = _Tally(salt if salt is not None else secrets.token_bytes(16))
    for row in rows:
        tally.add(row)
    responses = list(tally.responses.values())
    session_id = tally.session_id
    launch = (
        load_launch_context(state_dir, session_id)
        if state_dir is not None and session_id is not None
        else None
    )
    return {
        "rows": len(rows),
        "malformed_rows": tally.malformed,
        "responses": len(responses),
        "output_tokens_total": sum(r.output_tokens for r in responses),
        "max_output_tokens_single_response": max((r.output_tokens for r in responses), default=0),
        "tool_calls_total": sum(len(r.calls) for r in responses),
        "repeated_call_bursts": [b for r in responses for b in _bursts(r, burst_threshold)],
        "compactions": tally.compactions,
        "context_jumps": _context_jumps(responses, jump_threshold),
        "context_errors": tally.errors,
        "sustained_context": sustained_context(
            [r.context_tokens for r in responses], max(0, context_floor)
        ),
        "tool_results": {
            "count": len(tally.result_sizes),
            "total_bytes": sum(tally.result_sizes),
            "max_bytes": max(tally.result_sizes, default=0),
        },
        "max_context_tokens": launch.max_context_tokens.to_wire()
        if launch
        else {"value": None, "source": WireTag(UNAVAILABLE)},
        "launch_context": launch.to_wire() if launch else None,
        "per_response": [r.to_wire() for r in responses],
    }


def _max_context_line(report: TranscriptReport) -> str:
    mc = report["max_context_tokens"]
    if report["launch_context"] is None:
        return f"max context: {mc['source']}"
    return f"max context: {mc['value']} (source: {mc['source']})"


def sustained_context_lines(s: SustainedWire) -> list[str]:
    """The history-premium summary, plus the lever when the premium is large."""
    premium_tokens = s["premium_tokens"]
    lines = [
        f"sustained context: {s['responses_over_floor']}/{s['responses']} responses at or"
        f" above {s['floor_tokens'] // 1000}k, median {s['median_context_tokens'] // 1000}k,"
        f" p90 {s['p90_context_tokens'] // 1000}k, peak {s['peak_context_tokens'] // 1000}k,"
        f" premium {premium_tokens / 1e6:.1f}M tokens"
    ]
    if premium_tokens >= PREMIUM_HINT_TOKENS:
        lines.append(
            "  that premium is history re-sent on every request, not tool output: a"
            " long-lived session is cheaper when it compacts earlier"
            " (CLAUDE_AUTOCOMPACT_PCT_OVERRIDE, e.g. 45), not when it compacts later"
        )
    return lines


def _launch_line(launch: LaunchWire) -> str:
    compact = launch["auto_compact_window"]
    value, source = (compact["value"], compact["source"]) if compact else (None, None)
    return (
        f"launch: route: {launch['route']} provider: {launch['provider']}"
        f" model: {launch['wire_model']} clud: {launch['clud_version']}"
        f" auto-compact window: {value} (source: {source})"
    )


def render_text(report: TranscriptReport) -> str:
    tool_results = report["tool_results"]
    bursts = report["repeated_call_bursts"]
    compactions = report["compactions"]
    jumps = report["context_jumps"]
    errors = report["context_errors"]
    lines = [
        f"rows: {report['rows']} (malformed: {report['malformed_rows']})",
        f"responses (by message id): {report['responses']}",
        f"output tokens (once per response): {report['output_tokens_total']}"
        f" (max single response: {report['max_output_tokens_single_response']})",
        f"tool calls: {report['tool_calls_total']}",
        f"tool results: {tool_results['count']} totaling"
        f" {tool_results['total_bytes']} bytes"
        f" (largest {tool_results['max_bytes']})",
        _max_context_line(report),
        *sustained_context_lines(report["sustained_context"]),
        f"repeated tool-call bursts: {len(bursts)}",
    ]
    for b in bursts:
        lines.append(
            f"  {b['copies']} x {b['tool']} [{b['call_fingerprint']}] in response"
            f" {b['response']} (streak {b['longest_streak']}, {b['output_tokens']} output"
            f" tokens, {b['first_timestamp']} .. {b['last_timestamp']})"
        )
    launch = report["launch_context"]
    if launch is not None:
        lines.append(_launch_line(launch))
    lines.append(f"compaction boundaries: {len(compactions)}")
    for c in compactions:
        lines.append(f"  {c['timestamp']} trigger={c['trigger']} pre_tokens={c['pre_tokens']}")
    lines.append(f"context jumps: {len(jumps)}")
    for j in jumps:
        lines.append(f"  {j['timestamp']} {j['from']} -> {j['to']}")
    lines.append(f"context errors: {len(errors)}")
    for e in errors:
        lines.append(f"  {e['timestamp']} {e['kind']}")
    return "\n".join(lines)


def parse_line(line: str) -> Row | None:
    try:
        raw = json.loads(line)
    except json.JSONDecodeError:
        return None
    return parse_row(raw)


def load_rows(path: Path) -> list[Row | None]:
    rows: list[Row | None] = []
    with path.open("r", encoding="utf-8", errors="replace") as fh:
        for line in fh:
            line = line.strip()
            if line:
                rows.append(parse_line(line))
    return rows


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("transcript", type=Path)
    parser.add_argument("--json", action="store_true", help="print the report as JSON")
    parser.add_argument("--burst-threshold", type=int, default=DEFAULT_BURST_THRESHOLD)
    parser.add_argument("--jump-threshold", type=int, default=DEFAULT_JUMP_THRESHOLD)
    parser.add_argument(
        "--context-floor",
        type=int,
        default=DEFAULT_CONTEXT_FLOOR,
        help="context size at or above which a response is charged for its history",
    )
    parser.add_argument(
        "--state-dir", type=Path, default=None, help="clud state dir holding launch-context/"
    )
    try:
        args = parser.parse_args(argv)
    except SystemExit as exc:
        return 0 if exc.code == 0 else 1
    try:
        rows = load_rows(args.transcript)
    except OSError as exc:
        print(f"cannot read transcript: {exc.strerror}", file=sys.stderr)
        return 1
    report = analyze(
        rows,
        burst_threshold=max(2, args.burst_threshold),
        jump_threshold=args.jump_threshold,
        context_floor=max(0, args.context_floor),
        state_dir=args.state_dir or default_state_dir(),
    )
    emit_bounded(
        json.dumps(report, indent=2) if args.json else render_text(report), "transcript_report"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
