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
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, TypedDict

from ci.ci_types import JsonObject, parse_object

DATASHEET_URL = "https://openrouter.ai/api/v1/models"
ASSET_PATH = (
    Path(__file__).resolve().parent.parent / "crates/clud-bin/assets/openrouter-catalog.json"
)
SCHEMA_VERSION = 1
INPUT_WEIGHT, OUTPUT_WEIGHT, CACHED_INPUT_WEIGHT = 0.70, 0.20, 0.10
TOP_LIMIT = 20


class RefreshError(RuntimeError):
    """The upstream response is unsafe to publish."""


class Reasoning(TypedDict):
    supported_efforts: list[str] | None
    default_effort: str | None
    default_enabled: bool | None
    mandatory: bool | None


class ModelRow(TypedDict):
    id: str
    name: str
    provider: str
    context_length: int
    input_price_per_token: float | None
    output_price_per_token: float | None
    cached_input_price_per_token: float | None
    supports_tools: bool
    supports_text_input: bool
    supports_text_output: bool
    supports_reasoning: bool
    supports_reasoning_effort: bool
    reasoning: Reasoning
    supports_vision: bool
    eligible_for_coding: bool
    ineligibility_reasons: list[str]


class PricingEstimate(TypedDict):
    label: str
    input_weight: float
    output_weight: float
    cached_input_weight: float
    usd_per_million_tokens: str


class Eligibility(TypedDict):
    requires: list[str]
    note: str


class RankedModel(TypedDict):
    id: str
    weighted_usd_per_million_tokens: float


class CatalogDocument(TypedDict):
    schema_version: int
    generated_at: str
    source: str
    pricing_estimate: PricingEstimate
    eligibility: Eligibility
    models: list[ModelRow]
    cheapest_programming: list[RankedModel]


@dataclass(frozen=True)
class Pricing:
    input_price: float | None
    output_price: float | None
    cached_price: float | None


@dataclass(frozen=True)
class Capabilities:
    tools: bool
    text_input: bool
    text_output: bool
    vision: bool
    reasoning: bool
    reasoning_effort: bool


def parse_datasheet(raw: str | bytes) -> list[ModelRow]:
    payload = json.loads(raw)
    if (
        not isinstance(payload, dict)
        or not isinstance(payload.get("data"), list)
        or not payload["data"]
    ):
        raise RefreshError("datasheet root must contain a non-empty `data` list")
    return parse_rows(payload["data"])


def parse_rows(rows: list[Any]) -> list[ModelRow]:
    return [parse_row(row, index) for index, row in enumerate(rows)]


def fetch_rows(timeout: float = 30.0) -> list[ModelRow]:
    request = urllib.request.Request(
        DATASHEET_URL, headers={"User-Agent": "clud-openrouter-catalog/1"}
    )
    with urllib.request.urlopen(request, timeout=timeout) as response:
        return parse_datasheet(response.read())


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


def parse_reasoning(row: Any, model_id: str) -> Reasoning:
    """Reduce OpenRouter's `reasoning` object to the four keys clud consumes.

    Always returns the object with every key present, using `null` for a value
    OpenRouter does not publish, so the published document keeps one shape.
    A published value of the wrong type fails the whole refresh: the field is
    a capability claim clud may act on, so a silent coercion would be worse
    than no catalog at all.
    """
    if row is None:
        row = {}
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


def parse_context_length(row: JsonObject, model_id: str) -> int:
    context = row.members.get("context_length")
    if (
        not isinstance(context, int)
        or isinstance(context, bool)
        or not 1_000 <= context <= 10_000_000
    ):
        raise RefreshError(f"{model_id}: invalid context_length {context!r}")
    return context


def parse_pricing(row: JsonObject, model_id: str) -> Pricing:
    pricing = row.members.get("pricing")
    if not isinstance(pricing, dict):
        raise RefreshError(f"{model_id}: missing pricing object")
    input_price = _number(pricing.get("prompt"), model_id, "prompt")
    output_price = _number(pricing.get("completion"), model_id, "completion")
    cached_price = None
    if "input_cache_read" in pricing:
        cached_price = _number(pricing["input_cache_read"], model_id, "input_cache_read")
    return Pricing(
        input_price=input_price,
        output_price=output_price,
        cached_price=input_price if cached_price is None else cached_price,
    )


