"""Build the small, strict Codex model manifest published on Pages."""

from __future__ import annotations

import json
import re
from collections.abc import Iterable, Mapping
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from enum import Enum
from pathlib import Path
from typing import TypedDict


class CodexFamily(Enum):
    """Model families clud routes, in manifest order."""

    ASTRA = "astra"
    SOL = "sol"
    LUNA = "luna"
    TERRA = "terra"

    def to_wire(self) -> str:
        return self.value

    def owns(self, model_id: str) -> bool:
        return model_id.endswith(f"-{self.to_wire()}")


def parse_codex_family(text: str | None) -> CodexFamily | None:
    """A family named by the policy file or a flag; ``None`` when blank."""
    name = (text or "").strip().lower()
    if not name:
        return None
    try:
        return CodexFamily(name)
    except ValueError:
        raise ValueError(f"unknown Codex default family: {name!r}") from None


class CodexEffort(Enum):
    LOW = "low"
    MEDIUM = "medium"
    HIGH = "high"
    XHIGH = "xhigh"
    MAX = "max"

    def to_wire(self) -> str:
        return self.value


def parse_codex_effort(text: str | None) -> CodexEffort | None:
    """An effort named by the policy file or a flag; ``None`` when blank."""
    name = (text or "").strip().lower()
    if not name:
        return None
    try:
        return CodexEffort(name)
    except ValueError:
        raise ValueError(f"invalid Codex default effort: {name!r}") from None


class FamilyMap(dict[str, str]):
    """Flat mapping of Codex model family name to stable wire model ID."""


@dataclass(frozen=True, order=True)
class ModelCandidate:
    major: int
    minor: int
    model_id: str


@dataclass(frozen=True)
class CodexDefault:
    model: str
    effort: CodexEffort

    def to_wire(self) -> CodexDefaultWire:
        return {"model": self.model, "effort": self.effort.to_wire()}


class PublishTrigger(Enum):
    MANUAL = "manual"
    NIGHTLY = "nightly"

    def to_wire(self) -> str:
        return self.value


def parse_publish_trigger(text: str) -> PublishTrigger:
    try:
        return PublishTrigger(text)
    except ValueError:
        raise ValueError("trigger must be manual or nightly") from None


class CodexDefaultWire(TypedDict):
    model: str
    effort: str


class DefaultsWire(TypedDict):
    codex: CodexDefaultWire


class ModelManifestWire(TypedDict):
    schema_version: int
    source: str
    checked_at: str
    trigger: str
    families: dict[str, str]
    defaults: DefaultsWire


@dataclass(frozen=True)
class PublishedManifest:
    """A validated model document that is already on Pages."""

    checked_at: datetime
    trigger: PublishTrigger
    families: FamilyMap
    codex_default: CodexDefault
    #: The families or defaults hold entries this publisher does not write.
    has_unknown_entries: bool


@dataclass(frozen=True)
class CodexSnapshot:
    """``codex-models.json``; ``families`` is ``None`` when it is malformed."""

    from_openrouter: bool
    families: FamilyMap | None


class CodexSnapshotWire(TypedDict):
    source: str
    checked_at: str
    families: dict[str, str]


REQUIRED_FAMILIES = frozenset({CodexFamily.SOL, CodexFamily.LUNA})
DEFAULT_CODEX_FAMILY = CodexFamily.ASTRA
DEFAULT_CODEX_EFFORT = CodexEffort.MEDIUM

_MODEL_ID = re.compile(r"^gpt-([1-9][0-9]*)(?:\.([0-9]+))?-(astra|sol|luna|terra)$")
SCHEMA_VERSION = 1
SOURCE = "openrouter+models.dev-merge"
LEGACY_SOURCE = "openai-models+openrouter-cross-check"
BUILT_IN_MODELS = ("gpt-6.3-astra", "gpt-6-sol", "gpt-6-luna", "gpt-5.6-terra")
OPENROUTER_SNAPSHOT = (
    Path(__file__).resolve().parent.parent / "crates/clud-bin/assets/codex-models.json"
)


def is_valid_codex_model_id(model_id: str) -> bool:
    """Return True if ``model_id`` is a strict stable Codex family wire ID."""
    return isinstance(model_id, str) and _MODEL_ID.fullmatch(model_id) is not None


