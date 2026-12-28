"""Build the small, strict Codex model manifest published on Pages."""

from __future__ import annotations

import json
import re
from collections.abc import Iterable, Mapping
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import TypeAlias

#: Concrete recursive JSON value union recognized by `ci-lint` PY-002.
JsonValue: TypeAlias = None | bool | int | float | str | list["JsonValue"] | dict[str, "JsonValue"]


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
    effort: str

    def to_wire(self) -> dict[str, JsonValue]:
        return {"model": self.model, "effort": self.effort}

FAMILIES = ("astra", "sol", "luna", "terra")
REQUIRED_FAMILIES = frozenset({"sol", "luna"})
VALID_EFFORTS = frozenset({"low", "medium", "high", "xhigh", "max"})
DEFAULT_CODEX_FAMILY = "astra"
DEFAULT_CODEX_EFFORT = "medium"

_MODEL_ID = re.compile(r"^gpt-([1-9][0-9]*)(?:\.([0-9]+))?-(astra|sol|luna|terra)$")
SCHEMA_VERSION = 1
SOURCE = "openrouter+models.dev-merge"
LEGACY_SOURCE = "openai-models+openrouter-cross-check"
BUILT_IN_FAMILIES = {
    "astra": "gpt-6.3-astra",
    "sol": "gpt-6-sol",
    "luna": "gpt-6-luna",
    "terra": "gpt-5.6-terra",
}
OPENROUTER_SNAPSHOT = (
    Path(__file__).resolve().parent.parent / "crates/clud-bin/assets/codex-models.json"
)


def is_valid_codex_model_id(model_id: str) -> bool:
    """Return True if ``model_id`` is a strict stable Codex family wire ID."""
    return isinstance(model_id, str) and _MODEL_ID.fullmatch(model_id) is not None


def snapshot_families() -> FamilyMap:
    """Return the reviewed public OpenRouter snapshot bundled with this release."""
    document = json.loads(OPENROUTER_SNAPSHOT.read_text(encoding="utf-8"))
    if document.get("source") != "https://openrouter.ai/api/v1/models":
        raise ValueError("untrusted OpenRouter snapshot")
    families = document["families"]
    for family in FAMILIES:
        if family not in families:
            if family in REQUIRED_FAMILIES:
                raise ValueError(f"missing bundled {family} model")
            continue
        if not _MODEL_ID.fullmatch(families[family]) or not families[family].endswith(
            f"-{family}"
        ):
            raise ValueError(f"invalid bundled {family} model")
    return FamilyMap(families)


def _timestamp(value: str) -> datetime:
    parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    if parsed.tzinfo is None:
        raise ValueError("timestamp must include a UTC offset")
    return parsed.astimezone(timezone.utc)


def _select_default(
    families: Mapping[str, str],
    *,
    default_family: str | None = None,
    default_model: str | None = None,
    default_effort: str | None = None,
) -> CodexDefault:
    pinned = (default_model or "").strip()
    if pinned:
        if not is_valid_codex_model_id(pinned):
            raise ValueError(f"invalid Codex default model: {pinned!r}")
        chosen_model = pinned
    else:
        family = (default_family or "").strip().lower()
        if family:
            if family not in FAMILIES:
                raise ValueError(f"unknown Codex default family: {family!r}")
            if family not in families:
                raise ValueError(f"Codex default family {family!r} has no available stable model")
            chosen_model = families[family]
        elif DEFAULT_CODEX_FAMILY in families:
            chosen_model = families[DEFAULT_CODEX_FAMILY]
        else:
            chosen_model = families["sol"]

    effort = (default_effort or "").strip().lower()
    if not effort:
        effort = DEFAULT_CODEX_EFFORT if chosen_model.endswith("-astra") else "low"
    if effort not in VALID_EFFORTS:
        raise ValueError(f"invalid Codex default effort: {effort!r}")
    return CodexDefault(model=chosen_model, effort=effort)