def parse_capabilities(row: JsonObject, model_id: str) -> Capabilities:
    architecture = row.members.get("architecture")
    if not isinstance(architecture, dict):
        raise RefreshError(f"{model_id}: missing architecture")
    modalities = architecture.get("input_modalities")
    output_modalities = architecture.get("output_modalities")
    parameters = row.members.get("supported_parameters")
    if (
        not isinstance(modalities, list)
        or not isinstance(output_modalities, list)
        or not isinstance(parameters, list)
        or not all(isinstance(item, str) for item in (*modalities, *output_modalities, *parameters))
    ):
        raise RefreshError(f"{model_id}: malformed modalities or supported_parameters")
    return Capabilities(
        tools="tools" in parameters and "tool_choice" in parameters,
        text_input="text" in modalities,
        text_output="text" in output_modalities,
        vision="image" in modalities,
        reasoning="reasoning" in parameters or "include_reasoning" in parameters,
        reasoning_effort="reasoning_effort" in parameters,
    )


def ineligibility_reasons(
    capabilities: Capabilities, context_length: int, pricing: Pricing
) -> list[str]:
    reasons: list[str] = []
    if not (capabilities.text_input and capabilities.text_output):
        reasons.append("requires text input and output")
    if not capabilities.tools:
        reasons.append("requires tools and tool_choice support")
    if context_length < 16_000:
        reasons.append("requires at least 16000 context tokens")
    if pricing.input_price is None or pricing.output_price is None:
        reasons.append("requires known input and output prices")
    return reasons


def parse_row(row: Any, index: int) -> ModelRow:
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
    fields = parse_object(row)
    context = parse_context_length(fields, model_id)
    pricing = parse_pricing(fields, model_id)
    capabilities = parse_capabilities(fields, model_id)
    reasons = ineligibility_reasons(capabilities, context, pricing)
    return {
        "id": model_id,
        "name": name.strip(),
        "provider": model_id.split("/", 1)[0].lstrip("~"),
        "context_length": context,
        "input_price_per_token": pricing.input_price,
        "output_price_per_token": pricing.output_price,
        "cached_input_price_per_token": pricing.cached_price,
        "supports_tools": capabilities.tools,
        "supports_text_input": capabilities.text_input,
        "supports_text_output": capabilities.text_output,
        "supports_reasoning": capabilities.reasoning,
        "supports_reasoning_effort": capabilities.reasoning_effort,
        "reasoning": parse_reasoning(row.get("reasoning"), model_id),
        "supports_vision": capabilities.vision,
        "eligible_for_coding": not reasons,
        "ineligibility_reasons": reasons,
    }


def weighted_cost(model: ModelRow) -> float:
    input_price = model["input_price_per_token"]
    output_price = model["output_price_per_token"]
    cached_price = model["cached_input_price_per_token"]
    if input_price is None or output_price is None or cached_price is None:
        raise ValueError(f"{model['id']}: no weighted cost without known prices")
    return 1_000_000 * (
        input_price * INPUT_WEIGHT
        + output_price * OUTPUT_WEIGHT
        + cached_price * CACHED_INPUT_WEIGHT
    )


def normalize(models: list[ModelRow], generated_at: str | None = None) -> CatalogDocument:
    if not models:
        raise RefreshError("datasheet produced no models")
    models = sorted(models, key=lambda model: model["id"])
    if len({model["id"] for model in models}) != len(models):
        raise RefreshError("datasheet contains duplicate model IDs")
    eligible = sorted(
        (model for model in models if model["eligible_for_coding"]),
        key=lambda model: (weighted_cost(model), model["id"]),
    )
    cheapest: list[RankedModel] = [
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
        "models": models,
        "cheapest_programming": cheapest,
    }


def parse_reusable_stamp(original: str, document: CatalogDocument) -> str | None:
    """Return `original`'s `generated_at` when nothing else differs from `document`."""
    try:
        previous = json.loads(original)
    except json.JSONDecodeError:
        return None
    if not isinstance(previous, dict):
        return None
    stamp = previous.get("generated_at")
    if not isinstance(stamp, str) or {**document, "generated_at": stamp} != previous:
        return None
    return stamp


def rewrite(original: str, document: CatalogDocument) -> str:
    stamp = parse_reusable_stamp(original, document)
    if stamp is not None:
        document = {**document, "generated_at": stamp}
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
    print(f"OpenRouter catalog refreshed ({len(document['models'])} models)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
