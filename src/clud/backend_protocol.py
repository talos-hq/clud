# pyright: strict
"""Typed boundary for clud's local backend protocol."""

from collections.abc import Callable
from dataclasses import dataclass
from enum import Enum
from typing import NewType, TypedDict, TypeVar

from clud._json_node import (
    JsonNode,
    parse_json_text,
    parse_json_tree,
    parse_member,
    parse_text_member,
)

_T = TypeVar("_T", str, int, bool)
_R = TypeVar("_R")

#: Harness-defined subagent type, e.g. ``general-purpose``; an open set.
AgentType = NewType("AgentType", str)
#: Free text the daemon reports for a sealed turn, e.g. ``exit_0``.
TurnDisposition = NewType("TurnDisposition", str)


@dataclass(frozen=True)
class DaemonInfo:
    endpoint: "DaemonEndpoint"
    version: str | None


@dataclass(frozen=True)
class LimitedBoardPage:
    page: "BoardPage"
    skipped: int


@dataclass(frozen=True)
class DaemonEndpoint:
    base_url: str
    token: str

    @classmethod
    def parse_discovery(cls, payload: JsonNode) -> "DaemonEndpoint":
        fields = _fields(payload, "an API discovery")
        base_url = parse_text_member(fields, "base_url")
        token = parse_text_member(fields, "token")
        if not base_url:
            raise ValueError("API discovery requires a nonempty base_url")
        if not token:
            raise ValueError("API discovery requires a nonempty token")
        return cls(base_url, token)

    @classmethod
    def parse_daemon_info(cls, payload: JsonNode) -> DaemonInfo:
        """Parse ``daemon.json`` into ``DaemonInfo(endpoint, version)``."""
        fields = _fields(payload, "a daemon.json")
        port_node = parse_member(fields, "dashboard_port")
        port = port_node.scalar if port_node is not None else None
        token = parse_text_member(fields, "api_token")
        if not isinstance(port, int) or isinstance(port, bool) or not 1 <= port <= 65535:
            raise ValueError("daemon.json requires a valid dashboard_port")
        if not token:
            raise ValueError("daemon.json requires a nonempty api_token")
        return DaemonInfo(
            endpoint=cls(f"http://127.0.0.1:{port}", token),
            version=parse_text_member(fields, "version") or None,
        )

    def __repr__(self) -> str:
        return f"DaemonEndpoint(base_url={self.base_url!r}, token=<redacted>)"


class HttpMethod(Enum):
    GET = "GET"
    POST = "POST"
    DELETE = "DELETE"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value


class Backend(Enum):
    CLAUDE = "claude"
    CODEX = "codex"
    ANTIGRAVITY = "antigravity"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value

    # stringly: edge
    @classmethod
    def from_wire(cls, value: str) -> "Backend":
        return cls(value)


class SessionOrigin(Enum):
    MCP = "mcp"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value


class _CreateSession(TypedDict):
    backend: Backend
    cwd: str
    safe: bool
    origin: SessionOrigin


class CreateSessionWire(_CreateSession, total=False):
    name: str
    model: str
    board_parent: str


@dataclass(frozen=True)
class CreateSession:
    backend: Backend
    cwd: str
    safe: bool
    origin: SessionOrigin = SessionOrigin.MCP
    name: str | None = None
    model: str | None = None
    board_parent: str | None = None

    def to_wire(self) -> CreateSessionWire:
        wire: CreateSessionWire = {
            "backend": self.backend,
            "cwd": self.cwd,
            "safe": self.safe,
            "origin": self.origin,
        }
        if self.name is not None:
            wire["name"] = self.name
        if self.model is not None:
            wire["model"] = self.model
        if self.board_parent is not None:
            wire["board_parent"] = self.board_parent
        return wire


class SubmitTurnWire(TypedDict):
    message: str
    interrupt_running: bool


@dataclass(frozen=True)
class SubmitTurn:
    message: str
    interrupt_running: bool = False

    def to_wire(self) -> SubmitTurnWire:
        return {"message": self.message, "interrupt_running": self.interrupt_running}


@dataclass(frozen=True)
class CreatedSession:
    id: str

    @classmethod
    def parse_wire(cls, payload: JsonNode) -> "CreatedSession":
        return cls(parse_required_text(payload, "id"))


