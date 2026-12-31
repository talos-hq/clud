"""Unit tests for `.github/scripts/lint_stringly.py` (STR, DICT and EDGE rules, #3550)."""

from __future__ import annotations

import importlib.util
from pathlib import Path
from types import ModuleType

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / ".github" / "scripts" / "lint_stringly.py"


def _load_module() -> ModuleType:
    spec = importlib.util.spec_from_file_location("lint_stringly", SCRIPT)
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    import sys

    sys.modules["lint_stringly"] = module
    spec.loader.exec_module(module)
    return module


@pytest.fixture(scope="module")
def lint_stringly() -> ModuleType:
    return _load_module()


def test_str001_detects_tag_comparisons_and_ignores_non_tags(lint_stringly: ModuleType) -> None:
    src = """
def check_mode(raw: str, flag: str) -> bool:
    if raw == "fast":
        return True
    if raw in ("slow", "medium"):
        return True
    if flag == "--verbose":
        return False
    if __name__ == "__main__":
        return False
    return False
"""
    hits = lint_stringly.scan_text(src)
    assert [(h.line, h.rule) for h in hits] == [(3, "STR001"), (5, "STR001")]


def test_str002_detects_closed_set_fields_and_quoted_alternatives(
    lint_stringly: ModuleType,
) -> None:
    src = """
from dataclasses import dataclass

@dataclass(frozen=True)
class Record:
    state: str
    custom: str  # "alpha" or "beta"
    label: str
"""
    hits = lint_stringly.scan_text(src)
    assert [(h.line, h.rule) for h in hits] == [(6, "STR002"), (7, "STR002")]


def test_str003_detects_enum_value_outside_edges(lint_stringly: ModuleType) -> None:
    src = """
from enum import Enum

class Mode(Enum):
    FAST = "fast"

def render() -> str:
    return Mode.FAST.value

# stringly: edge
def to_wire() -> str:
    return Mode.FAST.value
"""
    hits = lint_stringly.scan_text(src)
    assert [(h.line, h.rule) for h in hits] == [(8, "STR003")]


def test_str004_detects_literal_with_two_or_more_strings(lint_stringly: ModuleType) -> None:
    src = """
from typing import Literal

Mode = Literal["fast", "slow"]
Single = Literal["only"]
"""
    hits = lint_stringly.scan_text(src)
    assert [(h.line, h.rule) for h in hits] == [(4, "STR004")]


def test_str005_detects_strenum_and_str_enum_subclass_and_comparison(
    lint_stringly: ModuleType,
) -> None:
    src = """
from enum import Enum, StrEnum

class OldMode(str, Enum):
    FAST = "fast"

class NewMode(StrEnum):
    SLOW = "slow"

def compare() -> bool:
    return OldMode.FAST == "fast"
"""
    hits = lint_stringly.scan_text(src)
    assert [(h.line, h.rule) for h in hits] == [
        (4, "STR005"),
        (7, "STR005"),
        (11, "STR005"),
    ]


def test_edge_and_ok_exemptions(lint_stringly: ModuleType) -> None:
    src = """
def parse_input(raw: str) -> bool:
    return raw == "fast"

# stringly: edge
def decode(raw: str) -> Mode:
    return Mode.SLOW if raw == "slow" else Mode.FAST

def normal(raw: str) -> bool:
    return raw == "fast"  # stringly-ok: external wire token
"""
    hits = lint_stringly.scan_text(src)
    assert [(h.line, h.rule) for h in hits] == [(10, "OK")]


def test_str001_detects_uppercase_tags_and_case_patterns(lint_stringly: ModuleType) -> None:
    src = """
def check(raw: str) -> bool:
    if raw != "VALID":
        return False
    match raw:
        case "Linux":
            return True
    return False
"""
    assert [(h.line, h.rule) for h in lint_stringly.scan_text(src)] == [
        (3, "STR001"),
        (6, "STR001"),
    ]


def test_str002_detects_closed_set_parameters_outside_edges(lint_stringly: ModuleType) -> None:
    src = """
def run(name: str, mode: str, *, last_status: str | None = None) -> None: ...

def parse_mode(mode: str) -> int: ...
"""
    assert [(h.line, h.rule) for h in lint_stringly.scan_text(src)] == [
        (2, "STR002"),
        (2, "STR002"),
    ]


def test_dict001_detects_named_untyped_bags(lint_stringly: ModuleType) -> None:
    src = """
class Bare(dict): ...
class Obj(dict[str, object]): ...
class Wire(dict[str, Any]): ...
class Mixed(dict[str, int | str]): ...
class Nested(dict[str, list[dict[str, int]]]): ...
class Index(dict[str, int]): ...
class Records(dict[str, tuple[Step, ...]]): ...
"""
    hits = lint_stringly.scan_text(src)
    assert [(h.line, h.rule) for h in hits] == [(n, "DICT001") for n in range(2, 7)]


def test_edge001_rejects_marked_predicates(lint_stringly: ModuleType) -> None:
    src = """
# stringly: edge
def is_fast(raw: str) -> bool:
    return raw == "fast"

# pyrighter: edge
def unannotated(raw: str): ...

def parse_flag(raw: str) -> bool:
    return raw == "1"
"""
    hits = lint_stringly.scan_text(src)
    assert [(h.line, h.rule) for h in hits] == [(3, "EDGE001"), (7, "EDGE001")]


