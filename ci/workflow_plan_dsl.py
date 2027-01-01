# pyright: strict
"""Stdlib-only typed GitHub Actions workflow plan DSL (`GEN-043f`, talos-hq/clud#3548).

Matches `ci_lint.workflow_dsl` byte-for-byte while staying 100% stdlib-only so
`forge-quick` containers and `basedpyright --strict` execute with zero
third-party packages.
"""

from __future__ import annotations

import dataclasses
import json
import re
import typing
from collections.abc import Callable, Sequence
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import TYPE_CHECKING, Generic, Protocol, TypeAlias, TypeVar, cast

from ci.ci_types import JsonObject, parse_object

if TYPE_CHECKING:
    from _typeshed import DataclassInstance

JsonScalar: TypeAlias = bool | int | float | str | None

#: Label that GitHub gives every self-hosted runner.
_SELF_HOSTED_LABEL = "self-hosted"


class NeedResult(Enum):
    """GitHub Actions `needs.<job>.result` values."""

    SUCCESS = "success"
    SKIPPED = "skipped"
    FAILURE = "failure"
    CANCELLED = "cancelled"
    EMPTY = ""
    OTHER = "<other>"

    # stringly: edge
    @classmethod
    def from_wire(cls, raw: object) -> NeedResult:
        if not isinstance(raw, str):
            return cls.EMPTY
        cleaned = raw.strip().lower()
        if not cleaned:
            return cls.EMPTY
        for member in cls:
            if member not in (cls.EMPTY, cls.OTHER) and member.value == cleaned:
                return member
        return cls.OTHER

    def is_ok_or_skipped(self) -> bool:
        return self in (NeedResult.SUCCESS, NeedResult.SKIPPED)

    def is_failed_or_cancelled(self) -> bool:
        return self in (NeedResult.FAILURE, NeedResult.CANCELLED)

    def is_unsuccessful_nonempty(self) -> bool:
        return self not in (NeedResult.EMPTY, NeedResult.SUCCESS, NeedResult.SKIPPED)


class WorkflowEvent(Enum):
    """GitHub Actions `github.event_name` values."""

    PUSH = "push"
    PULL_REQUEST = "pull_request"
    PULL_REQUEST_TARGET = "pull_request_target"
    MERGE_GROUP = "merge_group"
    SCHEDULE = "schedule"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    OTHER = ""

    # stringly: edge
    @classmethod
    def from_wire(cls, raw: object) -> WorkflowEvent:
        if not isinstance(raw, str):
            return cls.OTHER
        cleaned = raw.strip()
        for member in cls:
            if member is not cls.OTHER and member.value == cleaned:
                return member
        return cls.OTHER

    # stringly: edge
    def to_wire(self) -> str:
        return self.value


class PoolMode(Enum):
    """Runner pool routing mode (`CLUD_LINUX_X64_POOL_MODE`)."""

    AUTO = ""
    HOSTED = "hosted"
    SELF_HOSTED = "self-hosted"

    # stringly: edge
    @classmethod
    def from_wire(cls, raw: object) -> PoolMode:
        if isinstance(raw, cls):
            return raw
        if not isinstance(raw, str):
            return cls.AUTO
        cleaned = raw.strip().lower()
        for member in cls:
            if member.value == cleaned:
                return member
        return cls.AUTO


class RunnerOs(Enum):
    """GitHub Actions `runner.os` values."""

    LINUX = "linux"
    WINDOWS = "windows"
    MACOS = "macos"
    OTHER = ""

    # stringly: edge
    @classmethod
    def from_wire(cls, raw: object) -> RunnerOs:
        if not isinstance(raw, str):
            return cls.OTHER
        cleaned = raw.strip().lower()
        for member in cls:
            if member is not cls.OTHER and member.value == cleaned:
                return member
        return cls.OTHER