@dataclass(frozen=True)
class SubmittedTurn:
    turn_id: str

    @classmethod
    def parse_wire(cls, payload: JsonNode) -> "SubmittedTurn":
        return cls(parse_required_text(payload, "turn_id"))


def parse_required_text(payload: JsonNode, key: str) -> str:
    value = parse_text_member(payload, key)
    if not value:
        raise ValueError(f"expected nonempty {key}")
    return value


class SessionState(Enum):
    STARTING = "starting"
    RUNNING = "running"
    INTERRUPTING = "interrupting"
    IDLE = "idle"
    FAILED = "failed"
    TERMINATED = "terminated"

    @property
    def terminal(self) -> bool:
        return self in (SessionState.FAILED, SessionState.TERMINATED)

    # stringly: edge
    def to_wire(self) -> str:
        return self.value


class TurnState(Enum):
    STARTING = "starting"
    RUNNING = "running"
    COMPLETED = "completed"
    INTERRUPTED = "interrupted"
    FAILED = "failed"
    KILLED = "killed"

    @property
    def terminal(self) -> bool:
        return self not in (TurnState.STARTING, TurnState.RUNNING)

    # stringly: edge
    def to_wire(self) -> str:
        return self.value


class TurnWire(TypedDict, total=False):
    """A turn summary; empty when the session has recorded no turn."""

    id: str
    state: TurnState
    generation: int
    disposition: TurnDisposition
    completed_at_ms: int
    created_at_ms: int


@dataclass(frozen=True)
class TurnRecord:
    id: str
    state: TurnState
    generation: int | None
    disposition: TurnDisposition | None
    completed_at_ms: int | None
    created_at_ms: int | None = None

    @classmethod
    def parse_wire(cls, payload: JsonNode) -> "TurnRecord":
        fields = _fields(payload, "turn")
        disposition = parse_optional(fields, "disposition", str)
        return cls(
            id=parse_required_text(fields, "id"),
            state=TurnState(parse_required_text(fields, "state")),
            generation=parse_optional(fields, "generation", int),
            disposition=None if disposition is None else TurnDisposition(disposition),
            completed_at_ms=parse_optional(fields, "completed_at_ms", int),
            created_at_ms=parse_optional(fields, "created_at_ms", int),
        )

    def to_summary(self) -> TurnWire:
        wire: TurnWire = {"id": self.id, "state": self.state}
        if self.generation is not None:
            wire["generation"] = self.generation
        if self.disposition is not None:
            wire["disposition"] = self.disposition
        if self.completed_at_ms is not None:
            wire["completed_at_ms"] = self.completed_at_ms
        if self.created_at_ms is not None:
            wire["created_at_ms"] = self.created_at_ms
        return wire


class InjectionKind(Enum):
    DIRECTIVE = "directive"
    NOTE = "note"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value


class InjectionState(Enum):
    QUEUED = "queued"
    DELIVERING = "delivering"
    DELIVERED = "delivered"
    FAILED = "failed"
    SUPERSEDED = "superseded"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value


# Functional form: ``from`` is a Python keyword.
InjectionWire = TypedDict(
    "InjectionWire",
    {
        "seq": int | None,
        "from": str | None,
        "state": InjectionState,
        "superseded_by_seq": int | None,
    },
)


@dataclass(frozen=True)
class InjectionRecord:
    kind: InjectionKind
    state: InjectionState
    seq: int | None
    sender: str | None
    superseded_by_seq: int | None

    @classmethod
    def parse_wire(cls, payload: JsonNode) -> "InjectionRecord":
        fields = _fields(payload, "injection")
        kind = parse_member(fields, "kind")
        return cls(
            kind=InjectionKind.DIRECTIVE if kind is None else InjectionKind(kind.scalar),
            state=InjectionState(parse_required_text(fields, "state")),
            seq=parse_optional(fields, "seq", int),
            sender=parse_optional(fields, "from", str),
            superseded_by_seq=parse_optional(fields, "superseded_by_seq", int),
        )

    @property
    def visible_directive(self) -> bool:
        return self.kind is InjectionKind.DIRECTIVE and (
            self.state
            in (InjectionState.QUEUED, InjectionState.DELIVERING, InjectionState.SUPERSEDED)
            or self.superseded_by_seq is not None
        )

    def to_summary(self) -> InjectionWire:
        return {
            "seq": self.seq,
            "from": self.sender,
            "state": self.state,
            "superseded_by_seq": self.superseded_by_seq,
        }


