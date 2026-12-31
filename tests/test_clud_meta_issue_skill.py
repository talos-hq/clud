"""Tests for the dedicated bundled clud-meta-issue skill (#3391)."""

from __future__ import annotations

import re
from dataclasses import dataclass
from pathlib import Path

import yaml

from tests.json_types import JsonValue

ROOT = Path(__file__).resolve().parents[1]
SKILLS_DIR = ROOT / "crates" / "clud-bin" / "assets" / "skills"
META_SKILL = SKILLS_DIR / "clud-meta-issue" / "SKILL.md"
ISSUE_SKILL = SKILLS_DIR / "clud-issue" / "SKILL.md"


@dataclass(frozen=True)
class _SkillDoc:
    meta: dict[str, JsonValue]
    body: str


def _parse_frontmatter(path: Path) -> _SkillDoc:
    text = path.read_text(encoding="utf-8")
    assert text.startswith("---\n"), f"{path} must start with YAML frontmatter"
    parts = text.split("---\n", 2)
    assert len(parts) == 3, f"{path} missing closing frontmatter delimiter"
    meta = yaml.safe_load(parts[1])
    assert isinstance(meta, dict), f"{path} frontmatter must parse as a mapping"
    return _SkillDoc(meta=meta, body=parts[2])


def _extract_quoted_phrases(triggers: list[str]) -> list[str]:
    phrases: list[str] = []
    for item in triggers:
        phrases.extend(re.findall(r'"([^"]+)"', item.lower()))
    return phrases


def test_clud_meta_issue_skill_exists_and_is_auto_discoverable() -> None:
    assert META_SKILL.is_file(), f"missing bundled skill: {META_SKILL}"
    doc = _parse_frontmatter(META_SKILL)
    meta, body = doc.meta, doc.body

    assert meta["name"] == "clud-meta-issue"
    assert meta.get("disable-model-invocation") is not True
    assert "<!-- managed-by: clud -->" in body
    description = meta.get("description")
    assert isinstance(description, str)
    assert description.strip()
    triggers = meta.get("triggers")
    assert isinstance(triggers, list)
    assert triggers


def test_clud_meta_issue_triggers_match_natural_language_prompts() -> None:
    meta = _parse_frontmatter(META_SKILL).meta
    raw_triggers = meta["triggers"]
    assert isinstance(raw_triggers, list)
    triggers = [str(item) for item in raw_triggers]
    phrases = _extract_quoted_phrases(triggers)
    raw_description = meta["description"]
    assert isinstance(raw_description, str)
    description = raw_description.lower()

    # Plain natural-language requests must match without magic phrasing like
    # "where each sub issue is a sub issue".
    sample_prompts = [
        "create a meta issue for flaky CI jobs",
        "create a parent issue with sub-issues for the telemetry overhaul",
        "open a meta-issue tracking the renderer fixes",
        "file a parent-issue for the release pipeline",
        "roll up these issues under one epic",
    ]
    for prompt in sample_prompts:
        prompt_lower = prompt.lower()
        assert any(phrase in prompt_lower for phrase in phrases), (
            f"prompt {prompt!r} did not match any quoted trigger phrase in {phrases!r}"
        )

    for keyword in ("meta issue", "parent issue", "sub-issues", "epic"):
        assert keyword in description, (
            f"description must surface {keyword!r} for harness skill discovery"
        )


def test_clud_meta_issue_mandates_native_sub_issues_cross_org_limits_and_verification() -> None:
    body = _parse_frontmatter(META_SKILL).body
    flat = " ".join(body.split())

    for required in (
        "POST repos/OWNER/REPO/issues/PARENT/sub_issues",
        "gh issue create",
        "--parent",
        "sub_issue_id",
        "--paginate",
        "repos/OWNER/REPO/issues/PARENT/sub_issues",
        "repos/OWNER/REPO/issues/CHILD/parent",
        "same repository owner",
        "cross-org",
        "replace_parent",
        "RED -> GREEN",
        "/clud-issue",
    ):
        assert required in flat, f"clud-meta-issue missing required contract: {required!r}"

    # Must forbid Markdown checkboxes / body links as a completed meta issue.
    lower = flat.lower()
    assert "markdown" in lower
    assert "checkbox" in lower or "task list" in lower
    assert "never" in lower or "forbid" in lower or "not a completed" in lower


def test_clud_issue_cross_links_to_clud_meta_issue() -> None:
    doc = _parse_frontmatter(ISSUE_SKILL)
    description = doc.meta["description"]
    assert isinstance(description, str)
    assert "/clud-meta-issue" in description or "/clud-meta-issue" in doc.body
    assert "/clud-meta-issue" in doc.body