class RunnerEnv(Enum):
    """GitHub Actions `runner.environment` values."""

    SELF_HOSTED = _SELF_HOSTED_LABEL
    HOSTED = "hosted"
    GITHUB_HOSTED = "github-hosted"
    OTHER = ""

    # stringly: edge
    @classmethod
    def from_wire(cls, raw: object) -> RunnerEnv:
        if not isinstance(raw, str):
            return cls.OTHER
        cleaned = raw.strip().lower()
        for member in cls:
            if member is not cls.OTHER and member.value == cleaned:
                return member
        return cls.OTHER


class BuildTarget(Enum):
    """Target triples built and tested in clud workflows."""

    LINUX_X64 = "x86_64-unknown-linux-gnu"
    LINUX_ARM64 = "aarch64-unknown-linux-gnu"
    LINUX_MUSL_X64 = "x86_64-unknown-linux-musl"
    LINUX_MUSL_ARM64 = "aarch64-unknown-linux-musl"
    WINDOWS_X64 = "x86_64-pc-windows-msvc"
    WINDOWS_ARM64 = "aarch64-pc-windows-msvc"
    MACOS_X64 = "x86_64-apple-darwin"
    MACOS_ARM64 = "aarch64-apple-darwin"
    OTHER = ""

    # stringly: edge
    @classmethod
    def from_wire(cls, raw: object) -> BuildTarget:
        if not isinstance(raw, str):
            return cls.OTHER
        cleaned = raw.strip()
        for member in cls:
            if member is not cls.OTHER and member.value == cleaned:
                return member
        return cls.OTHER

    @property
    def is_windows(self) -> bool:
        return self in (BuildTarget.WINDOWS_X64, BuildTarget.WINDOWS_ARM64)

    @property
    def is_macos(self) -> bool:
        return self in (BuildTarget.MACOS_X64, BuildTarget.MACOS_ARM64)


def is_self_hosted_labels(runner_labels: str) -> bool:
    """True when a JSON runner-labels string selects a self-hosted runner."""
    return _SELF_HOSTED_LABEL in runner_labels


# stringly: edge
def parse_bool_flag(raw: str) -> bool:
    """Parse a workflow string boolean (`'true'` case-insensitively)."""
    return raw.strip().lower() == "true"


class JobId(Protocol):
    """A job of one workflow, as the workflow's own enum names it."""

    def to_wire(self) -> str: ...


@dataclass(frozen=True)
class Need:
    """One entry of `toJSON(needs)`: the job's result and its raw outputs."""

    result: NeedResult = NeedResult.EMPTY
    outputs: JsonObject = field(default_factory=JsonObject)


@dataclass(frozen=True)
class Needs:
    """Decoded `toJSON(needs)`, indexed by job id."""

    jobs: dict[str, Need] = field(default_factory=dict[str, Need])

    def of(self, job: JobId) -> Need:
        """The entry for `job`; a job missing from `needs` reads as an empty one."""
        return self.jobs.get(job.to_wire(), Need())


def parse_need(raw: object) -> Need:
    entry = parse_object(raw)
    return Need(
        result=NeedResult.from_wire(entry.members.get("result")), outputs=entry.child("outputs")
    )


def parse_needs(raw: object) -> Needs:
    members = parse_object(raw).members
    return Needs({str(job_id): parse_need(entry) for job_id, entry in members.items()})


def parse_needs_json(raw: str) -> Needs:
    """Decode `NEEDS_JSON` (no jobs on non-mapping payloads)."""
    return parse_needs(json.loads(raw or "{}"))


def need_result(needs: Needs, job: JobId) -> NeedResult:
    return needs.of(job).result


def parse_plan_scalar(raw: object, absent: PlanValue) -> PlanValue:
    """Coerce one present plan member to the type of its field."""
    if isinstance(absent, Enum):
        return next((member for member in type(absent) if member.value == raw), absent)
    if isinstance(absent, bool):
        # A flag of any other type is a malformed plan: fail the gate, never guess.
        if raw is not None and not isinstance(raw, bool):
            raise TypeError(f"plan flag must be a boolean, got {type(raw).__name__}")
        return absent if raw is None else raw
    if isinstance(absent, int):
        if not isinstance(raw, (int, float, str)):
            raise TypeError(f"plan number must be numeric, got {type(raw).__name__}")
        return int(raw)
    if isinstance(absent, str):
        return str(raw or absent)
    raise TypeError(f"plan field of type {type(absent).__name__!r} cannot be decoded")


