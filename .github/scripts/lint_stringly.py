#!/usr/bin/env python
"""Lint: ban stringly-typed closed sets; enums internally, strings at edges (#3550).

Ported from forge-ci/soldr (soldr#5131, soldr#5419, soldr#5551) with a
shrink-only baseline (`ci/python-stringly-baseline.json`).

    python .github/scripts/lint_stringly.py                   # check; exit 1 on violations
    python .github/scripts/lint_stringly.py --update-baseline # lower/drop baseline entries
    python .github/scripts/lint_stringly.py --require-base    # fail when no merge base resolves
    python .github/scripts/lint_stringly.py --report          # print every finding, exit 0

Scope: tracked production ``*.py`` under ``src/clud/``, ``ci/``,
``crates/clud-bin/assets/tools/``, ``installer/``, ``models/``, and
``.github/scripts/`` (tests are out).

Rules (AST-only):
  STR001  ``==`` / ``!=`` / ``in`` / ``not in`` between a tag-like string literal
          (``^[a-z0-9_:-]+$``, not empty, not ``__main__``, not a ``-flag``) and
          a non-literal. Compare against an enum member instead.
  STR002  a ``str``-annotated field in a dataclass / NamedTuple / TypedDict whose
          name looks like a closed set (mode, kind, state, status, phase, tier,
          policy, reason, outcome, ...), or whose trailing comment lists two or
          more quoted alternatives.
  STR003  ``Enum.MEMBER.value`` / ``.name`` read on an enum class defined in the
          repo. Read ``.value`` only inside edge functions.
  STR004  ``Literal["a", "b", ...]`` with two or more string members.
  STR005  ``class X(StrEnum)`` (or ``(str, Enum)``), and a StrEnum member
          compared with a string literal.

Edges are exempt:
  * files listed in ``ci/python-stringly-allowlist.txt`` (``path  # reason``);
  * functions named ``main`` or ``parse_*``, or carrying ``# stringly: edge`` on
    their ``def`` line or the line above;
  * lines carrying ``# stringly-ok: <reason>`` (counted as ``OK`` in the baseline).
"""

# pyright: strict, reportMissingTypeStubs=none

from __future__ import annotations

import argparse
import ast
import json
import re
from collections import Counter
from dataclasses import dataclass
from pathlib import Path
from typing import cast

from running_process import PIPE, RunningProcess

ROOT = Path(__file__).resolve().parents[2]
BASELINE_REL = "ci/python-stringly-baseline.json"
ALLOWLIST_REL = "ci/python-stringly-allowlist.txt"
BASELINE = ROOT / BASELINE_REL
ALLOWLIST = ROOT / ALLOWLIST_REL
DEFAULT_BASE_REF = "origin/main"
SCOPE = (
    "src/clud/",
    "ci/",
    "crates/clud-bin/assets/tools/",
    "installer/",
    "models/",
    ".github/scripts/",
)
SKIP_PREFIXES = ("tests/",)
RULES = ("STR001", "STR002", "STR003", "STR004", "STR005", "OK")
# #3550: rules and shipped src/clud/ tree burned down to 0 and locked
# unconditionally against reintroduction (findings and baseline entries alike).
ZERO_TOLERANCE_RULES = frozenset({"STR002", "STR003", "STR004", "STR005"})
ZERO_TOLERANCE_PREFIXES = ("src/clud/",)

ENUM_VALUE_EXEMPT: frozenset[str] = frozenset()

TAG_RE = re.compile(r"^[a-z0-9_:-]+$")
TAG_EXCLUDED = frozenset({"__main__"})
FIELD_RE = re.compile(
    r"(^|_)(mode|kind|state|status|phase|tier|policy|reason|outcome|result"
    r"|verdict|trust|severity|class_name|runtime|action|role)$"
)
QUOTED_ALTERNATIVES_RE = re.compile(r"#.*?([\"'][^\"']+[\"'].*?){2,}")
EDGE_MARKER = "# stringly: edge"
OK_MARKER_RE = re.compile(r"#\s*stringly-ok:\s*(\S.*)$")
STRUCT_BASES = frozenset({"NamedTuple", "TypedDict"})
EDGE_FUNC_RE = re.compile(r"^(main|parse_.*)$")


class RuleCounts(dict[str, int]):
    """Rule -> hit count map for one file (PY-002)."""


class FileCounts(dict[str, RuleCounts]):
    """Relative file path -> rule counts map (PY-002)."""


class AllowlistMap(dict[str, str]):
    """Relative file path -> allowlist reason map (PY-002)."""


class FindingsByFile(dict[str, tuple["Finding", ...]]):
    """Relative file path -> findings tuple map (PY-002)."""


