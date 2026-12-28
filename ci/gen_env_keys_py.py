"""Generate ``src/clud/_env_keys.py`` from ``docs/env.json`` (#3552).

``docs/env.json`` is exported by the Rust registry (``clud env list --schema``),
so the Python ``EnvKey`` enum and the Rust one share a single source of truth.

Usage:
    python -m ci.gen_env_keys_py          # rewrite the module
    python -m ci.gen_env_keys_py --check  # exit 1 when it is stale
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any

REPO = Path(__file__).resolve().parents[1]
REGISTRY = REPO / "docs" / "env.json"
MODULE = REPO / "src" / "clud" / "_env_keys.py"

HEADER = '''"""Typed environment keys, generated from docs/env.json -- do not edit.

Regenerate with ``python -m ci.gen_env_keys_py`` after changing the Rust
registry (``crates/clud-bin/src/env_keys.rs``) and ``docs/env.json``.
"""

from enum import Enum


class EnvKey(Enum):
    """Every registered environment variable; the value is its exact name."""

'''

# Ruff's limit for this repository (pyproject.toml); members past it are
# emitted in Ruff's parenthesized form so formatting never rewrites the file.
LINE_LENGTH = 100


def member(name: str) -> str:
    identifier = name.replace("-", "_")
    line = f'    {identifier} = "{name}"'
    if len(line) <= LINE_LENGTH:
        return line
    return f'    {identifier} = (\n        "{name}"\n    )'


def python_spellable(name: str) -> bool:
    """A class-body attribute with a leading ``__`` is name-mangled."""
    return not name.startswith("__")


def render(registry: dict[str, Any]) -> str:
    names = sorted(key["name"] for key in registry["keys"] if python_spellable(key["name"]))
    if len({name.replace("-", "_") for name in names}) != len(names):
        raise ValueError("environment names collide as Python symbols")
    return HEADER + "\n".join(member(name) for name in names) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--check", action="store_true", help="fail when the module is stale")
    args = parser.parse_args(argv)
    rendered = render(json.loads(REGISTRY.read_text(encoding="utf-8")))
    if args.check:
        current = MODULE.read_text(encoding="utf-8") if MODULE.exists() else ""
        if current != rendered:
            print(
                f"{MODULE.relative_to(REPO)} is stale; run python -m ci.gen_env_keys_py",
                file=sys.stderr,
            )
            return 1
        return 0
    MODULE.write_text(rendered, encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
