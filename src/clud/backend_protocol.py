"""Typed boundary for clud's local backend protocol."""

from dataclasses import asdict, dataclass
from enum import Enum
from typing import NamedTuple, TypeVar

_T = TypeVar("_T")


class DaemonEndpoint(NamedTuple):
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

    def __repr__(self) -> str:
        return f"DaemonEndpoint(base_url={self.base_url!r}, token=<redacted>)"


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

    @classmethod
    def from_wire(cls, payload: object) -> "TurnRecord":
        fields = _fields(payload, "turn")
        return cls(
            id=_required_text(fields, "id"),
            state=TurnState(_required_text(fields, "state")),
            generation=_optional(fields, "generation", int),
            disposition=_optional(fields, "disposition", str),
            completed_at_ms=_optional(fields, "completed_at_ms", int),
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
    error: str | None
    usage: object

    @classmethod
    def from_wire(cls, payload: object) -> "BackendResult":
        fields = _fields(payload, "backend result")
        return cls(
            response=_optional(fields, "response", str),
            conversation_id=_optional(fields, "conversation_id", str),
            error=_optional(fields, "error", str),
            usage=fields.get("usage"),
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

    def to_wire_events(self) -> list[dict[str, object]]:
        return [event.wire for event in self.events]
