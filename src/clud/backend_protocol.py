"""Typed boundary for clud's local backend protocol."""

import json
from dataclasses import asdict, dataclass
from enum import Enum
from typing import TypeVar

_T = TypeVar("_T")


@dataclass(frozen=True)
class DaemonEndpoint:
    base_url: str
    token: str

    @classmethod
    def from_discovery(cls, payload: object) -> "DaemonEndpoint":
        if not isinstance(payload, dict):
            raise ValueError("expected an API discovery object")
        base_url = payload.get("base_url")
        token = payload.get("token")
        if not isinstance(base_url, str) or not base_url:
            raise ValueError("API discovery requires a nonempty base_url")
        if not isinstance(token, str) or not token:
            raise ValueError("API discovery requires a nonempty token")
        return cls(base_url, token)

    @classmethod
    def from_daemon_info(cls, payload: object) -> tuple["DaemonEndpoint", str | None]:
        """Parse ``daemon.json`` into ``(DaemonEndpoint, version)``."""
        if not isinstance(payload, dict):
            raise ValueError("expected a daemon.json object")
        port = payload.get("dashboard_port")
        token = payload.get("api_token")
        if not isinstance(port, int) or isinstance(port, bool) or not 1 <= port <= 65535:
            raise ValueError("daemon.json requires a valid dashboard_port")
        if not isinstance(token, str) or not token:
            raise ValueError("daemon.json requires a nonempty api_token")
        version = payload.get("version")
        return (
            cls(f"http://127.0.0.1:{port}", token),
            version if isinstance(version, str) and version else None,
        )

    def __repr__(self) -> str:
        return f"DaemonEndpoint(base_url={self.base_url!r}, token=<redacted>)"


class HttpMethod(str, Enum):
    GET = "GET"
    POST = "POST"
    DELETE = "DELETE"


class Backend(str, Enum):
    CLAUDE = "claude"
    CODEX = "codex"
    ANTIGRAVITY = "antigravity"


class SessionOrigin(str, Enum):
    MCP = "mcp"


@dataclass(frozen=True)
class CreateSession:
    backend: Backend
    cwd: str
    safe: bool
    origin: SessionOrigin = SessionOrigin.MCP
    name: str | None = None
    model: str | None = None
    board_parent: str | None = None

    def to_wire(self) -> dict[str, object]:
        return {key: value for key, value in asdict(self).items() if value is not None}


@dataclass(frozen=True)
class SubmitTurn:
    message: str
    interrupt_running: bool = False

    def to_wire(self) -> dict[str, object]:
        return asdict(self)


@dataclass(frozen=True)
class CreatedSession:
    id: str

    @classmethod
    def from_wire(cls, payload: object) -> "CreatedSession":
        return cls(_required_text(payload, "id"))


@dataclass(frozen=True)
class SubmittedTurn:
    turn_id: str

    @classmethod
    def from_wire(cls, payload: object) -> "SubmittedTurn":
        return cls(_required_text(payload, "turn_id"))


def _required_text(payload: object, key: str) -> str:
    value = payload.get(key) if isinstance(payload, dict) else None
    if not isinstance(value, str) or not value:
        raise ValueError(f"expected nonempty {key}")
    return value


class SessionState(str, Enum):
    STARTING = "starting"
    RUNNING = "running"
    INTERRUPTING = "interrupting"
    IDLE = "idle"
    FAILED = "failed"
    TERMINATED = "terminated"

    @property
    def terminal(self) -> bool:
        return self in (SessionState.FAILED, SessionState.TERMINATED)


class TurnState(str, Enum):
    STARTING = "starting"
    RUNNING = "running"
    COMPLETED = "completed"
    INTERRUPTED = "interrupted"
    FAILED = "failed"
    KILLED = "killed"

    @property
    def terminal(self) -> bool:
        return self not in (TurnState.STARTING, TurnState.RUNNING)


