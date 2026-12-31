#!/usr/bin/env python
"""Lint: ban stringly-typed closed sets; enums internally, strings at edges (#3550).

Ported from forge-ci/soldr (soldr#5131, soldr#5419, soldr#5551). There is no
baseline: every finding fails.

    python .github/scripts/lint_stringly.py          # check; exit 1 on violations
    python .github/scripts/lint_stringly.py --report # also list OK lines, exit 0

Scope: tracked production ``*.py`` under ``src/clud/``, ``ci/``,
``crates/clud-bin/assets/``, ``installer/``, ``models/``, ``bench/``,
``.codex/hooks/`` and ``.github/scripts/`` (tests are out).

Rules (AST-only):
  STR001  ``==`` / ``!=`` / ``in`` / ``not in`` between a tag-like string literal
          (``^[A-Za-z0-9_:-]+$``, not empty, not ``__main__``, not a ``-flag``) and
          a non-literal, or a ``case "tag":`` pattern. Compare against an enum
          member instead.
  STR002  a ``str``-annotated field in a dataclass / NamedTuple whose
          name looks like a closed set (mode, kind, state, status, phase, tier,
          policy, reason, outcome, ...), or whose trailing comment lists two or
          more quoted alternatives. The same names on ``str`` function
          parameters count too. A ``TypedDict`` describes wire text, so its
          fields stay ``str``. ``NewType("...Kind", str)`` is the same string.
          So is any parameter or field typed ``SomeEnum | str``.
  STR003  ``Enum.MEMBER.value`` / ``.name`` read on an enum class defined in the
          repo. Read ``.value`` only inside edge functions.
  STR004  ``Literal["a", "b", ...]`` with two or more string members.
  STR005  ``class X(StrEnum)`` (or ``(str, Enum)``), and a StrEnum member
          compared with a string literal.
  STR006  the same comparison with the string moved into a named constant: ``==``
          against one of several module constants sharing a prefix (``CAT_A``,
          ``CAT_B``), or ``in`` a constant collection of two or more tags. That is
          an enum spelled as constants. Open vocabularies (syntax-tree names, file
          names, header names) say so with ``# stringly-ok: <reason>`` on the
          constant's definition.
  DICT001 ``class X(dict[str, object])`` (or ``Any`` / ``JsonValue`` / a union /
          a nested dict value): a named subclass of an untyped bag is still an
          untyped bag. Use a frozen dataclass or a concrete ``TypedDict``.
  DICT002 a class whose ``get`` / ``__getitem__`` takes a ``str`` key: a wrapper
          that reads like a dict hides missing and mistyped keys like one.
  EDGE001 an edge marker (``stringly``, ``pyrighter`` or ``typing``) on a function that returns ``bool``, ``int``,
          ``None`` or nothing declared. An edge turns text into a type (or a type
          into text); a predicate over strings is core logic.

  EDGE002 a keyed read (``.text("k")``, ``.integer("k")``, ``.child("k")``,
          ``.rows("k")``) on a JSON reader outside an edge. The readers narrow a
          document while parsing it; core code takes the parsed record.
  BASE001 a dict/string policy finding recorded in ``.pyrighter/baseline.json``.
          pyrighter enforces the type-aware half of this policy; its baseline may
          hold other rules' debt but never these.

Edges are exempt:
  * functions named ``main``, ``parse_*`` or ``_parse_*``, or carrying ``# stringly: edge`` on
    their ``def`` line or the line above;
  * lines carrying ``# stringly-ok: <reason>``.
"""

# pyright: strict, reportMissingTypeStubs=none

from __future__ import annotations

import argparse
import ast
import re
from collections import Counter
from dataclasses import dataclass
from pathlib import Path

from running_process import PIPE, RunningProcess

