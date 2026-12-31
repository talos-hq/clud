#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
# managed-by: clud
"""Count repeated Codex and Claude tool activity without exposing transcript content."""

from __future__ import annotations

import argparse
import hashlib
import hmac
import json
import posixpath
import re
import secrets
import shlex
import sys
from collections import Counter
from collections.abc import Iterable, Iterator, Sequence
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import NoReturn, TypedDict


class ToolName(Enum):
    WAIT = "wait"
    WAIT_AGENT = "wait_agent"
    SLEEP = "sleep"
    WRITE_STDIN = "write_stdin"
    EXEC_COMMAND = "exec_command"
    EXEC = "exec"
    OTHER = "other"


class CallCategory(Enum):
    WAIT = "wait"
    READ = "read"
    STATE_PROBE = "state_probe"
    VALIDATION = "validation"
    OTHER = "other"

    def to_wire(self) -> str:
        return self.value


class SimpleProgram(Enum):
    CAT = "cat"
    HEAD = "head"
    TAIL = "tail"
    RG = "rg"
    GREP = "grep"
    SED = "sed"
    GIT = "git"
    GH = "gh"
    BOSN = "bosn"
    SOLDR = "soldr"
    OTHER = "other"


class NestedTool(Enum):
    EXEC_COMMAND = "exec_command"
    WRITE_STDIN = "write_stdin"
    OTHER = "other"

    def to_wire(self) -> str:
        return self.value


class Friction(Enum):
    HOOK_REFUSAL = "hook_refusal"
    OUTPUT_CAP = "output_cap"
    OVER_32_KIB = "over_32_kib"


class OutputClass(Enum):
    FAILURE = "failure"
    WARNING = "warning"
    SUCCESS = "success"
    PROGRESS = "progress"
    TIMEOUT = "timeout"
    CANCELLATION = "cancellation"
    UNKNOWN = "unknown"

    def to_wire(self) -> str:
        return self.value


class WaitObservation(Enum):
    LIVE = "live"
    TERMINAL = "terminal"
    MISSING = "missing"
    UNKNOWN = "unknown"

    def to_wire(self) -> str:
        return self.value


class ReadObservation(Enum):
    SAME = "same_observed_text"
    CHANGED = "changed_observed_text"
    UNKNOWN = "unknown"

    def to_wire(self) -> str:
        return self.value


class Marker(Enum):
    """A transcript event that carries nothing but its occurrence."""

    TURN = "turn"
    COMPACTION = "compaction"
    MALFORMED = "malformed"
    MALFORMED_CALL = "malformed_call"


_WAIT_TOOL_NAMES = frozenset(
    {ToolName.WAIT, ToolName.WAIT_AGENT, ToolName.SLEEP, ToolName.WRITE_STDIN}
)
_READ_PROGRAMS = frozenset({SimpleProgram.CAT, SimpleProgram.HEAD, SimpleProgram.TAIL})


def parse_tool_name(raw: str) -> ToolName:
    for member in ToolName:
        if member is not ToolName.OTHER and member.value == raw:
            return member
    return ToolName.OTHER


def parse_simple_program(raw: str) -> SimpleProgram:
    for member in SimpleProgram:
        if member is not SimpleProgram.OTHER and member.value == raw:
            return member
    return SimpleProgram.OTHER


@dataclass(frozen=True)
class CallEvent:
    call_id: str
    tool: str
    arguments: str


@dataclass(frozen=True)
class ResultEvent:
    call_id: str
    text: str
    incomplete: bool  # non-text or binary content was excluded from `text`
    result_id: str | None
    has_id: bool  # also true for an id that is present but not a string


AuditEvent = Marker | CallEvent | ResultEvent


def parse_nested_tool(raw: str) -> NestedTool:
    for member in NestedTool:
        if member is not NestedTool.OTHER and member.value == raw:
            return member
    return NestedTool.OTHER


