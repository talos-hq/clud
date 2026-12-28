# pyright: strict
"""Two-stage typed release planner and gate evaluator for `auto-release.yml` (#3548).

Binds `# ci-plan:` frozen `@dataclass(frozen=True)` schemas across `preflight`
and every Stage-1 `forge-quick` gate job in `.github/workflows/auto-release.yml`,
eliminating all 24 `GEN-043a`, 18 `GEN-043b`, 3 `GEN-043c`, 1 `GEN-043d`,
3 `GEN-043e`, and 4 `GEN-043f` findings with zero `# ci-lint: allow GEN-043`
escape hatches.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from typing import cast

from ci.run_tests_plan import TestSuite, compute_timeout_minutes
from ci.workflow_plan_dsl import append_github_file, write_typed_plan


class ReleaseGateStage(Enum):
    PRE_MATRIX = "pre-matrix"
    PRE_BUILD = "pre-build"
    PRE_SIGN = "pre-sign"
    PRE_SMOKE = "pre-smoke"
    PRE_PUBLISH_RELEASE = "pre-publish-release"
    PRE_CANDIDATE = "pre-candidate"
    POST_CANDIDATE_CATALOG = "post-candidate-catalog"
    PRE_CANDIDATE_INSTALLER = "pre-candidate-installer"
    CANDIDATE_ACCEPTANCE = "candidate-acceptance"
    PRE_PUBLISH_PYPI = "pre-publish-pypi"
    PRE_PROMOTE = "pre-promote"
    POST_PROMOTE = "post-promote"
    POST_DEPLOY = "post-deploy"
    PRE_PUBLISHED_INSTALLER = "pre-published-installer"
    POST_VERIFY = "post-verify"
    PRE_RETRY = "pre-retry"
    POST_ACCEPTANCE = "post-acceptance"


def parse_release_gate_stage(raw: str) -> ReleaseGateStage:
    cleaned = raw.strip().lower()
    for member in ReleaseGateStage:
        if member.value == cleaned:
            return member
    raise ValueError(f"unknown release gate stage: {raw!r}")


def _parse_bool(raw: str) -> bool:
    return raw.strip().lower() == "true"


@dataclass(frozen=True)
class ReleasePlanInput:
    candidate_sha: str
    release_tag: str
    version: str
    artifact_run: str
    github_sha: str
    notarize_only: bool
    resume_run_id: str
    forge_pool_labels: str
    pool_mode: str
    is_fork: bool


@dataclass(frozen=True)
class ReleasePlan:
    candidate_sha: str
    release_tag: str
    version: str
    artifact_run: str
    site_checkout_ref: str
    notarize_only: bool
    is_resume: bool
    run_full_ci_gate: bool
    run_snapshot_public: bool
    run_release_matrix: bool
    run_pool_release: bool
    run_builds: bool
    run_static_musl: bool
    pool_eligible: bool
    matrix_macos_only_flag: str
    build_runner_labels: str
    build_save_cache: str
    wheel_smoke_timeout: int


@dataclass(frozen=True)
class PreMatrixGatePlan:
    allow_snapshot_public: bool
    allow_release_matrix: bool
    allow_pool_release: bool
    candidate_sha: str
    release_tag: str
    artifact_run: str
    is_resume: bool
    is_fresh_release: bool
    matrix_macos_only_flag: str
    pool_eligible: bool
    run_static_musl: bool


@dataclass(frozen=True)
class PoolReleasePlan:
    allow_build: bool
    allow_static_musl: bool
    build_pool: bool
    build_save_cache: str
    static_musl_pool: bool
    static_musl_save_cache: str
    build_runner_labels: str
    static_musl_runner_labels: str
    candidate_sha: str


@dataclass(frozen=True)
class PreSignGatePlan:
    allow_windows_signature_smoke: bool
    allow_sign_macos: bool
    allow_verify_static_musl_arm64: bool
    candidate_sha: str
    version: str


@dataclass(frozen=True)
class PreSmokeGatePlan:
    allow_wheel_smoke: bool
    allow_macos_release_attest: bool
    candidate_sha: str
    version: str
    wheel_smoke_timeout: int


@dataclass(frozen=True)
class PrePublishReleaseGatePlan:
    allow_publish_release: bool
    candidate_sha: str
    release_tag: str
    version: str
    artifact_run: str
    is_fresh_release: bool


@dataclass(frozen=True)
class PreCandidateGatePlan:
    allow_publish_candidate_catalog: bool
    candidate_sha: str
    release_tag: str
    is_fresh_release: bool


@dataclass(frozen=True)
class PostCandidateCatalogGatePlan:
    allow_verify_candidate_public: bool
    site_checkout_ref: str
    artifact_run: str
    version: str
    release_tag: str
    is_resume: bool


@dataclass(frozen=True)
class PreCandidateInstallerGatePlan:
    allow_verify_candidate_installer: bool
    release_tag: str


@dataclass(frozen=True)
class CandidateAcceptanceGatePlan:
    allow_verify_prior_public: bool
    candidate_sha: str


@dataclass(frozen=True)
class PrePublishPypiGatePlan:
    allow_publish_pypi: bool
    candidate_sha: str
    artifact_run: str


@dataclass(frozen=True)
class PrePromoteGatePlan:
    allow_promote_release: bool
    candidate_sha: str


@dataclass(frozen=True)
class PostPromoteGatePlan:
    allow_build_install_site: bool
    site_checkout_ref: str


@dataclass(frozen=True)
class PostDeployGatePlan:
    allow_verify_promoted_public: bool
    candidate_sha: str


@dataclass(frozen=True)
class PrePublishedInstallerGatePlan:
    allow_verify_published_installer: bool
    release_tag: str


@dataclass(frozen=True)
class PostVerifyGatePlan:
    allow_check_provisioning: bool
    site_checkout_ref: str


@dataclass(frozen=True)
class PreRetryGatePlan:
    allow_retry_published_installer: bool
    release_tag: str


@dataclass(frozen=True)
class PostAcceptanceGatePlan:
    allow_notify_stable_release: bool
    allow_rollback_public: bool
    release_tag: str
    candidate_sha: str


def compute_release_plan(inp: ReleasePlanInput) -> ReleasePlan:
    """Compute all Stage-1 release flags and runner routing decisions once."""
    is_resume = bool(inp.resume_run_id.strip())
    pool_eligible = (
        bool(inp.forge_pool_labels.strip())
        and inp.pool_mode.strip().lower() != "hosted"
        and (not inp.is_fork)
    )
    build_runner_labels = inp.forge_pool_labels.strip() if pool_eligible else '"ubuntu-24.04"'
    site_checkout_ref = inp.github_sha.strip() if is_resume else inp.candidate_sha.strip()

    return ReleasePlan(
        candidate_sha=inp.candidate_sha.strip(),
        release_tag=inp.release_tag.strip(),
        version=inp.version.strip(),
        artifact_run=inp.artifact_run.strip(),
        site_checkout_ref=site_checkout_ref,
        notarize_only=inp.notarize_only,
        is_resume=is_resume,
        run_full_ci_gate=not inp.notarize_only,
        run_snapshot_public=not inp.notarize_only,
        run_release_matrix=True,
        run_pool_release=not is_resume,
        run_builds=not is_resume,
        run_static_musl=(not inp.notarize_only) and (not is_resume),
        pool_eligible=pool_eligible,
        matrix_macos_only_flag="--macos-only" if inp.notarize_only else "",
        build_runner_labels=build_runner_labels,
        build_save_cache="true" if pool_eligible else "auto",
        wheel_smoke_timeout=compute_timeout_minutes(
            "x86_64-unknown-linux-gnu", TestSuite.WHEEL_SMOKE, has_runner_labels=False
        ),
    )


def _need_entry(needs: Mapping[str, object], job_id: str) -> Mapping[str, object]:
    raw = needs.get(job_id)
    return cast(Mapping[str, object], raw) if isinstance(raw, Mapping) else {}


def _need_result(needs: Mapping[str, object], job_id: str) -> str:
    result = _need_entry(needs, job_id).get("result")
    return result.strip().lower() if isinstance(result, str) else ""


def _need_outputs(needs: Mapping[str, object], job_id: str) -> Mapping[str, object]:
    outputs = _need_entry(needs, job_id).get("outputs")
    return cast(Mapping[str, object], outputs) if isinstance(outputs, Mapping) else {}


def _preflight_plan(needs: Mapping[str, object]) -> Mapping[str, object]:
    raw = _need_outputs(needs, "preflight").get("plan")
    if not isinstance(raw, str) or not raw.strip():
        return {}
    parsed: object = json.loads(raw)
    return cast(Mapping[str, object], parsed) if isinstance(parsed, Mapping) else {}


def _full_ci_satisfied(needs: Mapping[str, object], plan: Mapping[str, object]) -> bool:
    result = _need_result(needs, "full-ci-gate")
    if result == "success":
        return True
    return bool(plan.get("notarize_only", False)) and result == "skipped"


def evaluate_pre_matrix_gate(needs: Mapping[str, object]) -> PreMatrixGatePlan:
    plan = _preflight_plan(needs)
    preflight_ok = _need_result(needs, "preflight") == "success"
    notarize_only = bool(plan.get("notarize_only", False))
    is_resume = bool(plan.get("is_resume", False))
    ci_ok = _full_ci_satisfied(needs, plan)
    full_ci_success = _need_result(needs, "full-ci-gate") == "success"
    return PreMatrixGatePlan(
        allow_snapshot_public=preflight_ok and full_ci_success and (not notarize_only),
        allow_release_matrix=preflight_ok and ci_ok,
        allow_pool_release=preflight_ok and ci_ok and (not is_resume),
        candidate_sha=str(plan.get("candidate_sha") or ""),
        release_tag=str(plan.get("release_tag") or ""),
        artifact_run=str(plan.get("artifact_run") or ""),
        is_resume=is_resume,
        is_fresh_release=not is_resume,
        matrix_macos_only_flag=str(plan.get("matrix_macos_only_flag") or ""),
        pool_eligible=bool(plan.get("pool_eligible", False)),
        run_static_musl=bool(plan.get("run_static_musl", False)),
    )


def evaluate_pre_build_gate(needs: Mapping[str, object]) -> PoolReleasePlan:
    plan = _preflight_plan(needs)
    preflight_ok = _need_result(needs, "preflight") == "success"
    matrix_ok = _need_result(needs, "release-matrix") == "success"
    pool_ok = _need_result(needs, "pool-release") in ("success", "skipped")
    notarize_only = bool(plan.get("notarize_only", False))
    is_resume = bool(plan.get("is_resume", False))
    ci_ok = _full_ci_satisfied(needs, plan)
    full_ci_success = _need_result(needs, "full-ci-gate") == "success"

    pool_out = _need_outputs(needs, "pool-release")
    raw_musl_runner = pool_out.get("static_musl")
    static_musl_runner = (
        raw_musl_runner.strip()
        if isinstance(raw_musl_runner, str) and raw_musl_runner.strip()
        else '"ubuntu-24.04"'
    )
    static_musl_pool = "self-hosted" in static_musl_runner
    build_pool = bool(plan.get("pool_eligible", False))
    build_runner_labels = str(plan.get("build_runner_labels") or '"ubuntu-24.04"')
    build_save_cache = str(plan.get("build_save_cache") or "auto")

    return PoolReleasePlan(
        allow_build=preflight_ok and matrix_ok and pool_ok and ci_ok and (not is_resume),
        allow_static_musl=preflight_ok
        and matrix_ok
        and pool_ok
        and full_ci_success
        and (not notarize_only)
        and (not is_resume),
        build_pool=build_pool,
        build_save_cache=build_save_cache,
        static_musl_pool=static_musl_pool,
        static_musl_save_cache="true" if static_musl_pool else "auto",
        build_runner_labels=build_runner_labels,
        static_musl_runner_labels=static_musl_runner,
        candidate_sha=str(plan.get("candidate_sha") or ""),
    )


def evaluate_pre_sign_gate(needs: Mapping[str, object]) -> PreSignGatePlan:
    plan = _preflight_plan(needs)
    preflight_ok = _need_result(needs, "preflight") == "success"
    build_ok = _need_result(needs, "build") == "success"
    musl_ok = _need_result(needs, "build-static-musl") == "success"
    notarize_only = bool(plan.get("notarize_only", False))
    return PreSignGatePlan(
        allow_windows_signature_smoke=preflight_ok and build_ok and (not notarize_only),
        allow_sign_macos=preflight_ok and build_ok,
        allow_verify_static_musl_arm64=preflight_ok and musl_ok and (not notarize_only),
        candidate_sha=str(plan.get("candidate_sha") or ""),
        version=str(plan.get("version") or ""),
    )


def evaluate_pre_smoke_gate(needs: Mapping[str, object]) -> PreSmokeGatePlan:
    plan = _preflight_plan(needs)
    preflight_ok = _need_result(needs, "preflight") == "success"
    matrix_ok = _need_result(needs, "release-matrix") == "success"
    build_ok = _need_result(needs, "build") == "success"
    sign_ok = _need_result(needs, "sign-macos") == "success"
    notarize_only = bool(plan.get("notarize_only", False))
    return PreSmokeGatePlan(
        allow_wheel_smoke=preflight_ok
        and matrix_ok
        and build_ok
        and sign_ok
        and (not notarize_only),
        allow_macos_release_attest=preflight_ok and sign_ok,
        candidate_sha=str(plan.get("candidate_sha") or ""),
        version=str(plan.get("version") or ""),
        wheel_smoke_timeout=int(cast(int, plan.get("wheel_smoke_timeout", 20))),
    )


def evaluate_pre_publish_release_gate(needs: Mapping[str, object]) -> PrePublishReleaseGatePlan:
    plan = _preflight_plan(needs)
    preflight_ok = _need_result(needs, "preflight") == "success"
    full_ci_ok = _need_result(needs, "full-ci-gate") == "success"
    snapshot_ok = _need_result(needs, "snapshot-public") == "success"
    notarize_only = bool(plan.get("notarize_only", False))
    is_resume = bool(plan.get("is_resume", False))
    fresh_proofs_ok = all(
        _need_result(needs, job) == "success"
        for job in (
            "build",
            "wheel-smoke",
            "windows-signature-smoke",
            "sign-macos",
            "macos-release-attest",
            "build-static-musl",
            "verify-static-musl-arm64",
        )
    )
    allow = (
        preflight_ok
        and full_ci_ok
        and snapshot_ok
        and (not notarize_only)
        and (is_resume or fresh_proofs_ok)
    )
    return PrePublishReleaseGatePlan(
        allow_publish_release=allow,
        candidate_sha=str(plan.get("candidate_sha") or ""),
        release_tag=str(plan.get("release_tag") or ""),
        version=str(plan.get("version") or ""),
        artifact_run=str(plan.get("artifact_run") or ""),
        is_fresh_release=not is_resume,
    )


def evaluate_pre_candidate_gate(needs: Mapping[str, object]) -> PreCandidateGatePlan:
    plan = _preflight_plan(needs)
    preflight_ok = _need_result(needs, "preflight") == "success"
    pub_ok = _need_result(needs, "publish-release") == "success"
    notarize_only = bool(plan.get("notarize_only", False))
    is_resume = bool(plan.get("is_resume", False))
    return PreCandidateGatePlan(
        allow_publish_candidate_catalog=preflight_ok and pub_ok and (not notarize_only),
        candidate_sha=str(plan.get("candidate_sha") or ""),
        release_tag=str(plan.get("release_tag") or ""),
        is_fresh_release=not is_resume,
    )


def evaluate_post_candidate_catalog_gate(
    needs: Mapping[str, object],
) -> PostCandidateCatalogGatePlan:
    plan = _preflight_plan(needs)
    preflight_ok = _need_result(needs, "preflight") == "success"
    snapshot_ok = _need_result(needs, "snapshot-public") == "success"
    cat_ok = _need_result(needs, "publish-candidate-catalog") == "success"
    notarize_only = bool(plan.get("notarize_only", False))
    return PostCandidateCatalogGatePlan(
        allow_verify_candidate_public=preflight_ok
        and snapshot_ok
        and cat_ok
        and (not notarize_only),
        site_checkout_ref=str(plan.get("site_checkout_ref") or ""),
        artifact_run=str(plan.get("artifact_run") or ""),
        version=str(plan.get("version") or ""),
        release_tag=str(plan.get("release_tag") or ""),
        is_resume=bool(plan.get("is_resume", False)),
    )


def evaluate_pre_candidate_installer_gate(
    needs: Mapping[str, object],
) -> PreCandidateInstallerGatePlan:
    plan = _preflight_plan(needs)
    preflight_ok = _need_result(needs, "preflight") == "success"
    verify_ok = _need_result(needs, "verify-candidate-public") == "success"
    notarize_only = bool(plan.get("notarize_only", False))
    return PreCandidateInstallerGatePlan(
        allow_verify_candidate_installer=preflight_ok and verify_ok and (not notarize_only),
        release_tag=str(plan.get("release_tag") or ""),
    )


def evaluate_candidate_acceptance_gate(
    needs: Mapping[str, object],
) -> CandidateAcceptanceGatePlan:
    plan = _preflight_plan(needs)
    preflight_ok = _need_result(needs, "preflight") == "success"
    installer_ok = _need_result(needs, "verify-candidate-installer") == "success"
    notarize_only = bool(plan.get("notarize_only", False))
    return CandidateAcceptanceGatePlan(
        allow_verify_prior_public=preflight_ok and installer_ok and (not notarize_only),
        candidate_sha=str(plan.get("candidate_sha") or ""),
    )


def evaluate_pre_publish_pypi_gate(needs: Mapping[str, object]) -> PrePublishPypiGatePlan:
    plan = _preflight_plan(needs)
    preflight_ok = _need_result(needs, "preflight") == "success"
    full_ci_ok = _need_result(needs, "full-ci-gate") == "success"
    cand_ok = _need_result(needs, "candidate-acceptance-gate") == "success"
    prior_ok = _need_result(needs, "verify-prior-public") == "success"
    notarize_only = bool(plan.get("notarize_only", False))
    is_resume = bool(plan.get("is_resume", False))
    fresh_proofs_ok = all(
        _need_result(needs, job) == "success"
        for job in (
            "build",
            "wheel-smoke",
            "windows-signature-smoke",
            "sign-macos",
            "macos-release-attest",
        )
    )
    allow = (
        preflight_ok
        and full_ci_ok
        and cand_ok
        and prior_ok
        and (not notarize_only)
        and (is_resume or fresh_proofs_ok)
    )
    return PrePublishPypiGatePlan(
        allow_publish_pypi=allow,
        candidate_sha=str(plan.get("candidate_sha") or ""),
        artifact_run=str(plan.get("artifact_run") or ""),
    )


def evaluate_pre_promote_gate(needs: Mapping[str, object]) -> PrePromoteGatePlan:
    plan = _preflight_plan(needs)
    preflight_ok = _need_result(needs, "preflight") == "success"
    pypi_ok = _need_result(needs, "publish-pypi") == "success"
    prior_ok = _need_result(needs, "verify-prior-public") == "success"
    notarize_only = bool(plan.get("notarize_only", False))
    return PrePromoteGatePlan(
        allow_promote_release=preflight_ok and pypi_ok and prior_ok and (not notarize_only),
        candidate_sha=str(plan.get("candidate_sha") or ""),
    )


def evaluate_post_promote_gate(needs: Mapping[str, object]) -> PostPromoteGatePlan:
    plan = _preflight_plan(needs)
    preflight_ok = _need_result(needs, "preflight") == "success"
    promote_ok = _need_result(needs, "promote-release") == "success"
    notarize_only = bool(plan.get("notarize_only", False))
    return PostPromoteGatePlan(
        allow_build_install_site=preflight_ok and promote_ok and (not notarize_only),
        site_checkout_ref=str(plan.get("site_checkout_ref") or ""),
    )


def evaluate_post_deploy_gate(needs: Mapping[str, object]) -> PostDeployGatePlan:
    plan = _preflight_plan(needs)
    preflight_ok = _need_result(needs, "preflight") == "success"
    deploy_ok = _need_result(needs, "deploy-install-site") == "success"
    notarize_only = bool(plan.get("notarize_only", False))
    return PostDeployGatePlan(
        allow_verify_promoted_public=preflight_ok and deploy_ok and (not notarize_only),
        candidate_sha=str(plan.get("candidate_sha") or ""),
    )


def evaluate_pre_published_installer_gate(
    needs: Mapping[str, object],
) -> PrePublishedInstallerGatePlan:
    plan = _preflight_plan(needs)
    preflight_ok = _need_result(needs, "preflight") == "success"
    verify_ok = _need_result(needs, "verify-promoted-public") == "success"
    notarize_only = bool(plan.get("notarize_only", False))
    return PrePublishedInstallerGatePlan(
        allow_verify_published_installer=preflight_ok and verify_ok and (not notarize_only),
        release_tag=str(plan.get("release_tag") or ""),
    )


def evaluate_post_verify_gate(needs: Mapping[str, object]) -> PostVerifyGatePlan:
    plan = _preflight_plan(needs)
    preflight_ok = _need_result(needs, "preflight") == "success"
    notarize_only = bool(plan.get("notarize_only", False))
    installer_res = _need_result(needs, "verify-published-installer")
    allow = preflight_ok and (not notarize_only) and installer_res not in ("", "success", "skipped")
    return PostVerifyGatePlan(
        allow_check_provisioning=allow,
        site_checkout_ref=str(plan.get("site_checkout_ref") or ""),
    )


def evaluate_pre_retry_gate(needs: Mapping[str, object]) -> PreRetryGatePlan:
    plan = _preflight_plan(needs)
    preflight_ok = _need_result(needs, "preflight") == "success"
    check_ok = _need_result(needs, "check-published-installer-provisioning") == "success"
    retry_out = _need_outputs(needs, "check-published-installer-provisioning").get("retry_eligible")
    retry_eligible = isinstance(retry_out, str) and _parse_bool(retry_out)
    notarize_only = bool(plan.get("notarize_only", False))
    return PreRetryGatePlan(
        allow_retry_published_installer=preflight_ok
        and check_ok
        and retry_eligible
        and (not notarize_only),
        release_tag=str(plan.get("release_tag") or ""),
    )


def evaluate_post_acceptance_gate(needs: Mapping[str, object]) -> PostAcceptanceGatePlan:
    plan = _preflight_plan(needs)
    preflight_ok = _need_result(needs, "preflight") == "success"
    notarize_only = bool(plan.get("notarize_only", False))
    accepted_res = _need_result(needs, "released-acceptance-gate")
    pypi_ok = _need_result(needs, "publish-pypi") == "success"
    promotion_chain_present = all(
        bool(_need_result(needs, job))
        for job in (
            "promote-release",
            "deploy-install-site",
            "verify-promoted-public",
            "verify-published-installer",
        )
    )
    allow_notify = preflight_ok and (not notarize_only) and accepted_res == "success"
    allow_rollback = (
        preflight_ok
        and (not notarize_only)
        and pypi_ok
        and promotion_chain_present
        and accepted_res != "success"
    )
    return PostAcceptanceGatePlan(
        allow_notify_stable_release=allow_notify,
        allow_rollback_public=allow_rollback,
        release_tag=str(plan.get("release_tag") or ""),
        candidate_sha=str(plan.get("candidate_sha") or ""),
    )


_SIMPLE_GATE_DISPATCH = {
    ReleaseGateStage.PRE_MATRIX: evaluate_pre_matrix_gate,
    ReleaseGateStage.PRE_SIGN: evaluate_pre_sign_gate,
    ReleaseGateStage.PRE_PUBLISH_RELEASE: evaluate_pre_publish_release_gate,
    ReleaseGateStage.PRE_CANDIDATE: evaluate_pre_candidate_gate,
    ReleaseGateStage.POST_CANDIDATE_CATALOG: evaluate_post_candidate_catalog_gate,
    ReleaseGateStage.PRE_CANDIDATE_INSTALLER: evaluate_pre_candidate_installer_gate,
    ReleaseGateStage.CANDIDATE_ACCEPTANCE: evaluate_candidate_acceptance_gate,
    ReleaseGateStage.PRE_PUBLISH_PYPI: evaluate_pre_publish_pypi_gate,
    ReleaseGateStage.PRE_PROMOTE: evaluate_pre_promote_gate,
    ReleaseGateStage.POST_PROMOTE: evaluate_post_promote_gate,
    ReleaseGateStage.POST_DEPLOY: evaluate_post_deploy_gate,
    ReleaseGateStage.PRE_PUBLISHED_INSTALLER: evaluate_pre_published_installer_gate,
    ReleaseGateStage.POST_VERIFY: evaluate_post_verify_gate,
    ReleaseGateStage.PRE_RETRY: evaluate_pre_retry_gate,
    ReleaseGateStage.POST_ACCEPTANCE: evaluate_post_acceptance_gate,
}


def _matrix_output(needs: Mapping[str, object], key: str) -> str:
    raw = _need_outputs(needs, "release-matrix").get(key)
    if isinstance(raw, str) and raw.strip():
        return raw.strip()
    return '{"include":[]}'


def _cmd_plan(out_path: str | None) -> int:
    plan = compute_release_plan(
        ReleasePlanInput(
            candidate_sha=os.environ["CANDIDATE_SHA"],
            release_tag=os.environ["RELEASE_TAG"],
            version=os.environ["RELEASE_VERSION"],
            artifact_run=os.environ["ARTIFACT_RUN"],
            github_sha=os.environ.get("GITHUB_SHA", ""),
            notarize_only=_parse_bool(os.environ.get("NOTARIZE_ONLY", "false")),
            resume_run_id=os.environ.get("RESUME_RUN_ID", ""),
            forge_pool_labels=os.environ.get("FORGE_POOL_LABELS", ""),
            pool_mode=os.environ.get("CLUD_LINUX_X64_POOL_MODE", ""),
            is_fork=_parse_bool(os.environ.get("IS_FORK", "false")),
        )
    )
    encoded = write_typed_plan(plan, out_path)
    print(f"plan={encoded}")
    return 0


def _cmd_gate(stage: ReleaseGateStage, out_path: str | None) -> int:
    needs_raw: object = json.loads(os.environ.get("NEEDS_JSON", "{}") or "{}")
    needs: Mapping[str, object] = (
        cast(Mapping[str, object], needs_raw) if isinstance(needs_raw, Mapping) else {}
    )
    if stage is ReleaseGateStage.PRE_BUILD:
        encoded = write_typed_plan(evaluate_pre_build_gate(needs), out_path)
        append_github_file(
            out_path,
            [
                ("build_matrix", _matrix_output(needs, "build")),
                ("static_musl_matrix", _matrix_output(needs, "static_musl")),
            ],
        )
        print(f"plan={encoded}")
        return 0
    if stage is ReleaseGateStage.PRE_SMOKE:
        encoded = write_typed_plan(evaluate_pre_smoke_gate(needs), out_path)
        append_github_file(out_path, [("smoke_matrix", _matrix_output(needs, "smoke"))])
        print(f"plan={encoded}")
        return 0
    evaluator = _SIMPLE_GATE_DISPATCH[stage]
    encoded = write_typed_plan(evaluator(needs), out_path)
    print(f"plan={encoded}")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("plan", help="emit ReleasePlan JSON to GITHUB_OUTPUT")
    gate_cmd = sub.add_parser("gate", help="evaluate a Stage-1 release gate")
    gate_cmd.add_argument("--stage", required=True, choices=[s.value for s in ReleaseGateStage])
    args = parser.parse_args(argv)
    out_path = os.environ.get("GITHUB_OUTPUT")
    if args.command == "plan":
        return _cmd_plan(out_path)
    return _cmd_gate(parse_release_gate_stage(args.stage), out_path)


if __name__ == "__main__":
    sys.exit(main())
