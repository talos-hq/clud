"""Ratchet raw environment access across Rust and Python (ENV-002, #3552).

No changed or newly added source file may increase its count of raw environment
access sites relative to the git merge base. New files must start at zero.
Only the reviewed typed adapters (`crates/clud-bin/src/env.rs`,
`crates/clud-bin/src/env_flag.rs`, `src/clud/_env.py`) are exempt.

## What is counted

* **Rust** (`*.rs`, after masking comments and string literals):
  `env::var(`, `env::var_os(`, `env::vars(`, `env::vars_os(`,
  `env::set_var(`, `env::remove_var(` (with or without a `std::` prefix), and
  the child-environment builders `.env(`, `.envs(`, `.env_remove(`,
  `.env_clear(`. Typed calls (`EnvKey::X.get_os()`, `EnvKey::X.flag()`,
  `ChildEnv`) are not counted.
* **Python** (`*.py`, AST): `os.environ`, `os.getenv`, `os.putenv`,
  `os.unsetenv`, the same names imported from `os`, and `env=` keyword
  arguments -- except an `env=` built by the typed adapter (`_env.child_env(...)`
  / `_env.snapshot()` or an unmodified local variable bound to one).

Usage:
    python -m ci.env_access_ratchet [--base-ref origin/main] [--base-sha SHA]
    python -m ci.env_access_ratchet --list   # per-file inventory, exit 0
"""

from __future__ import annotations

import argparse
import ast
import re
import sys
from collections.abc import Iterator
from dataclasses import dataclass
from enum import Enum
from pathlib import Path, PurePosixPath

from ci import process

REPO_ROOT = Path(__file__).resolve().parents[1]

ADAPTERS = frozenset(
    {
        "crates/clud-bin/src/env.rs",
        "crates/clud-bin/src/env_flag.rs",
        "src/clud/_env.py",
    }
)
# stringly-ok: directory names on disk, an open vocabulary
EXCLUDED_DIR_NAMES = frozenset(
    {
        "vendor",
        "_vendor",
        "target",
        ".venv",
        ".git",
        ".clud",
        ".extern-repos",
        "worktrees",
    }
)

RUST_PROCESS_ENV_RE = re.compile(
    r"\benv\s*::\s*(?:var|var_os|vars|vars_os|set_var|remove_var)\s*\("
)
RUST_CHILD_ENV_RE = re.compile(r"\.\s*(?:env|envs|env_remove|env_clear)\s*\(")
# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
PY_OS_ENV_NAMES = frozenset({"environ", "getenv", "putenv", "unsetenv"})

_RUST_MASK_TOKEN_RE = re.compile(r'b?r(#*)"|//|/\*|"')
_BLOCK_COMMENT_TOKEN_RE = re.compile(r"/\*|\*/")
_STRING_END_RE = re.compile(r'(?:\\.|[^"\\])*\\?(?:"|$)', re.DOTALL)
_STRING_MASK_INNER_RE = re.compile(r"\\.?|[^\n\\]+", re.DOTALL)

# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
ADAPTER_MODULE_ALIASES = frozenset({"_env", "clud_env"})
# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
ADAPTER_BUILDERS = frozenset({"child_env", "snapshot"})
# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
DICT_MUTATORS = frozenset({"update", "pop", "popitem", "setdefault", "clear"})
FUNCTION_NODES = (ast.FunctionDef, ast.AsyncFunctionDef, ast.Lambda)


def _blank_preserving_newlines(span: str) -> str:
    if "\n" not in span:
        return " " * len(span)
    return "\n".join(" " * len(part) for part in span.split("\n"))


def _mask_normal_string(span: str) -> str:
    if "\\\n" not in span:
        return _blank_preserving_newlines(span)
    return " " + _STRING_MASK_INNER_RE.sub(lambda match: " " * len(match.group(0)), span[1:])


def _scan_block_comment_end(source: str, start: int) -> int:
    depth = 1
    cursor = start + 2
    while depth > 0:
        nested = _BLOCK_COMMENT_TOKEN_RE.search(source, cursor)
        if nested is None:
            return len(source)
        depth += 1 if nested.group(0) == "/*" else -1
        cursor = nested.end()
    return cursor