MAX_ROW_BYTES = 16 * 1024 * 1024
MAX_TRACKED = 100_000
MAX_NESTED_MENTIONS = 1000
FRICTION_MARKERS = {
    Friction.HOOK_REFUSAL: re.compile(
        r"^(?:Script error: )?Command blocked by PreToolUse hook:"
        r"|^[ \t]*PreToolUse[^\n]{0,160}\b(?:blocked\b|denied\b|Refused a )"
        r"|^[ \t]*(?:\[[a-z][a-z-]+\] )?Refused a ",
        re.I | re.M,
    ),
    Friction.OUTPUT_CAP: re.compile(
        r"^(?:Warning: truncated output\b|Original token count:|\[TRUNCATED:)",
        re.I | re.M,
    ),
}
READ = re.compile(r"(?:^|[\s;'\"(])(?:cat|head|tail|sed|rg|grep|read_file)(?:[\s;'\")]|$)")
FAIL = re.compile(
    r"(?:\berror(?:\[[^]\n]{1,32}\])?:|##\[error\]|\bcould not compile\b|"
    r"(?:^|\n)[ \t]*(?:FAIL(?:ED)?\b|panic\b))",
    re.I,
)
WARNING = re.compile(
    r"(?:\bwarning(?:\[[^]\n]{1,32}\])?:|##\[warning\]|(?:^|\n)[ \t]*warn\b)", re.I
)
SUCCESS = re.compile(r"(?:^|\n)[ \t]*(?:test result: ok\b|\d+ passed\b|PASS\b|finished `)", re.I)
ANSI = re.compile(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))")
PROGRESS = re.compile(
    r"(?:^|\n)[^\n]{0,160}(?:soldr\[cache\]|Compiling\s+\w|test\s+\S+\s+\.\.\.\s+ok\b|PASS\s+\[)",
    re.I,
)
TIMEOUT = re.compile(r"\b(?:timed out|timeout exceeded|deadline exceeded)\b", re.I)
CANCELLATION = re.compile(r"\b(?:cancelled|canceled)\b", re.I)
BINARY = re.compile(r"(?:data:[^\s;,]+;base64,|\"(?:image_url|data)\"\s*:\s*\"[A-Za-z0-9+/]{128})")


OUTPUT_CLASS_MARKERS = (
    (OutputClass.FAILURE, FAIL),
    (OutputClass.WARNING, WARNING),
    (OutputClass.SUCCESS, SUCCESS),
    (OutputClass.PROGRESS, PROGRESS),
    (OutputClass.TIMEOUT, TIMEOUT),
    (OutputClass.CANCELLATION, CANCELLATION),
)


class FrictionWire(TypedDict):
    hook_refusal: int
    output_cap: int
    over_32_kib: int


class AuditReport(TypedDict):
    schema_version: int
    tool_calls: int
    tool_results: int
    duplicate_calls: int
    conflicting_duplicate_calls: int
    duplicate_results: int
    result_identity_unknown: int
    conflicting_or_unknown_duplicate_results: int
    unmatched_results: int
    repeated_calls: int
    repeated_call_pairs: int
    repeated_pairs_by_category: dict[str, int]
    pair_interpretation: str
    repeated_by_category: dict[str, int]
    repeated_simple_command_shapes: int
    repeated_simple_read_targets: int
    nested_tool_mentions: dict[str, int]
    nested_interpretation: str
    output_bytes: int
    largest_output_bytes: int
    friction_results: FrictionWire
    incomplete_results: int
    malformed_rows: int
    turns: int
    compactions: int
    categories: dict[str, int]
    output_classes: dict[str, int]
    repeated_read_observations: dict[str, int]
    read_completeness: str
    target_interpretation: str
    wait_observations: dict[str, int]
    wait_interpretation: str
    category_interpretation: str
    output_class_interpretation: str
    command_shape_interpretation: str
    byte_scope: str
    tracking_truncated: bool
    nested_mentions_truncated: bool


class CohortReport(AuditReport):
    oversized_rows: int
    malformed_json_rows: int
    transcripts: int
    transcripts_with_friction: FrictionWire


@dataclass
class ReadStats:
    oversized_rows: int = 0
    malformed_json_rows: int = 0