def parse_plan(raw: str, absent: TPlan) -> TPlan:
    """Decode plan JSON into the type of `absent`, the inverse of `serialize_typed_plan`.

    `absent` supplies the value of every field the document lacks. Members are
    looked up by the dataclass's own field names, so reader and writer cannot
    disagree about a key.
    """
    members = parse_object(json.loads(raw)).members
    return dataclasses.replace(
        absent,
        **{
            item.name: parse_plan_scalar(members[item.name], getattr(absent, item.name))
            for item in dataclasses.fields(absent)
            if item.name in members
        },
    )


def parse_need_plan(need: Need, absent: TPlan) -> TPlan:
    """The `plan` output of an upstream job; `absent` when it published none."""
    raw = need.outputs.text("plan")
    if raw is None or not raw.strip():
        return absent
    return parse_plan(raw, absent)


@dataclass(frozen=True)
class GithubFileEntry:
    """One `key=value` line appended to `GITHUB_OUTPUT` or `GITHUB_ENV`."""

    key: str
    value: str


T = TypeVar("T", bound=Enum | JsonScalar)
TSchema = TypeVar("TSchema")
TVal = TypeVar("TVal", bound=Enum | JsonScalar)
TPlan = TypeVar("TPlan", bound="DataclassInstance")

_IDENT_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_-]*$")
_FLAT_PLAN_BOOL_RE = re.compile(
    r"\bneeds\.[A-Za-z0-9_-]+\.outputs\.[A-Za-z0-9_-]+\s*(?:==\s*'true'|!=\s*'false')",
    re.IGNORECASE,
)


def _validate_identifier(value: str, *, label: str) -> None:
    if not _IDENT_RE.match(value):
        raise ValueError(f"invalid {label}: {value!r}")


def _is_frozen_dataclass_type(cls: type[object]) -> bool:
    if not dataclasses.is_dataclass(cls):
        return False
    params = getattr(cls, "__dataclass_params__", None)
    return bool(getattr(params, "frozen", False))


def _is_frozen_dataclass_instance(obj: DataclassInstance) -> bool:
    if not dataclasses.is_dataclass(obj) or isinstance(obj, type):
        return False
    params = getattr(type(obj), "__dataclass_params__", None)
    return bool(getattr(params, "frozen", False))


if TYPE_CHECKING:
    PlanValue: TypeAlias = JsonScalar | Enum | DataclassInstance | Sequence["PlanValue"]


def render_plan_value(value: PlanValue) -> str:
    """Render a frozen `@dataclass` plan or field as compact JSON text."""
    if value is None or isinstance(value, (bool, int, float, str)):
        return json.dumps(value)
    if isinstance(value, Enum):
        return render_plan_value(value.value)
    if isinstance(value, (list, tuple)):
        return f"[{','.join(render_plan_value(item) for item in value)}]"
    if dataclasses.is_dataclass(value) and _is_frozen_dataclass_instance(value):
        members = (
            f"{json.dumps(field.name)}:{render_plan_value(getattr(value, field.name))}"
            for field in dataclasses.fields(value)
        )
        return f"{{{','.join(members)}}}"
    raise TypeError(
        f"unsupported typed-plan value of type {type(value).__name__!r}; "
        "use frozen @dataclass, Enum, bool, int, float, str, None, list, or tuple"
    )


def serialize_typed_plan(plan: DataclassInstance) -> str:
    """Serialize a frozen `@dataclass` plan into compact single-line JSON."""
    if not _is_frozen_dataclass_instance(plan):
        raise TypeError(
            f"typed plan must be a @dataclass(frozen=True) instance, got {type(plan).__name__!r}"
        )
    encoded = render_plan_value(plan)
    if "\n" in encoded or "\r" in encoded:  # pragma: no cover
        raise ValueError("serialized typed plan must be single-line JSON")
    return encoded