def test_edge002_rejects_keyed_reader_calls_outside_edges(lint_stringly: ModuleType) -> None:
    src = """
def describe(doc: JsonObject) -> str:
    return doc.text("title") or widget.text("a label")

def parse_issue(doc: JsonObject) -> Issue:
    return Issue(doc.text("title"))
"""
    assert [(h.line, h.rule) for h in lint_stringly.scan_text(src)] == [(3, "EDGE002")]


def test_str006_detects_closed_sets_spelled_as_constants(lint_stringly: ModuleType) -> None:
    src = """
CAT_OK = "ok"
CAT_BAD = "bad"
SOLO = "solo"
DONE = frozenset({"merged", "closed"})
# stringly-ok: file names, an open vocabulary
FILES = {"lint", "test"}

def check(raw: str) -> bool:
    return raw == CAT_BAD or raw == SOLO or raw in DONE or raw in FILES
"""
    hits = lint_stringly.scan_text(src)
    assert [(h.line, h.rule) for h in hits] == [(10, "STR006"), (10, "STR006")]


def test_str006_follows_imported_constants(lint_stringly: ModuleType) -> None:
    shared = lint_stringly.StringConstants(frozenset({"CAT_BAD"}), frozenset({"DONE"}))
    used = "def f(raw: str) -> bool:\n    return raw == CAT_BAD or raw in DONE\n"
    imported = "from models import CAT_BAD, DONE\n" + used
    assert len(lint_stringly.scan_text(imported, shared=shared)) == 2
    assert not lint_stringly.scan_text(used, shared=shared)


def test_str002_newtype_and_wire_typed_dicts(lint_stringly: ModuleType) -> None:
    src = """
KindText = NewType("KindText", str)
Title = NewType("Title", str)

class Row(TypedDict):
    backend: str

class Choice(NamedTuple):
    backend: str
"""
    assert [(h.line, h.rule) for h in lint_stringly.scan_text(src)] == [
        (2, "STR002"),
        (9, "STR002"),
    ]


def test_str002_rejects_enum_or_str_parameters(lint_stringly: ModuleType) -> None:
    src = """
class Lang(Enum):
    C = "c"

def language(name: Lang | str) -> None: ...
def optional(name: str | None | Lang) -> None: ...
def parse_lang(raw: Lang | str) -> Lang: ...
def typed(lang: Lang | None, path: str | Path) -> None: ...
def union(name: Union[Lang, str]) -> None: ...
def nested(name: Optional[Lang | str]) -> None: ...
def quoted(name: "Lang | str") -> None: ...

@dataclass
class Row:
    name: Lang | str
"""
    hits = lint_stringly.scan_text(src)
    assert [(h.line, h.rule) for h in hits] == [
        (line, "STR002") for line in (5, 6, 9, 10, 11, 15)
    ]


def test_dict002_detects_dict_like_wrappers(lint_stringly: ModuleType) -> None:
    src = """
class Bag:
    def get(self, key: str, default: object = None) -> object: ...
    def __getitem__(self, key: str) -> object: ...

class Cache:
    def get(self, key: CacheKey) -> object: ...
"""
    hits = lint_stringly.scan_text(src)
    assert [(h.line, h.rule) for h in hits] == [(3, "DICT002"), (4, "DICT002")]


def test_unreadable_tree_fails_instead_of_passing(
    lint_stringly: ModuleType, tmp_path: Path
) -> None:
    with pytest.raises(RuntimeError, match="nothing was checked"):
        lint_stringly.tracked_python(tmp_path)
    with pytest.raises(SyntaxError):
        lint_stringly.scan_text("def broken(:")


def test_scope_covers_every_production_tree(lint_stringly: ModuleType) -> None:
    for path in (
        "bench/idle_cpu/harness.py",
        ".codex/hooks/check-soldr.py",
        "crates/clud-bin/assets/scripts/extract_zip.py",
        "crates/clud-bin/assets/tools/diagnostics/test_report.py",
    ):
        assert lint_stringly.is_in_scope(path), path
    for path in ("tests/test_lint.py", "bench/codex_context_3361/test_study.py"):
        assert not lint_stringly.is_in_scope(path), path


def test_base001_rejects_baselined_policy_findings(lint_stringly: ModuleType) -> None:
    text = """
"code": "reportDictRecord",
"code": "reportArgparseNamespace",
"code": "reportStringlyTypedField",
"""
    hits = lint_stringly.baselined_policy_findings(text)
    assert [(h.line, h.rule) for h in hits] == [(2, "BASE001"), (4, "BASE001")]


def test_any_finding_fails_and_ok_lines_pass(
    lint_stringly: ModuleType,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    def found(rule: str) -> object:
        finding = lint_stringly.Finding(3, rule)
        return lint_stringly.ScanFindings(
            by_file=lint_stringly.FindingsByFile({"ci/sample.py": (finding,)})
        )

    monkeypatch.setattr(lint_stringly, "PYRIGHTER_BASELINE", Path("missing-baseline.json"))
    monkeypatch.setattr(lint_stringly, "scan", lambda _root: found("OK"))
    assert lint_stringly.main([]) == 0
    monkeypatch.setattr(lint_stringly, "scan", lambda _root: found("STR001"))
    assert lint_stringly.main([]) == 1
    assert "ci/sample.py:3 STR001" in capsys.readouterr().out
    assert lint_stringly.main(["--report"]) == 0