@dataclass
class Tally:
    """Every count of the audit; `merge` combines independent transcripts."""

    tool_calls: int = 0
    tool_results: int = 0
    duplicate_calls: int = 0
    conflicting_duplicate_calls: int = 0
    duplicate_results: int = 0
    result_identity_unknown: int = 0
    conflicting_duplicate_results: int = 0
    unmatched_results: int = 0
    repeated_calls: int = 0
    repeated_call_pairs: int = 0
    repeated_simple_command_shapes: int = 0
    repeated_simple_read_targets: int = 0
    output_bytes: int = 0
    largest_output_bytes: int = 0
    incomplete_results: int = 0
    malformed_rows: int = 0
    turns: int = 0
    compactions: int = 0
    tracking_truncated: bool = False
    nested_mentions_truncated: bool = False
    categories: Counter[CallCategory] = field(default_factory=Counter)
    repeated_categories: Counter[CallCategory] = field(default_factory=Counter)
    repeated_pair_categories: Counter[CallCategory] = field(default_factory=Counter)
    nested_tools: Counter[NestedTool] = field(default_factory=Counter)
    friction: Counter[Friction] = field(default_factory=Counter)
    output_classes: Counter[OutputClass] = field(default_factory=Counter)
    read_observations: Counter[ReadObservation] = field(default_factory=Counter)
    wait_observations: Counter[WaitObservation] = field(default_factory=Counter)

    def merge(self, other: Tally) -> None:
        self.tool_calls += other.tool_calls
        self.tool_results += other.tool_results
        self.duplicate_calls += other.duplicate_calls
        self.conflicting_duplicate_calls += other.conflicting_duplicate_calls
        self.duplicate_results += other.duplicate_results
        self.result_identity_unknown += other.result_identity_unknown
        self.conflicting_duplicate_results += other.conflicting_duplicate_results
        self.unmatched_results += other.unmatched_results
        self.repeated_calls += other.repeated_calls
        self.repeated_call_pairs += other.repeated_call_pairs
        self.repeated_simple_command_shapes += other.repeated_simple_command_shapes
        self.repeated_simple_read_targets += other.repeated_simple_read_targets
        self.output_bytes += other.output_bytes
        self.largest_output_bytes = max(self.largest_output_bytes, other.largest_output_bytes)
        self.incomplete_results += other.incomplete_results
        self.malformed_rows += other.malformed_rows
        self.turns += other.turns
        self.compactions += other.compactions
        self.tracking_truncated |= other.tracking_truncated
        self.nested_mentions_truncated |= other.nested_mentions_truncated
        self.categories.update(other.categories)
        self.repeated_categories.update(other.repeated_categories)
        self.repeated_pair_categories.update(other.repeated_pair_categories)
        self.nested_tools.update(other.nested_tools)
        self.friction.update(other.friction)
        self.output_classes.update(other.output_classes)
        self.read_observations.update(other.read_observations)
        self.wait_observations.update(other.wait_observations)

    def to_wire(self) -> AuditReport:
        return {
            "schema_version": 1,
            "tool_calls": self.tool_calls,
            "tool_results": self.tool_results,
            "duplicate_calls": self.duplicate_calls,
            "conflicting_duplicate_calls": self.conflicting_duplicate_calls,
            "duplicate_results": self.duplicate_results,
            "result_identity_unknown": self.result_identity_unknown,
            "conflicting_or_unknown_duplicate_results": self.conflicting_duplicate_results,
            "unmatched_results": self.unmatched_results,
            "repeated_calls": self.repeated_calls,
            "repeated_call_pairs": self.repeated_call_pairs,
            "repeated_pairs_by_category": {
                k.to_wire(): self.repeated_pair_categories[k] for k in CallCategory
            },
            "pair_interpretation": "consecutive accepted call shapes; necessity unverified",
            "repeated_by_category": {
                k.to_wire(): self.repeated_categories[k] for k in CallCategory
            },
            "repeated_simple_command_shapes": self.repeated_simple_command_shapes,
            "repeated_simple_read_targets": self.repeated_simple_read_targets,
            "nested_tool_mentions": {k.to_wire(): self.nested_tools[k] for k in NestedTool},
            "nested_interpretation": "static mentions and literal shapes; not necessarily executed",
            "output_bytes": self.output_bytes,
            "largest_output_bytes": self.largest_output_bytes,
            "friction_results": friction_counts(self.friction),
            "incomplete_results": self.incomplete_results,
            "malformed_rows": self.malformed_rows,
            "turns": self.turns,
            "compactions": self.compactions,
            "categories": {k.to_wire(): self.categories[k] for k in CallCategory},
            "output_classes": {k.to_wire(): self.output_classes[k] for k in OutputClass},
            "repeated_read_observations": {
                k.to_wire(): self.read_observations[k] for k in ReadObservation
            },
            "read_completeness": "unknown; equal observed text does not establish unchanged input",
            "target_interpretation": (
                "simple absolute or explicit-cwd reads only; identity unverified"
            ),
            "wait_observations": {k.to_wire(): self.wait_observations[k] for k in WaitObservation},
            "wait_interpretation": "reported markers only; necessity and tree state unverified",
            "category_interpretation": "heuristic classifications; not a judgment of necessity",
            "output_class_interpretation": "heuristic markers per result; classes can overlap",
            "command_shape_interpretation": "recognized program name only; arguments may differ",
            "byte_scope": "included text bytes; binary-containing blocks excluded; not model tokens",
            "tracking_truncated": self.tracking_truncated,
            "nested_mentions_truncated": self.nested_mentions_truncated,
        }


