"""Bidirectional zero-slack ratchet for swallowed child stdio (#3554).

Mirrors ``forge-ci/soldr``'s ``swallowed_stdio_ratchet.py`` for ``clud``:

1. **Python** (`*.py` production files): flags ``stdout=`` or ``stderr=`` set
   to ``DEVNULL`` (e.g. ``running_process.DEVNULL`` / ``asyncio.subprocess.DEVNULL``)
   or ``open(os.devnull, ...)``. ``stdin=`` is never flagged.
2. **Shell & GitHub Actions** (`*.sh`, root scripts `build`/`lint`/`push`/
   `test`/`install`, and `run:` blocks in `.github/workflows/*.yml` and
   `.github/actions/**/action.yml`): flags stdout/stderr redirects to
   `/dev/null`, exempting presence checks (`command -v`, `type`, `hash`).
3. **Rust** (`*.rs` repo-wide): flags any ``allow(ban_swallowed_child_stdio)``
   or ``expect(ban_swallowed_child_stdio)`` that lacks a ``// reason: ...``
   comment immediately above (or an inline ``reason = "..."``).

Per-line escape hatch: ``# stdio-ok: <reason>`` (Python/shell/YAML) or
``// stdio-ok: <reason>`` (Rust) with a non-empty reason.

Run via ``bash lint`` (see ``ci/lint.py``) or ``python -m ci.swallowed_stdio_ratchet --list``.
"""

from __future__ import annotations

import argparse
import ast
import re
import sys
from collections import Counter
from dataclasses import dataclass
from enum import Enum
from pathlib import Path, PurePosixPath
from typing import NamedTuple

from ci import process

ROOT = Path(__file__).resolve().parent.parent

# stringly-ok: directory names on disk, an open vocabulary
EXCLUDED_DIR_NAMES = frozenset({"vendor", "target", ".venv", ".clud", ".git", "worktrees"})
# stringly-ok: file names at the repository root, an open vocabulary
SHELL_ROOT_NAMES = frozenset({"build", "install", "lint", "push", "test"})
SHEBANG_RE = re.compile(r"^#!.*\b(?:ba|z|da)?sh\b")

STDIO_OK_RE = re.compile(r"#\s*stdio-ok:\s*(\S.*)$")
STDIO_OK_RE_RUST = re.compile(r"//\s*stdio-ok:\s*(\S.*)$")

DEVNULL_REDIRECT_RE = re.compile(r"(?:&>|[012]?>)\s*/dev/null")
PRESENCE_CHECK_RE = re.compile(r"\b(?:command\s+-v|type|hash)\s+\S+")

ALLOW_EXPECT_RE = re.compile(r"\b(?:allow|expect)\s*\(\s*ban_swallowed_child_stdio\s*\)")
ATTR_START_RE = re.compile(r"#!?\[")
REASON_COMMENT_RE = re.compile(r"^\s*//+!?\s*reason:\s*(\S.*)$")
INLINE_REASON_RE = re.compile(r'reason\s*=\s*"([^"]*)"')

RUN_KEY_RE = re.compile(r"^(?P<indent>[ \t]*)-?\s*run:\s*(?P<rest>.*)$")
BLOCK_SCALAR_RE = re.compile(r"^[|>][+-]?\d*\s*(#.*)?$")

# Zero-slack bidirectional per-file baselines for existing shell/workflow
# `/dev/null` sites. Lower or delete entries as sites migrate; never raise.
# Python production DEVNULL and Rust unreasoned allows are pinned at 0.
SHELL_DEVNULL_BASELINE: dict[str, int] = {
    "build": 1,
    "install.sh": 5,
    "installer/install.sh": 5,
    "lint": 1,
    "push": 1,
    "test": 1,
}
WORKFLOW_DEVNULL_BASELINE: dict[str, int] = {
    ".github/actions/setup-exec/action.yml": 5,
    ".github/actions/setup-linux-gui-runtime/action.yml": 5,
    ".github/workflows/_build-target.yml": 2,
    ".github/workflows/_run-tests.yml": 1,
    ".github/workflows/auto-release.yml": 1,
    ".github/workflows/ci.yml": 2,
    ".github/workflows/model-pages.yml": 1,
    ".github/workflows/rm-protection-docker.yml": 1,
}


