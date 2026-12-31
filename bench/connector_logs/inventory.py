"""Identify Claude and clud logs usable for connector error analysis.

The inventory deliberately reads only structured metadata. It never emits
prompts, responses, tool payloads, or raw provider error strings.
"""

from __future__ import annotations

import argparse
import json
import os
import re
from collections import Counter
from collections.abc import Iterable
from dataclasses import dataclass, field
from datetime import UTC, datetime, timedelta
from enum import Enum
from pathlib import Path
from typing import Any, NewType, TypedDict

from ci.ci_types import StrIntMap


@dataclass(frozen=True)
class TranscriptCandidate:
    delta_seconds: float
    transcript: TranscriptInventory



class Connector(Enum):
    CODEX = "codex"
    DEEPSEEK = "deepseek"
    KIMI = "kimi"

    def to_wire(self) -> str:
        return self.value


class Attribution(Enum):
    """How confidently a bridge log was matched to transcripts, or why it was not."""

    UNATTRIBUTED = "unattributed"
    INVALID_START = "invalid_start"
    TEST_CONTAMINATED = "test_contaminated"
    PROVIDER_ONLY = "provider_only"
    EXACT = "exact"

    def to_wire(self) -> str:
        return self.value


CONNECTOR_MODEL_PREFIXES = {
    Connector.CODEX: ("gpt-", "codex"),
    Connector.DEEPSEEK: ("deepseek-",),
    Connector.KIMI: ("kimi-",),
}

#: A value the bridge wrote to its log; only counted, never interpreted.
LogLabel = NewType("LogLabel", str)
#: A validated three-digit HTTP status.
HttpStatusText = NewType("HttpStatusText", str)

# These labels are control-flow metadata, not provider-authored prose. Keep the
# list explicit so a future error message cannot accidentally reach stdout.
SAFE_ERROR_LABELS = (
    "api_error",
    "authentication_error",
    "billing_error",
    "cancelled",
    "context_length_exceeded",
    "insufficient_quota",
    "invalid_request_error",
    "model_context_window_exceeded",
    "overloaded_error",
    "quota_exceeded",
    "rate_limit_exceeded",
    "timeout",
    "transport",
    "usage_limit_reached",
)

MIN_UTC = datetime.min.replace(tzinfo=UTC)


class TranscriptWire(TypedDict):
    path: str
    session_id: str
    project_matches: bool
    start: str | None
    end: str | None
    providers: list[str]
    models: list[str]
    assistant_records: int
    api_error_statuses: StrIntMap
    error_labels: StrIntMap
    stop_reasons: StrIntMap
    malformed_lines: int
    usable: bool


class BridgeWire(TypedDict):
    path: str
    process_dir: str
    start: str | None
    records: int
    malformed_lines: int
    events: StrIntMap
    reasons: StrIntMap
    kinds: StrIntMap
    downstream_statuses: StrIntMap
    upstream_statuses: StrIntMap
    classes: StrIntMap
    codes: StrIntMap
    contamination_reasons: list[str]
    attribution: str
    providers: list[str]
    transcript_ids: list[str]
    start_delta_seconds: float | None
    usable: bool


class InventoryWire(TypedDict):
    project: str
    transcripts: list[TranscriptWire]
    bridges: list[BridgeWire]


@dataclass
class TranscriptInventory:
    path: str
    session_id: str
    project_matches: bool
    start: datetime | None = None
    end: datetime | None = None
    providers: list[str] = field(default_factory=list)
    models: list[str] = field(default_factory=list)
    assistant_records: int = 0
    api_error_statuses: StrIntMap = field(default_factory=StrIntMap)
    error_labels: StrIntMap = field(default_factory=StrIntMap)
    stop_reasons: StrIntMap = field(default_factory=StrIntMap)
    malformed_lines: int = 0

    @property
    def usable(self) -> bool:
        return self.project_matches and bool(self.providers) and self.start is not None

    def to_wire(self) -> TranscriptWire:
        return {
            "path": self.path,
            "session_id": self.session_id,
            "project_matches": self.project_matches,
            "start": iso(self.start),
            "end": iso(self.end),
            "providers": self.providers,
            "models": self.models,
            "assistant_records": self.assistant_records,
            "api_error_statuses": self.api_error_statuses,
            "error_labels": self.error_labels,
            "stop_reasons": self.stop_reasons,
            "malformed_lines": self.malformed_lines,
            "usable": self.usable,
        }


