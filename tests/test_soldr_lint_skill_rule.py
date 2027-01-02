"""Bundled skills send agents to `soldr lint` for every Rust lint (DD-257)."""

import re
from pathlib import Path

ASSETS = Path(__file__).resolve().parents[1] / "crates" / "clud-bin" / "assets"
SKILLS = ASSETS / "skills"
RULE_START = "**Rust lint goes through `soldr lint`.**"
RULE_END = "Check any other flag against `soldr lint --help`."
DIRECT_LINT = re.compile(
    r"(?:soldr|cargo) (?:clippy|dylint|fmt|rustfmt)\b|cargo-(?:clippy|dylint|fmt)\b|--with-clippy"
)


def _flat(path: Path) -> str:
    return " ".join(path.read_text(encoding="utf-8").split())


def _rule() -> str:
    body = _flat(SKILLS / "clud-fix-quick" / "SKILL.md")
    assert body.count(RULE_START) == 1
    start = body.index(RULE_START)
    return body[start : body.index(RULE_END, start) + len(RULE_END)]


def test_fix_quick_owns_the_soldr_lint_rule() -> None:
    rule = _rule()
    for phrase in (
        "any gate, hook, script or CI step you write",
        "`soldr lint rust`",
        "`--check`",
        "`--with-clippy`",
        'dylint_targets = ["lib", "bins"]',
        "Arguments after `--` are rejected",
    ):
        assert phrase in rule, phrase


def test_review_and_git_skills_point_at_the_rule() -> None:
    for name in ("clud-review", "clud-git"):
        body = _flat(SKILLS / name / "SKILL.md")
        assert "`soldr lint`" in body, name
        assert "(rule in [[clud-fix-quick]])" in body, name


def test_no_bundled_guidance_recommends_a_direct_rust_linter() -> None:
    rule = _rule()
    paths = [*SKILLS.rglob("SKILL.md"), *(ASSETS / "workflows").rglob("*.js")]
    offenders = {
        str(path.relative_to(ASSETS)): found
        for path in paths
        if (found := DIRECT_LINT.findall(_flat(path).replace(rule, "")))
    }
    assert offenders == {}
