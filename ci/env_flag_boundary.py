"""Keep environment-flag parsing inside `env_flag.rs` and `src/clud/_env.py` (#3552).

"Is this environment variable on?" has one definition per language:
- Rust: `crates/clud-bin/src/env_flag.rs`
- Python: `src/clud/_env.py`

Both share the exact same canonical spelling matrices:
- Owned on: `{"1", "true", "yes", "on"}` (unknown defaults off)
- Explicit off: `{"0", "false", "no", "off"}` (empty is absent, not off)
- Foreign on: non-empty and not in explicit off

A Rust source file violates the boundary when it spells an adjacent pair of the
canonical on or off sets as a `|`-alternation (a copied `match` arm or
`matches!`). A Python source file violates the boundary when it spells a local
set/tuple/list with >= 2 canonical on/off spellings or directly compares an env
read expression against `"true"` / `"false"`.
"""

from __future__ import annotations

import argparse
import ast
import re
import sys
from dataclasses import dataclass
from pathlib import Path

from ci import process

REPO_ROOT = Path(__file__).resolve().parents[1]
SOURCE_ROOTS = (Path("crates"), Path("clud-webterm"))

DEFINITION_SITE = "crates/clud-bin/src/env_flag.rs"
PYTHON_DEFINITION_SITE = "src/clud/_env.py"

# Reviewed Rust exemptions: the definition site itself, plus HTTP query-param
# helpers that parse URL query strings rather than environment variables.
EXEMPT = frozenset(
    {
        DEFINITION_SITE,
    }
)

PYTHON_EXEMPT = frozenset(
    {
        PYTHON_DEFINITION_SITE,
        "ci/env_flag_boundary.py",
    }
)

PYTHON_SCOPE = (
    "src/",
    "ci/",
    ".github/scripts/",
    ".github/actions/",
    "crates/clud-bin/assets/tools/",
    "bench/",
    "installer/",
)

PYTHON_ON_SPELLINGS = frozenset({"1", "true", "yes", "on"})
PYTHON_OFF_SPELLINGS = frozenset({"0", "false", "no", "off"})
PYTHON_OK_RE = re.compile(r"#\s*env-flag-ok:\s*(\S.*)$")
RUST_OK_RE = re.compile(r"//\s*env-flag-ok:\s*(\S.*)$")

# Adjacent pairs from the two canonical sets, whitespace removed.
ON_PAIRS = ('"1"|"true"', '"true"|"yes"', '"yes"|"on"')
OFF_PAIRS = ('""|"0"', '"0"|"false"', '"false"|"no"', '"no"|"off"')


def strip_line_comments_preserving_exempt(source: str) -> str:
    """Drop `//` comments and any line explicitly marked `// env-flag-ok: <reason>`."""
    kept: list[str] = []
    for line in source.splitlines():
        if RUST_OK_RE.search(line):
            continue
        kept.append(line.split("//", 1)[0])
    return "\n".join(kept)


def hand_rolled_spelling_sets(source: str) -> list[str]:
    """Alternations that look like a copied flag parser."""
    compact = "".join(strip_line_comments_preserving_exempt(source).split())
    found: list[str] = []
    for label, pairs in (("on", ON_PAIRS), ("off", OFF_PAIRS)):
        hits = [pair for pair in pairs if pair in compact]
        if hits:
            found.append(f"{label}-spelling alternation {', '.join(hits)} written locally")
    return found


# stringly-ok: directory names on disk, an open vocabulary
EXCLUDED_RUST_DIRS = frozenset({"tests", "benches", "examples"})


def in_scope(rel: str) -> bool:
    """Every production Rust source under SOURCE_ROOTS, excluding tests and exemptions."""
    if not rel.endswith(".rs") or rel in EXEMPT:
        return False
    parts = rel.split("/")
    if any(part in EXCLUDED_RUST_DIRS for part in parts[:-1]):
        return False
    name = parts[-1]
    return not (name.endswith("_tests.rs") or name.endswith("_test.rs"))