@dataclass
class BridgeInventory:
    path: str
    process_dir: str
    start: datetime | None
    records: int = 0
    malformed_lines: int = 0
    events: StrIntMap = field(default_factory=StrIntMap)
    reasons: StrIntMap = field(default_factory=StrIntMap)
    kinds: StrIntMap = field(default_factory=StrIntMap)
    downstream_statuses: StrIntMap = field(default_factory=StrIntMap)
    upstream_statuses: StrIntMap = field(default_factory=StrIntMap)
    classes: StrIntMap = field(default_factory=StrIntMap)
    codes: StrIntMap = field(default_factory=StrIntMap)
    contamination_reasons: list[str] = field(default_factory=list)
    attribution: Attribution = Attribution.UNATTRIBUTED
    providers: list[str] = field(default_factory=list)
    transcript_ids: list[str] = field(default_factory=list)
    start_delta_seconds: float | None = None

    @property
    def usable(self) -> bool:
        return self.attribution in (Attribution.EXACT, Attribution.PROVIDER_ONLY)

    def to_wire(self) -> BridgeWire:
        return {
            "path": self.path,
            "process_dir": self.process_dir,
            "start": iso(self.start),
            "records": self.records,
            "malformed_lines": self.malformed_lines,
            "events": self.events,
            "reasons": self.reasons,
            "kinds": self.kinds,
            "downstream_statuses": self.downstream_statuses,
            "upstream_statuses": self.upstream_statuses,
            "classes": self.classes,
            "codes": self.codes,
            "contamination_reasons": self.contamination_reasons,
            "attribution": self.attribution.to_wire(),
            "providers": self.providers,
            "transcript_ids": self.transcript_ids,
            "start_delta_seconds": self.start_delta_seconds,
            "usable": self.usable,
        }


def parse_timestamp(value: Any) -> datetime | None:
    if not isinstance(value, str) or not value:
        return None
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError:
        return None
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=UTC)
    return parsed.astimezone(UTC)


def connector_provider(model: Any) -> Connector | None:
    if not isinstance(model, str) or model == "<synthetic>":
        return None
    lowered = model.lower()
    for provider, prefixes in CONNECTOR_MODEL_PREFIXES.items():
        if lowered.startswith(prefixes):
            return provider
    return None


def safe_error_labels(value: Any) -> list[str]:
    """Return only allowlisted labels found in a structured error value."""
    strings: list[str] = []
    if isinstance(value, str):
        strings.append(value.lower())
    elif isinstance(value, dict):
        for key in ("code", "type", "kind", "category", "reason"):
            candidate = value.get(key)
            if isinstance(candidate, str):
                strings.append(candidate.lower())
    labels = {
        label
        for text in strings
        for label in SAFE_ERROR_LABELS
        if re.search(rf"(?<![a-z0-9_]){re.escape(label)}(?![a-z0-9_])", text)
    }
    return sorted(labels)


def safe_http_status(value: Any) -> HttpStatusText | None:
    """Return a normalized HTTP status without forwarding arbitrary text."""
    if isinstance(value, bool) or not isinstance(value, (int, str)):
        return None
    text = str(value)
    if not re.fullmatch(r"[1-5]\d{2}", text):
        return None
    return HttpStatusText(text)


def _counter_dict(counter: Counter[str]) -> StrIntMap:
    return StrIntMap(sorted(counter.items()))


@dataclass(frozen=True)
class AssistantTurn:
    model: str
    connector: Connector | None
    stop_reason: LogLabel | None


@dataclass(frozen=True)
class TranscriptRecord:
    timestamp: datetime | None
    cwd: str | None
    assistant: AssistantTurn | None
    error_status: HttpStatusText | None
    error_labels: tuple[str, ...]


def parse_assistant_turn(message: object) -> AssistantTurn | None:
    if not isinstance(message, dict):
        return None
    model, stop_reason = message.get("model"), message.get("stop_reason")
    return AssistantTurn(
        model=str(model),
        connector=connector_provider(model),
        stop_reason=LogLabel(stop_reason) if isinstance(stop_reason, str) and stop_reason else None,
    )


