# pyright: strict
"""Typed Workflow Gate Spec & `--check` drift verifier for `ci.yml` (#3548).

Usage:
    python ci/ci_workflow_spec.py --check
"""

from __future__ import annotations

import argparse
import sys
from dataclasses import dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from ci.ci_plan import (  # noqa: E402
    CiOkPlan,
    CiPlan,
    PoolBuildsPlan,
    PostLinuxBuildGatePlan,
    PostMacosArmGatePlan,
    PreLintGatePlan,
)
from ci.workflow_plan_dsl import (  # noqa: E402
    DriftReport,
    JobGateExpectation,
    PlannerBindingExpectation,
    PlanRef,
    WithInputExpectation,
    check_gates_and_inputs,
    check_planners,
    extract_jobs,
    find_legacy_flat_bools,
    plan_ref,
    when_gated,
    when_plan,
)

DEFAULT_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "ci.yml"
CI_PLAN_REL = "ci/ci_plan.py"

CI_PLAN: PlanRef[CiPlan] = plan_ref("static", CiPlan, script_path=CI_PLAN_REL)
PRE_LINT_GATE: PlanRef[PreLintGatePlan] = plan_ref(
    "pre-lint-gate", PreLintGatePlan, script_path=CI_PLAN_REL
)
PRE_BUILD_GATE: PlanRef[PoolBuildsPlan] = plan_ref(
    "pre-build-gate", PoolBuildsPlan, script_path=CI_PLAN_REL
)
POST_LINUX_BUILD_GATE: PlanRef[PostLinuxBuildGatePlan] = plan_ref(
    "post-linux-build-gate", PostLinuxBuildGatePlan, script_path=CI_PLAN_REL
)
POST_MACOS_ARM_GATE: PlanRef[PostMacosArmGatePlan] = plan_ref(
    "post-macos-arm-gate", PostMacosArmGatePlan, script_path=CI_PLAN_REL
)
CI_OK_PLAN: PlanRef[CiOkPlan] = plan_ref("ci-ok", CiOkPlan, script_path=CI_PLAN_REL)


@dataclass(frozen=True)
class CiWorkflowContract:
    planners: tuple[PlannerBindingExpectation, ...]
    job_gates: tuple[JobGateExpectation, ...]
    with_inputs: tuple[WithInputExpectation, ...]


