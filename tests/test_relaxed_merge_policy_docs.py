"""Guardrail tests for DD-256 Relaxed Merge Rules policy documentation (#3497)."""

from __future__ import annotations

from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def _flat(rel_path: str) -> str:
    return " ".join((ROOT / rel_path).read_text(encoding="utf-8").split())


def test_design_decisions_codifies_dd_256_relaxed_merge_rules() -> None:
    text = _flat("docs/DESIGN_DECISIONS.md")
    for required in (
        "## DD-256:",
        "Relaxed Merge Rules for CI-Unblocker / Flake-Sweep Fixes",
        "Routine CI only — never `ci-full`",
        "Skip non-blocking ceremony",
        "--coderabbit-wait 0",
        "Fast-track merge",
        "Fix the whole class once, not one symptom per PR",
    ):
        assert required in text, f"docs/DESIGN_DECISIONS.md missing {required!r}"


def test_claude_md_and_ci_md_cross_link_dd_256() -> None:
    assert (ROOT / "CLAUDE.md").read_text(encoding="utf-8").strip() == "@AGENTS.md"
    for rel_path in ("AGENTS.md", "docs/architecture/ci.md"):
        text = _flat(rel_path)
        assert "DD-256" in text, f"{rel_path} must cross-link DD-256"
        assert "Relaxed Merge Rules" in text, f"{rel_path} must mention Relaxed Merge Rules"
