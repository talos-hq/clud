# pyright: strict
"""Typed results of the bridge's own MCP tools, and their JSON envelope."""

from __future__ import annotations

from dataclasses import dataclass
from typing import Literal, TypedDict

from clud._json_node import JsonNode, encode_json, parse_json_tree, parse_member
from clud.backend_protocol import (
    AgentCardWire,
    InjectionReplyWire,
    InjectionWire,
    SessionState,
    TurnWire,
)


class ErrorWire(TypedDict):
    error: str


class SessionErrorWire(ErrorWire, total=False):
    session_id: str


class ToolErrorWire(TypedDict):
    ok: bool
    code: str
    message: str
    fix: str
    candidates: list[str]
    error: str


class OkWire(TypedDict):
    ok: bool


class FailureWire(OkWire):
    code: str
    message: str
    fix: str
    candidates: list[str]


class SessionStartedWire(TypedDict):
    session_id: str
    turn_id: str
    state: Literal["submitted"]
    done: bool
    waited_s: float
    note: str


class SessionKilledWire(TypedDict):
    session_id: str
    status: Literal["terminated"]


class _InjectRejection(TypedDict):
    accepted: bool
    session_id: str


class InjectRejectedWire(_InjectRejection, total=False):
    code: str
    error: str


class BoardNoteWire(TypedDict):
    skipped_broadcasts: int
    note: str


class _EmptyBoardRead(TypedDict):
    waited_s: float
    next_wait_seconds: int
    note: str


class EmptyBoardReadWire(_EmptyBoardRead, total=False):
    wait_seconds_capped_to: int


class CodexModelWire(TypedDict):
    id: str
    cli_id: str
    discovery_id: str
    default: bool
    default_effort: str
    source: str


class CodexModelsWire(TypedDict):
    default_model: str
    default_effort: str
    default_source: str
    families: dict[str, str]
    models: list[CodexModelWire]


class ModelsWire(TypedDict):
    codex: CodexModelsWire


class ManagedModelsWire(TypedDict):
    note: str


class WorktreeWarningWire(TypedDict):
    warning: str


class BoardWaitWire(TypedDict):
    waited_s: float


class EmptyBoardPageWire(TypedDict):
    messages: list[JsonNode]
    next_cursor: int


class BoardUnreadWire(TypedDict):
    count: int
    senders: list[str]
    latest_cursor: int
    note: str


class _GatewayRunning(TypedDict):
    running: bool


class GatewayIdleWire(_GatewayRunning, total=False):
    starting: bool


class GatewayConnectionWire(TypedDict):
    running: bool
    base_url: str
    protocol: str
    models_url: str
    messages_url: str
    auth_header: str
    client_token: str
    backend: str
    openrouter: bool
    lifetime: str


class _GatewayFailure(ErrorWire):
    remedy: str


class GatewayFailureWire(_GatewayFailure, total=False):
    stderr_tail: str


GatewayWire = GatewayIdleWire | GatewayConnectionWire | GatewayFailureWire | ErrorWire


class SnapshotWire(TypedDict):
    session_id: str
    state: SessionState
    current_turn_id: str | None
    done: bool
    elapsed_s: float
    turn: TurnWire
    last_error: str | None
    directives: list[InjectionWire]


class ProviderFieldsWire(TypedDict, total=False):
    """Fields an Antigravity run copies from its provider's own result."""

    conversation_id: str | None
    usage: JsonNode
    last_error: JsonNode | str | None


class _Result(TypedDict):
    session_id: str
    turn_id: str
    state: SessionState
    done: bool
    elapsed_s: float
    turn: TurnWire
    text: str
    next_cursor: int
    retention_gap: bool
    truncated: bool
    directives: list[InjectionWire]


class ResultWire(_Result, ProviderFieldsWire, total=False):
    waited_s: float
    events: list[JsonNode]
    next_wait_seconds: int
    note: str
    board_unread: BoardUnreadWire


class _RunJson(TypedDict):
    session_id: str
    turn_id: str
    state: SessionState
    text: str
    events: list[JsonNode]
    truncated: bool


class RunJsonWire(_RunJson, ProviderFieldsWire):
    pass


class StillRunningWire(TypedDict):
    session_id: str
    state: SessionState
    current_turn_id: str | None
    elapsed_s: float


class UnreadableWire(TypedDict):
    session_id: str
    error: str


class ExpandedSealWire(TypedDict):
    session_id: str
    turn_id: str
    state: SessionState
    elapsed_s: float
    text: str
    next_cursor: int
    retention_gap: bool
    truncated: bool
    last_error: JsonNode | str | None
    expanded: bool


class CollapsedSealWire(TypedDict):
    session_id: str
    expanded: bool
    note: str


class _WaitAny(TypedDict):
    session_id: str
    done: bool
    waited_s: float
    sealed: list[ExpandedSealWire | CollapsedSealWire]
    still_running: list[StillRunningWire]
    unreadable: list[UnreadableWire]


class WaitAnyWire(_WaitAny, total=False):
    next_wait_seconds: int
    note: str
    board_unread: BoardUnreadWire


class SealNoticeWire(TypedDict):
    kind: Literal["clud.session.sealed"]
    schema: int
    session_id: str
    turn_id: str
    state: SessionState
    exit_code: int | None
    summary: str
    elapsed_ms: int


class _Whoami(TypedDict):
    id: str


class WhoamiWire(_Whoami, AgentCardWire, total=False):
    note: str


ToolPayload = (
    JsonNode
    | ErrorWire
    | SessionErrorWire
    | ToolErrorWire
    | SessionStartedWire
    | SessionKilledWire
    | InjectRejectedWire
    | InjectionReplyWire
    | ModelsWire
    | SnapshotWire
    | ResultWire
    | WaitAnyWire
    | WhoamiWire
    | GatewayWire
)

_FAILURE_FIX = (
    "Read `message`; if it names a session_id, probe it with session_status "
    "before retrying instead of relaunching the work."
)


@dataclass(frozen=True)
class Outcome:
    """What a tool payload already says about its own success."""

    enveloped: bool
    error: str | None


def parse_outcome(payload: JsonNode) -> Outcome:
    error = parse_member(payload, "error")
    return Outcome(
        enveloped=not payload.is_object or parse_member(payload, "ok") is not None,
        error=None if error is None else str(error),
    )


def normalize(payload: JsonNode) -> JsonNode:
    """Give any tool payload the ``{ok, code, message, fix}`` shape."""
    outcome = parse_outcome(payload)
    if outcome.enveloped:
        return payload
    if outcome.error is None:
        ok: OkWire = {"ok": True}
        return parse_json_tree(ok).merged(payload)
    failure: FailureWire = {
        "ok": False,
        "code": "tool_failed",
        "message": outcome.error,
        "fix": _FAILURE_FIX,
        "candidates": [],
    }
    return parse_json_tree(failure).merged(payload)


def dump_payload(payload: ToolPayload) -> str:
    """Serialize a tool result in the ``{ok, code, message, fix}`` shape."""
    return encode_json(normalize(parse_json_tree(payload)), indent=2)


def dump_page(payload: JsonNode) -> str:
    """Serialize a board page without indentation."""
    return encode_json(normalize(payload), compact=True)
