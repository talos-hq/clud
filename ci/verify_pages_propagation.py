"""Poll public GitHub Pages endpoints until the deployed digest matches staged bytes.

Replaces bare `curl` loops in auto-release.yml, install-pages.yml, and
model-pages.yml (TOOL-001) using stdlib urllib + hashlib.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
import time
import urllib.error
import urllib.request
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

from installer import verify_site


@dataclass(frozen=True)
class PageFile:
    rel_url: str
    rel_dest: str


BASE_URL = "https://talos-hq.github.io/clud"
INSTALL_FILES = (
    PageFile("index.html", "public-site/index.html"),
    PageFile("install/index.html", "public-site/install/index.html"),
    PageFile("install/manifest.json", "public-site/install/manifest.json"),
    PageFile("releases/index.html", "public-site/releases/index.html"),
    PageFile("releases/manifest.json", "public-site/releases/manifest.json"),
)
MODEL_FILE = PageFile("models/manifest.json", "models.json")
CODEX_MODEL_RE = re.compile(r"gpt-[1-9][0-9]*(?:\.[0-9]+)?-(?:astra|sol|luna|terra)")


class CodexEffort(Enum):
    LOW = "low"
    MEDIUM = "medium"
    HIGH = "high"
    XHIGH = "xhigh"
    MAX = "max"


def _fetch_url(url: str, dest: Path, *, retries: int = 3, retry_delay: float = 5.0) -> bool:
    dest.parent.mkdir(parents=True, exist_ok=True)
    for attempt in range(1, retries + 1):
        try:
            req = urllib.request.Request(url, headers={"User-Agent": "clud-ci-pages-verify/1"})
            with urllib.request.urlopen(req, timeout=30) as resp:
                if resp.status != 200:
                    raise urllib.error.HTTPError(url, resp.status, "non-200", resp.headers, None)
                dest.write_bytes(resp.read())
            return True
        except (urllib.error.URLError, TimeoutError, OSError):
            if attempt < retries:
                time.sleep(retry_delay)
    return False


def _combined_digest(paths: list[Path]) -> str:
    lines = [f"{hashlib.sha256(p.read_bytes()).hexdigest()}\n" for p in paths]
    return hashlib.sha256("".join(lines).encode("ascii")).hexdigest()


def _wait_for_digest(
    files: tuple[PageFile, ...],
    expected: str,
    *,
    attempts: int = 12,
    delay: float = 5.0,
) -> bool:
    for attempt in range(1, attempts + 1):
        actual = "fetch-failed"
        fetched_paths: list[Path] = []
        ok = True
        for page in files:
            dest = Path(page.rel_dest)
            if not _fetch_url(f"{BASE_URL}/{page.rel_url}", dest):
                ok = False
                break
            fetched_paths.append(dest)
        if ok:
            actual = _combined_digest(fetched_paths)
            if actual == expected:
                return True
        print(f"Waiting for Pages propagation ({attempt}/{attempts}): {actual}", flush=True)
        if attempt < attempts:
            time.sleep(delay)
    return False


def _verify_install_sh() -> None:
    dest = Path("public-site/install.sh")
    if not _fetch_url(f"{BASE_URL}/install.sh", dest):
        sys.exit("::error::Failed to fetch public install.sh")
    expected_bytes = Path("installer/install.sh").read_bytes()
    if dest.read_bytes() != expected_bytes:
        sys.exit("::error::Public install.sh differs from installer/install.sh")


class ModelManifestError(ValueError):
    """The published model manifest decoded to unexpected defaults."""


@dataclass(frozen=True)
class CodexDefaults:
    model: str
    effort: CodexEffort


def parse_model_manifest(raw: str) -> CodexDefaults:
    """Decode the published Codex defaults, naming the first unexpected value."""
    models = json.loads(raw)
    if models.get("schema_version") != 1:
        raise ModelManifestError(
            f"Unexpected models schema_version: {models.get('schema_version')!r}"
        )
    codex = models["defaults"]["codex"]
    model = str(codex.get("model", ""))
    if not CODEX_MODEL_RE.fullmatch(model):
        raise ModelManifestError(f"Unexpected codex default model: {codex.get('model')!r}")
    raw_effort = codex.get("effort")
    effort = next((known for known in CodexEffort if known.value == raw_effort), None)
    if effort is None:
        raise ModelManifestError(f"Unexpected codex default effort: {raw_effort!r}")
    return CodexDefaults(model=model, effort=effort)


def _verify_model_manifest() -> None:
    try:
        parse_model_manifest(Path("models.json").read_text(encoding="utf-8"))
    except ModelManifestError as error:
        sys.exit(f"::error::{error}")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Verify public GitHub Pages propagation.")
    parser.add_argument(
        "--mode",
        choices=("install", "install-pages", "model-pages"),
        required=True,
    )
    parser.add_argument("--expected-digest", required=True)
    parser.add_argument("--attempts", type=int, default=12)
    parser.add_argument("--delay", type=float, default=5.0)
    args = parser.parse_args(argv)

    files = (*INSTALL_FILES, MODEL_FILE) if args.mode == "model-pages" else INSTALL_FILES
    if not _wait_for_digest(files, args.expected_digest, attempts=args.attempts, delay=args.delay):
        label = "model" if args.mode == "model-pages" else "installer"
        print(f"::error::Public {label} Pages never matched the staged artifact", file=sys.stderr)
        return 1

    if args.mode == "model-pages":
        _verify_model_manifest()
    print(verify_site.verify(Path("public-site")))
    if args.mode == "install-pages":
        _verify_install_sh()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