@dataclass(frozen=True)
class EnumNames:
    all_enums: frozenset[str]
    str_enums: frozenset[str]


@dataclass(frozen=True)
class CountsTable:
    files: FileCounts

    def get_count(self, path: str, rule: str) -> int:
        return self.files.get(path, RuleCounts()).get(rule, 0)

    def to_json_files(self) -> FileCounts:
        return FileCounts(
            {
                path: RuleCounts(sorted(rules.items()))
                for path, rules in sorted(self.files.items())
            }
        )


@dataclass(frozen=True)
class Allowlist:
    entries: AllowlistMap


@dataclass(frozen=True)
class ScanFindings:
    by_file: FindingsByFile


@dataclass(frozen=True, order=True)
class Finding:
    line: int
    rule: str


@dataclass(frozen=True)
class CheckResult:
    violations: tuple[str, ...]
    stale: tuple[str, ...]


@dataclass(frozen=True)
class BaseBaselineResult:
    resolved: bool
    baseline: CountsTable | None


@dataclass(frozen=True)
class GitOutput:
    returncode: int
    stdout: str


def _run_git(args: list[str], cwd: Path) -> GitOutput:
    proc = RunningProcess.run(
        ["git", *args],
        cwd=cwd,
        capture_output=True,
        stderr=PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=30,
    )
    return GitOutput(returncode=proc.returncode, stdout=str(proc.stdout or ""))


def is_tag(node: ast.expr) -> bool:
    return (
        isinstance(node, ast.Constant)
        and isinstance(node.value, str)
        and node.value not in TAG_EXCLUDED
        and bool(TAG_RE.match(node.value))
        and not node.value.startswith("-")
    )


def _tag_container(node: ast.expr) -> bool:
    return isinstance(node, (ast.Tuple, ast.List, ast.Set)) and any(
        is_tag(elt) for elt in node.elts
    )


def _is_const(node: ast.expr) -> bool:
    return isinstance(node, ast.Constant) or (
        isinstance(node, (ast.Tuple, ast.List, ast.Set))
        and all(_is_const(elt) for elt in node.elts)
    )


def _name(node: ast.expr) -> str | None:
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute):
        return node.attr
    return None


# stringly: edge
def enum_classes(tree: ast.AST) -> EnumNames:
    """Return all Enum-derived class names and StrEnum-like subset in one module."""
    enums: set[str] = set()
    strenums: set[str] = set()
    for node in ast.walk(tree):
        if not isinstance(node, ast.ClassDef):
            continue
        bases = {_name(base) for base in node.bases}
        if bases & {"Enum", "IntEnum", "Flag", "IntFlag", "StrEnum"}:
            enums.add(node.name)
        if "StrEnum" in bases or ("str" in bases and "Enum" in bases):
            enums.add(node.name)
            strenums.add(node.name)
    return EnumNames(all_enums=frozenset(enums), str_enums=frozenset(strenums))


# stringly: edge
def _is_struct(node: ast.ClassDef) -> bool:
    for dec in node.decorator_list:
        target = dec.func if isinstance(dec, ast.Call) else dec
        if _name(target) == "dataclass":
            return True
    return any(_name(base) in STRUCT_BASES for base in node.bases)


_STR_ANNOTATIONS = frozenset({"str", "str|None", "None|str"})


# stringly: edge
def _is_str_annotation(ann: ast.expr) -> bool:
    if isinstance(ann, ast.Name):
        return ann.id in _STR_ANNOTATIONS
    if isinstance(ann, ast.Constant):
        return (
            isinstance(ann.value, str)
            and ann.value.replace(" ", "") in _STR_ANNOTATIONS
        )
    if isinstance(ann, ast.BinOp) and isinstance(ann.op, ast.BitOr):
        names = {_name(ann.left), _name(ann.right)}
        return names <= {"str", None} and "str" in names
    if isinstance(ann, ast.Subscript) and _name(ann.value) == "Optional":
        return _is_str_annotation(ann.slice)
    return False