@dataclass(frozen=True)
class SessionRecord:
    state: SessionState
    backend: Backend | None
    current_turn_id: str | None
    created_at_ms: int | None
    last_error: str | None
    turns: tuple[TurnRecord, ...]
    injections: tuple[InjectionRecord, ...]

    @classmethod
    def parse_wire(cls, payload: JsonNode) -> "SessionRecord":
        fields = _fields(payload, "session")
        backend = parse_optional(fields, "backend", str)
        return cls(
            state=SessionState(parse_required_text(fields, "state")),
            backend=Backend(backend) if backend else None,
            current_turn_id=parse_optional(fields, "current_turn_id", str),
            created_at_ms=parse_optional(fields, "created_at_ms", int),
            last_error=parse_optional(fields, "last_error", str),
            turns=parse_records(fields, "turns", TurnRecord.parse_wire),
            injections=parse_records(fields, "injections", InjectionRecord.parse_wire),
        )

    def turn(self, turn_id: str = "") -> TurnRecord | None:
        if turn_id:
            return next((turn for turn in self.turns if turn.id == turn_id), None)
        return self.turns[-1] if self.turns else None

    def turn_done(self, turn_id: str = "") -> bool:
        turn = self.turn(turn_id)
        return turn.state.terminal if turn else self.state.terminal


@dataclass(frozen=True)
class UnreadableSession:
    error: str


def _fields(payload: JsonNode, subject: str) -> JsonNode:
    if not payload.is_object:
        raise ValueError(f"expected {subject} object")
    return payload


def parse_records(fields: JsonNode, key: str, parse: Callable[[JsonNode], _R]) -> tuple[_R, ...]:
    values = parse_member(fields, key)
    if values is None:
        return ()
    if values.items is None:
        raise ValueError(f"expected {key} array")
    return tuple(map(parse, values.items))


def parse_optional(fields: JsonNode, key: str, kind: type[_T]) -> _T | None:
    node = parse_member(fields, key)
    if node is None or node.is_null:
        return None
    value = node.scalar
    if not isinstance(value, kind) or (kind is int and isinstance(value, bool)):
        raise ValueError(f"expected {key} to be {kind.__name__}")
    return value


class EventKind(Enum):
    RAW_JSONL = "raw_jsonl"
    BACKEND_RESULT = "backend_result"

    # stringly: edge
    @classmethod
    def from_wire(cls, value: str) -> "EventKind | None":
        try:
            return cls(value)
        except ValueError:
            return None


@dataclass(frozen=True)
class BackendResult:
    """A provider's final result; ``error`` and ``usage`` stay opaque."""

    response: str | None
    conversation_id: str | None
    has_conversation_id: bool
    error: JsonNode | None
    usage: JsonNode | None

    @classmethod
    def parse_wire(cls, payload: JsonNode) -> "BackendResult":
        fields = _fields(payload, "backend result")
        return cls(
            response=parse_text_member(fields, "response"),
            conversation_id=parse_text_member(fields, "conversation_id"),
            has_conversation_id=parse_member(fields, "conversation_id") is not None,
            error=parse_member(fields, "error"),
            usage=parse_member(fields, "usage"),
        )


@dataclass(frozen=True)
class SessionEvent:
    turn_id: str | None
    seq: int | None
    raw_line: str | None
    result: BackendResult | None
    wire: JsonNode

    @classmethod
    def parse_wire(cls, payload: JsonNode) -> "SessionEvent":
        fields = _fields(payload, "event")
        kind = EventKind.from_wire(parse_required_text(fields, "kind"))
        data = parse_member(fields, "data")
        raw_line = None
        result = None
        if data is not None and data.is_object:
            if kind is EventKind.RAW_JSONL:
                raw_line = parse_optional(data, "line", str)
            elif kind is EventKind.BACKEND_RESULT:
                result = BackendResult.parse_wire(data)
        seq_node = parse_member(fields, "seq")
        seq = seq_node.scalar if seq_node is not None else None
        return cls(
            turn_id=parse_optional(fields, "turn_id", str),
            seq=seq if isinstance(seq, int) and not isinstance(seq, bool) else None,
            raw_line=raw_line,
            result=result,
            wire=fields,
        )

    def text_fragments(self) -> tuple[str, ...]:
        if self.result and self.result.response is not None:
            return (self.result.response,)
        if self.raw_line is None:
            return ()
        return ProviderText.parse_line(self.raw_line).fragments

    def antigravity_text_delta(self) -> str | None:
        """Streamed text delta from an Antigravity `step_update` agent response."""
        if self.raw_line is None:
            return None
        return "".join(ProviderText.parse_antigravity_delta(self.raw_line).fragments) or None