ROOT = Path(__file__).resolve().parents[2]
PYRIGHTER_BASELINE = ROOT / ".pyrighter" / "baseline.json"
PYRIGHTER_POLICY_RULES = (
    "reportDataclassErasure",
    "reportDictRecord",
    "reportEdgeBagReturn",
    "reportEnumValueLeakage",
    "reportStrEnum",
    "reportStringLiteralUnion",
    "reportStringlyTyped",
    "reportStringlyTypedField",
    "reportTupleRecord",
    "reportUntypedDeserializer",
    "reportUntypedDictAccess",
    "reportUntypedObjectSignature",
)
SCOPE = (
    "src/clud/",
    "ci/",
    "crates/clud-bin/assets/",
    "installer/",
    "models/",
    "bench/",
    ".codex/hooks/",
    ".github/scripts/",
)
SKIP_PREFIXES = ("tests/",)
# Shipped tools whose names only look like test modules.
TEST_NAMED_PRODUCTION = frozenset(
    {"crates/clud-bin/assets/tools/diagnostics/test_report.py"}
)
ENUM_VALUE_EXEMPT: frozenset[str] = frozenset()

TAG_RE = re.compile(r"^[A-Za-z0-9_:-]+$")
TAG_EXCLUDED = frozenset({"__main__"})
FIELD_RE = re.compile(
    r"(^|_)(mode|kind|state|status|phase|tier|policy|reason|outcome|result"
    r"|verdict|trust|severity|class_name|runtime|action|role|backend|decision"
    r"|conclusion|category|method|effort)$"
)
QUOTED_ALTERNATIVES_RE = re.compile(r"#.*?([\"'][^\"']+[\"'].*?){2,}")
_OK = "OK"
STRINGLY_EDGE_RE = re.compile(r"#\s*stringly:\s*edge\b")
ANY_EDGE_RE = re.compile(r"#\s*(?:stringly|pyrighter|typing):\s*edge\b")
OK_MARKER_RE = re.compile(r"#\s*stringly-ok:\s*(\S.*)$")
NEWTYPE_RE = re.compile(
    r"(Kind|Mode|Status|State|Role|Tag|Reason|Verdict|Backend|Conclusion)(Text)?$"
)
_NEW_TYPE = "NewType"
_NAMED_TUPLE = "NamedTuple"
EDGE_FUNC_RE = re.compile(r"^(main|_?parse_.*)$")  # pyrighter's edge pattern


class FindingsByFile(dict[str, tuple["Finding", ...]]):
    """Relative file path -> findings tuple map (PY-002)."""


@dataclass(frozen=True)
class EnumNames:
    all_enums: frozenset[str]
    str_enums: frozenset[str]


@dataclass(frozen=True)
class ScanFindings:
    by_file: FindingsByFile


@dataclass(frozen=True, order=True)
class Finding:
    line: int
    rule: str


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


_DATACLASS = "dataclass"
_LITERAL = "Literal"
_OPTIONAL = "Optional"
_STR = "str"
_UNION = "Union"
# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
_ENUM_ATTRS = frozenset({"value", "name"})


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


def _is_struct(node: ast.ClassDef) -> bool:
    for dec in node.decorator_list:
        target = dec.func if isinstance(dec, ast.Call) else dec
        if _name(target) == _DATACLASS:
            return True
    return any(_name(base) == _NAMED_TUPLE for base in node.bases)


# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
_STR_ANNOTATIONS = frozenset({"str", "str|None", "None|str"})


# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
_UNION_GENERICS = frozenset({"Union", "Optional"})


def _union_names(ann: ast.expr) -> set[str | None]:
    if isinstance(ann, ast.BinOp) and isinstance(ann.op, ast.BitOr):
        return _union_names(ann.left) | _union_names(ann.right)
    if isinstance(ann, ast.Subscript) and _name(ann.value) in _UNION_GENERICS:
        parts = ann.slice.elts if isinstance(ann.slice, ast.Tuple) else [ann.slice]
        return {name for part in parts for name in _union_names(part)}
    if isinstance(ann, ast.Constant) and isinstance(ann.value, str):
        return _union_names(ast.parse(ann.value.strip(), mode="eval").body)
    return {_name(ann)}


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
        return _STR in names and names <= {_STR, None}
    if isinstance(ann, ast.Subscript) and _name(ann.value) == _OPTIONAL:
        return _is_str_annotation(ann.slice)
    return False


# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
_DICT_BASES = frozenset(
    {"dict", "Dict", "UserDict", "OrderedDict", "defaultdict", "Mapping"}
    | {"MutableMapping"}
)
# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
_KEYED_GETTERS = frozenset({"get", "__getitem__"})
# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
_READER_METHODS = frozenset({"text", "integer", "child", "rows"})
# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
_PREDICATE_RETURNS = frozenset({"bool", "int"})
# stringly-ok: Python identifiers in the syntax tree, an open vocabulary
_UNTYPED_VALUES = frozenset({"object", "Any", "JsonValue", "YamlValue", "TomlValue"})


def _is_bag_base(base: ast.expr) -> bool:
    """True for a dict base class whose values carry no single concrete type."""
    if not isinstance(base, ast.Subscript):
        return _name(base) in _DICT_BASES
    if _name(base.value) not in _DICT_BASES:
        return False
    if not (isinstance(base.slice, ast.Tuple) and len(base.slice.elts) == 2):
        return True
    value = base.slice.elts[1]
    return (
        isinstance(value, ast.BinOp)
        or _name(value) == _UNION
        or any(
            isinstance(node, (ast.Name, ast.Attribute))
            and _name(node) in _UNTYPED_VALUES | _DICT_BASES
            for node in ast.walk(value)
        )
    )


def _is_keyed_getter(node: ast.FunctionDef) -> bool:
    if node.name not in _KEYED_GETTERS or len(node.args.args) < 2:
        return False
    key = node.args.args[1].annotation
    return key is not None and _is_str_annotation(key)


@dataclass(frozen=True)
class StringConstants:
    """Module constants that spell out a closed set of string tags."""

    families: frozenset[str]
    collections: frozenset[str]


NO_CONSTANTS = StringConstants(frozenset(), frozenset())


def _collection_tags(node: ast.expr) -> int:
    """How many tags a set, tuple or list literal (or ``frozenset(...)``) holds."""
    if isinstance(node, ast.Call) and len(node.args) == 1:
        return _collection_tags(node.args[0])
    if isinstance(node, (ast.Set, ast.Tuple, ast.List)):
        return sum(is_tag(elt) for elt in node.elts)
    return 0


def string_constants(tree: ast.Module, lines: list[str]) -> StringConstants:
    singles: list[str] = []
    collections: set[str] = set()
    for stmt in tree.body:
        if isinstance(stmt, ast.Assign) and len(stmt.targets) == 1:
            target, value = stmt.targets[0], stmt.value
        elif isinstance(stmt, ast.AnnAssign) and stmt.value is not None:
            target, value = stmt.target, stmt.value
        else:
            continue
        above = lines[max(0, stmt.lineno - 2) : stmt.end_lineno]
        if not isinstance(target, ast.Name) or any(map(OK_MARKER_RE.search, above)):
            continue
        if is_tag(value):
            singles.append(target.id)
        elif _collection_tags(value) >= 2:
            collections.add(target.id)
    prefixes = Counter(name.lstrip("_").split("_")[0] for name in singles)
    families = frozenset(
        name for name in singles if prefixes[name.lstrip("_").split("_")[0]] >= 2
    )
    return StringConstants(families, frozenset(collections))