def friction_counts(counts: Counter[Friction]) -> FrictionWire:
    return {
        "hook_refusal": counts[Friction.HOOK_REFUSAL],
        "output_cap": counts[Friction.OUTPUT_CAP],
        "over_32_kib": counts[Friction.OVER_32_KIB],
    }


@dataclass(frozen=True)
class CallRecord:
    shape: bytes
    group: CallCategory


@dataclass(frozen=True)
class CallPair:
    first_shape: bytes
    next_shape: bytes


@dataclass(frozen=True)
class ResultRecord:
    call_identity: bytes
    digest: bytes
    incomplete: bool


@dataclass
class ReadState:
    observed: hmac.HMAC
    uncertain: bool = False


@dataclass(frozen=True)
class CommandIdentity:
    shape: bytes
    target: bytes | None


@dataclass
class AuditState:
    """Bounded per-transcript tracking; keeps salted digests, never content."""

    salt: bytes
    tally: Tally = field(default_factory=Tally)
    calls: dict[bytes, CallRecord] = field(default_factory=dict)
    seen_shapes: set[bytes] = field(default_factory=set)
    seen_results: dict[bytes, ResultRecord] = field(default_factory=dict)
    read_states: dict[bytes, ReadState] = field(default_factory=dict)
    command_shapes: set[bytes] = field(default_factory=set)
    read_targets: set[bytes] = field(default_factory=set)
    uncertain_calls: set[bytes] = field(default_factory=set)
    seen_pairs: set[CallPair] = field(default_factory=set)
    previous_shape: bytes | None = None


def fingerprint(salt: bytes, value: str) -> bytes:
    return hmac.new(salt, value.encode("utf-8", "replace"), hashlib.sha256).digest()


def category(name: str, arguments: str) -> CallCategory:
    if parse_tool_name(name) in _WAIT_TOOL_NAMES:
        return CallCategory.WAIT
    if "tools.write_stdin(" in arguments or "tools.clock__" in arguments:
        return CallCategory.WAIT
    if READ.search(arguments):
        return CallCategory.READ
    if re.search(r"\b(?:git status|gh run|bosn ci show)\b", arguments):
        return CallCategory.STATE_PROBE
    if re.search(r"\b(?:test|pytest|nextest|clippy|lint)\b", arguments):
        return CallCategory.VALIDATION
    return CallCategory.OTHER


@dataclass(frozen=True)
class ExecArguments:
    command: str
    workdir: str | None = None


def parse_exec_arguments(arguments: str) -> ExecArguments | None:
    try:
        obj = json.loads(arguments)
    except (ValueError, TypeError, RecursionError):
        return None
    command = obj.get("cmd") if isinstance(obj, dict) else None
    if not isinstance(command, str):
        return None
    workdir = obj.get("workdir")
    return ExecArguments(command, workdir if isinstance(workdir, str) else None)