def build_contract() -> CiWorkflowContract:
    return CiWorkflowContract(
        planners=(
            PlannerBindingExpectation(
                "static", CI_PLAN.binding(), "${{ steps.plan.outputs.plan }}"
            ),
            PlannerBindingExpectation(
                "pre-lint-gate", PRE_LINT_GATE.binding(), "${{ steps.gate.outputs.plan }}"
            ),
            PlannerBindingExpectation(
                "pre-build-gate", PRE_BUILD_GATE.binding(), "${{ steps.gate.outputs.plan }}"
            ),
            PlannerBindingExpectation(
                "post-linux-build-gate",
                POST_LINUX_BUILD_GATE.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
            PlannerBindingExpectation(
                "post-macos-arm-gate",
                POST_MACOS_ARM_GATE.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
            PlannerBindingExpectation(
                "ci-ok", CI_OK_PLAN.binding(), "${{ steps.verify.outputs.plan }}"
            ),
        ),
        job_gates=(
            *(
                JobGateExpectation(job, when_plan(CI_PLAN.field(lambda p: p.run_queue_tests)))
                for job in ("queue-rust", "queue-python", "queue-policy")
            ),
            JobGateExpectation(
                "pre-build-gate", when_gated(CI_PLAN.field(lambda p: p.run_pre_build_gate))
            ),
            *(
                JobGateExpectation(job, when_gated(CI_PLAN.field(lambda p: p.run_build_linux_x64)))
                for job in (
                    "pre-lint-gate",
                    "post-linux-build-gate",
                    "post-macos-arm-gate",
                )
            ),
            JobGateExpectation(
                "cache-maint", when_plan(CI_PLAN.field(lambda p: p.run_cache_maint))
            ),
            JobGateExpectation("lint-pool", when_plan(CI_PLAN.field(lambda p: p.run_lint_pool))),
            JobGateExpectation("lint", when_gated(PRE_LINT_GATE.field(lambda p: p.allow_lint))),
            JobGateExpectation(
                "pool-builds", when_plan(CI_PLAN.field(lambda p: p.run_build_linux_x64))
            ),
            JobGateExpectation(
                "dylint-crates",
                when_gated(PRE_BUILD_GATE.field(lambda p: p.allow_dylint_crates)),
            ),
            JobGateExpectation(
                "build-linux-x64",
                when_gated(PRE_BUILD_GATE.field(lambda p: p.allow_build_linux_x64)),
            ),
            JobGateExpectation(
                "test-linux-x64-unit",
                when_gated(POST_LINUX_BUILD_GATE.field(lambda p: p.allow_unit)),
            ),
            JobGateExpectation(
                "test-linux-x64-integration",
                when_gated(POST_LINUX_BUILD_GATE.field(lambda p: p.allow_integration)),
            ),
            JobGateExpectation(
                "test-linux-x64-harness",
                when_gated(POST_LINUX_BUILD_GATE.field(lambda p: p.allow_harness)),
            ),
            JobGateExpectation(
                "build-windows-x64",
                when_gated(PRE_BUILD_GATE.field(lambda p: p.allow_build_windows_x64)),
            ),
            JobGateExpectation(
                "build-macos-arm",
                when_gated(PRE_BUILD_GATE.field(lambda p: p.allow_build_macos_arm)),
            ),
            JobGateExpectation(
                "test-macos-arm",
                when_gated(POST_MACOS_ARM_GATE.field(lambda p: p.allow_test_macos_arm)),
            ),
            JobGateExpectation(
                "build-linux-arm",
                when_gated(PRE_BUILD_GATE.field(lambda p: p.allow_build_linux_arm)),
            ),
            JobGateExpectation(
                "build-windows-arm",
                when_gated(PRE_BUILD_GATE.field(lambda p: p.allow_build_windows_arm)),
            ),
            JobGateExpectation(
                "build-macos-x64",
                when_gated(PRE_BUILD_GATE.field(lambda p: p.allow_build_macos_x64)),
            ),
            JobGateExpectation(
                "auto-tag", when_gated(CI_OK_PLAN.field(lambda p: p.allow_auto_tag))
            ),
            JobGateExpectation(
                "nightly-report",
                when_gated(CI_PLAN.field(lambda p: p.run_nightly_report)),
            ),
            JobGateExpectation(
                "release-drift-alarm",
                when_plan(CI_PLAN.field(lambda p: p.run_release_drift_alarm)),
            ),
            JobGateExpectation(
                "queue-cache-janitor",
                when_gated(CI_PLAN.field(lambda p: p.run_queue_cache_janitor)),
            ),
        ),
        with_inputs=(
            WithInputExpectation(
                "build-linux-x64",
                "run-unit-tests",
                PRE_BUILD_GATE.field(lambda p: p.run_inline_unit_tests).as_gha(),
            ),
            WithInputExpectation(
                "build-linux-x64",
                "publish-bundle",
                PRE_BUILD_GATE.field(lambda p: p.publish_linux_x64_bundle).as_gha(),
            ),
            WithInputExpectation(
                "build-linux-x64",
                "runner-labels",
                PRE_BUILD_GATE.field(lambda p: p.linux_x64).as_gha(),
            ),
            WithInputExpectation(
                "test-linux-x64-unit",
                "timeout-minutes",
                POST_LINUX_BUILD_GATE.field(lambda p: p.timeout_unit).as_gha(),
            ),
            WithInputExpectation(
                "test-linux-x64-integration",
                "runner-labels",
                POST_LINUX_BUILD_GATE.field(lambda p: p.integration_runner).as_gha(),
            ),
            WithInputExpectation(
                "test-linux-x64-integration",
                "timeout-minutes",
                POST_LINUX_BUILD_GATE.field(lambda p: p.timeout_integration).as_gha(),
            ),
            WithInputExpectation(
                "test-linux-x64-harness",
                "runner-labels",
                POST_LINUX_BUILD_GATE.field(lambda p: p.harness_runner).as_gha(),
            ),
            WithInputExpectation(
                "test-linux-x64-harness",
                "timeout-minutes",
                POST_LINUX_BUILD_GATE.field(lambda p: p.timeout_harness).as_gha(),
            ),
            WithInputExpectation(
                "test-macos-arm",
                "timeout-minutes",
                POST_MACOS_ARM_GATE.field(lambda p: p.timeout_macos_arm).as_gha(),
            ),
        ),
    )


def check_workflow_drift(workflow_path: Path = DEFAULT_WORKFLOW) -> DriftReport:
    contract = build_contract()
    if not workflow_path.is_file():
        return DriftReport(False, str(workflow_path), (f"workflow not found: {workflow_path}",))

    text = workflow_path.read_text(encoding="utf-8")
    jobs = extract_jobs(text)
    issues: list[str] = []
    check_planners(issues, jobs, contract.planners)
    check_gates_and_inputs(issues, jobs, contract.job_gates, contract.with_inputs)

    for legacy in find_legacy_flat_bools(text):
        issues.append(f"legacy flat string-boolean gate still present: {legacy!r}")

    return DriftReport(in_sync=not issues, path=str(workflow_path), issues=tuple(issues))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", default=True)
    parser.add_argument("--workflow", type=Path, default=DEFAULT_WORKFLOW)
    args = parser.parse_args(argv)
    report = check_workflow_drift(args.workflow)
    if not report.in_sync:
        print(f"error: {report.path} drifted from CiPlan typed workflow spec:")
        for issue in report.issues:
            print(f"  - {issue}")
        return 1
    print(f"ci_workflow_spec: {report.path} is in sync (0 drift issues).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