def _returns_no_type(node: ast.FunctionDef | ast.AsyncFunctionDef) -> bool:
    returns = node.returns
    if returns is None or (
        isinstance(returns, ast.Constant) and returns.value is None
    ):
        return True
    return isinstance(returns, ast.Name) and returns.id in _PREDICATE_RETURNS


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
        self.constants = NO_CONSTANTS
        self._edge_depth = 0

    def _add(self, node: ast.AST, rule: str) -> None:
        line = int(getattr(node, "lineno", 0))
        text = self.lines[line - 1] if 0 < line <= len(self.lines) else ""
        if OK_MARKER_RE.search(text):
            self.found.append(Finding(line, _OK))
        else:
            self.found.append(Finding(line, rule))

    def _def_is_edge(self, node: ast.FunctionDef | ast.AsyncFunctionDef) -> bool:
        return bool(EDGE_FUNC_RE.match(node.name)) or self._has_marker(
            node, STRINGLY_EDGE_RE
        )

    def _is_marked(self, node: ast.FunctionDef | ast.AsyncFunctionDef) -> bool:
        return not EDGE_FUNC_RE.match(node.name) and self._has_marker(
            node, ANY_EDGE_RE
        )

    def _has_marker(
        self, node: ast.FunctionDef | ast.AsyncFunctionDef, marker: re.Pattern[str]
    ) -> bool:
        start = min([node.lineno] + [dec.lineno for dec in node.decorator_list])
        window = self.lines[max(0, start - 2) : node.lineno]
        return any(marker.search(line) for line in window)

    def _function(self, node: ast.FunctionDef | ast.AsyncFunctionDef) -> None:
        edge = self._def_is_edge(node)
        if self._is_marked(node) and _returns_no_type(node):
            self._add(node, "EDGE001")
        if not edge and self._edge_depth == 0:
            self._parameters(node.args)
        self._edge_depth += int(edge)
        self.generic_visit(node)
        self._edge_depth -= int(edge)

    visit_FunctionDef = _function
    visit_AsyncFunctionDef = _function

    def _parameters(self, args: ast.arguments) -> None:
        for arg in (*args.posonlyargs, *args.args, *args.kwonlyargs):
            if arg.annotation is None:
                continue
            closed = FIELD_RE.search(arg.arg) and _is_str_annotation(arg.annotation)
            if closed or self._is_enum_or_str(arg.annotation):
                self._add(arg, "STR002")

    def _is_enum_or_str(self, ann: ast.expr) -> bool:
        """``Kind | str``: the caller has the enum, so the text is not needed."""
        names = _union_names(ann)
        return _STR in names and bool(names & self.known_enums)

    def visit_MatchValue(self, node: ast.MatchValue) -> None:
        if self._edge_depth == 0 and is_tag(node.value):
            self._add(node, "STR001")
        self.generic_visit(node)

    def visit_ClassDef(self, node: ast.ClassDef) -> None:
        bases = {_name(base) for base in node.bases}
        if bases & {"StrEnum"} or bases >= {"str", "Enum"}:
            self._add(node, "STR005")
        if any(_is_bag_base(base) for base in node.bases):
            self._add(node, "DICT001")
        for stmt in node.body:
            if isinstance(stmt, ast.FunctionDef) and _is_keyed_getter(stmt):
                self._add(stmt, "DICT002")
        if _is_struct(node):
            for stmt in node.body:
                self._struct_field(stmt)
        self.generic_visit(node)

    def _struct_field(self, stmt: ast.stmt) -> None:
        if not (isinstance(stmt, ast.AnnAssign) and isinstance(stmt.target, ast.Name)):
            return
        if self._is_enum_or_str(stmt.annotation):
            self._add(stmt, "STR002")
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
                    if {_name(lit), _name(other)} & self.constants.families:
                        self._add(node, "STR006")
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
                elif _name(pair[1]) in self.constants.collections:
                    self._add(node, "STR006")

    def _strenum_member(self, node: ast.expr) -> bool:
        return (
            isinstance(node, ast.Attribute)
            and isinstance(node.value, ast.Name)
            and node.value.id in self.strenums
        )

    def visit_Call(self, node: ast.Call) -> None:
        if (
            _name(node.func) == _NEW_TYPE
            and len(node.args) == 2
            and _is_str_annotation(node.args[1])
            and isinstance(name := node.args[0], ast.Constant)
            and NEWTYPE_RE.search(str(name.value))
        ):
            self._add(node, "STR002")
        if (
            self._edge_depth == 0
            and isinstance(node.func, ast.Attribute)
            and node.func.attr in _READER_METHODS
            and len(node.args) == 1
            and is_tag(node.args[0])
        ):
            self._add(node, "EDGE002")
        self.generic_visit(node)

    def visit_Attribute(self, node: ast.Attribute) -> None:
        if (
            self._edge_depth == 0
            and node.attr in _ENUM_ATTRS
            and isinstance(node.value, ast.Attribute)
            and isinstance(node.value.value, ast.Name)
            and node.value.value.id in self.known_enums
            and isinstance(node.ctx, ast.Load)
        ):
            self._add(node, "STR003")
        self.generic_visit(node)

    def visit_Subscript(self, node: ast.Subscript) -> None:
        if _name(node.value) == _LITERAL:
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


