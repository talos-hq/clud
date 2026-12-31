"""Refresh the model document without rebuilding the release-history catalog."""

from __future__ import annotations

import argparse
import json
import re
import sys
import urllib.error
import urllib.request
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import TypedDict

from installer.site import published_paths
from models.manifest import (
    CodexEffort,
    CodexFamily,
    PublishedManifest,
    PublishTrigger,
    merge_manifest,
    parse_codex_effort,
    parse_codex_family,
    parse_manifest,
    parse_publish_trigger,
    should_publish,
    validate_manifest,
)


@dataclass(frozen=True)
class SelectionPolicy:
    blocked_chatgpt_backend_models: tuple[str, ...] = ()
    default_codex_family: CodexFamily | None = None
    default_codex_model: str | None = None
    default_codex_effort: CodexEffort | None = None


class SelectionPolicyWire(TypedDict, total=False):
    """``models/selection-policy.json``."""

    blocked_chatgpt_backend_models: list[str]
    default_codex_family: str | None
    default_codex_model: str | None
    default_codex_effort: str | None


PAGES = "https://talos-hq.github.io/clud"
# GitHub-owned fallback for the model document (published by model-pages.yml).
MODEL_MANIFEST_URLS = (
    f"{PAGES}/models/manifest.json",
    "https://github.com/talos-hq/clud/releases/latest/download/models-manifest.json",
)
OPENROUTER_MODELS = "https://openrouter.ai/api/v1/models"
MODELS_DEV = "https://models.dev/api.json"
MAX_RESPONSE = 8_000_000
POLICY_PATH = Path(__file__).with_name("selection-policy.json")


def fetch(url: str, *, max_response: int = MAX_RESPONSE) -> bytes:
    headers = {"User-Agent": "clud-model-publisher/1"}
    request = urllib.request.Request(url, headers=headers)
    with urllib.request.urlopen(request, timeout=15) as response:
        body = response.read(max_response + 1)
    if len(body) > max_response:
        raise ValueError(f"response too large: {url}")
    return body


def parse_openrouter_ids(raw: bytes) -> set[str]:
    """OpenAI model IDs in OpenRouter's catalog, without the vendor prefix."""
    payload = json.loads(raw)
    if not isinstance(payload, dict):
        raise ValueError(f"expected JSON object: {OPENROUTER_MODELS}")
    entries = payload.get("data")
    if not isinstance(entries, list):
        raise ValueError("model catalog has no data array")
    ids = (entry.get("id") for entry in entries if isinstance(entry, dict))
    return {
        model_id.removeprefix("openai/")
        for model_id in ids
        if isinstance(model_id, str) and model_id.startswith("openai/")
    }


def parse_models_dev_ids(raw: bytes) -> set[str]:
    payload = json.loads(raw)
    if not isinstance(payload, dict):
        raise ValueError(f"expected JSON object: {MODELS_DEV}")
    openai = payload.get("openai")
    models = openai.get("models") if isinstance(openai, dict) else None
    if not isinstance(models, dict):
        raise ValueError("models.dev has no OpenAI model catalog")
    return set(models)


def observed_model_ids() -> set[str]:
    """Union surviving public catalogs; failures cannot remove previous IDs."""
    observed: set[str] = set()
    for name, url, parse_ids in (
        ("OpenRouter", OPENROUTER_MODELS, parse_openrouter_ids),
        ("models.dev", MODELS_DEV, parse_models_dev_ids),
    ):
        try:
            observed.update(parse_ids(fetch(url)))
        except (OSError, ValueError, TypeError, KeyError) as exc:
            print(f"warning: {name} catalog unavailable: {exc}", file=sys.stderr)
    return observed


def parse_policy(raw: str) -> SelectionPolicyWire:
    """Decode the policy file; unknown keys survive a rewrite."""
    policy: SelectionPolicyWire = json.loads(raw)
    if not isinstance(policy, dict):
        raise ValueError("selection policy must be a JSON object")
    blocked_ids = policy.get("blocked_chatgpt_backend_models", [])
    if not isinstance(blocked_ids, list) or not all(
        isinstance(value, str) for value in blocked_ids
    ):
        raise ValueError("invalid blocked ChatGPT backend model policy")
    for key in ("default_codex_family", "default_codex_model", "default_codex_effort"):
        val = policy.get(key)
        if val is not None and not isinstance(val, str):
            raise ValueError(f"invalid {key} in selection policy")
    return policy


