"""Unit tests for `.github/scripts/lint_stringly.py` (`STR001`-`STR005`, #3550)."""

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
def check_mode(mode: str, flag: str) -> bool:
    if mode == "fast":
        return True
    if mode in ("slow", "medium"):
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
def decode(raw: str) -> bool:
    return raw == "slow"

def normal(raw: str) -> bool:
    return raw == "fast"  # stringly-ok: external wire token
"""
    hits = lint_stringly.scan_text(src)
    assert [(h.line, h.rule) for h in hits] == [(10, "OK")]


def test_shrink_only_ratchet_and_zero_tolerance_rejection(lint_stringly: ModuleType) -> None:
    RuleCounts = lint_stringly.RuleCounts
    FileCounts = lint_stringly.FileCounts
    CountsTable = lint_stringly.CountsTable

    baseline = CountsTable(files=FileCounts({"ci/sample.py": RuleCounts({"STR001": 2})}))
    grown = CountsTable(files=FileCounts({"ci/sample.py": RuleCounts({"STR001": 3})}))
    res_grown = lint_stringly.check(grown, baseline)
    assert len(res_grown.violations) == 1
    assert "baseline 2" in res_grown.violations[0]

    shrunk = CountsTable(files=FileCounts({"ci/sample.py": RuleCounts({"STR001": 1})}))
    res_shrunk = lint_stringly.check(shrunk, baseline)
    assert not res_shrunk.violations
    assert len(res_shrunk.stale) == 1

    # Zero-tolerance rule (STR002) and prefix (src/clud/) cannot be baselined.
    zt_current = CountsTable(
        files=FileCounts(
            {
                "ci/sample.py": RuleCounts({"STR002": 1}),
                "src/clud/mod.py": RuleCounts({"STR001": 1}),
            }
        )
    )
    zt_baseline = CountsTable(
        files=FileCounts(
            {
                "ci/sample.py": RuleCounts({"STR002": 1}),
                "src/clud/mod.py": RuleCounts({"STR001": 1}),
            }
        )
    )
    res_zt = lint_stringly.check(zt_current, zt_baseline)
    assert len(res_zt.violations) == 4
    assert all("zero-tolerance" in v for v in res_zt.violations)

    # Ratchet against base rejects new or raised baseline entries.
    base = CountsTable(files=FileCounts({"ci/sample.py": RuleCounts({"STR001": 2})}))
    raised = CountsTable(
        files=FileCounts(
            {
                "ci/sample.py": RuleCounts({"STR001": 3}),
                "ci/new.py": RuleCounts({"STR001": 1}),
            }
        )
    )
    ratchet_bad = lint_stringly.ratchet_against_base(raised, base)
    assert len(ratchet_bad) == 2


def test_shallow_clone_without_merge_base_enforces_baseline_even_in_ci(
    lint_stringly: ModuleType,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    RuleCounts = lint_stringly.RuleCounts
    FileCounts = lint_stringly.FileCounts
    CountsTable = lint_stringly.CountsTable
    Allowlist = lint_stringly.Allowlist
    AllowlistMap = lint_stringly.AllowlistMap
    BaseBaselineResult = lint_stringly.BaseBaselineResult

    monkeypatch.setenv("CI", "true")
    monkeypatch.setattr(
        lint_stringly,
        "base_baseline",
        lambda _root, _ref: BaseBaselineResult(resolved=False, baseline=None),
    )

    baseline = CountsTable(files=FileCounts({"ci/sample.py": RuleCounts({"STR001": 2})}))
    allowlist = Allowlist(entries=AllowlistMap())

    # Shallow CI checkout (no origin/main): passes when current matches baseline.
    rc = lint_stringly._evaluate_cli(
        baseline, baseline, allowlist, base_ref="origin/main", require_base=False
    )
    assert rc == 0
    out = capsys.readouterr().out
    assert "warning: no merge base with origin/main" in out
    assert "lint-stringly: ok" in out

    # Still rejects over-baseline and zero-tolerance violations in shallow checkout.
    grown = CountsTable(
        files=FileCounts(
            {
                "ci/sample.py": RuleCounts({"STR001": 3}),
                "src/clud/mod.py": RuleCounts({"STR001": 1}),
            }
        )
    )
    assert (
        lint_stringly._evaluate_cli(
            grown, baseline, allowlist, base_ref="origin/main", require_base=False
        )
        == 1
    )

    # Explicit --require-base still fails when the merge base is unavailable.
    assert (
        lint_stringly._evaluate_cli(
            baseline, baseline, allowlist, base_ref="origin/main", require_base=True
        )
        == 1
    )
