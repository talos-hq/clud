"""Refresh the bundled stable Codex model slugs from OpenRouter's public API."""

from __future__ import annotations

import json
import re
from datetime import datetime, timezone
from pathlib import Path

from models.manifest import CodexFamily, CodexSnapshotWire, FamilyMap, ModelCandidate
from models.publish import OPENROUTER_MODELS, fetch, parse_openrouter_ids

#: ``families`` order in the bundled documents.
BUNDLED_ORDER = (CodexFamily.ASTRA, CodexFamily.SOL, CodexFamily.TERRA, CodexFamily.LUNA)
MODEL_ID = re.compile(r"^gpt-([1-9][0-9]*)(?:\.([0-9]+))?-(astra|sol|luna|terra)$")
DESTINATION = Path(__file__).resolve().parent.parent / "crates/clud-bin/assets/codex-models.json"


def latest_models(ids: set[str]) -> FamilyMap:
    """Pick one stable model per family, excluding preview and pro variants."""
    found: dict[CodexFamily, ModelCandidate] = {}
    for model_id in ids:
        match = MODEL_ID.fullmatch(model_id)
        if match is None:
            continue
        major, minor, name = match.groups()
        family = CodexFamily(name)
        entry = ModelCandidate(int(major), int(minor or 0), model_id)
        if family not in found or entry > found[family]:
            found[family] = entry
    required = {CodexFamily.SOL, CodexFamily.LUNA, CodexFamily.TERRA}
    if not required.issubset(found):
        raise ValueError("OpenRouter is missing a stable Sol, Luna, or Terra model")
    return FamilyMap(
        {
            family.to_wire(): found[family].model_id
            for family in BUNDLED_ORDER
            if family in found
        }
    )


def main() -> None:
    ids = parse_openrouter_ids(fetch(OPENROUTER_MODELS))
    checked_at = (
        datetime.now(timezone.utc)
        .isoformat(timespec="seconds")
        .replace("+00:00", "Z")
    )
    document: CodexSnapshotWire = {
        "source": OPENROUTER_MODELS,
        "checked_at": checked_at,
        "families": latest_models(ids),
    }
    DESTINATION.write_text(json.dumps(document, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
