"""Refresh the ``model_contexts`` section of server-settings.json from
OpenRouter's public model datasheet (#1258).

Scheduled by ``.github/workflows/refresh-model-contexts.yml``; run by hand
with ``python -m ci.refresh_model_contexts``. The script rewrites only its
own section and exits non-zero when the datasheet cannot be fetched or
parsed, so a scheduled run goes red instead of silently publishing an empty
or stale map.

Python here is stdlib-only (``urllib``): this repository bans ``subprocess``.
"""

from __future__ import annotations

import json
import sys
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Final, TypedDict

from ci.ci_types import StrIntMap

DATASHEET_URL = "https://openrouter.ai/api/v1/models"
ASSET_PATH = Path(__file__).resolve().parent.parent / "crates/clud-bin/assets/server-settings.json"
SECTION_KEY: Final = "model_contexts"

# Bounds and charset mirror `ModelContexts::validate` in
# server_settings/sections.rs; change both together. The acceptance-relevant
# invariant is that everything this producer publishes also passes the Rust
# guard tests, so a mismatch turns CI red rather than shipping a section
# that silently falls back to the built-in copy.
MIN_CONTEXT_TOKENS = 1_000
MAX_CONTEXT_TOKENS = 10_000_000
MAX_MODEL_ID_LEN = 128
MODEL_ID_EXTRA_BYTES = frozenset("._-/:~")


class RefreshError(RuntimeError):
    """A datasheet row or response that must not be published."""


@dataclass(frozen=True)
class ModelWindow:
    model_id: str
    window: int


class SettingsSections(TypedDict, total=False):
    """The one section this producer owns; the others pass through untouched."""

    model_contexts: dict[str, int]


class SettingsDocument(TypedDict):
    sections: SettingsSections


def parse_datasheet(raw: str | bytes) -> list[ModelWindow]:
    document = json.loads(raw)
    if not isinstance(document, dict):
        raise RefreshError("datasheet root is not an object")
    rows = document.get("data")
    if not isinstance(rows, list) or not rows:
        raise RefreshError("datasheet has no `data` rows")
    return parse_rows(rows)


def parse_rows(rows: list[Any]) -> list[ModelWindow]:
    """A malformed row fails the whole run: skipping it would silently shrink
    the published map, which is exactly the failure this producer exists to
    prevent.
    """
    return [parse_row(row, index) for index, row in enumerate(rows)]


def fetch_rows(timeout: float = 30.0) -> list[ModelWindow]:
    with urllib.request.urlopen(DATASHEET_URL, timeout=timeout) as response:
        return parse_datasheet(response.read())


def _validate_model_id(model_id: Any, index: int) -> str:
    if not isinstance(model_id, str) or not model_id:
        raise RefreshError(f"row {index} has no non-empty string `id`")
    if len(model_id) > MAX_MODEL_ID_LEN:
        raise RefreshError(f"row {index}: id longer than {MAX_MODEL_ID_LEN} bytes: {model_id!r}")
    if not all(
        char.isascii() and (char.isalnum() or char in MODEL_ID_EXTRA_BYTES) for char in model_id
    ):
        raise RefreshError(f"{model_id}: id contains characters outside the wire-ID charset")
    return model_id


def parse_served_window(model_id: str, top_provider: Any) -> int | None:
    """``top_provider.context_length``, or ``None`` when the row has none.

    Router rows (``openrouter/auto-beta``) publish ``null``; they keep the
    advertised window instead of losing their row (DD-126). Any other shape
    fails the run, like every malformed datasheet field.
    """
    if top_provider is None:
        return None
    if not isinstance(top_provider, dict):
        raise RefreshError(f"{model_id}: `top_provider` is not an object: {top_provider!r}")
    served = top_provider.get("context_length")
    if served is None:
        return None
    if not isinstance(served, int) or isinstance(served, bool):
        raise RefreshError(
            f"{model_id}: `top_provider.context_length` is not an integer: {served!r}"
        )
    if not MIN_CONTEXT_TOKENS <= served <= MAX_CONTEXT_TOKENS:
        raise RefreshError(
            f"{model_id}: `top_provider.context_length` {served} outside "
            f"{MIN_CONTEXT_TOKENS}..={MAX_CONTEXT_TOKENS}"
        )
    return served


def parse_row(row: Any, index: int) -> ModelWindow:
    """One wire id with its served window.

    The served window is ``min(context_length, top_provider.context_length)``
    (#1634, DD-126): never more than the default-routed endpoint accepts.
    """
    if not isinstance(row, dict):
        raise RefreshError(f"row {index} is not an object")
    model_id = _validate_model_id(row.get("id"), index)
    context = row.get("context_length")
    if not isinstance(context, int) or isinstance(context, bool):
        raise RefreshError(
            f"{model_id}: `context_length` is missing or not an integer: {context!r}"
        )
    if not MIN_CONTEXT_TOKENS <= context <= MAX_CONTEXT_TOKENS:
        raise RefreshError(
            f"{model_id}: `context_length` {context} outside "
            f"{MIN_CONTEXT_TOKENS}..={MAX_CONTEXT_TOKENS}"
        )
    served = parse_served_window(model_id, row.get("top_provider"))
    if served is not None:
        # #1634 / DD-126: the top-level value is the maximum over every
        # endpoint; the default-routed endpoint may accept less.
        context = min(context, served)
    return ModelWindow(model_id=model_id, window=context)


def normalize(rows: list[ModelWindow]) -> StrIntMap:
    """``{wire id: served window}`` sorted by wire id (deterministic diffs)."""
    windows: dict[str, int] = {}
    for row in rows:
        if row.model_id in windows:
            raise RefreshError(f"{row.model_id}: duplicate id in the datasheet")
        windows[row.model_id] = row.window
    if not windows:
        raise RefreshError("datasheet produced no context windows")
    return StrIntMap(sorted(windows.items()))


def parse_settings(document_text: str) -> SettingsDocument:
    document = json.loads(document_text)
    if not isinstance(document, dict):
        raise RefreshError("server-settings root is not an object")
    if not isinstance(document.get("sections"), dict):
        raise RefreshError("server-settings has no `sections` object")
    return SettingsDocument(**document)


def rewrite(document_text: str, windows: dict[str, int]) -> str:
    """Return ``document_text`` with only ``sections.model_contexts`` replaced.

    JSON round-tripping preserves the order of every other key, so untouched
    sections come back byte-for-byte identical (pinned by a test).
    """
    document = parse_settings(document_text)
    document["sections"][SECTION_KEY] = dict(sorted(windows.items()))
    return json.dumps(document, indent=2) + "\n"


def main(argv: list[str] | None = None) -> int:
    del argv  # no flags today; kept so tests can call main() explicitly
    try:
        windows = normalize(fetch_rows())
        original = ASSET_PATH.read_text(encoding="utf-8")
        updated = rewrite(original, windows)
    except RefreshError as error:
        print(f"refresh_model_contexts: {error}", file=sys.stderr)
        return 1
    except (OSError, ValueError) as error:
        print(f"refresh_model_contexts: fetch or parse failed: {error}", file=sys.stderr)
        return 1
    if updated == original:
        print(f"model_contexts already fresh ({len(windows)} models)")
        return 0
    ASSET_PATH.write_text(updated, encoding="utf-8")
    print(f"model_contexts refreshed ({len(windows)} models)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