def build_manifest(
    model_ids: Iterable[str],
    *,
    checked_at: str,
    trigger: str = "manual",
    source: str = SOURCE,
    default_family: str | None = None,
    default_model: str | None = None,
    default_effort: str | None = None,
) -> dict[str, JsonValue]:
    """Select the highest stable Astra, Sol, Luna, and Terra IDs from a verified catalog."""
    if trigger not in {"manual", "nightly"}:
        raise ValueError("trigger must be manual or nightly")
    _timestamp(checked_at)
    candidates: dict[str, ModelCandidate] = {}
    for model_id in model_ids:
        match = _MODEL_ID.fullmatch(model_id)
        if match is None:
            continue
        major, minor, family = match.groups()
        candidate = ModelCandidate(int(major), int(minor or 0), model_id)
        if family not in candidates or candidate > candidates[family]:
            candidates[family] = candidate
    missing = REQUIRED_FAMILIES - candidates.keys()
    if missing:
        raise ValueError(f"missing stable model family: {', '.join(sorted(missing))}")
    families = {family: candidates[family].model_id for family in FAMILIES if family in candidates}
    codex_default = _select_default(
        families,
        default_family=default_family,
        default_model=default_model,
        default_effort=default_effort,
    )
    families_wire: dict[str, JsonValue] = dict(families)
    return {
        "schema_version": SCHEMA_VERSION,
        "source": source,
        "checked_at": checked_at,
        "trigger": trigger,
        "families": families_wire,
        "defaults": {"codex": codex_default.to_wire()},
    }


def _validate_families(families: dict[str, JsonValue]) -> None:
    for family in FAMILIES:
        if family not in families:
            continue
        model_id = families[family]
        if not isinstance(model_id, str) or not _MODEL_ID.fullmatch(model_id):
            raise ValueError(f"invalid {family} model ID")
        if not model_id.endswith(f"-{family}"):
            raise ValueError(f"mismatched {family} model ID")


def validate_manifest(document: dict[str, JsonValue]) -> None:
    """Reject malformed or internally inconsistent published documents."""
    if (
        not {"schema_version", "source", "checked_at", "trigger", "families", "defaults"}.issubset(
            document
        )
        or document["schema_version"] != SCHEMA_VERSION
    ):
        raise ValueError("unsupported model manifest schema")
    if document["source"] not in {SOURCE, LEGACY_SOURCE}:
        raise ValueError("untrusted model manifest source")
    if document["trigger"] not in {"manual", "nightly"}:
        raise ValueError("invalid model manifest trigger")
    checked_at = document["checked_at"]
    if not isinstance(checked_at, str):
        raise ValueError("invalid model manifest timestamp")
    _timestamp(checked_at)
    families = document["families"]
    if not isinstance(families, dict) or not REQUIRED_FAMILIES.issubset(families):
        raise ValueError("invalid model families")
    _validate_families(families)
    defaults = document["defaults"]
    if not isinstance(defaults, dict):
        raise ValueError("invalid Codex default")
    codex = defaults.get("codex")
    if not isinstance(codex, dict):
        raise ValueError("invalid Codex default")
    model_val = codex.get("model", "")
    if (
        not isinstance(model_val, str)
        or not is_valid_codex_model_id(model_val)
        or codex.get("effort") not in VALID_EFFORTS
    ):
        raise ValueError("invalid Codex default")


def merge_manifest(
    previous: dict[str, JsonValue] | None,
    observed_ids: Iterable[str],
    *,
    checked_at: str,
    trigger: str,
    blocked_ids: Iterable[str] = (),
    default_family: str | None = None,
    default_model: str | None = None,
    default_effort: str | None = None,
) -> dict[str, JsonValue]:
    """Advance stable IDs except models rejected by the ChatGPT backend."""
    baseline_raw = previous.get("families") if previous else None
    baseline = baseline_raw if isinstance(baseline_raw, dict) else {}
    blocked = set(blocked_ids)
    candidates = [
        model_id
        for model_id in [
            *BUILT_IN_FAMILIES.values(),
            *snapshot_families().values(),
            *(value for value in baseline.values() if isinstance(value, str)),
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
    previous: dict[str, JsonValue] | None, *, now: datetime, trigger: str
) -> bool:
    """Skip a nightly check when a manual publication succeeded within 24 hours."""
    if trigger != "nightly" or not previous or previous.get("trigger") != "manual":
        return True
    checked_at_raw = previous.get("checked_at")
    if not isinstance(checked_at_raw, str):
        return True
    try:
        checked_at = _timestamp(checked_at_raw)
    except (KeyError, TypeError, ValueError):
        return True
    if now.tzinfo is None:
        raise ValueError("now must include a UTC offset")
    age = now.astimezone(timezone.utc) - checked_at
    return not (timedelta(0) <= age < timedelta(hours=24))
