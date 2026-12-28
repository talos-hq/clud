"""Build the deterministic OpenRouter pricing catalog used by clud (#1256).

Besides pricing and the derived ``supports_*`` capability booleans, each row
publishes OpenRouter's own reasoning vocabulary (#1528):

- ``supports_reasoning_effort`` -- true when OpenRouter's
  ``supported_parameters`` carries the ``reasoning_effort`` token, i.e. the
  model accepts a per-request effort setting at all.
- ``reasoning`` -- OpenRouter's ``reasoning`` object, reduced to the four keys
  clud consumes (``supported_efforts``, ``default_effort``,
  ``default_enabled``, ``mandatory``), each ``null`` when upstream publishes
  nothing. The object is always emitted so the document shape is stable.

OpenRouter publishes no per-turn *delivery* field: whether a mid-session
effort change keeps the prompt cache is a property of its Messages endpoint,
checked live rather than read from this artifact. See
``docs/architecture/server-settings.md``.
"""

from __future__ import annotations

import json
import math
import sys
import urllib.request
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from ci.ci_types import JsonValue

DATASHEET_URL = "https://openrouter.ai/api/v1/models"
ASSET_PATH = (
    Path(__file__).resolve().parent.parent / "crates/clud-bin/assets/openrouter-catalog.json"
)
SCHEMA_VERSION = 1
INPUT_WEIGHT, OUTPUT_WEIGHT, CACHED_INPUT_WEIGHT = 0.70, 0.20, 0.10
TOP_LIMIT = 20


class RefreshError(RuntimeError):
    """The upstream response is unsafe to publish."""


def fetch_rows(timeout: float = 30.0) -> list[dict[str, JsonValue]]:
    request = urllib.request.Request(
        DATASHEET_URL, headers={"User-Agent": "clud-openrouter-catalog/1"}
    )
    with urllib.request.urlopen(request, timeout=timeout) as response:
        payload = json.load(response)
    if (
        not isinstance(payload, dict)
        or not isinstance(payload.get("data"), list)
        or not payload["data"]
    ):
        raise RefreshError("datasheet root must contain a non-empty `data` list")
    return payload["data"]


def _number(value: Any, model_id: str, field: str) -> float | None:
    try:
        number = float(value)
    except (TypeError, ValueError):
        raise RefreshError(f"{model_id}: invalid pricing {field}: {value!r}") from None
    if not math.isfinite(number):
        raise RefreshError(f"{model_id}: invalid pricing {field}: {value!r}")
    # OpenRouter's automatic router uses -1 as an "unknown cost" sentinel.
    # Preserve that fact as null; never rank it as a free or negative price.
    return None if number < 0 else number


REASONING_KEYS = ("supported_efforts", "default_effort", "default_enabled", "mandatory")


def _reasoning(row: Any, model_id: str) -> dict[str, JsonValue]:
    """Reduce OpenRouter's `reasoning` object to the four keys clud consumes.

    Always returns the object with every key present, using `null` for a value
    OpenRouter does not publish, so the published document keeps one shape.
    A published value of the wrong type fails the whole refresh: the field is
    a capability claim clud may act on, so a silent coercion would be worse
    than no catalog at all.
    """
    empty: dict[str, JsonValue] = dict.fromkeys(REASONING_KEYS)
    if row is None:
        return empty
    if not isinstance(row, dict):
        raise RefreshError(f"{model_id}: reasoning must be an object, got {row!r}")
    supported_efforts = row.get("supported_efforts")
    if supported_efforts is not None and not (
        isinstance(supported_efforts, list)
        and all(isinstance(item, str) for item in supported_efforts)
    ):
        raise RefreshError(
            f"{model_id}: reasoning.supported_efforts must be a list of strings: "
            f"{supported_efforts!r}"
        )
    default_effort = row.get("default_effort")
    if default_effort is not None and not isinstance(default_effort, str):
        raise RefreshError(
            f"{model_id}: reasoning.default_effort must be a string: {default_effort!r}"
        )
    for key in ("default_enabled", "mandatory"):
        value = row.get(key)
        if value is not None and not isinstance(value, bool):
            raise RefreshError(f"{model_id}: reasoning.{key} must be a boolean: {value!r}")
    return {
        "supported_efforts": supported_efforts,
        "default_effort": default_effort,
        "default_enabled": row.get("default_enabled"),
        "mandatory": row.get("mandatory"),
    }