class HitLang(Enum):
    PYTHON = "python"
    SHELL = "shell"
    WORKFLOW = "workflow"
    RUST = "rust"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value


class _YamlLine(NamedTuple):
    lineno: int
    text: str


@dataclass(frozen=True)
class Hit:
    path: str
    line: int
    lang: HitLang
    text: str


def is_excluded(path: str) -> bool:
    parts = PurePosixPath(path).parts
    return any(part in EXCLUDED_DIR_NAMES for part in parts[:-1])


def is_workflow_path(path: str) -> bool:
    posix = PurePosixPath(path)
    if path.startswith(".github/workflows/") and posix.suffix in (".yml", ".yaml"):
        return True
    if path.startswith(".github/actions/") and posix.name in ("action.yml", "action.yaml"):
        return True
    return False


_PYTHON_SUFFIX = ".py"
_TESTS_DIR = "tests"


def is_python_production_path(path: str) -> bool:
    posix = PurePosixPath(path)
    if posix.suffix != _PYTHON_SUFFIX:
        return False
    if _TESTS_DIR in posix.parts[:-1]:
        return False
    return not (posix.name.startswith("test_") or posix.name.endswith("_test.py"))


def classify(path: str, source: str) -> HitLang | None:
    posix = PurePosixPath(path)
    if posix.suffix == ".py":
        return HitLang.PYTHON if is_python_production_path(path) else None
    if posix.suffix == ".rs":
        return HitLang.RUST if not path.startswith("dylints/") else None
    if is_workflow_path(path):
        return HitLang.WORKFLOW
    if posix.suffix == ".sh":
        return HitLang.SHELL
    if posix.suffix == "" and (posix.name in SHELL_ROOT_NAMES or SHEBANG_RE.match(source)):
        first_line = source.split("\n", 1)[0]
        if SHEBANG_RE.match(first_line):
            return HitLang.SHELL
    return None


# Python spellings of the null device: `subprocess.DEVNULL`, `open(os.devnull)`.
# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
_DEVNULL_CONSTANT = "DEVNULL"
# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
_DEVNULL_PATH = "devnull"
# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
_OPEN_FUNCTION = "open"


def _is_devnull_value(node: ast.AST) -> bool:
    if isinstance(node, ast.Attribute) and node.attr == _DEVNULL_CONSTANT:
        return True
    if isinstance(node, ast.Name) and node.id == _DEVNULL_CONSTANT:
        return True
    if isinstance(node, ast.Call) and node.args:
        func_name = (
            node.func.id
            if isinstance(node.func, ast.Name)
            else node.func.attr
            if isinstance(node.func, ast.Attribute)
            else None
        )
        if func_name == _OPEN_FUNCTION:
            first = node.args[0]
            if isinstance(first, ast.Attribute) and first.attr == _DEVNULL_PATH:
                return True
            if isinstance(first, ast.Name) and first.id == _DEVNULL_PATH:
                return True
    return False


def _has_stdio_ok(lines: list[str], start: int, end: int) -> bool:
    for lineno in range(start, end + 1):
        if 1 <= lineno <= len(lines) and STDIO_OK_RE.search(lines[lineno - 1]):
            return True
    return False


# stringly: edge
def python_hits(path: str, source: str) -> list[Hit]:
    try:
        tree = ast.parse(source, filename=path)
    except (SyntaxError, ValueError):
        return []
    lines = source.splitlines()
    hits: list[Hit] = []
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        for kw in node.keywords:
            if kw.arg not in ("stdout", "stderr") or not _is_devnull_value(kw.value):
                continue
            start = getattr(node, "lineno", kw.lineno)
            end = getattr(node, "end_lineno", kw.lineno) or kw.lineno
            if _has_stdio_ok(lines, start, end):
                continue
            segment = ast.get_source_segment(source, kw) or f"{kw.arg}=DEVNULL"
            hits.append(Hit(path, kw.lineno, HitLang.PYTHON, segment.strip()))
    hits.sort(key=lambda item: (item.line, item.text))
    return hits