def scan_text(
    text: str,
    known_enums: set[str] | None = None,
    shared: StringConstants = NO_CONSTANTS,
) -> list[Finding]:
    """Return sorted findings for one module's source."""
    tree = ast.parse(text)
    enum_names = enum_classes(tree)
    scanner = _Scanner(
        text.splitlines(),
        enum_names.all_enums,
        enum_names.str_enums,
        known_enums or set(),
    )
    own = string_constants(tree, text.splitlines())
    imported = {
        alias.name
        for node in ast.walk(tree)
        if isinstance(node, ast.ImportFrom)
        for alias in node.names
    }
    scanner.constants = StringConstants(
        own.families | (shared.families & imported),
        own.collections | (shared.collections & imported),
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
    if rel_path in TEST_NAMED_PRODUCTION:
        return True
    name = Path(rel_path).name
    return not (name.startswith("test_") or name.endswith("_test.py"))


def tracked_python(root: Path = ROOT) -> list[str]:
    git_out = _run_git(
        ["ls-files", "--cached", "--others", "--exclude-standard", "-z"], root
    )
    if git_out.returncode != 0:
        raise RuntimeError("lint-stringly: git ls-files failed; nothing was checked")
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


def scan(root: Path = ROOT) -> ScanFindings:
    sources: dict[str, str] = {}
    for path in tracked_python(root):
        sources[path] = (root / path).read_text(encoding="utf-8")
    known: set[str] = set()
    families: set[str] = set()
    collections: set[str] = set()
    for path, text in sources.items():
        tree = ast.parse(text, filename=path)
        known |= enum_classes(tree).all_enums
        constants = string_constants(tree, text.splitlines())
        families |= constants.families
        collections |= constants.collections
    shared = StringConstants(frozenset(families), frozenset(collections))
    result = FindingsByFile()
    for path, text in sources.items():
        hits = scan_text(text, known, shared)
        if hits:
            result[path] = tuple(hits)
    return ScanFindings(by_file=result)


def baselined_policy_findings(text: str) -> list[Finding]:
    """Return policy findings hidden in the text of a pyrighter baseline."""
    pattern = re.compile(rf'"code": *"(?:{"|".join(PYRIGHTER_POLICY_RULES)})"')
    return [
        Finding(number, "BASE001")
        for number, line in enumerate(text.splitlines(), 1)
        if pattern.search(line)
    ]


def parse_report_flag(argv: list[str] | None) -> bool:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--report", action="store_true")
    return bool(parser.parse_args(argv).report)


def main(argv: list[str] | None = None) -> int:
    report = parse_report_flag(argv)
    by_file = scan(ROOT).by_file
    if hidden := baselined_policy_findings(
        PYRIGHTER_BASELINE.read_text(encoding="utf-8")
        if PYRIGHTER_BASELINE.exists()
        else ""
    ):
        by_file[PYRIGHTER_BASELINE.relative_to(ROOT).as_posix()] = tuple(hidden)
    failures = 0
    for path, hits in by_file.items():
        for hit in hits:
            allowed = hit.rule == _OK
            failures += not allowed
            if report or not allowed:
                print(f"{path}:{hit.line} {hit.rule}")
    if report:
        return 0
    if failures:
        print(
            f"lint-stringly: {failures} violation(s); parse strings and dicts into enums "
            "and dataclasses at the edge (rules: .github/scripts/lint_stringly.py)"
        )
        return 1
    print("lint-stringly: ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