class ProviderEventKind(Enum):
    RESULT = "result"
    ASSISTANT = "assistant"
    ITEM_COMPLETED = "item.completed"


@dataclass(frozen=True)
class ProviderText:
    fragments: tuple[str, ...] = ()

    @classmethod
    def parse_result(cls, payload: JsonNode) -> "ProviderText":
        result = parse_member(payload, "result")
        if result is not None and result.is_object:
            result = parse_member(result, "result") or parse_member(result, "text")
        if result is None or not isinstance(result.scalar, str):
            return cls()
        return cls((result.scalar,))

    @classmethod
    def parse_item_completed(cls, payload: JsonNode) -> "ProviderText":
        item = parse_member(payload, "item")
        if item is None or parse_text_member(item, "type") != "agent_message":
            return cls()
        text = parse_text_member(item, "text")
        return cls() if text is None else cls((text,))

    @classmethod
    def parse_content(cls, payload: JsonNode) -> "ProviderText":
        message = parse_member(payload, "message")
        content = parse_member(message, "content") if message is not None else None
        if content is None or content.items is None:
            return cls()
        texts = (
            parse_text_member(block, "text")
            for block in content.items
            if parse_text_member(block, "type") == "text"
        )
        return cls(tuple(text for text in texts if text is not None))

    @classmethod
    def parse_antigravity_delta(cls, line: str) -> "ProviderText":
        try:
            payload = _fields(parse_json_text(line), "provider event")
        except ValueError:
            return cls()
        update = parse_member(payload, "step_update")
        if parse_text_member(payload, "event") != "step_update" or update is None:
            return cls()
        if parse_text_member(update, "step_type") != "agent_response":
            return cls()
        text = parse_text_member(update, "text_delta")
        return cls() if text is None else cls((text,))

    @classmethod
    def parse_line(cls, line: str) -> "ProviderText":
        try:
            payload = _fields(parse_json_text(line), "provider event")
            kind = ProviderEventKind(parse_text_member(payload, "type"))
        except ValueError:
            return cls()
        if kind is ProviderEventKind.RESULT:
            return cls.parse_result(payload)
        if kind is ProviderEventKind.ITEM_COMPLETED:
            return cls.parse_item_completed(payload)
        return cls.parse_content(payload)


@dataclass(frozen=True)
class EventPage:
    events: tuple[SessionEvent, ...]
    next_cursor: int | None
    retention_gap: bool

    @classmethod
    def parse_wire(cls, payload: JsonNode) -> "EventPage":
        fields = _fields(payload, "event page")
        return cls(
            events=parse_records(fields, "events", SessionEvent.parse_wire),
            next_cursor=parse_optional(fields, "next_cursor", int),
            retention_gap=parse_optional(fields, "retention_gap", bool) or False,
        )


@dataclass(frozen=True)
class CollectedEvents:
    events: tuple[SessionEvent, ...]
    text: str
    next_cursor: int
    retention_gap: bool
    truncated: bool = False

    def to_wire_events(self) -> list[JsonNode]:
        return [event.wire for event in self.events]


_InjectSender = TypedDict("_InjectSender", {"from": str}, total=False)


class _InjectTurn(TypedDict):
    message: str
    client_msg_id: str
    interrupt: bool
    kind: InjectionKind


class InjectTurnWire(_InjectTurn, _InjectSender, total=False):
    ticket: str