def _shell_line_hit(line: str) -> str | None:
    stripped = line.strip()
    if stripped.startswith("#"):
        return None
    if PRESENCE_CHECK_RE.search(line):
        return None
    if STDIO_OK_RE.search(line):
        return None
    if not DEVNULL_REDIRECT_RE.search(line):
        return None
    return stripped


def shell_hits(path: str, source: str) -> list[Hit]:
    hits: list[Hit] = []
    for lineno, line in enumerate(source.splitlines(), start=1):
        text = _shell_line_hit(line)
        if text:
            hits.append(Hit(path, lineno, HitLang.SHELL, text))
    return hits


def yaml_shell_lines(lines: list[str]) -> list[_YamlLine]:
    result: list[_YamlLine] = []
    index = 0
    total = len(lines)
    while index < total:
        match = RUN_KEY_RE.match(lines[index])
        if not match:
            index += 1
            continue
        indent = len(match.group("indent"))
        rest = match.group("rest").strip()
        if rest and not BLOCK_SCALAR_RE.match(rest):
            result.append(_YamlLine(index + 1, rest))
            index += 1
            continue
        index += 1
        while index < total:
            candidate = lines[index]
            if not candidate.strip():
                index += 1
                continue
            candidate_indent = len(candidate) - len(candidate.lstrip(" \t"))
            if candidate_indent <= indent:
                break
            result.append(_YamlLine(index + 1, candidate))
            index += 1
    return result


def workflow_hits(path: str, source: str) -> list[Hit]:
    hits: list[Hit] = []
    for lineno, text in yaml_shell_lines(source.splitlines()):
        offending = _shell_line_hit(text)
        if offending:
            hits.append(Hit(path, lineno, HitLang.WORKFLOW, offending))
    return hits


def _mask_rust(source: str) -> str:
    """Mask Rust comments and quoted strings while preserving character offsets."""
    from ci.banned_imports import _rust_code_only

    return _rust_code_only(source)


def _rust_has_reason(lines: list[str], attr_line: int, match_line: int) -> bool:
    if INLINE_REASON_RE.search(lines[match_line]) or STDIO_OK_RE_RUST.search(lines[match_line]):
        return True
    cursor = attr_line - 1
    while cursor >= 0 and lines[cursor].strip().startswith("//"):
        if REASON_COMMENT_RE.match(lines[cursor]) or STDIO_OK_RE_RUST.search(lines[cursor]):
            return True
        cursor -= 1
    return False


# stringly: edge
def rust_hits(path: str, source: str) -> list[Hit]:
    if "ban_swallowed_child_stdio" not in source:
        return []
    masked = _mask_rust(source)
    lines = source.splitlines()
    hits: list[Hit] = []
    for match in ALLOW_EXPECT_RE.finditer(masked):
        match_line = source[: match.start()].count("\n")
        if match_line >= len(lines):
            continue
        window_start = max(0, match.start() - 400)
        attr_pos = match.start()
        for candidate in ATTR_START_RE.finditer(masked, window_start, match.start() + 1):
            attr_pos = candidate.start()
        attr_line = source[:attr_pos].count("\n")
        if not _rust_has_reason(lines, attr_line, match_line):
            hits.append(Hit(path, match_line + 1, HitLang.RUST, lines[match_line].strip()))
    return hits


def scan_source(path: str, source: str) -> list[Hit]:
    lang = classify(path, source)
    if lang is HitLang.PYTHON:
        return python_hits(path, source)
    if lang is HitLang.SHELL:
        return shell_hits(path, source)
    if lang is HitLang.WORKFLOW:
        return workflow_hits(path, source)
    if lang is HitLang.RUST:
        return rust_hits(path, source)
    return []