def parse_codex_snapshot(raw: str) -> CodexSnapshot:
    document = json.loads(raw)
    if not isinstance(document, dict):
        raise ValueError("codex model snapshot must be a JSON object")
    families = document.get("families")
    if not isinstance(families, dict) or not all(
        isinstance(model_id, str) for model_id in families.values()
    ):
        families = None
    return CodexSnapshot(
        from_openrouter=document.get("source") == "https://openrouter.ai/api/v1/models",
        families=None if families is None else FamilyMap(families),
    )


def snapshot_families() -> FamilyMap:
    """Return the reviewed public OpenRouter snapshot bundled with this release."""
    snapshot = parse_codex_snapshot(OPENROUTER_SNAPSHOT.read_text(encoding="utf-8"))
    if not snapshot.from_openrouter:
        raise ValueError("untrusted OpenRouter snapshot")
    families = snapshot.families
    if families is None:
        raise ValueError("malformed bundled model families")
    for family in CodexFamily:
        name = family.to_wire()
        if name not in families:
            if family in REQUIRED_FAMILIES:
                raise ValueError(f"missing bundled {name} model")
            continue
        if not _MODEL_ID.fullmatch(families[name]) or not family.owns(families[name]):
            raise ValueError(f"invalid bundled {name} model")
    return families


def _timestamp(value: str) -> datetime:
    parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    if parsed.tzinfo is None:
        raise ValueError("timestamp must include a UTC offset")
    return parsed.astimezone(timezone.utc)


def _select_default(
    models: Mapping[CodexFamily, str],
    *,
    default_family: CodexFamily | None = None,
    default_model: str | None = None,
    default_effort: CodexEffort | None = None,
) -> CodexDefault:
    pinned = (default_model or "").strip()
    if pinned:
        if not is_valid_codex_model_id(pinned):
            raise ValueError(f"invalid Codex default model: {pinned!r}")
        chosen_model = pinned
    elif default_family is not None:
        if default_family not in models:
            raise ValueError(
                f"Codex default family {default_family.to_wire()!r} has no available stable model"
            )
        chosen_model = models[default_family]
    elif DEFAULT_CODEX_FAMILY in models:
        chosen_model = models[DEFAULT_CODEX_FAMILY]
    else:
        chosen_model = models[CodexFamily.SOL]

    effort = default_effort or (
        DEFAULT_CODEX_EFFORT if CodexFamily.ASTRA.owns(chosen_model) else CodexEffort.LOW
    )
    return CodexDefault(model=chosen_model, effort=effort)


def build_manifest(
    model_ids: Iterable[str],
    *,
    checked_at: str,
    trigger: PublishTrigger = PublishTrigger.MANUAL,
    source: str = SOURCE,
    default_family: CodexFamily | None = None,
    default_model: str | None = None,
    default_effort: CodexEffort | None = None,
) -> ModelManifestWire:
    """Select the highest stable Astra, Sol, Luna, and Terra IDs from a verified catalog."""
    _timestamp(checked_at)
    candidates: dict[CodexFamily, ModelCandidate] = {}
    for model_id in model_ids:
        match = _MODEL_ID.fullmatch(model_id)
        if match is None:
            continue
        major, minor, name = match.groups()
        family = CodexFamily(name)
        candidate = ModelCandidate(int(major), int(minor or 0), model_id)
        if family not in candidates or candidate > candidates[family]:
            candidates[family] = candidate
    missing = REQUIRED_FAMILIES - candidates.keys()
    if missing:
        raise ValueError(f"missing stable model family: {', '.join(sorted(family.to_wire() for family in missing))}")
    models = {f: candidates[f].model_id for f in CodexFamily if f in candidates}
    codex_default = _select_default(
        models,
        default_family=default_family,
        default_model=default_model,
        default_effort=default_effort,
    )
    return {
        "schema_version": SCHEMA_VERSION,
        "source": source,
        "checked_at": checked_at,
        "trigger": trigger.to_wire(),
        "families": {family.to_wire(): model_id for family, model_id in models.items()},
        "defaults": {"codex": codex_default.to_wire()},
    }


