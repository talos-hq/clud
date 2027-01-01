"""An attested PR skips the single `lint` job cleanly via Stage-1 `CiPlan` / `PreLintGatePlan`."""

from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path

import pytest
import yaml

from ci.ci_plan import CiMode, CiPlanInput, compute_ci_plan, evaluate_pre_lint_gate
from ci.workflow_plan_dsl import parse_needs, serialize_typed_plan
from tests.json_types import JsonValue

ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = ROOT / ".github" / "workflows"


@dataclass(frozen=True)
class _WorkflowJob:
    needs: object
    condition: str
    steps: list[dict[str, JsonValue]]


def _load_jobs(name: str) -> dict[str, _WorkflowJob]:
    doc = yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))
    raw_jobs = doc["jobs"]
    return {
        job_name: _WorkflowJob(
            needs=job.get("needs"),
            condition=str(job.get("if", "")),
            steps=list(job.get("steps", [])),
        )
        for job_name, job in raw_jobs.items()
    }


def _minimal_plan_json(*, skip_lint: bool) -> str:
    plan = compute_ci_plan(
        CiPlanInput(
            mode=CiMode.MINIMAL,
            event_name="pull_request",
            ref="refs/pull/1/merge",
            candidate_sha="",
            source_ref="a" * 40,
            pool_eligible=True,
            dell_pool=True,
            dylints_changed=False,
            skip_lint=skip_lint,
            reuse=False,
            run_linux_integration=False,
            run_linux_harness=False,
            run_hosted_macos_arm=False,
        )
    )
    return serialize_typed_plan(plan)


@pytest.mark.parametrize(
    ("skip_lint", "cache_maint", "lint_pool", "expected"),
    [
        (True, "skipped", "skipped", False),
        (True, "success", "skipped", False),
        (False, "skipped", "success", True),
        (False, "skipped", "skipped", True),
        (False, "success", "success", True),
        (False, "failure", "success", False),
        (False, "skipped", "failure", False),
    ],
)
def test_lint_job_skips_only_when_attested_and_otherwise_runs(
    skip_lint: bool, cache_maint: str, lint_pool: str, expected: bool
) -> None:
    jobs = _load_jobs("ci.yml")
    lint = jobs["lint"]
    assert lint.needs == "pre-lint-gate"
    assert (
        lint.condition == "${{ always() && !cancelled() && needs.pre-lint-gate.result == 'success' "
        "&& fromJSON(needs.pre-lint-gate.outputs.plan).allow_lint }}"
    )
    gate = evaluate_pre_lint_gate(
        parse_needs(
            {
                "static": {
                    "result": "success",
                    "outputs": {"plan": _minimal_plan_json(skip_lint=skip_lint)},
                },
                "cache-maint": {"result": cache_maint},
                "lint-pool": {"result": lint_pool, "outputs": {"runner-labels": '["self-hosted"]'}},
            }
        )
    )
    assert gate.allow_lint is expected


def test_lint_pool_skips_when_attested_and_runs_when_unattested() -> None:
    text = (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    steps = yaml.safe_load(text)["jobs"]["pre-lint-gate"]["steps"]
    selectors = [step for step in steps if "actions/pool-select@" in str(step.get("uses", ""))]
    assert len(selectors) == 2
    for step in selectors:
        assert "fromJSON(needs.static.outputs.plan).run_lint_pool" in step["if"]
    assert (
        compute_ci_plan(
            CiPlanInput(
                mode=CiMode.MINIMAL,
                event_name="pull_request",
                ref="refs/pull/1/merge",
                candidate_sha="",
                source_ref="a" * 40,
                pool_eligible=True,
                dell_pool=True,
                dylints_changed=False,
                skip_lint=True,
                reuse=False,
                run_linux_integration=False,
                run_linux_harness=False,
                run_hosted_macos_arm=False,
            )
        ).run_lint_pool
        is False
    )
    assert (
        compute_ci_plan(
            CiPlanInput(
                mode=CiMode.MINIMAL,
                event_name="pull_request",
                ref="refs/pull/1/merge",
                candidate_sha="",
                source_ref="a" * 40,
                pool_eligible=True,
                dell_pool=True,
                dylints_changed=False,
                skip_lint=False,
                reuse=False,
                run_linux_integration=False,
                run_linux_harness=False,
                run_hosted_macos_arm=False,
            )
        ).run_lint_pool
        is True
    )


def test_lint_job_runs_single_soldr_lint_pass_and_retired_dylint_workflow_is_gone() -> None:
    assert not (WORKFLOWS / "_dylint.yml").exists()
    jobs = _load_jobs("ci.yml")
    assert "dylint" not in jobs
    assert "lint-linux-x64" not in jobs
    steps = jobs["lint"].steps
    assert any(
        "soldr lint rust --check --cross-dylint" in str(step.get("run", "")) for step in steps
    )
    assert not any(step.get("name") == "Test dylint crates" for step in steps)
    dylint_test_steps = jobs["dylint-crates"].steps
    assert any(step.get("name") == "Test dylint crates" for step in dylint_test_steps)
    assert any(
        "soldr cargo test --locked" in str(step.get("run", "")) for step in dylint_test_steps
    )