def mask_comments_and_strings(source: str) -> str:
    """Replace Rust comments and string literals with whitespace (newlines kept)."""
    output: list[str] = []
    pos = 0
    length = len(source)
    while pos < length:
        match = _RUST_MASK_TOKEN_RE.search(source, pos)
        if match is None:
            output.append(source[pos:])
            break
        start = match.start()
        if start > pos:
            output.append(source[pos:start])
        token = match.group(0)
        if token == "//":
            nl = source.find("\n", start + 2)
            end = length if nl == -1 else nl
            output.append(" " * (end - start))
            pos = end
        elif token == "/*":
            end = _scan_block_comment_end(source, start)
            output.append(_blank_preserving_newlines(source[start:end]))
            pos = end
        elif token == '"':
            end_match = _STRING_END_RE.match(source, start + 1)
            end = length if end_match is None else end_match.end()
            output.append(_mask_normal_string(source[start:end]))
            pos = end
        else:
            hashes = match.group(1) or ""
            terminator = '"' + hashes
            found = source.find(terminator, match.end())
            end = length if found == -1 else found + len(terminator)
            output.append(_blank_preserving_newlines(source[start:end]))
            pos = end
    return "".join(output)


def rust_count(source: str) -> int:
    if source.find("env") == -1:
        return 0
    masked = mask_comments_and_strings(source)
    return len(RUST_PROCESS_ENV_RE.findall(masked)) + len(RUST_CHILD_ENV_RE.findall(masked))


@dataclass(frozen=True)
class ScopedKeyword:
    """An `env=` keyword and the innermost function (or module) holding it."""

    keyword: ast.keyword
    scope: ast.AST


def _is_adapter_build(node: ast.AST | None) -> bool:
    return (
        isinstance(node, ast.Call)
        and isinstance(node.func, ast.Attribute)
        and node.func.attr in ADAPTER_BUILDERS
        and isinstance(node.func.value, ast.Name)
        and node.func.value.id in ADAPTER_MODULE_ALIASES
    )


# stringly: edge
def _env_keywords(node: ast.AST, scope: ast.AST) -> Iterator[ScopedKeyword]:
    for child in ast.iter_child_nodes(node):
        if isinstance(child, ast.keyword) and child.arg == "env":
            yield ScopedKeyword(child, scope)
        inner = child if isinstance(child, FUNCTION_NODES) else scope
        yield from _env_keywords(child, inner)


def _names(target: ast.AST, name: str) -> bool:
    return any(isinstance(n, ast.Name) and n.id == name for n in ast.walk(target))


def _subscripts(target: ast.AST, name: str) -> bool:
    return any(
        isinstance(n, ast.Subscript) and isinstance(n.value, ast.Name) and n.value.id == name
        for n in ast.walk(target)
    )


def _is_parameter(name: str, scope: ast.AST) -> bool:
    if not isinstance(scope, FUNCTION_NODES):
        return False
    params = scope.args
    every = [*params.posonlyargs, *params.args, *params.kwonlyargs]
    every += [a for a in (params.vararg, params.kwarg) if a is not None]
    return any(arg.arg == name for arg in every)


def _mutates(node: ast.AST, name: str) -> bool:
    """`name` is changed in place, or rebound by a loop or `with` target."""
    if isinstance(node, ast.Delete):
        return any(_subscripts(target, name) for target in node.targets)
    if isinstance(node, (ast.AugAssign, ast.For, ast.AsyncFor)):
        return _names(node.target, name)
    if isinstance(node, (ast.With, ast.AsyncWith)):
        return any(
            item.optional_vars is not None and _names(item.optional_vars, name)
            for item in node.items
        )
    return (
        isinstance(node, ast.Call)
        and isinstance(node.func, ast.Attribute)
        and node.func.attr in DICT_MUTATORS
        and isinstance(node.func.value, ast.Name)
        and node.func.value.id == name
    )


@dataclass(frozen=True)
class Binding:
    """One assignment target and the value bound to it (None when bare)."""

    target: ast.AST
    value: ast.AST | None


def _bindings(node: ast.AST) -> Iterator[Binding]:
    if isinstance(node, ast.Assign):
        for target in node.targets:
            yield Binding(target, node.value)
    elif isinstance(node, (ast.AnnAssign, ast.NamedExpr)):
        yield Binding(node.target, node.value)


def _adapter_built_name(name: str, scope: ast.AST) -> bool:
    """True when every binding of `name` in `scope` is an adapter build and
    the mapping is never mutated in place there."""
    if _is_parameter(name, scope):
        return False
    bound = False
    for node in ast.walk(scope):
        if _mutates(node, name):
            return False
        for binding in _bindings(node):
            if _subscripts(binding.target, name):
                return False
            if not _names(binding.target, name):
                continue
            if not (isinstance(binding.target, ast.Name) and _is_adapter_build(binding.value)):
                return False
            bound = True
    return bound