def parse_string_literal(text: str) -> str | None:
    """A double-quoted JS literal, read as JSON; None when it is not valid JSON."""
    try:
        value = json.loads(text)
    except ValueError:
        return None
    return value if isinstance(value, str) else None


def simple_command_identity(call: ExecArguments, salt: bytes) -> CommandIdentity | None:
    """Recognize only direct, simple argv; compound shell syntax remains unknown."""
    if any(c in call.command for c in "|;&<>`$\n\r"):
        return None
    try:
        argv = shlex.split(call.command)
    except ValueError:
        return None
    prog = parse_simple_program(argv[0]) if argv else SimpleProgram.OTHER
    if prog is SimpleProgram.OTHER:
        return None
    command_shape = fingerprint(salt, "program\0" + argv[0])
    target = None
    if prog in _READ_PROGRAMS and len(argv) == 2 and not argv[-1].startswith("-"):
        value = argv[-1]
        workdir = call.workdir
        if value.startswith("/"):
            target = fingerprint(salt, "target\0" + posixpath.normpath(value))
        elif workdir is not None and workdir.startswith("/"):
            target = fingerprint(
                salt, "target\0" + posixpath.normpath(posixpath.join(workdir, value))
            )
    return CommandIdentity(command_shape, target)


def static_exec_calls(name: str, arguments: str) -> Iterator[ExecArguments]:
    tool = parse_tool_name(name)
    if tool is ToolName.EXEC_COMMAND:
        call = parse_exec_arguments(arguments)
        if call is not None:
            yield call
    elif tool is ToolName.EXEC:
        # Static mentions are not proof that a JS branch actually executed.
        pattern = r'tools\.exec_command\(\s*\{\s*cmd\s*:\s*("(?:\\.|[^"\\])*")'
        for index, match in enumerate(re.finditer(pattern, arguments)):
            if index >= MAX_NESTED_MENTIONS:
                break
            command = parse_string_literal(match.group(1))
            if command is not None:
                yield ExecArguments(command)


def observe_repeat(state: AuditState, seen: set[bytes], item: bytes) -> bool:
    """Whether `item` was seen before; tracks it while there is room."""
    if item in seen:
        return True
    if len(seen) < MAX_TRACKED:
        seen.add(item)
    else:
        state.tally.tracking_truncated = True
    return False


def observe_identity(state: AuditState, identity: CommandIdentity) -> None:
    tally = state.tally
    tally.repeated_simple_command_shapes += int(
        observe_repeat(state, state.command_shapes, identity.shape)
    )
    if identity.target is not None:
        tally.repeated_simple_read_targets += int(
            observe_repeat(state, state.read_targets, identity.target)
        )


def wait_observation(text: str) -> WaitObservation:
    # These markers describe only what this tool result says, not whether
    # polling was necessary or a process tree has fully exited.
    terminal = re.search(r'["\']?exit_code["\']?\s*[:=]\s*-?\d+|Process exited with code', text)
    live = re.search(r'["\']?session_id["\']?\s*[:=]\s*\d+|Script running with cell ID', text)
    missing = re.search(r"(?:session|cell) (?:was )?not found", text, re.I)
    present = [
        observation
        for observation, found in (
            (WaitObservation.TERMINAL, terminal),
            (WaitObservation.LIVE, live),
            (WaitObservation.MISSING, missing),
        )
        if found
    ]
    return present[0] if len(present) == 1 else WaitObservation.UNKNOWN


@dataclass(frozen=True)
class OutputText:
    text: str
    incomplete: bool


def parse_block_text(item: object) -> str | None:
    """The text of one output block; None when it holds none or is binary."""
    if isinstance(item, dict) and item.get("type") in {"input_text", "output_text", "text"}:
        item = item.get("text")
    return item if isinstance(item, str) and not BINARY.search(item) else None