def tracked_files(root: Path = ROOT) -> list[str]:
    out = process.check_output(["git", "ls-files", "-z"], cwd=root, timeout=30)
    return sorted(p for p in str(out).split("\0") if p and not is_excluded(p))


def collect_inventory(root: Path = ROOT) -> list[Hit]:
    hits: list[Hit] = []
    for rel in tracked_files(root):
        try:
            source = (root / rel).read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        hits.extend(scan_source(rel, source))
    hits.sort(key=lambda item: (item.lang.to_wire(), item.path, item.line))
    return hits


def evaluate_ratchet(actual: dict[str, int], baseline: dict[str, int], label: str) -> list[str]:
    errors: list[str] = []
    for path, count in sorted(actual.items()):
        expected = baseline.get(path, 0)
        if count > expected:
            errors.append(f"  {path}: found {count} {label} site(s) (baseline: {expected})")
        elif count < expected:
            errors.append(
                f"  {path}: found {count} {label} site(s), below baseline {expected} "
                f"— lower `{path!r}: {expected}` to `{count}`"
            )
    for path, expected in sorted(baseline.items()):
        if expected > 0 and path not in actual:
            errors.append(
                f"  {path}: baseline expects {expected} {label} site(s) but found 0 "
                "— remove stale entry"
            )
    return errors


def check_inventory(hits: list[Hit]) -> list[str]:
    failures: list[str] = []
    shell_counts: Counter[str] = Counter()
    workflow_counts: Counter[str] = Counter()
    for hit in hits:
        if hit.lang is HitLang.PYTHON:
            failures.append(
                f"Forbidden Python stdout/stderr DEVNULL (zero tolerance, #3554): "
                f"{hit.path}:{hit.line}: {hit.text}"
            )
        elif hit.lang is HitLang.RUST:
            failures.append(
                f"Rust allow/expect(ban_swallowed_child_stdio) missing `// reason:` (#3554): "
                f"{hit.path}:{hit.line}: {hit.text}"
            )
        elif hit.lang is HitLang.SHELL:
            shell_counts[hit.path] += 1
        elif hit.lang is HitLang.WORKFLOW:
            workflow_counts[hit.path] += 1

    shell_err = evaluate_ratchet(dict(shell_counts), SHELL_DEVNULL_BASELINE, "shell /dev/null")
    if shell_err:
        failures.append("Shell /dev/null ratchet mismatch (#3554):\n" + "\n".join(shell_err))
    wf_err = evaluate_ratchet(
        dict(workflow_counts), WORKFLOW_DEVNULL_BASELINE, "workflow /dev/null"
    )
    if wf_err:
        failures.append("Workflow /dev/null ratchet mismatch (#3554):\n" + "\n".join(wf_err))
    return failures


def _print_inventory(hits: list[Hit]) -> None:
    by_lang: Counter[str] = Counter(h.lang.to_wire() for h in hits)
    print(f"swallowed_stdio_ratchet: {len(hits)} total, by language:")
    for lang in sorted(by_lang):
        print(f"  {lang}: {by_lang[lang]}")
    for hit in hits:
        print(f"  - [{hit.lang.to_wire()}] {hit.path}:{hit.line}: {hit.text}")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Ratchet for swallowed child stdio (#3554).")
    parser.add_argument(
        "--list",
        "--all",
        dest="list_all",
        action="store_true",
        help="print full current inventory and exit 0",
    )
    args = parser.parse_args(argv)
    hits = collect_inventory()
    if args.list_all:
        _print_inventory(hits)
        return 0
    failures = check_inventory(hits)
    if not failures:
        print(
            "swallowed_stdio_ratchet: OK "
            "(0 Python DEVNULL, 0 unreasoned Rust allows, ratchets matched)."
        )
        return 0
    for msg in failures:
        print(msg, file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