@dataclass(frozen=True)
class InjectTurn:
    message: str
    client_msg_id: str
    interrupt: bool
    sender: str
    kind: InjectionKind
    ticket: str | None = None

    def to_wire(self) -> InjectTurnWire:
        wire: InjectTurnWire = {
            "message": self.message,
            "client_msg_id": self.client_msg_id,
            "interrupt": self.interrupt,
            "kind": self.kind,
        }
        if self.ticket is not None:
            wire["ticket"] = self.ticket
        wire["from"] = self.sender
        return wire


class _InjectionReply(TypedDict):
    accepted: bool
    session_id: str
    seq: int
    state: InjectionState
    duplicate: bool


class InjectionReplyWire(_InjectionReply, total=False):
    turn_id: str
    error: str


@dataclass(frozen=True)
class InjectionReply:
    accepted: bool
    session_id: str
    seq: int
    state: InjectionState
    duplicate: bool
    turn_id: str | None
    error: str | None

    @classmethod
    def parse_wire(cls, payload: JsonNode) -> "InjectionReply":
        fields = _fields(payload, "injection reply")
        accepted = parse_optional(fields, "accepted", bool)
        seq = parse_optional(fields, "seq", int)
        duplicate = parse_optional(fields, "duplicate", bool)
        if accepted is None or seq is None or duplicate is None:
            raise ValueError("injection reply is missing accepted, seq, or duplicate")
        return cls(
            accepted=accepted,
            session_id=parse_required_text(fields, "session_id"),
            seq=seq,
            state=InjectionState(parse_required_text(fields, "state")),
            duplicate=duplicate,
            turn_id=parse_optional(fields, "turn_id", str),
            error=parse_optional(fields, "error", str),
        )

    def to_wire(self) -> InjectionReplyWire:
        wire: InjectionReplyWire = {
            "accepted": self.accepted,
            "session_id": self.session_id,
            "seq": self.seq,
            "state": self.state,
            "duplicate": self.duplicate,
        }
        if self.turn_id is not None:
            wire["turn_id"] = self.turn_id
        if self.error is not None:
            wire["error"] = self.error
        return wire


@dataclass(frozen=True)
class ApiError:
    code: str
    message: JsonNode

    @classmethod
    def parse_wire(cls, payload: JsonNode) -> "ApiError":
        code = parse_text_member(payload, "code")
        message = parse_member(payload, "message")
        return cls("error" if code is None else code, payload if message is None else message)


BoardPostWire = TypedDict("BoardPostWire", {"to": str, "from": str, "body": str})


@dataclass(frozen=True)
class BoardPost:
    to: str
    sender: str
    body: str

    def to_wire(self) -> BoardPostWire:
        return {"to": self.to, "from": self.sender, "body": self.body}


class AgentState(Enum):
    ACTIVE = "active"
    IDLE = "idle"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value

    # stringly: edge
    @classmethod
    def from_wire(cls, value: str | None) -> "AgentState | None":
        if not value:
            return None
        return cls(value)


class AgentCardWire(TypedDict, total=False):
    parent: str
    cwd: str
    worktree: str
    kind: AgentType
    repo: str
    branch: str
    working_on: str
    state: AgentState
    lease_remaining_ms: int
    idle_ms: int


@dataclass(frozen=True)
class AgentCard:
    parent: str | None = None
    cwd: str | None = None
    worktree: str | None = None
    agent_type: AgentType | None = None
    repo: str | None = None
    branch: str | None = None
    working_on: str | None = None
    state: AgentState | None = None
    lease_remaining_ms: int | None = None
    idle_ms: int | None = None

    @classmethod
    def parse_wire(cls, payload: JsonNode) -> "AgentCard":
        fields = _fields(payload, "agent card")
        agent_type = parse_optional(fields, "kind", str)
        return cls(
            parent=parse_optional(fields, "parent", str),
            cwd=parse_optional(fields, "cwd", str),
            worktree=parse_optional(fields, "worktree", str),
            agent_type=None if agent_type is None else AgentType(agent_type),
            repo=parse_optional(fields, "repo", str),
            branch=parse_optional(fields, "branch", str),
            working_on=parse_optional(fields, "working_on", str),
            state=AgentState.from_wire(parse_optional(fields, "state", str)),
            lease_remaining_ms=parse_optional(fields, "lease_remaining_ms", int),
            idle_ms=parse_optional(fields, "idle_ms", int),
        )

    def to_summary(self) -> AgentCardWire:
        """The card's nonempty fields."""
        wire: AgentCardWire = {}
        if self.parent:
            wire["parent"] = self.parent
        if self.cwd:
            wire["cwd"] = self.cwd
        if self.worktree:
            wire["worktree"] = self.worktree
        if self.agent_type:
            wire["kind"] = self.agent_type
        if self.repo:
            wire["repo"] = self.repo
        if self.branch:
            wire["branch"] = self.branch
        self._add_activity(wire)
        return wire

    def _add_activity(self, wire: AgentCardWire) -> None:
        if self.working_on:
            wire["working_on"] = self.working_on
        if self.state is not None:
            wire["state"] = self.state
        if self.lease_remaining_ms is not None:
            wire["lease_remaining_ms"] = self.lease_remaining_ms
        if self.idle_ms is not None:
            wire["idle_ms"] = self.idle_ms


