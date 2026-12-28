# pyright: strict
"""Typed Workflow Gate Spec & `--check` drift verifier for `auto-release.yml` (#3548).

Usage:
    python ci/auto_release_workflow_spec.py --check
"""

from __future__ import annotations

import argparse
import sys
from dataclasses import dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from ci.release_plan import (  # noqa: E402
    CandidateAcceptanceGatePlan,
    PoolReleasePlan,
    PostAcceptanceGatePlan,
    PostCandidateCatalogGatePlan,
    PostDeployGatePlan,
    PostPromoteGatePlan,
    PostVerifyGatePlan,
    PreCandidateGatePlan,
    PreCandidateInstallerGatePlan,
    PreMatrixGatePlan,
    PrePromoteGatePlan,
    PrePublishedInstallerGatePlan,
    PrePublishPypiGatePlan,
    PrePublishReleaseGatePlan,
    PreRetryGatePlan,
    PreSignGatePlan,
    PreSmokeGatePlan,
    ReleasePlan,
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

DEFAULT_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "auto-release.yml"
RELEASE_PLAN_REL = "ci/release_plan.py"

RELEASE_PLAN: PlanRef[ReleasePlan] = plan_ref(
    "preflight", ReleasePlan, script_path=RELEASE_PLAN_REL
)
PRE_MATRIX_GATE: PlanRef[PreMatrixGatePlan] = plan_ref(
    "pre-matrix-gate", PreMatrixGatePlan, script_path=RELEASE_PLAN_REL
)
PRE_BUILD_GATE: PlanRef[PoolReleasePlan] = plan_ref(
    "pre-build-gate", PoolReleasePlan, script_path=RELEASE_PLAN_REL
)
PRE_SIGN_GATE: PlanRef[PreSignGatePlan] = plan_ref(
    "pre-sign-gate", PreSignGatePlan, script_path=RELEASE_PLAN_REL
)
PRE_SMOKE_GATE: PlanRef[PreSmokeGatePlan] = plan_ref(
    "pre-smoke-gate", PreSmokeGatePlan, script_path=RELEASE_PLAN_REL
)
PRE_PUBLISH_RELEASE_GATE: PlanRef[PrePublishReleaseGatePlan] = plan_ref(
    "pre-publish-release-gate", PrePublishReleaseGatePlan, script_path=RELEASE_PLAN_REL
)
PRE_CANDIDATE_GATE: PlanRef[PreCandidateGatePlan] = plan_ref(
    "pre-candidate-gate", PreCandidateGatePlan, script_path=RELEASE_PLAN_REL
)
POST_CANDIDATE_CATALOG_GATE: PlanRef[PostCandidateCatalogGatePlan] = plan_ref(
    "post-candidate-catalog-gate", PostCandidateCatalogGatePlan, script_path=RELEASE_PLAN_REL
)
PRE_CANDIDATE_INSTALLER_GATE: PlanRef[PreCandidateInstallerGatePlan] = plan_ref(
    "pre-candidate-installer-gate", PreCandidateInstallerGatePlan, script_path=RELEASE_PLAN_REL
)
CANDIDATE_ACCEPTANCE_GATE: PlanRef[CandidateAcceptanceGatePlan] = plan_ref(
    "candidate-acceptance-gate", CandidateAcceptanceGatePlan, script_path=RELEASE_PLAN_REL
)
PRE_PUBLISH_PYPI_GATE: PlanRef[PrePublishPypiGatePlan] = plan_ref(
    "pre-publish-pypi-gate", PrePublishPypiGatePlan, script_path=RELEASE_PLAN_REL
)
PRE_PROMOTE_GATE: PlanRef[PrePromoteGatePlan] = plan_ref(
    "pre-promote-gate", PrePromoteGatePlan, script_path=RELEASE_PLAN_REL
)
POST_PROMOTE_GATE: PlanRef[PostPromoteGatePlan] = plan_ref(
    "post-promote-gate", PostPromoteGatePlan, script_path=RELEASE_PLAN_REL
)
POST_DEPLOY_GATE: PlanRef[PostDeployGatePlan] = plan_ref(
    "post-deploy-gate", PostDeployGatePlan, script_path=RELEASE_PLAN_REL
)
PRE_PUBLISHED_INSTALLER_GATE: PlanRef[PrePublishedInstallerGatePlan] = plan_ref(
    "pre-published-installer-gate", PrePublishedInstallerGatePlan, script_path=RELEASE_PLAN_REL
)
POST_VERIFY_GATE: PlanRef[PostVerifyGatePlan] = plan_ref(
    "post-verify-gate", PostVerifyGatePlan, script_path=RELEASE_PLAN_REL
)
PRE_RETRY_GATE: PlanRef[PreRetryGatePlan] = plan_ref(
    "pre-retry-gate", PreRetryGatePlan, script_path=RELEASE_PLAN_REL
)
POST_ACCEPTANCE_GATE: PlanRef[PostAcceptanceGatePlan] = plan_ref(
    "post-acceptance-gate", PostAcceptanceGatePlan, script_path=RELEASE_PLAN_REL
)


@dataclass(frozen=True)
class AutoReleaseWorkflowContract:
    planners: tuple[PlannerBindingExpectation, ...]
    job_gates: tuple[JobGateExpectation, ...]
    with_inputs: tuple[WithInputExpectation, ...]


def build_contract() -> AutoReleaseWorkflowContract:
    return AutoReleaseWorkflowContract(
        planners=(
            PlannerBindingExpectation(
                "preflight", RELEASE_PLAN.binding(), "${{ steps.plan.outputs.plan }}"
            ),
            PlannerBindingExpectation(
                "pre-matrix-gate", PRE_MATRIX_GATE.binding(), "${{ steps.gate.outputs.plan }}"
            ),
            PlannerBindingExpectation(
                "pre-build-gate", PRE_BUILD_GATE.binding(), "${{ steps.gate.outputs.plan }}"
            ),
            PlannerBindingExpectation(
                "pre-sign-gate", PRE_SIGN_GATE.binding(), "${{ steps.gate.outputs.plan }}"
            ),
            PlannerBindingExpectation(
                "pre-smoke-gate", PRE_SMOKE_GATE.binding(), "${{ steps.gate.outputs.plan }}"
            ),
            PlannerBindingExpectation(
                "pre-publish-release-gate",
                PRE_PUBLISH_RELEASE_GATE.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
            PlannerBindingExpectation(
                "pre-candidate-gate",
                PRE_CANDIDATE_GATE.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
            PlannerBindingExpectation(
                "post-candidate-catalog-gate",
                POST_CANDIDATE_CATALOG_GATE.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
            PlannerBindingExpectation(
                "pre-candidate-installer-gate",
                PRE_CANDIDATE_INSTALLER_GATE.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
            PlannerBindingExpectation(
                "candidate-acceptance-gate",
                CANDIDATE_ACCEPTANCE_GATE.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
            PlannerBindingExpectation(
                "pre-publish-pypi-gate",
                PRE_PUBLISH_PYPI_GATE.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
            PlannerBindingExpectation(
                "pre-promote-gate", PRE_PROMOTE_GATE.binding(), "${{ steps.gate.outputs.plan }}"
            ),
            PlannerBindingExpectation(
                "post-promote-gate", POST_PROMOTE_GATE.binding(), "${{ steps.gate.outputs.plan }}"
            ),
            PlannerBindingExpectation(
                "post-deploy-gate", POST_DEPLOY_GATE.binding(), "${{ steps.gate.outputs.plan }}"
            ),
            PlannerBindingExpectation(
                "pre-published-installer-gate",
                PRE_PUBLISHED_INSTALLER_GATE.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
            PlannerBindingExpectation(
                "post-verify-gate", POST_VERIFY_GATE.binding(), "${{ steps.gate.outputs.plan }}"
            ),
            PlannerBindingExpectation(
                "pre-retry-gate", PRE_RETRY_GATE.binding(), "${{ steps.gate.outputs.plan }}"
            ),
            PlannerBindingExpectation(
                "post-acceptance-gate",
                POST_ACCEPTANCE_GATE.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
        ),
        job_gates=(
            JobGateExpectation(
                "full-ci-gate", when_plan(RELEASE_PLAN.field(lambda p: p.run_full_ci_gate))
            ),
            JobGateExpectation(
                "snapshot-public",
                when_gated(PRE_MATRIX_GATE.field(lambda p: p.allow_snapshot_public)),
            ),
            JobGateExpectation(
                "release-matrix",
                when_gated(PRE_MATRIX_GATE.field(lambda p: p.allow_release_matrix)),
            ),
            JobGateExpectation(
                "pool-release",
                when_gated(PRE_MATRIX_GATE.field(lambda p: p.allow_pool_release)),
            ),
            JobGateExpectation("build", when_gated(PRE_BUILD_GATE.field(lambda p: p.allow_build))),
            JobGateExpectation(
                "build-static-musl",
                when_gated(PRE_BUILD_GATE.field(lambda p: p.allow_static_musl)),
            ),
            JobGateExpectation(
                "windows-signature-smoke",
                when_gated(PRE_SIGN_GATE.field(lambda p: p.allow_windows_signature_smoke)),
            ),
            JobGateExpectation(
                "sign-macos", when_gated(PRE_SIGN_GATE.field(lambda p: p.allow_sign_macos))
            ),
            JobGateExpectation(
                "verify-static-musl-arm64",
                when_gated(PRE_SIGN_GATE.field(lambda p: p.allow_verify_static_musl_arm64)),
            ),
            JobGateExpectation(
                "wheel-smoke", when_gated(PRE_SMOKE_GATE.field(lambda p: p.allow_wheel_smoke))
            ),
            JobGateExpectation(
                "macos-release-attest",
                when_gated(PRE_SMOKE_GATE.field(lambda p: p.allow_macos_release_attest)),
            ),
            JobGateExpectation(
                "publish-release",
                when_gated(PRE_PUBLISH_RELEASE_GATE.field(lambda p: p.allow_publish_release)),
            ),
            JobGateExpectation(
                "publish-candidate-catalog",
                when_gated(PRE_CANDIDATE_GATE.field(lambda p: p.allow_publish_candidate_catalog)),
            ),
            JobGateExpectation(
                "verify-candidate-public",
                when_gated(
                    POST_CANDIDATE_CATALOG_GATE.field(lambda p: p.allow_verify_candidate_public)
                ),
            ),
            JobGateExpectation(
                "verify-candidate-installer",
                when_gated(
                    PRE_CANDIDATE_INSTALLER_GATE.field(lambda p: p.allow_verify_candidate_installer)
                ),
            ),
            JobGateExpectation(
                "candidate-acceptance-gate",
                when_gated(RELEASE_PLAN.field(lambda p: p.run_full_ci_gate)),
            ),
            JobGateExpectation(
                "verify-prior-public",
                when_gated(CANDIDATE_ACCEPTANCE_GATE.field(lambda p: p.allow_verify_prior_public)),
            ),
            JobGateExpectation(
                "publish-pypi",
                when_gated(PRE_PUBLISH_PYPI_GATE.field(lambda p: p.allow_publish_pypi)),
            ),
            JobGateExpectation(
                "promote-release",
                when_gated(PRE_PROMOTE_GATE.field(lambda p: p.allow_promote_release)),
            ),
            JobGateExpectation(
                "build-install-site",
                when_gated(POST_PROMOTE_GATE.field(lambda p: p.allow_build_install_site)),
            ),
            JobGateExpectation(
                "verify-promoted-public",
                when_gated(POST_DEPLOY_GATE.field(lambda p: p.allow_verify_promoted_public)),
            ),
            JobGateExpectation(
                "verify-published-installer",
                when_gated(
                    PRE_PUBLISHED_INSTALLER_GATE.field(lambda p: p.allow_verify_published_installer)
                ),
            ),
            JobGateExpectation(
                "check-published-installer-provisioning",
                when_gated(POST_VERIFY_GATE.field(lambda p: p.allow_check_provisioning)),
            ),
            JobGateExpectation(
                "retry-published-installer",
                when_gated(PRE_RETRY_GATE.field(lambda p: p.allow_retry_published_installer)),
            ),
            JobGateExpectation(
                "released-acceptance-gate",
                when_gated(RELEASE_PLAN.field(lambda p: p.run_full_ci_gate)),
            ),
            JobGateExpectation(
                "notify-stable-release",
                when_gated(POST_ACCEPTANCE_GATE.field(lambda p: p.allow_notify_stable_release)),
            ),
            JobGateExpectation(
                "rollback-public",
                when_gated(POST_ACCEPTANCE_GATE.field(lambda p: p.allow_rollback_public)),
            ),
        ),
        with_inputs=(
            WithInputExpectation(
                "full-ci-gate",
                "candidate_sha",
                RELEASE_PLAN.field(lambda p: p.candidate_sha).as_gha(),
            ),
            WithInputExpectation(
                "build",
                "runner-labels",
                PRE_BUILD_GATE.field(lambda p: p.build_runner_labels).as_gha(),
            ),
            WithInputExpectation(
                "build",
                "save-cache",
                PRE_BUILD_GATE.field(lambda p: p.build_save_cache).as_gha(),
            ),
            WithInputExpectation(
                "build-static-musl",
                "runner-labels",
                PRE_BUILD_GATE.field(lambda p: p.static_musl_runner_labels).as_gha(),
            ),
            WithInputExpectation(
                "build-static-musl",
                "save-cache",
                PRE_BUILD_GATE.field(lambda p: p.static_musl_save_cache).as_gha(),
            ),
            WithInputExpectation(
                "wheel-smoke",
                "timeout-minutes",
                PRE_SMOKE_GATE.field(lambda p: p.wheel_smoke_timeout).as_gha(),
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
        print(f"error: {report.path} drifted from auto-release typed workflow spec:")
        for issue in report.issues:
            print(f"  - {issue}")
        return 1
    print(f"auto_release_workflow_spec: {report.path} is in sync (0 drift issues).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