def _typed_child_env(scoped: ScopedKeyword) -> bool:
    value = scoped.keyword.value
    if _is_adapter_build(value):
        return True
    return isinstance(value, ast.Name) and _adapter_built_name(value.id, scoped.scope)


_OS_MODULE = "os"


def _python_os_env_count(tree: ast.AST) -> int:
    imported: set[str] = set()
    os_attr_count = 0
    load_names: list[str] = []
    for node in ast.walk(tree):
        if isinstance(node, ast.ImportFrom) and node.module == _OS_MODULE:
            for alias in node.names:
                if alias.name in PY_OS_ENV_NAMES:
                    imported.add(alias.asname or alias.name)
        elif (
            isinstance(node, ast.Attribute)
            and node.attr in PY_OS_ENV_NAMES
            and isinstance(node.value, ast.Name)
            and node.value.id == _OS_MODULE
        ):
            os_attr_count += 1
        elif isinstance(node, ast.Name) and isinstance(node.ctx, ast.Load):
            load_names.append(node.id)
    if not imported:
        return os_attr_count
    return os_attr_count + sum(1 for name in load_names if name in imported)


def python_count(source: str) -> int:
    if source.find("env") == -1:
        return 0
    try:
        tree = ast.parse(source)
    except (SyntaxError, ValueError):
        return 0
    total = _python_os_env_count(tree)
    if source.find("env=") != -1 or source.find("env =") != -1:
        total += sum(1 for scoped in _env_keywords(tree, tree) if not _typed_child_env(scoped))
    return total


def count(path: str, source: str | None) -> int:
    if source is None or path in ADAPTERS:
        return 0
    suffix = PurePosixPath(path).suffix
    if suffix == ".rs":
        return rust_count(source)
    if suffix == ".py":
        return python_count(source)
    return 0


def is_scanned(path: str) -> bool:
    posix = PurePosixPath(path)
    if posix.suffix not in (".rs", ".py"):
        return False
    return not any(part in EXCLUDED_DIR_NAMES for part in posix.parts[:-1])


@dataclass(frozen=True)
class Growth:
    path: str
    base_path: str | None
    before: int
    after: int

    def describe(self) -> str:
        origin = "" if self.base_path in (None, self.path) else f" (from {self.base_path})"
        return (
            f"{self.path}{origin}: raw env access {self.before} -> {self.after}. "
            "Use EnvKey (`EnvKey::X.get_os()`, `.get::<T>()`, `.flag()`, `ChildEnv`) "
            "in Rust or `clud._env` in Python instead."
        )


@dataclass(frozen=True)
class ChangedFile:
    """A changed file: head path and the base path it came from (None if new)."""

    path: str
    base_path: str | None


@dataclass(frozen=True)
class Evaluation:
    """Growth found plus how many changed files were checked."""

    growth: list[Growth]
    checked: int


@dataclass(frozen=True)
class InventoryRow:
    """One file and its raw env-access site count."""

    path: str
    count: int


def resolve_base(base_ref: str, base_sha: str | None = None, root: Path = REPO_ROOT) -> str | None:
    if base_sha:
        res = process.run(
            ["git", "rev-parse", "--verify", f"{base_sha}^{{commit}}"],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=30,
        )
        return str(res.stdout or "").strip() if res.returncode == 0 else None
    res = process.run(
        ["git", "merge-base", base_ref, "HEAD"],
        cwd=root,
        capture_output=True,
        text=True,
        timeout=30,
    )
    sha = str(res.stdout or "").strip()
    return sha if res.returncode == 0 and sha else None


class GitChange(Enum):
    """The `git diff --name-status` letters the ratchet follows."""

    ADDED = "A"
    MODIFIED = "M"
    RENAMED = "R"
    COPIED = "C"
    OTHER = "other"


def parse_git_change(status: str) -> GitChange:
    """Classify a status such as `M` or `R100`; the score is ignored."""
    return next((change for change in GitChange if change.value == status[0]), GitChange.OTHER)