class _Scanner(ast.NodeVisitor):
    def __init__(
        self,
        lines: list[str],
        enums: frozenset[str],
        strenums: frozenset[str],
        known_enums: set[str],
    ) -> None:
        self.lines = lines
        self.strenums = strenums
        self.known_enums = (known_enums | set(enums)) - ENUM_VALUE_EXEMPT
        self.found: list[Finding] = []
        self._edge_depth = 0

    def _add(self, node: ast.AST, rule: str) -> None:
        line = int(getattr(node, "lineno", 0))
        text = self.lines[line - 1] if 0 < line <= len(self.lines) else ""
        if OK_MARKER_RE.search(text):
            self.found.append(Finding(line, "OK"))
        else:
            self.found.append(Finding(line, rule))

    def _def_is_edge(self, node: ast.FunctionDef | ast.AsyncFunctionDef) -> bool:
        if EDGE_FUNC_RE.match(node.name):
            return True
        start = min([node.lineno] + [dec.lineno for dec in node.decorator_list])
        window = self.lines[max(0, start - 2) : node.lineno]
        return any(EDGE_MARKER in line for line in window)

    def _function(self, node: ast.FunctionDef | ast.AsyncFunctionDef) -> None:
        edge = self._def_is_edge(node)
        self._edge_depth += int(edge)
        self.generic_visit(node)
        self._edge_depth -= int(edge)

    visit_FunctionDef = _function
    visit_AsyncFunctionDef = _function

    def visit_ClassDef(self, node: ast.ClassDef) -> None:
        bases = {_name(base) for base in node.bases}
        if bases & {"StrEnum"} or bases >= {"str", "Enum"}:
            self._add(node, "STR005")
        if _is_struct(node):
            for stmt in node.body:
                self._struct_field(stmt)
        self.generic_visit(node)

    def _struct_field(self, stmt: ast.stmt) -> None:
        if not (isinstance(stmt, ast.AnnAssign) and isinstance(stmt.target, ast.Name)):
            return
        if not _is_str_annotation(stmt.annotation):
            return
        text = self.lines[stmt.lineno - 1] if stmt.lineno <= len(self.lines) else ""
        if FIELD_RE.search(stmt.target.id) or QUOTED_ALTERNATIVES_RE.search(text):
            self._add(stmt, "STR002")

    def visit_Compare(self, node: ast.Compare) -> None:
        if self._edge_depth == 0:
            self._compare(node)
        self.generic_visit(node)

    def _compare(self, node: ast.Compare) -> None:
        left = node.left
        for op, right in zip(node.ops, node.comparators, strict=True):
            pair = (left, right)
            left = right
            if isinstance(op, (ast.Eq, ast.NotEq)):
                lit, other = (
                    (pair[0], pair[1]) if is_tag(pair[0]) else (pair[1], pair[0])
                )
                if not is_tag(lit) or _is_const(other):
                    continue
                if self._strenum_member(other):
                    self._add(node, "STR005")
                else:
                    self._add(node, "STR001")
            elif isinstance(op, (ast.In, ast.NotIn)):
                if (is_tag(pair[0]) and not _is_const(pair[1])) or (
                    _tag_container(pair[1]) and not _is_const(pair[0])
                ):
                    self._add(node, "STR001")

    def _strenum_member(self, node: ast.expr) -> bool:
        return (
            isinstance(node, ast.Attribute)
            and isinstance(node.value, ast.Name)
            and node.value.id in self.strenums
        )

    def visit_Attribute(self, node: ast.Attribute) -> None:
        if (
            self._edge_depth == 0
            and node.attr in ("value", "name")  # stringly-ok: enum attr name
            and isinstance(node.value, ast.Attribute)
            and isinstance(node.value.value, ast.Name)
            and node.value.value.id in self.known_enums
            and isinstance(node.ctx, ast.Load)
        ):
            self._add(node, "STR003")
        self.generic_visit(node)

    def visit_Subscript(self, node: ast.Subscript) -> None:
        if _name(node.value) == "Literal":
            elts = (
                list(node.slice.elts)
                if isinstance(node.slice, ast.Tuple)
                else [node.slice]
            )
            if (
                sum(
                    isinstance(elt, ast.Constant) and isinstance(elt.value, str)
                    for elt in elts
                )
                >= 2
            ):
                self._add(node, "STR004")
        self.generic_visit(node)


def scan_text(text: str, known_enums: set[str] | None = None) -> list[Finding]:
    """Return sorted findings for one module's source."""
    try:
        tree = ast.parse(text)
    except SyntaxError:
        return []
    enum_names = enum_classes(tree)
    scanner = _Scanner(
        text.splitlines(),
        enum_names.all_enums,
        enum_names.str_enums,
        known_enums or set(),
    )
    scanner.visit(tree)
    return sorted(scanner.found)


def is_in_scope(rel_path: str) -> bool:
    if (
        not rel_path.endswith(".py")
        or rel_path.startswith(SKIP_PREFIXES)
        or not rel_path.startswith(SCOPE)
    ):
        return False
    name = Path(rel_path).name
    return not (name.startswith("test_") or name.endswith("_test.py"))


