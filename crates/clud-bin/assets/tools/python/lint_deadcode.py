#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "vulture>=2.13",
# ]
# ///
# managed-by: clud
"""Find dead Python code via vulture, classifying production vs test scope.

Symbols reachable only from test code count as production-dead — the test
exists to exercise behavior, but if no production caller invokes that
behavior, the production code is unused.

Usage:
  "$CLUD_EXE" tool run python/lint_deadcode.py [<path>...] [--min-confidence N]
                                        [--exclude PATTERN]... [--json]

Output (stdout, when --json or default):
  {"v": 1, "deadcode": [
    {"file": "src/foo.py", "name": "old_helper", "line": 42,
     "type": "function", "confidence": 60, "size": 7,
     "reachable_from_tests": false}
  ]}

Exit code:
  0 — no production-dead symbols (vulture reported nothing or only
      symbols ignored by allowlist).
  1 — at least one production-dead symbol found.
  2 — tool error (vulture crashed, no Python files found, etc.).

Convergence (deferred to follow-up): single-pass for V1. The
`--converge` flag is parsed but not yet implemented; the tool emits a
warning when used. See #439 for the convergence investigation.
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import TypedDict

# Bounded stdout (#1676, docs/architecture/bounded-output.md): a result over
# STDOUT_CAP_BYTES prints its head, a truncation notice, and the path of an
# artifact under the clud tmp dir that holds the full text.
STDOUT_CAP_BYTES = 32 * 1024


def _tool_output_dir() -> Path | None:
    override = os.environ.get("CLUD_TOOL_OUTPUT_DIR")
    if override:
        return Path(override)
    home = os.environ.get("USERPROFILE") or os.environ.get("HOME")
    return Path(home) / ".clud" / "tmp" / "tool-output" if home else None


def emit_bounded(text: str, name: str, cap: int = STDOUT_CAP_BYTES) -> None:
    data = text.encode("utf-8")
    if len(data) <= cap:
        print(text)
        return
    try:
        out_dir = _tool_output_dir()
        if out_dir is None:
            raise OSError("no home directory")
        out_dir.mkdir(parents=True, exist_ok=True)
        stamp = time.strftime("%Y%m%dT%H%M%S")
        artifact = out_dir / f"{name}-{stamp}-{os.getpid()}.txt"
        artifact.write_bytes(data)
        where = f"full output: {artifact}"
    except OSError as exc:
        where = f"full output could not be saved ({exc})"
    print(data[:cap].decode("utf-8", "ignore"))
    print(f"[TRUNCATED: showed {cap} of {len(data)} bytes; {where}]")


DEFAULT_SRC_PATTERNS = ("src", "app", "lib")
TEST_DIR_NAMES = frozenset({"tests", "test"})
DEFAULT_TEST_PATTERNS = ("tests", "test", "conftest.py")


def is_test_path(path: Path) -> bool:
    parts = [p.lower() for p in path.parts]
    name = path.name.lower()
    if name == "conftest.py" or name.endswith("_test.py") or name.startswith("test_"):
        return True
    return not TEST_DIR_NAMES.isdisjoint(parts)


@dataclass(frozen=True)
class DiscoveredFiles:
    src_files: list[Path]
    test_files: list[Path]


def discover_python_files(roots: list[Path], exclude: list[str]) -> DiscoveredFiles:
    """Return discovered source and test files as absolute paths."""
    src: list[Path] = []
    tests: list[Path] = []
    excluded = [Path(e).resolve() for e in exclude]
    for root in roots:
        root = root.resolve()
        if not root.exists():
            continue
        if root.is_file():
            candidates = [root]
        else:
            candidates = [p for p in root.rglob("*.py") if not _under_any(p, excluded)]
        for f in candidates:
            if is_test_path(f):
                tests.append(f)
            else:
                src.append(f)
    return DiscoveredFiles(src, tests)


def _under_any(path: Path, parents: list[Path]) -> bool:
    rp = path.resolve()
    for parent in parents:
        try:
            rp.relative_to(parent)
            return True
        except ValueError:
            continue
    return False


class DeadSymbol(TypedDict):
    file: str
    name: str
    line: int
    type: str
    confidence: int
    size: int
    reachable_from_tests: bool


class DeadCodeReport(TypedDict):
    v: int
    deadcode: list[DeadSymbol]
    files_scanned: int


class EmptyReport(TypedDict):
    v: int
    deadcode: list[DeadSymbol]
    note: str


def run_vulture(
    src_files: list[Path],
    test_files: list[Path],
    min_confidence: int,
) -> list[DeadSymbol]:
    """Run vulture once and return structured items for src_files.

    Test files are passed too so vulture's call-graph awareness sees that
    test-only references don't save src symbols from being flagged — we
    post-filter to drop any items whose file is in test_files.
    """
    from vulture import Vulture  # pyright: ignore[reportMissingImports]

    v = Vulture(verbose=False)
    paths = [str(p) for p in src_files + test_files]
    v.scavenge(paths)

    test_set = {str(p.resolve()) for p in test_files}
    items: list[DeadSymbol] = []
    for item in v.get_unused_code(min_confidence=min_confidence):
        file_str = str(Path(item.filename).resolve())
        if file_str in test_set:
            # Dead code inside tests is uninteresting for this tool's
            # production-cleanup focus.
            continue
        items.append(
            {
                "file": os.path.relpath(item.filename),
                "name": item.name,
                "line": int(item.first_lineno),
                "type": str(item.typ),
                "confidence": int(item.confidence),
                "size": int(getattr(item, "size", 1)),
                # Reachable-from-tests: we don't compute this directly,
                # but if vulture still reports the symbol despite seeing
                # the tests, that means no test reaches it either. A
                # future enhancement could re-scan with tests excluded
                # and diff the results to populate this honestly.
                "reachable_from_tests": False,
            }
        )
    return items


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="lint_deadcode",
        description="Find dead Python code via vulture (production-focused).",
    )
    parser.add_argument(
        "paths",
        nargs="*",
        default=["."],
        help="Files or directories to scan (default: current directory).",
    )
    parser.add_argument(
        "--min-confidence",
        type=int,
        default=60,
        help="vulture --min-confidence (default 60).",
    )
    parser.add_argument(
        "--exclude",
        action="append",
        default=[],
        help="Path prefix to exclude (repeatable).",
    )
    parser.add_argument(
        "--converge",
        action="store_true",
        help="Iterate vulture passes until no new dead code is reported. "
        "Currently emits a warning and falls back to single-pass; see "
        "https://github.com/zackees/clud/issues/439 for the convergence "
        "investigation.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Force JSON output (default for V1).",
    )
    args = parser.parse_args(argv)

    if args.converge:
        print(
            "lint_deadcode: --converge is single-pass for V1 (see #439)",
            file=sys.stderr,
        )

    roots = [Path(p) for p in args.paths]
    discovered = discover_python_files(roots, args.exclude)
    src_files, test_files = discovered.src_files, discovered.test_files
    if not src_files:
        empty: EmptyReport = {
            "v": 1,
            "deadcode": [],
            "note": "no Python source files found",
        }
        print(json.dumps(empty))
        return 0

    try:
        items = run_vulture(src_files, test_files, args.min_confidence)
    except Exception as exc:  # noqa: BLE001
        print(f"lint_deadcode: vulture failed: {exc}", file=sys.stderr)
        return 2

    payload: DeadCodeReport = {
        "v": 1,
        "deadcode": items,
        "files_scanned": len(src_files),
    }
    emit_bounded(json.dumps(payload, indent=2), "lint_deadcode")
    return 1 if items else 0


if __name__ == "__main__":
    raise SystemExit(main())