def parse_transcript_line(line: str) -> TranscriptRecord | None:
    """One transcript record; ``None`` when the line is JSON but not an object."""
    record = json.loads(line)
    if not isinstance(record, dict):
        return None
    cwd = record.get("cwd")
    api_error = record.get("isApiErrorMessage") is True
    has_error = api_error or record.get("type") == "error"
    return TranscriptRecord(
        timestamp=parse_timestamp(record.get("timestamp")),
        cwd=cwd if isinstance(cwd, str) else None,
        assistant=parse_assistant_turn(record.get("message"))
        if record.get("type") == "assistant"
        else None,
        error_status=safe_http_status(record.get("apiErrorStatus")) if api_error else None,
        error_labels=tuple(safe_error_labels(record.get("error"))) if has_error else (),
    )


def _normalized_cwd(cwd: str) -> str:
    try:
        return os.path.normcase(str(Path(cwd).resolve()))
    except OSError:
        return os.path.normcase(os.path.abspath(cwd))


def inventory_transcript(path: Path, project: Path) -> TranscriptInventory:
    models: set[str] = set()
    providers: set[str] = set()
    statuses: Counter[str] = Counter()
    labels: Counter[str] = Counter()
    stop_reasons: Counter[str] = Counter()
    timestamps: list[datetime] = []
    project_matches = False
    assistant_records = 0
    malformed = 0
    expected_project = os.path.normcase(str(project.resolve()))

    with path.open("r", encoding="utf-8", errors="replace") as stream:
        for line in stream:
            try:
                record = parse_transcript_line(line)
            except (json.JSONDecodeError, UnicodeError):
                malformed += 1
                continue
            if record is None:
                continue
            if record.timestamp is not None:
                timestamps.append(record.timestamp)
            if record.cwd is not None:
                project_matches |= _normalized_cwd(record.cwd) == expected_project
            if turn := record.assistant:
                assistant_records += 1
                if turn.connector is not None:
                    providers.add(turn.connector.to_wire())
                    models.add(turn.model)
                stop_reasons.update([turn.stop_reason] if turn.stop_reason else [])
            statuses.update([record.error_status] if record.error_status else [])
            labels.update(record.error_labels)

    return TranscriptInventory(
        path=str(path),
        session_id=path.stem,
        project_matches=project_matches,
        start=min(timestamps, default=None),
        end=max(timestamps, default=None),
        providers=sorted(providers),
        models=sorted(models),
        assistant_records=assistant_records,
        api_error_statuses=_counter_dict(statuses),
        error_labels=_counter_dict(labels),
        stop_reasons=_counter_dict(stop_reasons),
        malformed_lines=malformed,
    )


def bridge_start(process_dir: str) -> datetime | None:
    match = re.fullmatch(r"\d+__(\d+)", process_dir)
    if match is None:
        return None
    try:
        return datetime.fromtimestamp(int(match.group(1)), tz=UTC)
    except (OSError, OverflowError, ValueError):
        return None


@dataclass(frozen=True)
class BridgeRecord:
    event: LogLabel | None
    reason: LogLabel | None
    kind: LogLabel | None
    error_class: LogLabel | None
    downstream_status: HttpStatusText | None
    upstream_status: HttpStatusText | None
    codes: tuple[str, ...]


def parse_log_label(value: object) -> LogLabel | None:
    return LogLabel(str(value)) if isinstance(value, (int, str)) and str(value) else None


def parse_bridge_line(line: str) -> BridgeRecord | None:
    """One bridge record; ``None`` when the line is JSON but not an object."""
    record = json.loads(line)
    if not isinstance(record, dict):
        return None
    return BridgeRecord(
        event=parse_log_label(record.get("event")),
        reason=parse_log_label(record.get("reason")),
        kind=parse_log_label(record.get("kind")),
        error_class=parse_log_label(record.get("class")),
        downstream_status=safe_http_status(record.get("downstream_status")),
        upstream_status=safe_http_status(record.get("upstream_status")),
        codes=tuple(safe_error_labels(record.get("code"))),
    )