def load_policy(policy_path: Path | None = None) -> SelectionPolicy:
    """Read and validate ``models/selection-policy.json``."""
    policy = parse_policy((policy_path or POLICY_PATH).read_text(encoding="utf-8"))
    return SelectionPolicy(
        blocked_chatgpt_backend_models=tuple(policy.get("blocked_chatgpt_backend_models", [])),
        default_codex_family=parse_codex_family(policy.get("default_codex_family")),
        default_codex_model=policy.get("default_codex_model"),
        default_codex_effort=parse_codex_effort(policy.get("default_codex_effort")),
    )


def parse_published_manifest(raw: bytes, url: str) -> PublishedManifest:
    document = json.loads(raw)
    if not isinstance(document, dict):
        raise ValueError(f"expected JSON object: {url}")
    return parse_manifest(document)


def _previous_document() -> PublishedManifest | None:
    error: Exception | None = None
    for url in MODEL_MANIFEST_URLS:
        try:
            body = fetch(url)
        except urllib.error.HTTPError as exc:
            if exc.code == 404 and url == MODEL_MANIFEST_URLS[0]:
                return None
            error = exc
            continue
        except OSError as exc:
            error = exc
            continue
        return parse_published_manifest(body, url)
    raise OSError("no published model manifest is reachable") from error


def stage_site(
    destination: Path,
    *,
    trigger: PublishTrigger,
    now: datetime,
    default_family: CodexFamily | None = None,
    default_model: str | None = None,
    default_effort: CodexEffort | None = None,
) -> str:
    """Return 'publish', 'unchanged', or 'recent-manual'. Errors leave Pages untouched."""
    previous = _previous_document()
    if not should_publish(previous, now=now, trigger=trigger):
        return "recent-manual"
    checked_at = now.astimezone(timezone.utc).isoformat(timespec="seconds").replace("+00:00", "Z")
    policy = load_policy()
    explicit_model = (default_model or "").strip()
    effective_family = default_family or policy.default_codex_family
    effective_model = explicit_model or (
        None if default_family else policy.default_codex_model
    )
    effective_effort = default_effort or policy.default_codex_effort
    document = merge_manifest(
        previous.families if previous else None,
        observed_model_ids(),
        checked_at=checked_at,
        trigger=trigger,
        blocked_ids=policy.blocked_chatgpt_backend_models,
        default_family=effective_family,
        default_model=effective_model,
        default_effort=effective_effort,
    )
    validate_manifest(document)
    if (
        previous
        and not previous.has_unknown_entries
        and previous.families == document["families"]
        and previous.codex_default.to_wire() == document["defaults"]["codex"]
    ):
        return "unchanged"
    # Pages deployment replaces the entire site. Preserve the already-verified
    # installer subtree byte for byte, and only then add the new model document.
    for relative in published_paths():
        target = destination / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(fetch(f"{PAGES}/{relative}"))
    page = (destination / "index.html").read_text(encoding="utf-8")
    for href in sorted(set(re.findall(r'href="(/clud/downloads/[^"<>]+)"', page))):
        relative = href.removeprefix("/clud/")
        if ".." in Path(relative).parts:
            raise ValueError("unsafe installer download path")
        target = destination / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(fetch(f"{PAGES}/{relative}", max_response=128_000_000))
    (destination / ".nojekyll").write_text("", encoding="utf-8")
    model_path = destination / "models" / "manifest.json"
    model_path.parent.mkdir(parents=True, exist_ok=True)
    model_path.write_text(json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    return "publish"


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("destination", type=Path)
    parser.add_argument("--trigger", choices=("manual", "nightly"), required=True)
    parser.add_argument("--github-output", type=Path)
    parser.add_argument("--default-family", default="")
    parser.add_argument("--default-model", default="")
    parser.add_argument("--default-effort", default="")
    args = parser.parse_args()
    result = stage_site(
        args.destination,
        trigger=parse_publish_trigger(args.trigger),
        now=datetime.now(timezone.utc),
        default_family=parse_codex_family(args.default_family),
        default_model=args.default_model or None,
        default_effort=parse_codex_effort(args.default_effort),
    )
    if args.github_output:
        with args.github_output.open("a", encoding="utf-8") as output:
            output.write(f"result={result}\n")
    print(result, file=sys.stderr)


if __name__ == "__main__":
    main()