def parse_output(value: object) -> OutputText:
    """The text, and whether non-text/binary content was excluded."""
    if isinstance(value, list):
        blocks = [parse_block_text(item) for item in value]
        text = "".join(block for block in blocks if block is not None)
        return OutputText(text, any(block is None for block in blocks))
    if isinstance(value, str) and not BINARY.search(value):
        return OutputText(value, False)
    return OutputText("", True)


def parse_call(call_id: object, name: object, arguments: object) -> CallEvent | Marker:
    if not isinstance(call_id, str) or not isinstance(name, str):
        return Marker.MALFORMED_CALL
    if not isinstance(arguments, str):
        try:
            arguments = json.dumps(
                arguments, sort_keys=True, ensure_ascii=True, separators=(",", ":")
            )
        except (TypeError, ValueError, RecursionError):
            return Marker.MALFORMED_CALL
    return CallEvent(call_id, name, arguments)


def parse_result(call_id: object, output: object, result_id: object) -> ResultEvent | Marker:
    if not isinstance(call_id, str):
        return Marker.MALFORMED
    parsed = parse_output(output)
    return ResultEvent(
        call_id=call_id,
        text=parsed.text,
        incomplete=parsed.incomplete,
        result_id=result_id if isinstance(result_id, str) and result_id else None,
        has_id=bool(result_id),
    )


def parse_row(row: object) -> list[AuditEvent]:
    """Return bounded event kinds; retain no transcript content in the final report."""
    if not isinstance(row, dict):
        return [Marker.MALFORMED]
    kind = row.get("type")
    if kind == "turn_context":
        return [Marker.TURN]
    if kind == "compacted" or (kind == "system" and row.get("subtype") == "compact_boundary"):
        return [Marker.COMPACTION]
    if kind == "response_item":
        return parse_codex_item(row.get("payload"))
    if kind in {"assistant", "user"}:
        return parse_claude_blocks(row)
    return []


def parse_codex_item(item: object) -> list[AuditEvent]:
    if not isinstance(item, dict):
        return [Marker.MALFORMED]
    item_type = item.get("type")
    if item_type in {"custom_tool_call", "function_call"}:
        arguments = item.get("input", item.get("arguments"))
        return [parse_call(item.get("call_id"), item.get("name"), arguments)]
    if item_type in {"custom_tool_call_output", "function_call_output"}:
        return [parse_result(item.get("call_id"), item.get("output"), item.get("id"))]
    return []


def parse_claude_blocks(raw: object) -> list[AuditEvent]:
    row = raw if isinstance(raw, dict) else {}
    message = row.get("message")
    content = message.get("content") if isinstance(message, dict) else None
    out: list[AuditEvent] = []
    for index, item in enumerate(content if isinstance(content, list) else []):
        if not isinstance(item, dict):
            out.append(Marker.MALFORMED)
        elif item.get("type") == "tool_use":
            out.append(parse_call(item.get("id"), item.get("name"), item.get("input")))
        elif item.get("type") == "tool_result":
            row_id = row.get("uuid")
            result_id = f"{row_id}:{index}" if isinstance(row_id, str) else None
            out.append(parse_result(item.get("tool_use_id"), item.get("content"), result_id))
    return out


def analyze(rows: Iterable[list[AuditEvent]], *, salt: bytes | None = None) -> AuditReport:
    return tally_rows(rows, salt=salt).to_wire()


def tally_rows(rows: Iterable[list[AuditEvent]], *, salt: bytes | None = None) -> Tally:
    state = AuditState(salt if salt is not None else secrets.token_bytes(32))
    for row in rows:
        for event in row:
            if isinstance(event, CallEvent):
                record_call(state, event)
            elif isinstance(event, ResultEvent):
                record_result(state, event)
            else:
                record_marker(state, event)
    finalize_reads(state)
    return state.tally


def record_marker(state: AuditState, marker: Marker) -> None:
    if marker is Marker.TURN:
        state.tally.turns += 1
    elif marker is Marker.COMPACTION:
        state.tally.compactions += 1
    else:
        state.tally.malformed_rows += 1
        if marker is Marker.MALFORMED_CALL:
            break_pair_if_truncated(state)


