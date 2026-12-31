"""Refresh ``sections.codex`` in server-settings.json and codex-models.json from
public catalogs plus ``models/selection-policy.json`` (or developer overrides).

Run daily by ``.github/workflows/refresh-model-contexts.yml`` or on demand via
``workflow_dispatch`` when the developer promotes a new King Champion Codex
model or effort level.
"""

from __future__ import annotations

import argparse
import json
import sys
from datetime import datetime, timezone
from pathlib import Path
from typing import TypedDict

from models.manifest import (
    FAMILIES,
    VALID_EFFORTS,
    CodexSnapshotWire,
    FamilyMap,
    PublishTrigger,
    is_valid_codex_model_id,
    merge_manifest,
    parse_codex_snapshot,
    validate_manifest,
)
from models.publish import (
    OPENROUTER_MODELS,
    POLICY_PATH,
    SelectionPolicy,
    load_policy,
    observed_model_ids,
    parse_policy,
)


class CodexSectionWire(TypedDict):
    default_model: str
    default_effort: str
    families: FamilyMap


class ServerSectionsWire(TypedDict, total=False):
    codex: CodexSectionWire


class ServerSettingsWire(TypedDict):
    """The part of the bundled settings this refresh owns; the rest is carried through."""

    sections: ServerSectionsWire


ROOT = Path(__file__).resolve().parent.parent
SERVER_SETTINGS_PATH = ROOT / "crates/clud-bin/assets/server-settings.json"
CODEX_MODELS_PATH = ROOT / "crates/clud-bin/assets/codex-models.json"


def build_codex_section(
    observed_ids: set[str],
    *,
    policy: SelectionPolicy,
    previous_families: FamilyMap | None = None,
    checked_at: str,
    default_family: str | None = None,
    default_model: str | None = None,
    default_effort: str | None = None,
) -> CodexSectionWire:
    """Compute the updated ``sections.codex`` object."""
    explicit_family = (default_family or "").strip()
    explicit_model = (default_model or "").strip()
    effective_family = explicit_family or policy.default_codex_family
    effective_model = explicit_model or (
        None if explicit_family else policy.default_codex_model
    )
    effective_effort = (default_effort or "").strip() or policy.default_codex_effort
    document = merge_manifest(
        previous_families,
        observed_ids,
        checked_at=checked_at,
        trigger=PublishTrigger.MANUAL,
        blocked_ids=policy.blocked_chatgpt_backend_models,
        default_family=effective_family,
        default_model=effective_model,
        default_effort=effective_effort,
    )
    validate_manifest(document)
    codex_default = document["defaults"]["codex"]
    families = document["families"]
    return {
        "default_model": codex_default["model"],
        "default_effort": codex_default["effort"],
        "families": FamilyMap(
            {
                family: families[family]
                for family in ("astra", "sol", "terra", "luna")
                if family in families
            }
        ),
    }


def parse_server_settings(document_text: str) -> ServerSettingsWire:
    document: ServerSettingsWire = json.loads(document_text)
    if not isinstance(document, dict) or not isinstance(document.get("sections"), dict):
        raise ValueError("server-settings.json must be an object with a `sections` object")
    return document


def parse_previous_families(document_text: str) -> FamilyMap:
    """The recognized families in ``sections.codex``; empty when it is missing or malformed."""
    codex = parse_server_settings(document_text)["sections"].get("codex")
    families = codex.get("families") if isinstance(codex, dict) else None
    if not isinstance(families, dict):
        return FamilyMap()
    return FamilyMap(
        {k: v for k, v in families.items() if k in FAMILIES and isinstance(v, str)}
    )


def rewrite_server_settings(document_text: str, codex_section: CodexSectionWire) -> str:
    """Return ``document_text`` with only ``sections.codex`` replaced."""
    document = parse_server_settings(document_text)
    document["sections"]["codex"] = codex_section
    return json.dumps(document, indent=2) + "\n"


def update_policy_file(
    policy_path: Path,
    *,
    default_family: str | None = None,
    default_model: str | None = None,
    default_effort: str | None = None,
) -> bool:
    """Persist validated developer overrides into ``models/selection-policy.json``."""
    raw = parse_policy(policy_path.read_text(encoding="utf-8"))
    updated = raw.copy()
    if default_family:
        family = default_family.strip().lower()
        if family not in FAMILIES:
            raise ValueError(f"unknown Codex default family: {family!r}")
        updated["default_codex_family"] = family
        updated.pop("default_codex_model", None)
    if default_model:
        pinned = default_model.strip()
        if not is_valid_codex_model_id(pinned):
            raise ValueError(f"invalid Codex default model: {pinned!r}")
        updated["default_codex_model"] = pinned
    if default_effort:
        effort = default_effort.strip().lower()
        if effort not in VALID_EFFORTS:
            raise ValueError(f"invalid Codex default effort: {effort!r}")
        updated["default_codex_effort"] = effort
    if updated == raw:
        return False
    policy_path.write_text(json.dumps(updated, indent=2) + "\n", encoding="utf-8")
    return True


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Refresh Codex server-settings and bundled snapshot from public catalogs."
    )
    parser.add_argument("--default-family", default="")
    parser.add_argument("--default-model", default="")
    parser.add_argument("--default-effort", default="")
    parser.add_argument(
        "--update-policy",
        action="store_true",
        help="Persist explicit override flags into models/selection-policy.json.",
    )
    args = parser.parse_args(argv)

    default_family = args.default_family.strip() or None
    default_model = args.default_model.strip() or None
    default_effort = args.default_effort.strip() or None

    try:
        policy = load_policy(POLICY_PATH)
        observed = observed_model_ids()
        original_settings = SERVER_SETTINGS_PATH.read_text(encoding="utf-8")
        checked_at = (
            datetime.now(timezone.utc)
            .isoformat(timespec="seconds")
            .replace("+00:00", "Z")
        )
        codex_section = build_codex_section(
            observed,
            policy=policy,
            previous_families=parse_previous_families(original_settings),
            checked_at=checked_at,
            default_family=default_family,
            default_model=default_model,
            default_effort=default_effort,
        )
        updated_settings = rewrite_server_settings(original_settings, codex_section)
        # Only persist policy changes after the full build & validation succeeded.
        policy_changed = False
        if args.update_policy and (default_family or default_model or default_effort):
            policy_changed = update_policy_file(
                POLICY_PATH,
                default_family=default_family,
                default_model=default_model,
                default_effort=default_effort,
            )
    except (OSError, ValueError, KeyError) as exc:
        print(f"refresh_server_settings: {exc}", file=sys.stderr)
        return 1

    changed = policy_changed
    if updated_settings != original_settings:
        SERVER_SETTINGS_PATH.write_text(updated_settings, encoding="utf-8")
        changed = True

    families = codex_section["families"]
    snapshot = parse_codex_snapshot(CODEX_MODELS_PATH.read_text(encoding="utf-8"))
    if snapshot.families != families:
        snapshot_doc: CodexSnapshotWire = {
            "source": OPENROUTER_MODELS,
            "checked_at": checked_at,
            "families": families,
        }
        CODEX_MODELS_PATH.write_text(json.dumps(snapshot_doc, indent=2) + "\n", encoding="utf-8")
        changed = True

    if changed:
        print(
            f"codex server-settings refreshed: default={codex_section['default_model']}"
            f"@{codex_section['default_effort']}"
        )
    else:
        print("codex server-settings already fresh")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