def inventory_bridge(path: Path) -> BridgeInventory:
    events: Counter[str] = Counter()
    reasons: Counter[str] = Counter()
    kinds: Counter[str] = Counter()
    downstream: Counter[str] = Counter()
    upstream: Counter[str] = Counter()
    classes: Counter[str] = Counter()
    codes: Counter[str] = Counter()
    records = 0
    malformed = 0

    with path.open("r", encoding="utf-8", errors="replace") as stream:
        for line in stream:
            try:
                record = parse_bridge_line(line)
            except (json.JSONDecodeError, UnicodeError):
                malformed += 1
                continue
            if record is None:
                continue
            records += 1
            for value, counter in (
                (record.event, events),
                (record.reason, reasons),
                (record.kind, kinds),
                (record.error_class, classes),
                (record.downstream_status, downstream),
                (record.upstream_status, upstream),
            ):
                if value is not None:
                    counter[value] += 1
            codes.update(record.codes)

    contamination_reasons: list[str] = []
    reap_path = path.with_name("reap.jsonl")
    if reap_path.is_file() and reap_has_rust_build_or_test_process(reap_path):
        contamination_reasons.append("rust_build_or_test_process")
    if (
        reasons["bearer_mismatch"]
        and reasons["token_counting_unsupported"]
        and reasons["admission_cap"]
    ):
        contamination_reasons.append("bridge_fixture_matrix")
    if downstream["400"] >= 40 and kinds["status"] >= 40:
        contamination_reasons.append("repeated_400_fixture_pattern")

    process_dir = path.parent.name
    return BridgeInventory(
        path=str(path),
        process_dir=process_dir,
        start=bridge_start(process_dir),
        records=records,
        malformed_lines=malformed,
        events=_counter_dict(events),
        reasons=_counter_dict(reasons),
        kinds=_counter_dict(kinds),
        downstream_statuses=_counter_dict(downstream),
        upstream_statuses=_counter_dict(upstream),
        classes=_counter_dict(classes),
        codes=_counter_dict(codes),
        contamination_reasons=contamination_reasons,
    )


def parse_reaped_rust_tool(line: str) -> str | None:
    """The reaped image's name when it is part of the Rust toolchain."""
    record = json.loads(line)
    image_name = record.get("image_name") if isinstance(record, dict) else None
    if not isinstance(image_name, str):
        return None
    image_name = image_name.lower()
    return image_name if image_name in {"cargo", "cargo.exe", "rustc", "rustc.exe"} else None


def reap_has_rust_build_or_test_process(path: Path) -> bool:
    """Conservatively identify a bridge log that may include Rust test output."""
    with path.open("r", encoding="utf-8", errors="replace") as stream:
        for line in stream:
            try:
                if parse_reaped_rust_tool(line):
                    return True
            except (json.JSONDecodeError, UnicodeError):
                continue
    return False


def attribute_bridge(
    bridge: BridgeInventory,
    transcripts: Iterable[TranscriptInventory],
    window_seconds: float,
) -> None:
    if bridge.start is None:
        bridge.attribution = Attribution.INVALID_START
        return
    candidates: list[TranscriptCandidate] = []
    for transcript in transcripts:
        if not transcript.usable or transcript.start is None:
            continue
        delta = abs((bridge.start - transcript.start).total_seconds())
        if delta <= window_seconds:
            candidates.append(TranscriptCandidate(delta, transcript))
    if not candidates:
        bridge.attribution = Attribution.UNATTRIBUTED
        return

    best_delta = min(item.delta_seconds for item in candidates)
    # Several transcript files can be created by the same harness launch. Keep
    # candidates in the same one-second start cluster, not every loose match in
    # the caller's correlation window.
    nearest = [item.transcript for item in candidates if item.delta_seconds <= best_delta + 1.0]
    bridge.providers = sorted({provider for item in nearest for provider in item.providers})
    bridge.transcript_ids = sorted(item.session_id for item in nearest)
    bridge.start_delta_seconds = round(best_delta, 3)
    if bridge.contamination_reasons:
        bridge.attribution = Attribution.TEST_CONTAMINATED
    else:
        bridge.attribution = (
            Attribution.EXACT if len(nearest) == 1 else Attribution.PROVIDER_ONLY
        )


def encoded_project_dir(project: Path) -> str:
    return str(project.resolve()).replace(":", "-").replace("\\", "-").replace("/", "-")