def parse_published_families(raw: object) -> FamilyMap:
    """Every usable model ID, including families this release does not know."""
    if not isinstance(raw, dict) or not {f.to_wire() for f in REQUIRED_FAMILIES} <= raw.keys():
        raise ValueError("invalid model families")
    for family in CodexFamily:
        name = family.to_wire()
        if name not in raw:
            continue
        model_id = raw[name]
        if not isinstance(model_id, str) or not _MODEL_ID.fullmatch(model_id):
            raise ValueError(f"invalid {name} model ID")
        if not family.owns(model_id):
            raise ValueError(f"mismatched {name} model ID")
    return FamilyMap({name: value for name, value in raw.items() if isinstance(value, str)})


def parse_codex_default(raw: object) -> CodexDefault:
    codex = raw.get("codex") if isinstance(raw, dict) else None
    if not isinstance(codex, dict):
        raise ValueError("invalid Codex default")
    model = codex.get("model")
    if not isinstance(model, str) or not is_valid_codex_model_id(model):
        raise ValueError("invalid Codex default")
    try:
        return CodexDefault(model=model, effort=CodexEffort(codex.get("effort")))
    except ValueError:
        raise ValueError("invalid Codex default") from None


def parse_manifest(document: object) -> PublishedManifest:
    """Reject malformed or internally inconsistent published documents."""
    if (
        not isinstance(document, dict)
        or not {"schema_version", "source", "checked_at", "trigger", "families", "defaults"}
        <= document.keys()
        or document["schema_version"] != SCHEMA_VERSION
    ):
        raise ValueError("unsupported model manifest schema")
    if document["source"] not in (SOURCE, LEGACY_SOURCE):
        raise ValueError("untrusted model manifest source")
    try:
        trigger = PublishTrigger(document["trigger"])
    except ValueError:
        raise ValueError("invalid model manifest trigger") from None
    checked_at = document["checked_at"]
    if not isinstance(checked_at, str):
        raise ValueError("invalid model manifest timestamp")
    published_at = _timestamp(checked_at)
    families = parse_published_families(document["families"])
    codex_default = parse_codex_default(document["defaults"])
    return PublishedManifest(
        checked_at=published_at,
        trigger=trigger,
        families=families,
        codex_default=codex_default,
        has_unknown_entries=document["families"] != families
        or document["defaults"] != {"codex": codex_default.to_wire()},
    )


def parse_manifest_text(raw: str | bytes) -> PublishedManifest:
    return parse_manifest(json.loads(raw))


def validate_manifest(document: ModelManifestWire) -> None:
    """Hold a freshly built document to the rules for published ones."""
    parse_manifest(document)


def merge_manifest(
    previous_families: Mapping[str, str] | None,
    observed_ids: Iterable[str],
    *,
    checked_at: str,
    trigger: PublishTrigger,
    blocked_ids: Iterable[str] = (),
    default_family: CodexFamily | None = None,
    default_model: str | None = None,
    default_effort: CodexEffort | None = None,
) -> ModelManifestWire:
    """Advance stable IDs except models rejected by the ChatGPT backend."""
    blocked = set(blocked_ids)
    candidates = [
        model_id
        for model_id in [
            *BUILT_IN_MODELS,
            *snapshot_families().values(),
            *(previous_families or {}).values(),
            *observed_ids,
        ]
        if model_id not in blocked
    ]
    effective_model = default_model if default_model not in blocked else None
    return build_manifest(
        candidates,
        checked_at=checked_at,
        trigger=trigger,
        source=SOURCE,
        default_family=default_family,
        default_model=effective_model,
        default_effort=default_effort,
    )


def should_publish(
    previous: PublishedManifest | None, *, now: datetime, trigger: PublishTrigger
) -> bool:
    """Skip a nightly check when a manual publication succeeded within 24 hours."""
    if (
        trigger is not PublishTrigger.NIGHTLY
        or previous is None
        or previous.trigger is not PublishTrigger.MANUAL
    ):
        return True
    if now.tzinfo is None:
        raise ValueError("now must include a UTC offset")
    age = now.astimezone(timezone.utc) - previous.checked_at
    return not (timedelta(0) <= age < timedelta(hours=24))
