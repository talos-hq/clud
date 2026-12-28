# pyright: strict
"""Typed Workflow Gate Spec & `--check` drift verifier for `installer-check.yml` (#3548).

Usage:
    python ci/installer_workflow_spec.py --check
"""

from __future__ import annotations

import argparse
import sys
from dataclasses import dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from ci.installer_plan import (  # noqa: E402
    CandidateCatalogGatePlan,
    CandidateGatePlan,
    InstallerPlan,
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

DEFAULT_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "installer-check.yml"
INSTALLER_PLAN_REL = "ci/installer_plan.py"

INSTALLER_PLAN: PlanRef[InstallerPlan] = plan_ref(
    "plan", InstallerPlan, script_path=INSTALLER_PLAN_REL
)
CANDIDATE_BUILD_GATE: PlanRef[CandidateGatePlan] = plan_ref(
    "candidate-build-gate", CandidateGatePlan, script_path=INSTALLER_PLAN_REL
)
CANDIDATE_CATALOG_GATE: PlanRef[CandidateCatalogGatePlan] = plan_ref(
    "candidate-catalog-gate", CandidateCatalogGatePlan, script_path=INSTALLER_PLAN_REL
)


@dataclass(frozen=True)
class InstallerWorkflowContract:
    planners: tuple[PlannerBindingExpectation, ...]
    job_gates: tuple[JobGateExpectation, ...]
    with_inputs: tuple[WithInputExpectation, ...]


def build_contract() -> InstallerWorkflowContract:
    run_candidate = INSTALLER_PLAN.field(lambda p: p.run_candidate_lanes)
    run_public = INSTALLER_PLAN.field(lambda p: p.run_public_lanes)
    run_public_macos = INSTALLER_PLAN.field(lambda p: p.run_public_macos)
    run_catalog_unit = INSTALLER_PLAN.field(lambda p: p.run_catalog_unit_suite)
    source_ref = INSTALLER_PLAN.field(lambda p: p.source_ref)

    allow_catalog = when_gated(CANDIDATE_BUILD_GATE.field(lambda p: p.allow_candidate_catalog))
    allow_dsh = when_gated(CANDIDATE_BUILD_GATE.field(lambda p: p.allow_candidate_dsh))
    allow_hosts = when_gated(CANDIDATE_CATALOG_GATE.field(lambda p: p.allow_candidate_hosts))
    public_gate = when_gated(run_public)
    catalog_unit_gate = when_gated(run_catalog_unit)

    return InstallerWorkflowContract(
        planners=(
            PlannerBindingExpectation(
                "plan", INSTALLER_PLAN.binding(), "${{ steps.plan.outputs.plan }}"
            ),
            PlannerBindingExpectation(
                "candidate-build-gate",
                CANDIDATE_BUILD_GATE.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
            PlannerBindingExpectation(
                "candidate-catalog-gate",
                CANDIDATE_CATALOG_GATE.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
        ),
        job_gates=(
            JobGateExpectation("candidate-build", when_plan(run_candidate)),
            JobGateExpectation("candidate-catalog", allow_catalog),
            JobGateExpectation("candidate-host", allow_hosts),
            JobGateExpectation("candidate-nixos", allow_hosts),
            JobGateExpectation("candidate-distros", allow_hosts),
            JobGateExpectation("candidate-dsh", allow_dsh),
            JobGateExpectation("candidate-aggregate", when_gated(run_candidate)),
            JobGateExpectation("public-host", public_gate),
            JobGateExpectation("public-host-macos", when_gated(run_public_macos)),
            JobGateExpectation("public-nixos", public_gate),
            JobGateExpectation("public-distros", public_gate),
            JobGateExpectation("catalog-unit", catalog_unit_gate),
            JobGateExpectation("resolver-unit", catalog_unit_gate),
            JobGateExpectation("catalog-site", catalog_unit_gate),
            JobGateExpectation("installer-acceptance", public_gate),
        ),
        with_inputs=(WithInputExpectation("candidate-build", "source_ref", source_ref.as_gha()),),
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
        print(f"error: {report.path} drifted from InstallerPlan typed workflow spec:")
        for issue in report.issues:
            print(f"  - {issue}")
        return 1
    print(f"installer_workflow_spec: {report.path} is in sync (0 drift issues).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