def discover_transcripts(claude_root: Path, project: Path) -> list[Path]:
    direct = claude_root / encoded_project_dir(project)
    if direct.is_dir():
        return sorted(direct.glob("*.jsonl"))
    # Fallback for a client that changes its directory encoding. The content
    # pass still requires an exact structured `cwd` match before use.
    return sorted(claude_root.glob("*/*.jsonl"))


def iso(value: datetime | None) -> str | None:
    return value.isoformat().replace("+00:00", "Z") if value is not None else None


def report_text(
    project: Path,
    transcripts: list[TranscriptInventory],
    bridges: list[BridgeInventory],
    show_unusable: bool,
) -> str:
    lines = [f"project: {project.resolve()}", "", "usable connector transcripts:"]
    usable_transcripts = [item for item in transcripts if item.usable]
    if not usable_transcripts:
        lines.append("  none")
    for item in sorted(usable_transcripts, key=lambda row: row.start or MIN_UTC, reverse=True):
        lines.append(
            "  "
            f"{item.session_id[:8]} providers={','.join(item.providers)} "
            f"models={','.join(item.models)} start={iso(item.start)} "
            f"api_statuses={item.api_error_statuses or '{}'} "
            f"error_labels={item.error_labels or '{}'}"
        )

    usable_bridges = [item for item in bridges if item.usable]
    lines.extend(["", "usable attributed bridge logs:"])
    if not usable_bridges:
        lines.append("  none")
    for item in sorted(usable_bridges, key=lambda row: row.start or MIN_UTC, reverse=True):
        lines.append(
            "  "
            f"{item.process_dir} attribution={item.attribution.to_wire()} "
            f"providers={','.join(item.providers)} delta={item.start_delta_seconds}s "
            f"records={item.records} downstream={item.downstream_statuses or '{}'} "
            f"upstream={item.upstream_statuses or '{}'} codes={item.codes or '{}'}"
        )

    unusable_counts = Counter(item.attribution.to_wire() for item in bridges if not item.usable)
    lines.extend(["", f"unusable bridge logs by reason: {_counter_dict(unusable_counts)}"])
    if show_unusable:
        for item in sorted(
            (row for row in bridges if not row.usable),
            key=lambda row: row.start or MIN_UTC,
            reverse=True,
        ):
            lines.append(
                f"  {item.process_dir} attribution={item.attribution.to_wire()} records={item.records} "
                f"contamination={item.contamination_reasons or '[]'}"
            )
    return "\n".join(lines)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--project", type=Path, default=Path.cwd())
    parser.add_argument(
        "--claude-root",
        type=Path,
        default=Path.home() / ".claude" / "projects",
    )
    parser.add_argument(
        "--clud-state",
        type=Path,
        default=Path.home() / ".clud" / "state" / "sessions",
    )
    parser.add_argument("--window-seconds", type=float, default=120.0)
    parser.add_argument(
        "--since-days",
        type=float,
        default=14.0,
        help="ignore logs older than this many days; 0 means all logs",
    )
    parser.add_argument("--json", action="store_true", dest="as_json")
    parser.add_argument("--show-unusable", action="store_true")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    project = args.project.resolve()
    cutoff = datetime.now(tz=UTC) - timedelta(days=args.since_days) if args.since_days > 0 else None

    transcript_paths = discover_transcripts(args.claude_root, project)
    transcripts = [inventory_transcript(path, project) for path in transcript_paths]
    transcripts = [
        item
        for item in transcripts
        if item.project_matches and (cutoff is None or item.end is None or item.end >= cutoff)
    ]

    bridge_paths = (
        sorted(args.clud_state.glob("*/bridge.jsonl")) if args.clud_state.is_dir() else []
    )
    bridges = [inventory_bridge(path) for path in bridge_paths]
    bridges = [
        item for item in bridges if cutoff is None or item.start is None or item.start >= cutoff
    ]
    for bridge in bridges:
        attribute_bridge(bridge, transcripts, args.window_seconds)

    if args.as_json:
        report: InventoryWire = {
            "project": str(project),
            "transcripts": [item.to_wire() for item in transcripts if item.usable],
            "bridges": [item.to_wire() for item in bridges],
        }
        print(json.dumps(report, indent=2, sort_keys=True))
    else:
        print(report_text(project, transcripts, bridges, args.show_unusable))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
