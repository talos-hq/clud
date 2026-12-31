"""AST guard: enforce explicit timeouts on production Python process calls (#3554).

Closes the upstream ``PY-004`` gap (which only scans stdlib ``subprocess.run``,
already banned by ``ci/banned_imports.py``) by scanning production Python files
for:

1. ``RunningProcess.run(...)`` and ``ci.process.{run,check_output}(...)`` calls
   that omit an explicit ``timeout=`` keyword argument (unless marked on the
   call line with ``# timeout-ok: <reason>``).
2. Unbounded ``await <proc>.communicate()`` calls outside
   ``asyncio.wait_for(..., timeout=...)``.
3. Silent stderr discarding (``_discard(stderr)``) in ``src/clud/serve_mcp.py``.

Run via ``bash lint`` (see ``ci/lint.py``).
"""

from __future__ import annotations

import ast
import os
import re
import sys
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# stringly-ok: directory names on disk, an open vocabulary
EXCLUDED_PARTS = frozenset(
    {
        ".git",
        ".venv",
        ".clud",
        ".extern-repos",
        "target",
        "__pycache__",
        "worktrees",
        "tests",
        "vendor",
        "dylints",
    }
)

TIMEOUT_OK_RE = re.compile(r"#\s*timeout-ok:\s*(\S.*)$")

PROCESS_CALLEES = frozenset(
    {
        "RunningProcess.run",
        "process.run",
        "process.check_output",
        "ci.process.run",
        "ci.process.check_output",
    }
)


@dataclass(frozen=True)
class TimeoutViolation:
    path: str
    line: int
    rule: str
    detail: str


def _callee_name(node: ast.expr) -> str:
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute):
        parent = _callee_name(node.value)
        return f"{parent}.{node.attr}" if parent else node.attr
    return ""


def _has_timeout_ok(lines: list[str], start: int, end: int) -> bool:
    for lineno in range(start, end + 1):
        if 1 <= lineno <= len(lines) and TIMEOUT_OK_RE.search(lines[lineno - 1]):
            return True
    return False


# stringly: edge
def _imported_ci_process_names(tree: ast.AST) -> set[str]:
    names: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.ImportFrom) and node.module == "ci.process":
            for alias in node.names:
                if alias.name in ("run", "check_output"):
                    names.add(alias.asname or alias.name)
    return names


def _is_forwarding_wrapper(rel_path: str, call: ast.Call) -> bool:
    """Wrapper helpers that forward explicit ``timeout`` via ``**kwargs``."""
    if rel_path == "ci/process.py":
        return True
    return any(kw.arg is None for kw in call.keywords)


# stringly: edge
def _check_run_calls(rel_path: str, tree: ast.AST, lines: list[str]) -> list[TimeoutViolation]:
    imported = _imported_ci_process_names(tree)
    violations: list[TimeoutViolation] = []
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        name = _callee_name(node.func)
        if name not in PROCESS_CALLEES and name not in imported:
            continue
        if _is_forwarding_wrapper(rel_path, node):
            continue
        has_timeout = any(kw.arg == "timeout" for kw in node.keywords)
        if has_timeout:
            continue
        end = getattr(node, "end_lineno", node.lineno) or node.lineno
        if _has_timeout_ok(lines, node.lineno, end):
            continue
        violations.append(
            TimeoutViolation(
                path=rel_path,
                line=node.lineno,
                rule="missing-timeout",
                detail=f"{name}(...) omits explicit timeout=",
            )
        )
    return violations


_WAIT_FOR_NAMES = frozenset({"asyncio.wait_for", "wait_for"})
_TIMEOUT_KEYWORD = "timeout"


def _is_wait_for_call(node: ast.AST) -> bool:
    if not isinstance(node, ast.Call):
        return False
    name = _callee_name(node.func)
    if name not in _WAIT_FOR_NAMES:
        return False
    return any(kw.arg == _TIMEOUT_KEYWORD for kw in node.keywords) or len(node.args) >= 2