def write_typed_plan(
    plan: DataclassInstance, output_path: Path | str | None, *, key: str = "plan"
) -> str:
    """Serialize a frozen `@dataclass` plan and append `<key>=<json>` to `GITHUB_OUTPUT`."""
    _validate_identifier(key, label="output key")
    encoded = serialize_typed_plan(plan)
    if output_path is not None:
        path = Path(output_path)
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("a", encoding="utf-8") as handle:
            handle.write(f"{key}={encoded}\n")
    return encoded


def append_github_file(path: Path | str | None, entries: Sequence[GithubFileEntry]) -> None:
    """Append `key=value` lines to `GITHUB_OUTPUT` or `GITHUB_ENV`."""
    if path is None or not entries:
        return
    target = Path(path)
    target.parent.mkdir(parents=True, exist_ok=True)
    with target.open("a", encoding="utf-8") as handle:
        for entry in entries:
            if "\n" in entry.value or "\r" in entry.value:
                raise ValueError(f"multiline value not allowed for {entry.key!r}")
            handle.write(f"{entry.key}={entry.value}\n")


def _gha_literal(value: Enum | JsonScalar) -> str:
    if isinstance(value, Enum):
        return _gha_literal(value.value)
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, str):
        escaped = value.replace("'", "''")
        return f"'{escaped}'"
    raise TypeError(f"unsupported GHA literal of type {type(value).__name__!r}")


def _merge_unique(groups: tuple[tuple[str, ...], ...]) -> tuple[str, ...]:
    seen: set[str] = set()
    ordered: list[str] = []
    for group in groups:
        for item in group:
            if item not in seen:
                seen.add(item)
                ordered.append(item)
    return tuple(ordered)


@dataclass(frozen=True)
class Expr(Generic[T]):
    """Statically typed GitHub Actions expression AST node."""

    raw: str
    needs_jobs: tuple[str, ...] = ()

    def as_gha(self) -> str:
        return f"${{{{ {self.raw} }}}}"

    def eq(self, value: T) -> Expr[bool]:
        return Expr(f"{self.raw} == {_gha_literal(value)}", self.needs_jobs)

    def ne(self, value: T) -> Expr[bool]:
        return Expr(f"{self.raw} != {_gha_literal(value)}", self.needs_jobs)


@dataclass(frozen=True)
class PlanField(Expr[T]):
    """Typed reference to a field of a Stage-1 frozen dataclass JSON `plan` output."""

    job_id: str = ""
    output_key: str = "plan"
    field_path: tuple[str, ...] = ()


def not_expr(expr: Expr[bool]) -> Expr[bool]:
    """Logical negation of a typed boolean expression."""
    inner = f"({expr.raw})" if (" " in expr.raw and not expr.raw.startswith("!")) else expr.raw
    return Expr(f"!{inner}", expr.needs_jobs)


def and_expr(*exprs: Expr[bool]) -> Expr[bool]:
    """Logical conjunction of one or more typed boolean expressions."""
    if not exprs:
        raise ValueError("and_expr requires at least one Expr[bool]")
    joined = " && ".join(e.raw for e in exprs)
    return Expr(joined, _merge_unique(tuple(e.needs_jobs for e in exprs)))


@dataclass(frozen=True)
class PlanBinding:
    """Static `# ci-plan: <script.py>::<DataclassName>` binding above a planner job."""

    script_path: str
    dataclass_name: str
    output_key: str = "plan"

    def comment(self) -> str:
        return f"# ci-plan: {self.script_path}::{self.dataclass_name}"


def _resolve_field_type(schema: type[object], field_name: str) -> type[object] | None:
    try:
        hints = typing.get_type_hints(schema)
    except Exception:
        return None
    hint = hints.get(field_name)
    return hint if isinstance(hint, type) else None