def break_pair_if_truncated(state: AuditState) -> None:
    """An untracked call leaves a gap, so the next call has no known predecessor."""
    if state.tally.tracking_truncated:
        state.previous_shape = None


def observe_pair(state: AuditState, call: CallRecord) -> None:
    previous, state.previous_shape = state.previous_shape, call.shape
    if previous is None:
        return
    pair = CallPair(previous, call.shape)
    if pair in state.seen_pairs:
        state.tally.repeated_call_pairs += 1
        state.tally.repeated_pair_categories[call.group] += 1
    elif len(state.seen_pairs) < MAX_TRACKED:
        state.seen_pairs.add(pair)
    else:
        state.tally.tracking_truncated = True


def record_call(state: AuditState, event: CallEvent) -> None:
    tally, salt = state.tally, state.salt
    identity = fingerprint(salt, event.call_id)
    shape = fingerprint(salt, event.tool + "\0" + event.arguments)
    known = state.calls.get(identity)
    if known is not None:
        tally.duplicate_calls += 1
        if known.shape != shape:
            tally.conflicting_duplicate_calls += 1
            state.uncertain_calls.add(identity)
        break_pair_if_truncated(state)
        return
    if len(state.calls) >= MAX_TRACKED:
        tally.tracking_truncated = True
        break_pair_if_truncated(state)
        return
    call = CallRecord(shape, category(event.tool, event.arguments))
    for exec_call in static_exec_calls(event.tool, event.arguments):
        command_identity = simple_command_identity(exec_call, salt)
        if command_identity is not None:
            observe_identity(state, command_identity)
    if parse_tool_name(event.tool) is ToolName.EXEC:
        count_nested_mentions(event.arguments, tally)
    state.calls[identity] = call
    tally.tool_calls += 1
    tally.categories[call.group] += 1
    if shape in state.seen_shapes:
        tally.repeated_calls += 1
        tally.repeated_categories[call.group] += 1
    else:
        state.seen_shapes.add(shape)
    observe_pair(state, call)


def count_nested_mentions(arguments: str, tally: Tally) -> None:
    for index, match in enumerate(
        re.finditer(r"\btools\.([a-zA-Z_][a-zA-Z_0-9]*)\s*\(", arguments)
    ):
        if index >= MAX_NESTED_MENTIONS:
            tally.nested_mentions_truncated = True
            break
        tally.nested_tools[parse_nested_tool(match.group(1))] += 1


def is_replayed_result(state: AuditState, result_id: str | None, record: ResultRecord) -> bool:
    if result_id is None:
        # Without an event identity, count every observed block and mark the
        # uncertainty rather than assuming a second chunk is a replay.
        state.tally.result_identity_unknown += 1
        return False
    result_identity = fingerprint(state.salt, result_id)
    old = state.seen_results.get(result_identity)
    if old is None:
        if len(state.seen_results) < MAX_TRACKED:
            state.seen_results[result_identity] = record
        else:
            state.tally.tracking_truncated = True
        return False
    state.tally.duplicate_results += 1
    if old != record or record.incomplete:
        state.tally.conflicting_duplicate_results += 1
        state.uncertain_calls.update(
            identity
            for identity in (old.call_identity, record.call_identity)
            if identity in state.calls
        )
        read = state.read_states.get(record.call_identity)
        if read is not None:
            read.uncertain = True
    return True


def record_result(state: AuditState, event: ResultEvent) -> None:
    tally, salt, text = state.tally, state.salt, event.text
    call_identity = fingerprint(salt, event.call_id)
    record = ResultRecord(call_identity, fingerprint(salt, text), event.incomplete)
    if is_replayed_result(state, event.result_id, record):
        return
    size = len(text.encode("utf-8", "replace"))
    tally.tool_results += 1
    tally.output_bytes += size
    tally.largest_output_bytes = max(tally.largest_output_bytes, size)
    tally.incomplete_results += int(event.incomplete)
    record_output_classes(text, event.incomplete, tally)
    tally.friction[Friction.OVER_32_KIB] += int(size > 32 * 1024)
    for marker, pattern in FRICTION_MARKERS.items():
        tally.friction[marker] += int(bool(pattern.search(text)))
    call = state.calls.get(call_identity)
    if call is None:
        tally.unmatched_results += 1
    elif call.group is CallCategory.WAIT:
        observation = WaitObservation.UNKNOWN if event.incomplete else wait_observation(text)
        tally.wait_observations[observation] += 1
    elif call.group is CallCategory.READ:
        record_read(state, call_identity, text, event.incomplete or not event.has_id)