def boundary_sources(root: Path = REPO_ROOT) -> list[str]:
    """Tracked and untracked-non-ignored Rust files under SOURCE_ROOTS."""
    result = process.run(
        ["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z", "--", "*.rs"],
        cwd=root,
        capture_output=True,
        text=True,
        timeout=30,
    )
    if result.returncode != 0:
        return []
    prefixes = tuple(f"{src.as_posix()}/" for src in SOURCE_ROOTS)
    out: list[str] = []
    for rel in sorted(set(str(result.stdout or "").split("\0"))):
        if not rel or not rel.startswith(prefixes):
            continue
        if (root / rel).is_file():
            out.append(rel)
    return out


@dataclass(frozen=True)
class BoundaryViolation:
    """Findings for one workspace file that parses an env flag outside env_flag."""

    path: str
    details: tuple[str, ...]


def _strip_cfg_test_tail(source: str) -> str:
    """Drop a trailing `#[cfg(test)] mod tests` block so unit test tables don't trip."""
    lines = source.splitlines()
    for idx, raw in enumerate(lines):
        if raw.strip() == "#[cfg(test)]":
            next_idx = idx + 1
            while next_idx < len(lines) and not lines[next_idx].strip():
                next_idx += 1
            if next_idx < len(lines) and re.match(r"^\s*mod\s+\w+\s*\{", lines[next_idx]):
                return "\n".join(lines[:idx])
    return source


def violations(root: Path = REPO_ROOT) -> list[BoundaryViolation]:
    """One record per workspace file that parses a flag locally."""
    found: list[BoundaryViolation] = []
    for rel in boundary_sources(root):
        if not in_scope(rel):
            continue
        try:
            source = (root / rel).read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        details = hand_rolled_spelling_sets(_strip_cfg_test_tail(source))
        if details:
            found.append(BoundaryViolation(path=rel, details=tuple(details)))
    return found


# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
_TEXT_CLEANUP_METHODS = frozenset({"strip", "lower", "casefold", "upper"})
# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
_ENV_READ_METHODS = frozenset({"get", "get_key", "require"})
# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
_ENV_RECEIVERS = frozenset({"_env", "env", "environ", "base_env", "source"})
_OS_MODULE = "os"
_ENVIRON = "environ"
# stringly-ok: spellings accepted for an environment flag
_BOOL_SPELLINGS = frozenset({"true", "false"})


def _is_env_read_expr(node: ast.AST) -> bool:
    """True when `node` reads from `_env.get(...)` / `env.get(...)` / `os.environ.get(...)`."""
    cur = node
    while isinstance(cur, ast.Call) and isinstance(cur.func, ast.Attribute):
        if cur.func.attr in _TEXT_CLEANUP_METHODS and not cur.args:
            cur = cur.func.value
            continue
        if cur.func.attr in _ENV_READ_METHODS:
            target = cur.func.value
            if isinstance(target, ast.Name) and target.id in _ENV_RECEIVERS:
                return True
            if (
                isinstance(target, ast.Attribute)
                and target.attr == _ENVIRON
                and isinstance(target.value, ast.Name)
                and target.value.id == _OS_MODULE
            ):
                return True
        return False
    return False


def _is_bool_literal_str(node: ast.AST) -> bool:
    return (
        isinstance(node, ast.Constant)
        and isinstance(node.value, str)
        and node.value.strip().lower() in _BOOL_SPELLINGS
    )


@dataclass(frozen=True)
class PythonFlagFinding:
    """One hand-rolled Python environment-flag parser finding."""

    line: int
    detail: str


class PythonFindingsByFile(dict[str, list[PythonFlagFinding]]):
    """Per-file hand-rolled Python env-flag findings."""


def _inspect_python_node(node: ast.AST) -> list[PythonFlagFinding]:
    if isinstance(node, (ast.Set, ast.Tuple, ast.List)):
        strs = {
            elt.value.strip().lower()
            for elt in node.elts
            if isinstance(elt, ast.Constant) and isinstance(elt.value, str)
        }
        if len(strs & PYTHON_ON_SPELLINGS) >= 2:
            return [PythonFlagFinding(node.lineno, "hand-rolled on-spelling set")]
        if len(strs & PYTHON_OFF_SPELLINGS) >= 2:
            return [PythonFlagFinding(node.lineno, "hand-rolled off-spelling set")]
        return []
    if isinstance(node, ast.Compare):
        hits: list[PythonFlagFinding] = []
        left = node.left
        for op, right in zip(node.ops, node.comparators, strict=True):
            if isinstance(op, (ast.Eq, ast.NotEq)) and (
                (_is_env_read_expr(left) and _is_bool_literal_str(right))
                or (_is_env_read_expr(right) and _is_bool_literal_str(left))
            ):
                hits.append(
                    PythonFlagFinding(node.lineno, "direct env == 'true'/'false' comparison")
                )
            left = right
        return hits
    return []