def tracked_python(root: Path = ROOT) -> list[str]:
    git_out = _run_git(
        ["ls-files", "--cached", "--others", "--exclude-standard", "-z"], root
    )
    if git_out.returncode != 0:
        return []
    entries = [p for p in git_out.stdout.split("\0") if p]
    files: list[str] = []
    for path in sorted(set(entries)):
        if not is_in_scope(path):
            continue
        full = root / path
        if full.is_symlink() or not full.is_file():
            continue
        files.append(path)
    return files


def load_allowlist(text: str | None) -> Allowlist:
    allowed = AllowlistMap()
    for raw in (text or "").splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        path, _, reason = line.partition("#")
        allowed[path.strip()] = reason.strip()
    return Allowlist(entries=allowed)


def scan(root: Path = ROOT, allowlist: Allowlist | None = None) -> ScanFindings:
    allowed = allowlist.entries if allowlist is not None else AllowlistMap()
    sources: dict[str, str] = {}
    for path in tracked_python(root):
        try:
            sources[path] = (root / path).read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
    known: set[str] = set()
    for text in sources.values():
        try:
            known |= enum_classes(ast.parse(text)).all_enums
        except SyntaxError:
            continue
    result = FindingsByFile()
    for path, text in sources.items():
        if path in allowed:
            continue
        hits = scan_text(text, known)
        if hits:
            result[path] = tuple(hits)
    return ScanFindings(by_file=result)


def to_counts(found: ScanFindings) -> CountsTable:
    counts = FileCounts()
    for path, hits in sorted(found.by_file.items()):
        per_rule = Counter(item.rule for item in hits)
        counts[path] = RuleCounts(
            {rule: per_rule[rule] for rule in RULES if per_rule[rule]}
        )
    return CountsTable(files=counts)


def load_baseline(text: str | None) -> CountsTable:
    if not text:
        return CountsTable(files=FileCounts())
    raw: object = json.loads(text)
    if not isinstance(raw, dict):
        return CountsTable(files=FileCounts())
    raw_map = cast(dict[object, object], raw)
    files_obj = raw_map.get("files")
    if not isinstance(files_obj, dict):
        return CountsTable(files=FileCounts())
    files_map = cast(dict[object, object], files_obj)
    counts = FileCounts()
    for path, rules_obj in files_map.items():
        if isinstance(path, str) and isinstance(rules_obj, dict):
            rules_map = cast(dict[object, object], rules_obj)
            counts[path] = RuleCounts(
                {
                    rule: num
                    for rule, num in rules_map.items()
                    if isinstance(rule, str) and isinstance(num, int)
                }
            )
    return CountsTable(files=counts)


def is_zero_tolerance(path: str, rule: str) -> bool:
    """True when ``(path, rule)`` may never be baselined or tolerated."""
    return rule in ZERO_TOLERANCE_RULES or path.startswith(ZERO_TOLERANCE_PREFIXES)


def check(current: CountsTable, baseline: CountsTable) -> CheckResult:
    bad: list[str] = []
    stale: list[str] = []
    for path, rules in sorted(current.files.items()):
        for rule, n in sorted(rules.items()):
            if is_zero_tolerance(path, rule):
                bad.append(
                    f"{path}: {rule} has {n} hit(s) (zero-tolerance; cannot be baselined)"
                )
                continue
            allowed = baseline.get_count(path, rule)
            if n > allowed:
                bad.append(f"{path}: {rule} has {n} hit(s) (baseline {allowed})")
    for path, rules in sorted(baseline.files.items()):
        for rule, allowed in sorted(rules.items()):
            if is_zero_tolerance(path, rule):
                bad.append(
                    f"{path}: forbidden baseline entry {rule} ({allowed}) "
                    "(zero-tolerance rule/prefix)"
                )
                continue
            n = current.get_count(path, rule)
            if n < allowed:
                stale.append(f"{path}: {rule} {allowed} -> {n}")
    return CheckResult(violations=tuple(bad), stale=tuple(stale))


def ratchet_against_base(current: CountsTable, base: CountsTable) -> list[str]:
    bad: list[str] = []
    for path, rules in sorted(current.files.items()):
        for rule, n in sorted(rules.items()):
            old = base.files.get(path, RuleCounts()).get(rule)
            if old is None:
                bad.append(f"{path}: new baseline entry {rule} ({n})")
            elif n > old:
                bad.append(f"{path}: baseline raised {rule} {old} -> {n}")
    return bad


def stale_allowlist(allowlist: Allowlist, root: Path = ROOT) -> list[str]:
    return [
        f"{path}: allowlisted path no longer exists"
        for path in sorted(allowlist.entries)
        if not (root / path).is_file()
    ]