class _FieldRecorder:
    """Runtime attribute path recorder backing `PlanRef.field(lambda p: p.flag)`."""

    def __init__(self, schema: type[object], path: tuple[str, ...] = ()) -> None:
        self._schema = schema
        self._path = path

    @property
    def path(self) -> tuple[str, ...]:
        return self._path

    def __getattr__(self, name: str) -> _FieldRecorder:
        if not dataclasses.is_dataclass(self._schema):
            raise AttributeError(f"{self._schema.__name__} is not a dataclass (accessing {name!r})")
        known = {field.name for field in dataclasses.fields(self._schema)}
        if name not in known:
            raise AttributeError(f"{self._schema.__name__} has no field {name!r}")
        nested = _resolve_field_type(self._schema, name)
        next_schema = (
            nested if (nested is not None and _is_frozen_dataclass_type(nested)) else object
        )
        return _FieldRecorder(next_schema, (*self._path, name))


@dataclass(frozen=True)
class PlanRef(Generic[TSchema]):
    """Statically typed handle to a Stage-1 planner/gate job's JSON `plan` output."""

    job_id: str
    schema: type[TSchema]
    output_key: str = "plan"
    script_path: str | None = None

    def __post_init__(self) -> None:
        if not _is_frozen_dataclass_type(self.schema):
            raise TypeError(f"{self.schema!r} must be a @dataclass(frozen=True) class")
        _validate_identifier(self.job_id, label="job_id")
        _validate_identifier(self.output_key, label="output_key")

    def field(self, getter: Callable[[TSchema], TVal]) -> PlanField[TVal]:
        """Extract a statically typed `PlanField[TVal]` via attribute access on `TSchema`."""
        recorder = _FieldRecorder(self.schema)
        result = getter(cast(TSchema, recorder))
        if not isinstance(result, _FieldRecorder) or not result.path:
            raise TypeError(
                "PlanRef.field getter must return a field attribute of the schema parameter"
            )
        field_expr = ".".join(result.path)
        raw = f"fromJSON(needs.{self.job_id}.outputs.{self.output_key}).{field_expr}"
        return PlanField(
            raw=raw,
            needs_jobs=(self.job_id,),
            job_id=self.job_id,
            output_key=self.output_key,
            field_path=result.path,
        )

    def binding(self, script_path: str | None = None) -> PlanBinding:
        resolved = script_path or self.script_path
        if not resolved:
            raise ValueError("PlanRef.binding requires script_path on PlanRef or as an argument")
        return PlanBinding(
            script_path=resolved,
            dataclass_name=self.schema.__name__,
            output_key=self.output_key,
        )


def plan_ref(
    job_id: str,
    schema: type[TSchema],
    *,
    output_key: str = "plan",
    script_path: str | None = None,
) -> PlanRef[TSchema]:
    """Create a statically typed `PlanRef[TSchema]` for a Stage-1 planner/gate job."""
    return PlanRef(job_id=job_id, schema=schema, output_key=output_key, script_path=script_path)


@dataclass(frozen=True)
class GateExpr:
    """Rendered Stage-2 job `if:` gate plus its automatically inferred `needs:`."""

    expression: str
    needs: tuple[str, ...]
    is_bridged: bool = False


def when_plan(expr: Expr[bool]) -> GateExpr:
    """Unbridged Stage-2 consumer gate: `${{ fromJSON(needs.<job>.outputs.plan).<field> }}`."""
    return GateExpr(expression=expr.as_gha(), needs=expr.needs_jobs, is_bridged=False)


def when_gated(expr: Expr[bool], *, gate_job: str | None = None) -> GateExpr:
    """Bridged (`GEN-043e`/`GEN-043f`-safe) Stage-2 consumer gate."""
    if gate_job is not None:
        _validate_identifier(gate_job, label="gate_job")
        gate = gate_job
    elif len(expr.needs_jobs) == 1:
        gate = expr.needs_jobs[0]
    else:
        raise ValueError(
            "when_gated requires an expression referencing one job, or explicit gate_job="
        )
    needs = _merge_unique(((gate,), expr.needs_jobs))
    rendered = (
        f"${{{{ always() && !cancelled() && needs.{gate}.result == 'success' && {expr.raw} }}}}"
    )
    return GateExpr(expression=rendered, needs=needs, is_bridged=True)


