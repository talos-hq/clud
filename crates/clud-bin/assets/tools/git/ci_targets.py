#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
# managed-by: clud
"""ci_targets.py — the Rust target triples a project's CI actually tests (#1430).

Usage:
  ci_targets.py [--root DIR] [--host TRIPLE]

A code error can hide on the host and surface only on another OS's CI: a
`#[cfg(test)]` helper whose only caller sits behind `#[cfg(target_os =
"linux")]` compiles clean on Linux and fails `-D warnings` on Windows. The
grind integrator uses this inventory only when platform implementations
change, and selects targets exercising those changes. Shared business logic
calling unchanged platform code stays on the routine gate. This tool finds
available targets (including release-only targets); it runs nothing and does
not select PR coverage.

Targets come from what the project's CI tests, never from a fixed list:
  * `runs-on:` runner names in `.github/workflows/*.yml|yaml` (ubuntu /
    windows / macos families, with their arm and intel variants);
  * explicit `--target <triple>` and `target: <triple>` in those files;
  * `targets = [...]` in `rust-toolchain.toml` / `rust-toolchain`.

Only triples soldr owns cross toolchains for are returned as `targets`; every
other triple is listed under `skipped` with a reason, never dropped silently.
`--host` removes the host triple (host verification is a separate step).

Prints JSON on stdout:
  {"rust": bool, "targets": [{"triple", "source"}],
   "skipped": [{"triple", "reason"}]}
A repository with no Cargo.toml prints `not a Rust project` instead and exits 0.

Run through clud's `tool run` subcommand.

Exit codes:
  0  answered
  1  usage error
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import TypeAlias, TypedDict

# Human-readable text, not a closed set.
FreeText: TypeAlias = str

EXIT_OK = 0
EXIT_USAGE = 1

#: Triples soldr can cross-check from another host (Apple, MSVC and GNU/musl Linux).
SOLDR_OWNED = (
    re.compile(r"^(x86_64|aarch64)-pc-windows-msvc$"),
    re.compile(r"^(x86_64|aarch64)-apple-darwin$"),
    re.compile(r"^(x86_64|aarch64)-unknown-linux-(gnu|musl)$"),
)

NOT_OWNED = "not a triple soldr owns a cross toolchain for"

_TRIPLE = re.compile(
    r"\b((?:x86_64|aarch64|i686|i586|armv7|arm|riscv64gc|wasm32|powerpc64le|s390x)"
    r"-[a-z0-9_]+-[a-z0-9_]+(?:-[a-z0-9_]+)?)\b"
)
# The lookbehind keeps `pc-windows-gnu` (a triple) from reading as a runner.
_RUNNER = re.compile(r"(?<![\w-])((?:ubuntu|windows|macos)-[a-z0-9.]+(?:-[a-z0-9.]+)*)\b", re.I)


class TargetWire(TypedDict):
    triple: str
    source: FreeText


class SkippedWire(TypedDict):
    triple: str
    reason: FreeText


class DiscoveryWire(TypedDict):
    rust: bool
    targets: list[TargetWire]
    skipped: list[SkippedWire]


@dataclass(frozen=True)
class Target:
    triple: str
    source: FreeText

    @property
    def soldr_owned(self) -> bool:
        return any(pattern.match(self.triple) for pattern in SOLDR_OWNED)


@dataclass(frozen=True)
class Discovery:
    rust: bool
    targets: tuple[Target, ...] = ()
    skipped: tuple[Target, ...] = ()

    def to_wire(self) -> DiscoveryWire:
        return {
            "rust": self.rust,
            "targets": [{"triple": t.triple, "source": t.source} for t in self.targets],
            "skipped": [{"triple": t.triple, "reason": NOT_OWNED} for t in self.skipped],
        }


def parse_runner_triple(runner: str) -> str | None:
    """The target a GitHub-hosted runner name implies, or `None` for an unknown one."""
    name = runner.lower()
    arm = "arm" in name
    if name.startswith("ubuntu-"):
        return "aarch64-unknown-linux-gnu" if arm else "x86_64-unknown-linux-gnu"
    if name.startswith("windows-"):
        return "aarch64-pc-windows-msvc" if arm else "x86_64-pc-windows-msvc"
    if name.startswith("macos-"):
        # macos-13 and *-intel / *-x86 are Intel; macos-latest and 14+ are Apple silicon.
        intel = name.endswith(("-intel", "-x86", "-large")) or re.match(r"macos-1[0-3]\b", name)
        return "x86_64-apple-darwin" if intel else "aarch64-apple-darwin"
    return None


def _toolchain_targets(root: Path) -> list[str]:
    found: list[str] = []
    for name in ("rust-toolchain.toml", "rust-toolchain"):
        path = root / name
        if not path.is_file():
            continue
        text = path.read_text(encoding="utf-8", errors="replace")
        match = re.search(r"targets\s*=\s*\[([^\]]*)\]", text, re.S)
        if match:
            found += re.findall(r"[\"']([^\"']+)[\"']", match.group(1))
    return found


def parse_workflow_line(filename: str, line: str) -> list[Target]:
    """The targets one workflow line names: runner labels, then explicit triples."""
    code = line.split("#", 1)[0]
    found: list[Target] = []
    for runner in _RUNNER.findall(code):
        triple = parse_runner_triple(runner)
        if triple:
            found.append(Target(triple, f"{filename}: runs-on {runner}"))
    if "target" in code:
        for triple in _TRIPLE.findall(code):
            found.append(Target(triple, f"{filename}: {code.strip()[:60]}"))
    return found


def discover(root: Path, host: str | None = None) -> Discovery:
    if not (root / "Cargo.toml").is_file():
        return Discovery(rust=False)
    # First source wins for each triple.
    seen: dict[str, Target] = {}

    workflows = root / ".github" / "workflows"
    files = sorted([*workflows.glob("*.yml"), *workflows.glob("*.yaml")]) if workflows.is_dir() else []
    for path in files:
        text = path.read_text(encoding="utf-8", errors="replace")
        for line in text.splitlines():
            for target in parse_workflow_line(path.name, line):
                seen.setdefault(target.triple, target)
    for triple in _toolchain_targets(root):
        seen.setdefault(triple, Target(triple, "rust-toolchain"))

    found = [target for target in seen.values() if target.triple != host]
    return Discovery(
        rust=True,
        targets=tuple(t for t in found if t.soldr_owned),
        skipped=tuple(t for t in found if not t.soldr_owned),
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="ci_targets", description=(__doc__ or "").split("\n")[0])
    parser.add_argument("--root", default=".", help="repository root (default: cwd)")
    parser.add_argument("--host", help="host triple to leave out of the targets")
    try:
        ns = parser.parse_args(argv if argv is not None else sys.argv[1:])
    except SystemExit as exit_:
        return EXIT_USAGE if exit_.code not in (0, None) else EXIT_OK
    result = discover(Path(ns.root), ns.host)
    if not result.rust:
        print("not a Rust project")
        return EXIT_OK
    print(json.dumps(result.to_wire()))
    return EXIT_OK


if __name__ == "__main__":
    sys.exit(main())