class _AgentUpdate(TypedDict):
    id: str
    working_on: str


class AgentUpdateWire(_AgentUpdate, total=False):
    parent: str
    cwd: str
    worktree: str
    repo: str
    branch: str
    lease_ttl_ms: int


class LeaseReleaseWire(TypedDict):
    id: str
    release: bool


#: Every JSON body the bridge sends to the daemon.
RequestBody = (
    CreateSessionWire
    | SubmitTurnWire
    | InjectTurnWire
    | BoardPostWire
    | AgentUpdateWire
    | LeaseReleaseWire
)


@dataclass(frozen=True)
class AgentUpdate:
    id: str
    working_on: str
    parent: str | None = None
    cwd: str | None = None
    worktree: str | None = None
    repo: str | None = None
    branch: str | None = None
    lease_ttl_ms: int | None = None

    def to_wire(self) -> AgentUpdateWire:
        wire: AgentUpdateWire = {"id": self.id, "working_on": self.working_on}
        if self.parent is not None:
            wire["parent"] = self.parent
        if self.cwd is not None:
            wire["cwd"] = self.cwd
        if self.worktree is not None:
            wire["worktree"] = self.worktree
        if self.repo is not None:
            wire["repo"] = self.repo
        if self.branch is not None:
            wire["branch"] = self.branch
        if self.lease_ttl_ms is not None:
            wire["lease_ttl_ms"] = self.lease_ttl_ms
        return wire


@dataclass(frozen=True)
class RepoLocation:
    repo: str | None = None
    branch: str | None = None
    worktree: str | None = None


class BoardMessagesWire(TypedDict):
    messages: list[JsonNode]


@dataclass(frozen=True)
class BoardMessage:
    to: str | None
    wire: JsonNode
    broadcast: bool = False

    @classmethod
    def parse_wire(cls, payload: JsonNode) -> "BoardMessage":
        fields = _fields(payload, "board message")
        to = parse_optional(fields, "to", str)
        return cls(to=to, wire=fields, broadcast=(to == "all"))


@dataclass(frozen=True)
class BoardPage:
    messages: tuple[BoardMessage, ...]
    next_cursor: int
    wire: JsonNode

    @classmethod
    def parse_wire(cls, payload: JsonNode, cursor: int) -> "BoardPage":
        fields = _fields(payload, "board page")
        next_cursor = parse_optional(fields, "next_cursor", int)
        messages = parse_records(fields, "messages", BoardMessage.parse_wire)
        return cls(messages, cursor if next_cursor is None else next_cursor, fields)

    def with_broadcast_limit(self, cap: int) -> LimitedBoardPage:
        if cap < 0:
            return LimitedBoardPage(self, 0)
        skipped = sum(message.broadcast for message in self.messages) - cap
        if skipped <= 0:
            return LimitedBoardPage(self, 0)
        remaining = skipped
        kept: list[BoardMessage] = []
        for message in self.messages:
            if message.broadcast and remaining:
                remaining -= 1
            else:
                kept.append(message)
        messages: BoardMessagesWire = {"messages": [message.wire for message in kept]}
        wire = self.wire.merged(parse_json_tree(messages))
        return LimitedBoardPage(BoardPage(tuple(kept), self.next_cursor, wire), skipped)
