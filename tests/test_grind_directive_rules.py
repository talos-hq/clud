"""Guard the mid-run directive wording in the bundled grind assets (#2996).

The router text is model behavior: a scripted model cannot exercise "the user
adds a rule mid-run", so these tests pin the instructions that make the main
session record a directive instead of reaching for a channel that cannot
deliver it.
"""

from __future__ import annotations

from pathlib import Path

ASSETS = Path(__file__).resolve().parents[1] / "crates/clud-bin/assets"
MARKER = "[clud grind directive]"
STEERED_ROLES = ("worker", "chaperone", "integrator", "editor", "reviewer", "lander", "planner")


def _router() -> str:
    return (ASSETS / "skills/grind/SKILL.md").read_text(encoding="utf-8")


def _section() -> str:
    text = _router()
    start = text.index("## 4d. The user adds a rule mid-run")
    return text[start : text.index("\n## ", start + 1)]


def test_router_records_a_mid_run_rule_as_a_directive() -> None:
    section = _section()
    assert "`clud grind-facts directive --" in section
    assert "`clud grind-facts directives`" in section
    assert "Never edit the plan comment" in section
    # The run step points at the section, so it is read while a workflow runs.
    assert "handle it with 4d before anything else" in _router()


def test_router_never_delivers_through_channels_agents_cannot_read() -> None:
    section = " ".join(_section().split())
    assert "This is the only channel that reaches running grind agents" in section
    assert "Do not use `SendMessage`, `board_post` or issue and PR comments" in section
    assert "Never say running agents cannot take instructions" in section


def test_router_checks_prs_pushed_before_delivery_and_keeps_the_plan_fixed() -> None:
    section = " ".join(_section().split())
    assert "For every PR pushed before its agent received the directive" in section
    assert "adds, drops or reorders goals" in section


def test_a_new_run_starts_from_cleared_facts() -> None:
    text = " ".join(_router().split())
    assert "Run `clud grind-facts clear` first" in text


def test_steered_agents_know_a_directive_refusal_is_a_rule() -> None:
    for role in STEERED_ROLES:
        body = (ASSETS / f"agents/grind-{role}.md").read_text(encoding="utf-8")
        assert MARKER in body, role
        assert "not an error" in body, role
    chaperone = (ASSETS / "agents/grind-chaperone.md").read_text(encoding="utf-8")
    assert "breaks a directive, return verdict `needs_fix`" in chaperone
    reviewer = (ASSETS / "agents/grind-reviewer.md").read_text(encoding="utf-8")
    assert "breaks a directive is a blocking finding" in reviewer