def _parse_name_status_z(output: str) -> list[ChangedFile]:
    tokens = output.split("\0")
    pairs: list[ChangedFile] = []
    idx = 0
    while idx < len(tokens):
        status = tokens[idx]
        idx += 1
        if not status:
            continue
        change = parse_git_change(status)
        if change in (GitChange.RENAMED, GitChange.COPIED):
            if idx + 1 >= len(tokens):
                break
            old_path, new_path = tokens[idx], tokens[idx + 1]
            idx += 2
            pairs.append(ChangedFile(new_path, old_path))
        else:
            if idx >= len(tokens):
                break
            path = tokens[idx]
            idx += 1
            if change is GitChange.ADDED:
                pairs.append(ChangedFile(path, None))
            elif change is GitChange.MODIFIED:
                pairs.append(ChangedFile(path, path))
    return pairs


def changed_files(base: str, root: Path = REPO_ROOT) -> list[ChangedFile]:
    """Every added/modified/renamed file relative to `base`, plus untracked files."""
    diff = process.run(
        ["git", "diff", "--name-status", "-z", "-M", "--diff-filter=AMR", base],
        cwd=root,
        capture_output=True,
        text=True,
        timeout=30,
    )
    pairs = _parse_name_status_z(str(diff.stdout or "")) if diff.returncode == 0 else []
    seen = {pair.path for pair in pairs}

    untracked = process.run(
        ["git", "ls-files", "--others", "--exclude-standard", "-z"],
        cwd=root,
        capture_output=True,
        text=True,
        timeout=30,
    )
    if untracked.returncode == 0:
        for path in str(untracked.stdout or "").split("\0"):
            if path and path not in seen:
                pairs.append(ChangedFile(path, None))
                seen.add(path)

    return sorted(
        (pair for pair in pairs if is_scanned(pair.path)),
        key=lambda pair: (pair.path, pair.base_path or ""),
    )


def read_worktree(path: str, root: Path = REPO_ROOT) -> str | None:
    try:
        return (root / path).read_bytes().decode("utf-8", errors="replace")
    except OSError:
        return None


def read_at_ref(ref: str, path: str, root: Path = REPO_ROOT) -> str | None:
    res = process.run(
        ["git", "show", f"{ref}:{path}"],
        cwd=root,
        capture_output=True,
        text=False,
        timeout=30,
    )
    if res.returncode != 0 or not isinstance(res.stdout, (bytes, bytearray)):
        return None
    return bytes(res.stdout).decode("utf-8", errors="replace")


def evaluate(
    base_ref: str = "origin/main",
    base_sha: str | None = None,
    root: Path = REPO_ROOT,
) -> Evaluation | None:
    base = resolve_base(base_ref, base_sha, root=root)
    if base is None:
        return None
    growth: list[Growth] = []
    files = changed_files(base, root=root)
    for changed in files:
        path, base_path = changed.path, changed.base_path
        after = count(path, read_worktree(path, root=root))
        before = 0 if base_path is None else count(base_path, read_at_ref(base, base_path, root))
        if after > before:
            growth.append(Growth(path, base_path, before, after))
    return Evaluation(growth, len(files))


def inventory(root: Path = REPO_ROOT) -> list[InventoryRow]:
    res = process.run(
        ["git", "ls-files", "-z"],
        cwd=root,
        capture_output=True,
        text=True,
        timeout=30,
    )
    if res.returncode != 0:
        return []
    rows: list[InventoryRow] = []
    for path in str(res.stdout or "").split("\0"):
        if not path or not is_scanned(path):
            continue
        found = count(path, read_worktree(path, root=root))
        if found:
            rows.append(InventoryRow(path, found))
    rows.sort(key=lambda row: (-row.count, row.path))
    return rows


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--base-ref", default="origin/main")
    parser.add_argument("--base-sha", default=None)
    parser.add_argument("--list", dest="list_all", action="store_true")
    args = parser.parse_args(argv)

    if args.list_all:
        rows = inventory(REPO_ROOT)
        total = sum(row.count for row in rows)
        print(f"env_access_ratchet: {total} raw sites in {len(rows)} files")
        for row in rows:
            print(f"  {row.count:5d} {row.path}")
        return 0

    result = evaluate(args.base_ref, args.base_sha, root=REPO_ROOT)
    if result is None:
        print(
            f"env_access_ratchet: no merge base with {args.base_ref} (shallow checkout?); skipping",
            file=sys.stderr,
        )
        return 0
    if not result.growth:
        print(f"env_access_ratchet: {result.checked} changed file(s) checked, no growth.")
        return 0
    print("env_access_ratchet: FAIL (ENV-002, #3552)", file=sys.stderr)
    for item in result.growth:
        print(f"  - {item.describe()}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