def normalize_row(row: Any, index: int) -> dict[str, JsonValue]:  # noqa: C901
    if not isinstance(row, dict):
        raise RefreshError(f"row {index} is not an object")
    model_id, name = row.get("id"), row.get("name")
    if (
        not isinstance(model_id, str)
        or not model_id
        or len(model_id) > 128
        or not all(char.isascii() and (char.isalnum() or char in "._-/:~") for char in model_id)
    ):
        raise RefreshError(f"row {index} has an invalid model id: {model_id!r}")
    if not isinstance(name, str) or not name.strip():
        raise RefreshError(f"{model_id}: missing name")
    context = row.get("context_length")
    if (
        not isinstance(context, int)
        or isinstance(context, bool)
        or not 1_000 <= context <= 10_000_000
    ):
        raise RefreshError(f"{model_id}: invalid context_length {context!r}")
    pricing = row.get("pricing")
    if not isinstance(pricing, dict):
        raise RefreshError(f"{model_id}: missing pricing object")
    input_price = _number(pricing.get("prompt"), model_id, "prompt")
    output_price = _number(pricing.get("completion"), model_id, "completion")
    if "input_cache_read" in pricing:
        cached_price = _number(pricing["input_cache_read"], model_id, "input_cache_read")
    else:
        cached_price = input_price
    if cached_price is None:
        cached_price = input_price
    architecture = row.get("architecture")
    if not isinstance(architecture, dict):
        raise RefreshError(f"{model_id}: missing architecture")
    modalities = architecture.get("input_modalities")
    output_modalities = architecture.get("output_modalities")
    parameters = row.get("supported_parameters")
    if (
        not isinstance(modalities, list)
        or not isinstance(output_modalities, list)
        or not isinstance(parameters, list)
        or not all(isinstance(item, str) for item in (*modalities, *output_modalities, *parameters))
    ):
        raise RefreshError(f"{model_id}: malformed modalities or supported_parameters")
    tools = "tools" in parameters and "tool_choice" in parameters
    is_text_model = "text" in modalities and "text" in output_modalities
    eligible = (
        is_text_model
        and tools
        and context >= 16_000
        and input_price is not None
        and output_price is not None
    )
    reasons = []
    if not is_text_model:
        reasons.append("requires text input and output")
    if not tools:
        reasons.append("requires tools and tool_choice support")
    if context < 16_000:
        reasons.append("requires at least 16000 context tokens")
    if input_price is None or output_price is None:
        reasons.append("requires known input and output prices")
    return {
        "id": model_id,
        "name": name.strip(),
        "provider": model_id.split("/", 1)[0].lstrip("~"),
        "context_length": context,
        "input_price_per_token": input_price,
        "output_price_per_token": output_price,
        "cached_input_price_per_token": cached_price,
        "supports_tools": tools,
        "supports_text_input": "text" in modalities,
        "supports_text_output": "text" in output_modalities,
        "supports_reasoning": "reasoning" in parameters or "include_reasoning" in parameters,
        "supports_reasoning_effort": "reasoning_effort" in parameters,
        "reasoning": _reasoning(row.get("reasoning"), model_id),
        "supports_vision": "image" in modalities,
        "eligible_for_coding": eligible,
        "ineligibility_reasons": reasons,
    }


def weighted_cost(model: dict[str, JsonValue]) -> float:
    return 1_000_000 * (
        float(model["input_price_per_token"]) * INPUT_WEIGHT  # type: ignore[arg-type]
        + float(model["output_price_per_token"]) * OUTPUT_WEIGHT  # type: ignore[arg-type]
        + float(model["cached_input_price_per_token"]) * CACHED_INPUT_WEIGHT  # type: ignore[arg-type]
    )


def normalize(rows: list[Any], generated_at: str | None = None) -> dict[str, JsonValue]:
    models = [normalize_row(row, index) for index, row in enumerate(rows)]
    if not models:
        raise RefreshError("datasheet produced no models")
    models.sort(key=lambda model: str(model["id"]))
    if len({str(model["id"]) for model in models}) != len(models):
        raise RefreshError("datasheet contains duplicate model IDs")
    eligible = sorted(
        (model for model in models if model["eligible_for_coding"]),
        key=lambda model: (weighted_cost(model), str(model["id"])),
    )
    models_json: list[JsonValue] = list(models)
    cheapest_json: list[JsonValue] = [
        {"id": model["id"], "weighted_usd_per_million_tokens": round(weighted_cost(model), 12)}
        for model in eligible[:TOP_LIMIT]
    ]
    return {
        "schema_version": SCHEMA_VERSION,
        "generated_at": generated_at
        or datetime.now(timezone.utc).replace(microsecond=0).isoformat().replace("+00:00", "Z"),
        "source": DATASHEET_URL,
        "pricing_estimate": {
            "label": (
                "lowest-priced eligible models by weighted token-mix estimate; "
                "not a quality ranking"
            ),
            "input_weight": INPUT_WEIGHT,
            "output_weight": OUTPUT_WEIGHT,
            "cached_input_weight": CACHED_INPUT_WEIGHT,
            "usd_per_million_tokens": "input*0.70 + output*0.20 + cached_input*0.10",
        },
        "eligibility": {
            "requires": [
                "text input",
                "text output",
                "tools",
                "tool_choice",
                "context >= 16000",
                "known input and output prices",
            ],
            "note": (
                "OpenRouter does not publish a coding-quality score; eligible is "
                "a capability and pricing filter."
            ),
        },
        "models": models_json,
        "cheapest_programming": cheapest_json,
    }


def rewrite(original: str, document: dict[str, JsonValue]) -> str:
    try:
        previous = json.loads(original)
    except json.JSONDecodeError:
        previous = None
    if isinstance(previous, dict):
        current_data = {key: value for key, value in document.items() if key != "generated_at"}
        previous_data = {key: value for key, value in previous.items() if key != "generated_at"}
        if current_data == previous_data and isinstance(previous.get("generated_at"), str):
            document = dict(document, generated_at=previous["generated_at"])
    return json.dumps(document, ensure_ascii=False, indent=2, allow_nan=False) + "\n"


def main(argv: list[str] | None = None) -> int:
    del argv
    try:
        document = normalize(fetch_rows())
        try:
            original = ASSET_PATH.read_text(encoding="utf-8")
        except FileNotFoundError:
            original = ""
        updated = rewrite(original, document)
    except RefreshError as error:
        print(f"refresh_openrouter_catalog: {error}", file=sys.stderr)
        return 1
    except (OSError, ValueError) as error:
        print(f"refresh_openrouter_catalog: fetch or parse failed: {error}", file=sys.stderr)
        return 1
    if updated == original:
        print("OpenRouter catalog already fresh")
        return 0
    ASSET_PATH.write_text(updated, encoding="utf-8")
    models_out = document["models"]
    count = len(models_out) if isinstance(models_out, list) else 0
    print(f"OpenRouter catalog refreshed ({count} models)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
