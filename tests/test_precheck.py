"""`./push` runs the merge queue's policy precheck, the same one, beside the lint."""

from __future__ import annotations

import re
import shlex
import threading
from collections.abc import Sequence
from pathlib import Path

import pytest

from ci import precheck, push
from clud import _env

REPO_ROOT = Path(__file__).resolve().parents[1]

OUTPUT = """\
== GEN-005 (2) ==
[GEN-005] APPROVED EXCEPTION build
[GEN-005] VIOLATION .github/scripts/x.sh
    what:  bash script
    fix:   write it in Python

== GEN-044 (1) ==
[GEN-044] NEEDS REVIEW docs/a.md:1
    what:  broken link
ci-lint precheck: 1 violation(s), 1 approved exception(s), 1 needs_review, in 1.00s
"""


def test_the_command_is_the_one_the_queue_runs() -> None:
    ci_yml = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    sha = precheck.linter_pin().rsplit("@", 1)[1]
    checked_out = re.findall(r"repository: forge-ci/ci\.yml\n\s+ref: ([0-9a-f]{40})", ci_yml)
    assert checked_out
    assert set(checked_out) == {sha}
    step = ci_yml.split("- name: Policy precheck (ci-lint)\n", 1)[1].split("- name: ", 1)[0]
    python = f"--python {precheck.PYTHON_VERSION} --with pyyaml"
    assert f"uv run --no-project {python} {' '.join(precheck.PRECHECK)}\n" in step


def test_a_violation_is_reported_with_its_rule_and_fix() -> None:
    text = precheck.report(1, OUTPUT)
    assert "eject this PR for 1 violation(s)" in text
    assert "[GEN-005] VIOLATION .github/scripts/x.sh" in text
    assert "fix:   write it in Python" in text
    assert "APPROVED" not in text
    assert "GEN-044" not in text


def test_a_pass_is_one_line_and_a_run_without_a_verdict_is_not_one() -> None:
    passed = "ci-lint precheck: 0 violation(s), 2 approved exception(s), 0 needs_review, in 1s"
    assert precheck.report(0, f"noise\n{passed}\n") == f"precheck passed: {passed}"
    assert "did not run to a verdict" in precheck.report(0, "")
    assert "no network" in precheck.report(2, "error: no network")


def _on_a_clean_feature_branch(monkeypatch: pytest.MonkeyPatch) -> None:
    def fake(argv: list[str], **_kwargs: int) -> push.CommandOutput:
        return push.CommandOutput(0, "feat/x" if "rev-parse" in argv else "")

    monkeypatch.setattr(push, "_out", fake)


@pytest.mark.parametrize(("precheck_rc", "expected"), [(0, 0), (1, 1)])
def test_push_runs_it_beside_the_lint_and_stops_before_publishing(
    monkeypatch: pytest.MonkeyPatch, precheck_rc: int, expected: int
) -> None:
    _on_a_clean_feature_branch(monkeypatch)
    lint_started = threading.Event()
    ran: list[str] = []

    def check() -> int:
        # Finishes only once the lint is running: a serial order times out.
        assert lint_started.wait(timeout=60)
        return precheck_rc

    def run(argv: Sequence[str]) -> int:
        ran.append(shlex.join(argv))
        lint_started.set()
        return 0

    env = _env.child_env({"CLUD_PIPELINE_GUARD_CHECKED": "1", "SOLDR_PUSH_LOCAL": "1"})
    assert push.main(["--no-pr"], run=run, env=env, precheck=check) == expected
    assert any("ci.attest" in step for step in ran)
    assert any(step.startswith("git push ") for step in ran) is (expected == 0)
