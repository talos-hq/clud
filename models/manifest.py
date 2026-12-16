"""Build the small, strict Codex model manifest published on Pages."""

from __future__ import annotations

import json
import re
from collections.abc import Iterable
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any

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


def snapshot_families() -> dict[str, str]:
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
    return families


def _timestamp(value: str) -> datetime:
    parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    if parsed.tzinfo is None:
        raise ValueError("timestamp must include a UTC offset")
    return parsed.astimezone(timezone.utc)


def _select_default(
    families: dict[str, str],
    *,
    default_family: str | None = None,
    default_model: str | None = None,
    default_effort: str | None = None,
) -> dict[str, str]:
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
    return {"model": chosen_model, "effort": effort}


def build_manifest(
    model_ids: Iterable[str],
    *,
    checked_at: str,
    trigger: str = "manual",
    source: str = SOURCE,
    default_family: str | None = None,
    default_model: str | None = None,
    default_effort: str | None = None,
) -> dict[str, Any]:
    """Select the highest stable Astra, Sol, Luna, and Terra IDs from a verified catalog."""
    if trigger not in {"manual", "nightly"}:
        raise ValueError("trigger must be manual or nightly")
    _timestamp(checked_at)
    candidates: dict[str, tuple[tuple[int, int], str]] = {}
    for model_id in model_ids:
        match = _MODEL_ID.fullmatch(model_id)
        if match is None:
            continue
        major, minor, family = match.groups()
        version = (int(major), int(minor or 0))
        if family not in candidates or (version, model_id) > candidates[family]:
            candidates[family] = (version, model_id)
    missing = REQUIRED_FAMILIES - candidates.keys()
    if missing:
        raise ValueError(f"missing stable model family: {', '.join(sorted(missing))}")
    families = {family: candidates[family][1] for family in FAMILIES if family in candidates}
    codex_default = _select_default(
        families,
        default_family=default_family,
        default_model=default_model,
        default_effort=default_effort,
    )
    return {
        "schema_version": SCHEMA_VERSION,
        "source": source,
        "checked_at": checked_at,
        "trigger": trigger,
        "families": families,
        "defaults": {"codex": codex_default},
    }


def _validate_families(families: dict[str, Any]) -> None:
    for family in FAMILIES:
        if family not in families:
            continue
        model_id = families[family]
        if not isinstance(model_id, str) or not _MODEL_ID.fullmatch(model_id):
            raise ValueError(f"invalid {family} model ID")
        if not model_id.endswith(f"-{family}"):
            raise ValueError(f"mismatched {family} model ID")


def validate_manifest(document: dict[str, Any]) -> None:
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
    _timestamp(document["checked_at"])
    families = document["families"]
    if not isinstance(families, dict) or not REQUIRED_FAMILIES.issubset(families):
        raise ValueError("invalid model families")
    _validate_families(families)
    defaults = document["defaults"]
    if not isinstance(defaults, dict) or not isinstance(defaults.get("codex"), dict):
        raise ValueError("invalid Codex default")
    codex = defaults["codex"]
    if (
        not is_valid_codex_model_id(codex.get("model", ""))
        or codex.get("effort") not in VALID_EFFORTS
    ):
        raise ValueError("invalid Codex default")


def merge_manifest(
    previous: dict[str, Any] | None,
    observed_ids: Iterable[str],
    *,
    checked_at: str,
    trigger: str,
    blocked_ids: Iterable[str] = (),
    default_family: str | None = None,
    default_model: str | None = None,
    default_effort: str | None = None,
) -> dict[str, Any]:
    """Advance stable IDs except models rejected by the ChatGPT backend."""
    baseline = previous["families"] if previous else {}
    blocked = set(blocked_ids)
    candidates = [
        model_id
        for model_id in [
            *BUILT_IN_FAMILIES.values(),
            *snapshot_families().values(),
            *baseline.values(),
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


def should_publish(previous: dict[str, Any] | None, *, now: datetime, trigger: str) -> bool:
    """Skip a nightly check when a manual publication succeeded within 24 hours."""
    if trigger != "nightly" or not previous or previous.get("trigger") != "manual":
        return True
    try:
        checked_at = _timestamp(previous["checked_at"])
    except (KeyError, TypeError, ValueError):
        return True
    if now.tzinfo is None:
        raise ValueError("now must include a UTC offset")
    age = now.astimezone(timezone.utc) - checked_at
    return not (timedelta(0) <= age < timedelta(hours=24))