def python_hand_rolled_flag_sets(source: str) -> list[PythonFlagFinding]:
    """Find hand-rolled boolean env-flag parsers in Python source."""
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return []
    lines = source.splitlines()
    findings: list[PythonFlagFinding] = []
    seen: set[PythonFlagFinding] = set()
    for node in ast.walk(tree):
        end_lineno = getattr(node, "end_lineno", None)
        for finding in _inspect_python_node(node):
            stop = end_lineno if isinstance(end_lineno, int) else finding.line
            span = lines[max(0, finding.line - 1) : min(len(lines), stop)]
            if any(PYTHON_OK_RE.search(line) for line in span):
                continue
            if finding not in seen:
                seen.add(finding)
                findings.append(finding)
    return sorted(findings, key=lambda item: (item.line, item.detail))


def python_in_scope(rel_path: str) -> bool:
    """Every production Python source under PYTHON_SCOPE, excluding tests and exemptions."""
    if not rel_path.endswith(".py") or rel_path in PYTHON_EXEMPT:
        return False
    if not rel_path.startswith(PYTHON_SCOPE):
        return False
    name = Path(rel_path).name
    return not (name.startswith("test_") or name.endswith("_test.py"))


def tracked_python_sources(root: Path = REPO_ROOT) -> list[str]:
    """Tracked and untracked-non-ignored Python files under PYTHON_SCOPE."""
    result = process.run(
        ["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z", "--", "*.py"],
        cwd=root,
        capture_output=True,
        text=True,
        timeout=30,
    )
    if result.returncode != 0:
        return []
    out: list[str] = []
    for rel in sorted(set(str(result.stdout or "").split("\0"))):
        if not rel or not python_in_scope(rel):
            continue
        full = root / rel
        if full.is_file() and not full.is_symlink():
            out.append(rel)
    return out


def scan_python(root: Path = REPO_ROOT) -> PythonFindingsByFile:
    """Map repo-relative Python path -> findings for every file with >= 1 hit."""
    found = PythonFindingsByFile()
    for rel in tracked_python_sources(root):
        try:
            text = (root / rel).read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        hits = python_hand_rolled_flag_sets(text)
        if hits:
            found[rel] = hits
    return found


def _report_failures(rust_found: list[BoundaryViolation], py_found: PythonFindingsByFile) -> int:
    print("env-flag boundary failed:", file=sys.stderr)
    for violation in rust_found:
        for detail in violation.details:
            print(
                f"  {violation.path}: hand-rolled environment-flag parsing: {detail}. "
                "Use `crate::env_flag` (`flag` / `is_off_value` / `foreign_flag`) "
                "or `EnvKey::*::flag()` (#3552)",
                file=sys.stderr,
            )
    for path, hits in sorted(py_found.items()):
        for hit in hits:
            print(
                f"  {path}:{hit.line}: hand-rolled Python env-flag parsing: "
                f"{hit.detail}. Use `clud._env.flag(EnvKey.*)` / `is_off_value` / "
                "`foreign_flag` (#3552)",
                file=sys.stderr,
            )
    return 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument(
        "--report-python",
        action="store_true",
        help="print every Python env-flag finding and exit 0",
    )
    args = parser.parse_args(argv)

    py_found = scan_python(REPO_ROOT)

    if args.report_python:
        for path, hits in sorted(py_found.items()):
            for hit in hits:
                print(f"{path}:{hit.line}: {hit.detail}")
        return 0

    rust_found = violations(REPO_ROOT)
    if rust_found or py_found:
        return _report_failures(rust_found, py_found)
    print("env-flag boundary: zero Rust violations; zero Python violations")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