# --- Stdlib YAML block extractor & drift-check primitives --------------------


@dataclass(frozen=True)
class KeyVal:
    key: str
    value: str


@dataclass(frozen=True)
class _JobHeader:
    start_idx: int
    job_id: str
    comments: tuple[str, ...]


@dataclass(frozen=True)
class ParsedJob:
    job_id: str
    header_comments: tuple[str, ...]
    scalars: tuple[KeyVal, ...]
    needs: tuple[str, ...]
    outputs: tuple[KeyVal, ...]
    with_inputs: tuple[KeyVal, ...]
    raw_body: str

    def scalar(self, key: str) -> str | None:
        for entry in self.scalars:
            if entry.key == key:
                return entry.value
        return None

    def output(self, key: str) -> str | None:
        for entry in self.outputs:
            if entry.key == key:
                return entry.value
        return None

    def with_input(self, key: str) -> str | None:
        for entry in self.with_inputs:
            if entry.key == key:
                return entry.value
        return None


@dataclass(frozen=True)
class PlannerBindingExpectation:
    job_id: str
    binding: PlanBinding
    plan_output_expr: str


@dataclass(frozen=True)
class JobGateExpectation:
    job_id: str
    gate: GateExpr


@dataclass(frozen=True)
class WithInputExpectation:
    job_id: str
    input_key: str
    expression: str


@dataclass(frozen=True)
class DriftReport:
    """Result of verifying a workflow YAML against its typed DSL contract."""

    in_sync: bool
    path: str
    issues: tuple[str, ...]


class _YamlBlockKey(Enum):
    OUTPUTS = "outputs"
    WITH = "with"
    NEEDS = "needs"


def _parse_block_key(raw: str) -> _YamlBlockKey | None:
    for member in _YamlBlockKey:
        if raw == member.value:
            return member
    return None


# stringly: edge
def _split_kv(line: str) -> KeyVal | None:
    if ":" not in line:
        return None
    key, value = line.split(":", 1)
    return KeyVal(key.strip(), value.strip())


def _parse_needs_scalar(raw: str) -> tuple[str, ...]:
    cleaned = raw.strip()
    if not cleaned:
        return ()
    if cleaned.startswith("[") and cleaned.endswith("]"):
        parts = [p.strip().strip("'\"") for p in cleaned[1:-1].split(",")]
        return tuple(p for p in parts if p)
    return (cleaned.strip("'\""),)


def _consume_nested_line(
    active_block: _YamlBlockKey,
    stripped: str,
    needs: list[str],
    outputs: list[KeyVal],
    with_inputs: list[KeyVal],
) -> None:
    if active_block is _YamlBlockKey.NEEDS:
        if stripped.startswith("- "):
            needs.append(stripped[2:].strip().strip("'\""))
        return
    kv = _split_kv(stripped)
    if kv is None:
        return
    if active_block is _YamlBlockKey.OUTPUTS:
        outputs.append(kv)
    elif active_block is _YamlBlockKey.WITH:
        with_inputs.append(kv)


def _consume_top_job_line(
    stripped: str,
    scalars: list[KeyVal],
    needs: list[str],
) -> _YamlBlockKey | None:
    kv = _split_kv(stripped)
    if kv is None:
        return None
    block_key = _parse_block_key(kv.key)
    if block_key is _YamlBlockKey.NEEDS:
        if kv.value:
            needs.extend(_parse_needs_scalar(kv.value))
            return None
        return _YamlBlockKey.NEEDS
    if block_key in (_YamlBlockKey.OUTPUTS, _YamlBlockKey.WITH):
        return block_key
    if kv.value:
        scalars.append(kv)
    return None