@dataclass(frozen=True)
class TurnRecord:
    id: str
    state: TurnState
    generation: int | None
    disposition: str | None
    completed_at_ms: int | None
    created_at_ms: int | None = None

    @classmethod
    def from_wire(cls, payload: object) -> "TurnRecord":
        fields = _fields(payload, "turn")
        return cls(
            id=_required_text(fields, "id"),
            state=TurnState(_required_text(fields, "state")),
            generation=_optional(fields, "generation", int),
            disposition=_optional(fields, "disposition", str),
            completed_at_ms=_optional(fields, "completed_at_ms", int),
            created_at_ms=_optional(fields, "created_at_ms", int),
        )

    def to_summary(self) -> dict[str, object]:
        return {key: value for key, value in asdict(self).items() if value is not None}


class InjectionKind(str, Enum):
    DIRECTIVE = "directive"
    NOTE = "note"


class InjectionState(str, Enum):
    QUEUED = "queued"
    DELIVERING = "delivering"
    DELIVERED = "delivered"
    FAILED = "failed"
    SUPERSEDED = "superseded"


@dataclass(frozen=True)
class InjectionRecord:
    kind: InjectionKind
    state: InjectionState
    seq: int | None
    sender: str | None
    superseded_by_seq: int | None

    @classmethod
    def from_wire(cls, payload: object) -> "InjectionRecord":
        fields = _fields(payload, "injection")
        return cls(
            kind=InjectionKind(fields.get("kind", "directive")),
            state=InjectionState(_required_text(fields, "state")),
            seq=_optional(fields, "seq", int),
            sender=_optional(fields, "from", str),
            superseded_by_seq=_optional(fields, "superseded_by_seq", int),
        )

    @property
    def visible_directive(self) -> bool:
        return self.kind is InjectionKind.DIRECTIVE and (
            self.state
            in (InjectionState.QUEUED, InjectionState.DELIVERING, InjectionState.SUPERSEDED)
            or self.superseded_by_seq is not None
        )

    def to_summary(self) -> dict[str, object]:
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
    def from_wire(cls, payload: object) -> "SessionRecord":
        fields = _fields(payload, "session")
        backend = _optional(fields, "backend", str)
        return cls(
            state=SessionState(_required_text(fields, "state")),
            backend=Backend(backend) if backend else None,
            current_turn_id=_optional(fields, "current_turn_id", str),
            created_at_ms=_optional(fields, "created_at_ms", int),
            last_error=_optional(fields, "last_error", str),
            turns=tuple(map(TurnRecord.from_wire, _array(fields, "turns"))),
            injections=tuple(map(InjectionRecord.from_wire, _array(fields, "injections"))),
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


def _fields(payload: object, subject: str) -> dict[str, object]:
    if not isinstance(payload, dict):
        raise ValueError(f"expected {subject} object")
    return payload


def _array(fields: dict[str, object], key: str) -> list[object]:
    values = fields.get(key, [])
    if not isinstance(values, list):
        raise ValueError(f"expected {key} array")
    return values


def _optional(fields: dict[str, object], key: str, kind: type[_T]) -> _T | None:
    value = fields.get(key)
    if value is None:
        return None
    if not isinstance(value, kind) or (kind is int and isinstance(value, bool)):
        raise ValueError(f"expected {key} to be {kind.__name__}")
    return value


class EventKind(str, Enum):
    RAW_JSONL = "raw_jsonl"
    BACKEND_RESULT = "backend_result"


@dataclass(frozen=True)
class BackendResult:
    response: str | None
    conversation_id: str | None
    has_conversation_id: bool
    error: object
    usage: object
    has_usage: bool

    @classmethod
    def from_wire(cls, payload: object) -> "BackendResult":
        fields = _fields(payload, "backend result")
        response = fields.get("response")
        conversation_id = fields.get("conversation_id")
        return cls(
            response=response if isinstance(response, str) else None,
            conversation_id=conversation_id if isinstance(conversation_id, str) else None,
            has_conversation_id="conversation_id" in fields,
            error=fields.get("error"),
            usage=fields.get("usage"),
            has_usage="usage" in fields,
        )


@dataclass(frozen=True)
class SessionEvent:
    turn_id: str | None
    raw_line: str | None
    result: BackendResult | None
    wire: dict[str, object]

    @classmethod
    def from_wire(cls, payload: object) -> "SessionEvent":
        fields = _fields(payload, "event")
        kind = _required_text(fields, "kind")
        data = fields.get("data")
        raw_line = None
        result = None
        if isinstance(data, dict):
            if kind == EventKind.RAW_JSONL:
                raw_line = _optional(data, "line", str)
            elif kind == EventKind.BACKEND_RESULT:
                result = BackendResult.from_wire(data)
        return cls(_optional(fields, "turn_id", str), raw_line, result, fields)

    @property
    def seq(self) -> int | None:
        raw = self.wire.get("seq")
        return raw if isinstance(raw, int) and not isinstance(raw, bool) else None

    def text_fragments(self) -> tuple[str, ...]:
        if self.result and self.result.response is not None:
            return (self.result.response,)
        if self.raw_line is None:
            return ()
        return ProviderText.from_line(self.raw_line).fragments

    def antigravity_text_delta(self) -> str | None:
        """Streamed text delta from an Antigravity `step_update` agent response."""
        if self.raw_line is None:
            return None
        try:
            payload = _fields(json.loads(self.raw_line), "provider event")
        except ValueError:
            return None
        if payload.get("event") != "step_update":
            return None
        update = payload.get("step_update")
        if not isinstance(update, dict) or update.get("step_type") != "agent_response":
            return None
        delta = update.get("text_delta")
        return delta if isinstance(delta, str) and delta else None


class ProviderEventKind(str, Enum):
    RESULT = "result"
    ASSISTANT = "assistant"
    ITEM_COMPLETED = "item.completed"


@dataclass(frozen=True)
class ProviderText:
    fragments: tuple[str, ...] = ()

    @classmethod
    def from_line(cls, line: str) -> "ProviderText":
        try:
            payload = _fields(json.loads(line), "provider event")
            kind = ProviderEventKind(payload.get("type"))
        except (TypeError, ValueError):
            return cls()
        if kind is ProviderEventKind.RESULT:
            result = payload.get("result")
            if isinstance(result, dict):
                result = result.get("result") or result.get("text")
            return cls((result,)) if isinstance(result, str) else cls()
        if kind is ProviderEventKind.ITEM_COMPLETED:
            item = payload.get("item")
            if isinstance(item, dict) and item.get("type") == "agent_message":
                text = item.get("text")
                if isinstance(text, str):
                    return cls((text,))
            return cls()
        message = payload.get("message")
        content = message.get("content") if isinstance(message, dict) else None
        if not isinstance(content, list):
            return cls()
        return cls(
            tuple(
                block["text"]
                for block in content
                if isinstance(block, dict)
                and block.get("type") == "text"
                and isinstance(block.get("text"), str)
            )
        )


@dataclass(frozen=True)
class EventPage:
    events: tuple[SessionEvent, ...]
    next_cursor: int | None
    retention_gap: bool

    @classmethod
    def from_wire(cls, payload: object) -> "EventPage":
        fields = _fields(payload, "event page")
        return cls(
            events=tuple(map(SessionEvent.from_wire, _array(fields, "events"))),
            next_cursor=_optional(fields, "next_cursor", int),
            retention_gap=_optional(fields, "retention_gap", bool) or False,
        )


@dataclass(frozen=True)
class CollectedEvents:
    events: tuple[SessionEvent, ...]
    text: str
    next_cursor: int
    retention_gap: bool
    truncated: bool = False

    def to_wire_events(self) -> list[dict[str, object]]:
        return [event.wire for event in self.events]


@dataclass(frozen=True)
class InjectTurn:
    message: str
    client_msg_id: str
    interrupt: bool
    sender: str
    kind: InjectionKind
    ticket: str | None = None

    def to_wire(self) -> dict[str, object]:
        fields = asdict(self)
        fields["from"] = fields.pop("sender")
        return {key: value for key, value in fields.items() if value is not None}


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
    def from_wire(cls, payload: object) -> "InjectionReply":
        fields = _fields(payload, "injection reply")
        accepted = _optional(fields, "accepted", bool)
        seq = _optional(fields, "seq", int)
        duplicate = _optional(fields, "duplicate", bool)
        if accepted is None or seq is None or duplicate is None:
            raise ValueError("injection reply is missing accepted, seq, or duplicate")
        return cls(
            accepted=accepted,
            session_id=_required_text(fields, "session_id"),
            seq=seq,
            state=InjectionState(_required_text(fields, "state")),
            duplicate=duplicate,
            turn_id=_optional(fields, "turn_id", str),
            error=_optional(fields, "error", str),
        )

    def to_wire(self) -> dict[str, object]:
        return {key: value for key, value in asdict(self).items() if value is not None}


@dataclass(frozen=True)
class ApiError:
    code: str
    message: object

    @classmethod
    def from_wire(cls, payload: object) -> "ApiError":
        if not isinstance(payload, dict):
            return cls("error", payload)
        code = payload.get("code")
        return cls(code if isinstance(code, str) else "error", payload.get("message", payload))


@dataclass(frozen=True)
class BoardPost:
    to: str
    sender: str
    body: str

    def to_wire(self) -> dict[str, object]:
        return {"to": self.to, "from": self.sender, "body": self.body}


@dataclass(frozen=True)
class AgentCard:
    parent: str | None = None
    cwd: str | None = None
    worktree: str | None = None
    kind: str | None = None
    repo: str | None = None
    branch: str | None = None
    working_on: str | None = None
    state: str | None = None
    lease_remaining_ms: int | None = None
    idle_ms: int | None = None

    @classmethod
    def from_wire(cls, payload: object) -> "AgentCard":
        fields = _fields(payload, "agent card")
        return cls(
            parent=_optional(fields, "parent", str),
            cwd=_optional(fields, "cwd", str),
            worktree=_optional(fields, "worktree", str),
            kind=_optional(fields, "kind", str),
            repo=_optional(fields, "repo", str),
            branch=_optional(fields, "branch", str),
            working_on=_optional(fields, "working_on", str),
            state=_optional(fields, "state", str),
            lease_remaining_ms=_optional(fields, "lease_remaining_ms", int),
            idle_ms=_optional(fields, "idle_ms", int),
        )

    def to_summary(self) -> dict[str, object]:
        return {
            key: value for key, value in asdict(self).items() if value is not None and value != ""
        }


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

    def to_wire(self) -> dict[str, object]:
        return {key: value for key, value in asdict(self).items() if value is not None}


@dataclass(frozen=True)
class RepoLocation:
    repo: str | None = None
    branch: str | None = None
    worktree: str | None = None


@dataclass(frozen=True)
class BoardMessage:
    to: str | None
    wire: dict[str, object]

    @classmethod
    def from_wire(cls, payload: object) -> "BoardMessage":
        fields = _fields(payload, "board message")
        return cls(_optional(fields, "to", str), fields)

    @property
    def broadcast(self) -> bool:
        return self.to == "all"


@dataclass(frozen=True)
class BoardPage:
    messages: tuple[BoardMessage, ...]
    next_cursor: int
    wire: dict[str, object]

    @classmethod
    def from_wire(cls, payload: object, cursor: int) -> "BoardPage":
        fields = _fields(payload, "board page")
        next_cursor = _optional(fields, "next_cursor", int)
        messages = tuple(map(BoardMessage.from_wire, _array(fields, "messages")))
        return cls(messages, cursor if next_cursor is None else next_cursor, fields)

    def with_broadcast_limit(self, cap: int) -> tuple["BoardPage", int]:
        if cap < 0:
            return self, 0
        skipped = sum(message.broadcast for message in self.messages) - cap
        if skipped <= 0:
            return self, 0
        remaining = skipped
        kept = []
        for message in self.messages:
            if message.broadcast and remaining:
                remaining -= 1
            else:
                kept.append(message)
        wire = {**self.wire, "messages": [message.wire for message in kept]}
        return BoardPage(tuple(kept), self.next_cursor, wire), skipped