# stringly: edge
def _check_asyncio_communicate(
    rel_path: str, tree: ast.AST, lines: list[str]
) -> list[TimeoutViolation]:
    bounded_nodes: set[int] = set()
    for node in ast.walk(tree):
        if _is_wait_for_call(node) and isinstance(node, ast.Call) and node.args:
            for inner in ast.walk(node.args[0]):
                bounded_nodes.add(id(inner))

    violations: list[TimeoutViolation] = []
    for node in ast.walk(tree):
        if not isinstance(node, ast.Await):
            continue
        val = node.value
        if (
            isinstance(val, ast.Call)
            and isinstance(val.func, ast.Attribute)
            and val.func.attr == "communicate"
            and id(val) not in bounded_nodes
        ):
            end = getattr(node, "end_lineno", node.lineno) or node.lineno
            if not _has_timeout_ok(lines, node.lineno, end):
                violations.append(
                    TimeoutViolation(
                        path=rel_path,
                        line=node.lineno,
                        rule="unbounded-communicate",
                        detail=(
                            "await proc.communicate() must be wrapped in "
                            "asyncio.wait_for(..., timeout=...)"
                        ),
                    )
                )
    return violations


# stringly: edge
def _check_serve_mcp_stderr_discard(
    rel_path: str, tree: ast.AST, lines: list[str]
) -> list[TimeoutViolation]:
    if rel_path != "src/clud/serve_mcp.py":
        return []
    violations: list[TimeoutViolation] = []
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        if isinstance(node.func, ast.Attribute) and node.func.attr == "_discard":
            if node.args and isinstance(node.args[0], ast.Name) and node.args[0].id == "stderr":
                end = getattr(node, "end_lineno", node.lineno) or node.lineno
                if not _has_timeout_ok(lines, node.lineno, end):
                    violations.append(
                        TimeoutViolation(
                            path=rel_path,
                            line=node.lineno,
                            rule="discarded-stderr",
                            detail=(
                                "serve_mcp.py discards gateway stderr instead of "
                                "retaining a bounded tail"
                            ),
                        )
                    )
    return violations


def scan_source(rel_path: str, source: str) -> list[TimeoutViolation]:
    """Scan one Python source file for timeout and stderr-discard violations."""
    try:
        tree = ast.parse(source, filename=rel_path)
    except SyntaxError:
        return []
    lines = source.splitlines()
    violations = _check_run_calls(rel_path, tree, lines)
    violations.extend(_check_asyncio_communicate(rel_path, tree, lines))
    violations.extend(_check_serve_mcp_stderr_discard(rel_path, tree, lines))
    violations.sort(key=lambda item: (item.line, item.rule))
    return violations


def iter_production_python_files(root: Path = ROOT) -> list[Path]:
    paths: list[Path] = []
    for dirpath, dirs, files in os.walk(root):
        dirs[:] = sorted(d for d in dirs if d not in EXCLUDED_PARTS)
        for name in sorted(files):
            if (
                name.endswith(".py")
                and not name.startswith("test_")
                and not name.endswith("_test.py")
            ):
                paths.append(Path(dirpath, name))
    return paths


def main() -> int:
    violations: list[TimeoutViolation] = []
    for path in iter_production_python_files():
        rel = path.relative_to(ROOT).as_posix()
        try:
            source = path.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        violations.extend(scan_source(rel, source))

    if not violations:
        print("python_process_timeouts: OK (all production process calls bounded).")
        return 0

    for item in violations:
        print(f"{item.path}:{item.line}: [{item.rule}] {item.detail}", file=sys.stderr)
    print(
        f"\npython_process_timeouts: FAIL — {len(violations)} unbounded process site(s). "
        "Pass an explicit timeout= (or `# timeout-ok: <reason>`).",
        file=sys.stderr,
    )
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