def record_output_classes(text: str, incomplete: bool, tally: Tally) -> None:
    matched = False
    clean = ANSI.sub("", text)
    for output_class, pattern in OUTPUT_CLASS_MARKERS:
        if pattern.search(clean):
            tally.output_classes[output_class] += 1
            matched = True
    if not matched or incomplete:
        tally.output_classes[OutputClass.UNKNOWN] += 1


def record_read(state: AuditState, call_identity: bytes, text: str, uncertain: bool) -> None:
    if call_identity not in state.read_states:
        observed = hmac.new(state.salt, digestmod=hashlib.sha256)
        state.read_states[call_identity] = ReadState(observed)
    read = state.read_states[call_identity]
    read.observed.update(text.encode("utf-8", "replace"))
    read.uncertain |= uncertain


def finalize_reads(state: AuditState) -> None:
    previous: dict[bytes, bytes | None] = {}
    for call_identity, call in state.calls.items():
        if call.group is not CallCategory.READ:
            continue
        read = state.read_states.get(call_identity)
        digest = (
            read.observed.digest()
            if read is not None
            and not read.uncertain
            and call_identity not in state.uncertain_calls
            else None
        )
        if call.shape in previous:
            old = previous[call.shape]
            observation = (
                ReadObservation.UNKNOWN
                if old is None or digest is None
                else ReadObservation.SAME
                if old == digest
                else ReadObservation.CHANGED
            )
            state.tally.read_observations[observation] += 1
        previous[call.shape] = digest


def parse_line(line: bytes) -> list[AuditEvent] | None:
    """The events of one JSONL row; None when it is not valid JSON."""
    try:
        row = json.loads(line)
    except (ValueError, UnicodeDecodeError, RecursionError):
        return None
    return parse_row(row)


def read_rows(path: str | Path, stats: ReadStats) -> Iterator[list[AuditEvent]]:
    with open(path, "rb") as stream:
        while True:
            line = stream.readline(MAX_ROW_BYTES + 1)
            if not line:
                break
            if len(line) > MAX_ROW_BYTES:
                while line and not line.endswith(b"\n"):
                    line = stream.readline(MAX_ROW_BYTES + 1)
                stats.oversized_rows += 1
                continue
            row = parse_line(line)
            if row is None:
                stats.malformed_json_rows += 1
            else:
                yield row


class SafeParser(argparse.ArgumentParser):
    def error(self, message: str) -> NoReturn:
        raise ValueError("invalid arguments")


def audit_transcripts(paths: Sequence[str]) -> CohortReport:
    total = Tally()
    stats = ReadStats()
    prevalence: Counter[Friction] = Counter()
    for path in paths:
        tally = tally_rows(read_rows(path, stats))
        for marker, count in tally.friction.items():
            prevalence[marker] += int(count > 0)
        total.merge(tally)
    return {
        **total.to_wire(),
        "oversized_rows": stats.oversized_rows,
        "malformed_json_rows": stats.malformed_json_rows,
        "transcripts": len(paths),
        "transcripts_with_friction": friction_counts(prevalence),
    }


def main(argv: list[str] | None = None) -> int:
    parser = SafeParser(description=__doc__)
    parser.add_argument("transcript", nargs="+")
    try:
        args = parser.parse_args(argv)
    except ValueError:
        print("codex_audit: invalid arguments", file=sys.stderr)
        return 2
    try:
        result = audit_transcripts(args.transcript)
    except OSError:
        print("codex_audit: could not read transcript", file=sys.stderr)
        return 1
    print(json.dumps(result, sort_keys=True, separators=(",", ":")))
    return 0


if __name__ == "__main__":
    sys.exit(main())