def updated_baseline(current: CountsTable, old: CountsTable | None) -> CountsTable:
    """Lower or drop existing entries; seed from current tree when none exists."""
    if old is None:
        return CountsTable(
            files=FileCounts(
                {
                    path: RuleCounts(
                        {
                            rule: num
                            for rule, num in sorted(rules.items())
                            if not is_zero_tolerance(path, rule)
                        }
                    )
                    for path, rules in sorted(current.files.items())
                    if any(not is_zero_tolerance(path, rule) for rule in rules)
                }
            )
        )
    new = FileCounts()
    for path, rules in sorted(old.files.items()):
        kept = RuleCounts(
            {
                rule: min(allowed, current.get_count(path, rule))
                for rule, allowed in sorted(rules.items())
                if not is_zero_tolerance(path, rule)
            }
        )
        kept = RuleCounts({rule: num for rule, num in kept.items() if num})
        if kept:
            new[path] = kept
    return CountsTable(files=new)


def base_baseline(
    root: Path = ROOT, base_ref: str = DEFAULT_BASE_REF
) -> BaseBaselineResult:
    merge_out = _run_git(["merge-base", "HEAD", base_ref], root)
    base_sha = merge_out.stdout.strip()
    if merge_out.returncode != 0 or not base_sha:
        return BaseBaselineResult(resolved=False, baseline=None)
    show_out = _run_git(["show", f"{base_sha}:{BASELINE_REL}"], root)
    return BaseBaselineResult(
        resolved=True,
        baseline=load_baseline(show_out.stdout) if show_out.returncode == 0 else None,
    )


def _write_baseline(counts: CountsTable) -> None:
    payload = {
        "_comment": (
            "Python stringly-typed closed-set ratchet (#3550, ported from "
            "forge-ci/soldr#5131). Counts may only go down; new files start at 0. "
            "Regenerate with `python .github/scripts/lint_stringly.py --update-baseline`."
        ),
        "files": counts.to_json_files(),
    }
    BASELINE.write_text(
        json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )


def _evaluate_cli(
    current: CountsTable,
    baseline: CountsTable,
    allowlist: Allowlist,
    *,
    base_ref: str,
    require_base: bool,
) -> int:
    result = check(current, baseline)
    bad = list(result.violations) + stale_allowlist(allowlist)
    base_res = base_baseline(ROOT, base_ref)
    if base_res.resolved and base_res.baseline is not None:
        bad += ratchet_against_base(baseline, base_res.baseline)
    elif not base_res.resolved:
        msg = (
            f"no merge base with {base_ref}; cannot check that the baseline "
            "did not grow"
        )
        if require_base:
            bad.append(msg)
        else:
            print(f"lint-stringly: warning: {msg}")
    for line in bad:
        print(f"  {line}")
    for line in result.stale:
        print(f"  stale baseline: {line}")
    if result.stale:
        print(
            "lint-stringly: baseline can drop "
            "(run python .github/scripts/lint_stringly.py --update-baseline)"
        )
    if bad or result.stale:
        print(
            "lint-stringly: a stringly-typed hit grew or is new; use an enum parsed "
            "at the edge (#3550; python .github/scripts/lint_stringly.py --report lists lines)"
        )
        return 1
    print(
        f"lint-stringly: ok ({sum(sum(r.values()) for r in current.files.values())} baselined)"
    )
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--report", action="store_true")
    parser.add_argument("--update-baseline", action="store_true")
    parser.add_argument("--require-base", action="store_true")
    parser.add_argument("--base-ref", default=DEFAULT_BASE_REF)
    args = parser.parse_args(argv)

    allowlist = load_allowlist(
        ALLOWLIST.read_text(encoding="utf-8") if ALLOWLIST.exists() else None
    )
    found = scan(ROOT, allowlist)
    if args.report:
        for path, hits in found.by_file.items():
            for hit in hits:
                print(f"{path}:{hit.line} {hit.rule}")
        return 0
    current = to_counts(found)
    existing = BASELINE.read_text(encoding="utf-8") if BASELINE.exists() else None
    old = load_baseline(existing) if existing is not None else None
    if args.update_baseline:
        new = updated_baseline(current, old)
        _write_baseline(new)
        total = sum(sum(rules.values()) for rules in new.files.values())
        print(f"lint-stringly: baseline {len(new.files)} file(s), {total} hit(s)")
        return 0
    return _evaluate_cli(
        current,
        old or CountsTable(files=FileCounts()),
        allowlist,
        base_ref=args.base_ref,
        require_base=args.require_base,
    )


if __name__ == "__main__":
    raise SystemExit(main())