def _parse_job_body(job_id: str, comments: tuple[str, ...], body_lines: list[str]) -> ParsedJob:
    scalars: list[KeyVal] = []
    needs: list[str] = []
    outputs: list[KeyVal] = []
    with_inputs: list[KeyVal] = []
    active_block: _YamlBlockKey | None = None

    for raw in body_lines:
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(raw) - len(raw.lstrip())
        if indent == 4:
            active_block = _consume_top_job_line(stripped, scalars, needs)
        elif indent == 6 and active_block is not None:
            _consume_nested_line(active_block, stripped, needs, outputs, with_inputs)

    return ParsedJob(
        job_id=job_id,
        header_comments=comments,
        scalars=tuple(scalars),
        needs=tuple(needs),
        outputs=tuple(outputs),
        with_inputs=tuple(with_inputs),
        raw_body="\n".join(body_lines),
    )


# stringly: edge
def extract_jobs(text: str) -> dict[str, ParsedJob]:
    """Parse top-level `jobs:` blocks from a GitHub Actions workflow using stdlib only."""
    lines = text.splitlines()
    jobs_start: int | None = None
    for idx, line in enumerate(lines):
        if line.rstrip() == "jobs:":
            jobs_start = idx + 1
            break
    if jobs_start is None:
        return {}

    headers: list[_JobHeader] = []
    pending_comments: list[str] = []
    for idx in range(jobs_start, len(lines)):
        raw = lines[idx]
        stripped = raw.strip()
        if not stripped:
            pending_comments.clear()
            continue
        indent = len(raw) - len(raw.lstrip())
        if indent == 0:
            break
        if indent == 2 and stripped.startswith("#"):
            pending_comments.append(stripped)
            continue
        if indent == 2 and stripped.endswith(":"):
            headers.append(_JobHeader(idx, stripped[:-1].strip(), tuple(pending_comments)))
            pending_comments.clear()

    parsed: dict[str, ParsedJob] = {}
    for pos, header in enumerate(headers):
        end_idx = headers[pos + 1].start_idx if pos + 1 < len(headers) else len(lines)
        parsed[header.job_id] = _parse_job_body(
            header.job_id, header.comments, lines[header.start_idx + 1 : end_idx]
        )
    return parsed


def check_equal(issues: list[str], label: str, actual: str | None, expected: str | None) -> None:
    if actual != expected:
        issues.append(f"{label}: expected {expected!r}, got {actual!r}")


def check_planners(
    issues: list[str],
    jobs: dict[str, ParsedJob],
    planners: tuple[PlannerBindingExpectation, ...],
) -> None:
    for planner in planners:
        job = jobs.get(planner.job_id)
        if job is None:
            issues.append(f"jobs.{planner.job_id}: missing planner/gate job")
            continue
        comment = planner.binding.comment()
        if comment not in job.header_comments:
            issues.append(
                f"jobs.{planner.job_id} header comment: missing {comment!r} "
                f"(found {job.header_comments!r})"
            )
        check_equal(
            issues,
            f"jobs.{planner.job_id}.outputs.plan",
            job.output("plan"),
            planner.plan_output_expr,
        )


def check_gates_and_inputs(
    issues: list[str],
    jobs: dict[str, ParsedJob],
    gates: tuple[JobGateExpectation, ...],
    with_inputs: tuple[WithInputExpectation, ...] = (),
) -> None:
    for expected_gate in gates:
        job = jobs.get(expected_gate.job_id)
        if job is None:
            issues.append(f"jobs.{expected_gate.job_id}: missing consumer job")
            continue
        missing_needs = [n for n in expected_gate.gate.needs if n not in job.needs]
        if missing_needs:
            issues.append(
                f"jobs.{expected_gate.job_id}.needs: missing {missing_needs!r} (has {job.needs!r})"
            )
        check_equal(
            issues,
            f"jobs.{expected_gate.job_id}.if",
            job.scalar("if"),
            expected_gate.gate.expression,
        )
    for expected_with in with_inputs:
        job = jobs.get(expected_with.job_id)
        if job is not None:
            check_equal(
                issues,
                f"jobs.{expected_with.job_id}.with.{expected_with.input_key}",
                job.with_input(expected_with.input_key),
                expected_with.expression,
            )


def find_legacy_flat_bools(text: str) -> tuple[str, ...]:
    return tuple(match.group(0) for match in _FLAT_PLAN_BOOL_RE.finditer(text))
