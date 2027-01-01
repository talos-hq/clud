"""Unit tests for `ci/release_plan.py` and `ci/auto_release_workflow_spec.py`."""

from __future__ import annotations

from typing import TypedDict

import pytest

from ci import auto_release_workflow_spec
from ci.release_plan import (
    ReleasePlanInput,
    compute_release_plan,
    evaluate_candidate_acceptance_gate,
    evaluate_post_acceptance_gate,
    evaluate_post_candidate_catalog_gate,
    evaluate_post_deploy_gate,
    evaluate_post_promote_gate,
    evaluate_post_verify_gate,
    evaluate_pre_build_gate,
    evaluate_pre_candidate_gate,
    evaluate_pre_candidate_installer_gate,
    evaluate_pre_matrix_gate,
    evaluate_pre_promote_gate,
    evaluate_pre_publish_pypi_gate,
    evaluate_pre_publish_release_gate,
    evaluate_pre_published_installer_gate,
    evaluate_pre_retry_gate,
    evaluate_pre_sign_gate,
    evaluate_pre_smoke_gate,
)
from ci.workflow_plan_dsl import PoolMode, parse_needs, serialize_typed_plan


def _plan_json(*, notarize_only: bool = False, resume_run_id: str = "", pool: bool = True) -> str:
    plan = compute_release_plan(
        ReleasePlanInput(
            candidate_sha="a" * 40,
            release_tag="v2.8.90",
            version="2.8.90",
            artifact_run="999",
            github_sha="b" * 40,
            notarize_only=notarize_only,
            resume_run_id=resume_run_id,
            forge_pool_labels='["self-hosted","forge-pool"]' if pool else "",
            pool_mode=PoolMode.AUTO,
            is_fork=False,
        )
    )
    return serialize_typed_plan(plan)


class PreflightOutputs(TypedDict):
    plan: str


class PreflightNeed(TypedDict):
    result: str
    outputs: PreflightOutputs


def _preflight_need(*, notarize_only: bool = False, resume_run_id: str = "") -> PreflightNeed:
    plan = _plan_json(notarize_only=notarize_only, resume_run_id=resume_run_id)
    return {"result": "success", "outputs": {"plan": plan}}


def test_release_plan_normal_vs_notarize_only_vs_resume() -> None:
    normal = compute_release_plan(
        ReleasePlanInput(
            candidate_sha="a" * 40,
            release_tag="v2.8.90",
            version="2.8.90",
            artifact_run="100",
            github_sha="b" * 40,
            notarize_only=False,
            resume_run_id="",
            forge_pool_labels='["self-hosted","forge-pool"]',
            pool_mode=PoolMode.AUTO,
            is_fork=False,
        )
    )
    assert normal.run_full_ci_gate is True
    assert normal.run_builds is True
    assert normal.run_static_musl is True
    assert normal.pool_eligible is True
    assert normal.build_save_cache == "true"
    assert normal.site_checkout_ref == "a" * 40

    proof = compute_release_plan(
        ReleasePlanInput(
            candidate_sha="a" * 40,
            release_tag="notarize-proof-2.8.90",
            version="2.8.90",
            artifact_run="100",
            github_sha="b" * 40,
            notarize_only=True,
            resume_run_id="",
            forge_pool_labels="",
            pool_mode=PoolMode.AUTO,
            is_fork=False,
        )
    )
    assert proof.run_full_ci_gate is False
    assert proof.run_snapshot_public is False
    assert proof.run_static_musl is False
    assert proof.matrix_macos_only_flag == "--macos-only"
    assert proof.build_save_cache == "auto"

    resumed = compute_release_plan(
        ReleasePlanInput(
            candidate_sha="a" * 40,
            release_tag="v2.8.90",
            version="2.8.90",
            artifact_run="555",
            github_sha="b" * 40,
            notarize_only=False,
            resume_run_id="555",
            forge_pool_labels="",
            pool_mode=PoolMode.AUTO,
            is_fork=False,
        )
    )
    assert resumed.is_resume is True
    assert resumed.run_builds is False
    assert resumed.run_pool_release is False
    assert resumed.site_checkout_ref == "b" * 40


def test_notarize_only_proof_run_allows_only_signing_chain_and_never_publishes() -> None:
    pf = _preflight_need(notarize_only=True)

    pre_matrix = evaluate_pre_matrix_gate(
        parse_needs({"preflight": pf, "full-ci-gate": {"result": "skipped"}})
    )
    assert pre_matrix.allow_release_matrix is True
    assert pre_matrix.allow_pool_release is True
    assert pre_matrix.allow_snapshot_public is False

    pre_build = evaluate_pre_build_gate(
        parse_needs(
            {
                "preflight": pf,
                "full-ci-gate": {"result": "skipped"},
                "release-matrix": {"result": "success"},
                "pool-release": {"result": "skipped"},
            }
        )
    )
    assert pre_build.allow_build is True
    assert pre_build.allow_static_musl is False

    pre_sign = evaluate_pre_sign_gate(
        parse_needs(
            {
                "preflight": pf,
                "build": {"result": "success"},
                "build-static-musl": {"result": "skipped"},
            }
        )
    )
    assert pre_sign.allow_sign_macos is True
    assert pre_sign.allow_windows_signature_smoke is False
    assert pre_sign.allow_verify_static_musl_arm64 is False

    pre_smoke = evaluate_pre_smoke_gate(
        parse_needs(
            {
                "preflight": pf,
                "release-matrix": {"result": "success"},
                "build": {"result": "success"},
                "sign-macos": {"result": "success"},
            }
        )
    )
    assert pre_smoke.allow_macos_release_attest is True
    assert pre_smoke.allow_wheel_smoke is False

    # Every publish / promote / site / verify / rollback gate is DENIED in notarize_only!
    assert (
        evaluate_pre_publish_release_gate(
            parse_needs(
                {
                    "preflight": pf,
                    "full-ci-gate": {"result": "skipped"},
                    "snapshot-public": {"result": "skipped"},
                    "build": {"result": "success"},
                    "wheel-smoke": {"result": "skipped"},
                    "windows-signature-smoke": {"result": "skipped"},
                    "sign-macos": {"result": "success"},
                    "macos-release-attest": {"result": "success"},
                    "build-static-musl": {"result": "skipped"},
                    "verify-static-musl-arm64": {"result": "skipped"},
                }
            )
        ).allow_publish_release
        is False
    )
    assert (
        evaluate_pre_candidate_gate(
            parse_needs({"preflight": pf, "publish-release": {"result": "success"}})
        ).allow_publish_candidate_catalog
        is False
    )
    assert (
        evaluate_post_candidate_catalog_gate(
            parse_needs(
                {
                    "preflight": pf,
                    "snapshot-public": {"result": "success"},
                    "publish-candidate-catalog": {"result": "success"},
                }
            )
        ).allow_verify_candidate_public
        is False
    )
    assert (
        evaluate_pre_candidate_installer_gate(
            parse_needs({"preflight": pf, "verify-candidate-public": {"result": "success"}})
        ).allow_verify_candidate_installer
        is False
    )
    assert (
        evaluate_candidate_acceptance_gate(
            parse_needs({"preflight": pf, "verify-candidate-installer": {"result": "success"}})
        ).allow_verify_prior_public
        is False
    )
    assert (
        evaluate_pre_publish_pypi_gate(
            parse_needs(
                {
                    "preflight": pf,
                    "full-ci-gate": {"result": "success"},
                    "candidate-acceptance-gate": {"result": "success"},
                    "verify-prior-public": {"result": "success"},
                    "build": {"result": "success"},
                    "wheel-smoke": {"result": "success"},
                    "windows-signature-smoke": {"result": "success"},
                    "sign-macos": {"result": "success"},
                    "macos-release-attest": {"result": "success"},
                }
            )
        ).allow_publish_pypi
        is False
    )
    assert (
        evaluate_pre_promote_gate(
            parse_needs(
                {
                    "preflight": pf,
                    "publish-pypi": {"result": "success"},
                    "verify-prior-public": {"result": "success"},
                }
            )
        ).allow_promote_release
        is False
    )
    assert (
        evaluate_post_promote_gate(
            parse_needs({"preflight": pf, "promote-release": {"result": "success"}})
        ).allow_build_install_site
        is False
    )
    assert (
        evaluate_post_deploy_gate(
            parse_needs({"preflight": pf, "deploy-install-site": {"result": "success"}})
        ).allow_verify_promoted_public
        is False
    )
    assert (
        evaluate_pre_published_installer_gate(
            parse_needs({"preflight": pf, "verify-promoted-public": {"result": "success"}})
        ).allow_verify_published_installer
        is False
    )
    assert (
        evaluate_post_verify_gate(
            parse_needs({"preflight": pf, "verify-published-installer": {"result": "failure"}})
        ).allow_check_provisioning
        is False
    )
    assert (
        evaluate_pre_retry_gate(
            parse_needs(
                {
                    "preflight": pf,
                    "check-published-installer-provisioning": {
                        "result": "success",
                        "outputs": {"retry_eligible": "true"},
                    },
                }
            )
        ).allow_retry_published_installer
        is False
    )
    post_acc = evaluate_post_acceptance_gate(
        parse_needs(
            {
                "preflight": pf,
                "publish-pypi": {"result": "success"},
                "promote-release": {"result": "success"},
                "deploy-install-site": {"result": "success"},
                "verify-promoted-public": {"result": "success"},
                "verify-published-installer": {"result": "failure"},
                "released-acceptance-gate": {"result": "failure"},
            }
        )
    )
    assert post_acc.allow_notify_stable_release is False
    assert post_acc.allow_rollback_public is False


def test_resume_skips_builders_and_still_allows_publish_and_pypi() -> None:
    pf = _preflight_need(resume_run_id="555")
    pre_build = evaluate_pre_build_gate(
        parse_needs(
            {
                "preflight": pf,
                "full-ci-gate": {"result": "success"},
                "release-matrix": {"result": "success"},
                "pool-release": {"result": "skipped"},
            }
        )
    )
    assert pre_build.allow_build is False
    assert pre_build.allow_static_musl is False

    pub_rel = evaluate_pre_publish_release_gate(
        parse_needs(
            {
                "preflight": pf,
                "full-ci-gate": {"result": "success"},
                "snapshot-public": {"result": "success"},
                "build": {"result": "skipped"},
                "wheel-smoke": {"result": "skipped"},
                "windows-signature-smoke": {"result": "skipped"},
                "sign-macos": {"result": "skipped"},
                "macos-release-attest": {"result": "skipped"},
                "build-static-musl": {"result": "skipped"},
                "verify-static-musl-arm64": {"result": "skipped"},
            }
        )
    )
    assert pub_rel.allow_publish_release is True
    assert pub_rel.is_fresh_release is False

    pub_pypi = evaluate_pre_publish_pypi_gate(
        parse_needs(
            {
                "preflight": pf,
                "full-ci-gate": {"result": "success"},
                "candidate-acceptance-gate": {"result": "success"},
                "verify-prior-public": {"result": "success"},
                "build": {"result": "skipped"},
                "wheel-smoke": {"result": "skipped"},
                "windows-signature-smoke": {"result": "skipped"},
                "sign-macos": {"result": "skipped"},
                "macos-release-attest": {"result": "skipped"},
            }
        )
    )
    assert pub_pypi.allow_publish_pypi is True


@pytest.mark.parametrize(
    ("accepted_res", "expect_notify", "expect_rollback"),
    [
        ("success", True, False),
        ("failure", False, True),
        ("skipped", False, True),
    ],
)
def test_post_acceptance_gate_routes_notify_vs_rollback(
    accepted_res: str, expect_notify: bool, expect_rollback: bool
) -> None:
    pf = _preflight_need()
    res = evaluate_post_acceptance_gate(
        parse_needs(
            {
                "preflight": pf,
                "publish-pypi": {"result": "success"},
                "promote-release": {"result": "success"},
                "deploy-install-site": {"result": "success"},
                "verify-promoted-public": {"result": "success"},
                "verify-published-installer": {"result": "failure"},
                "released-acceptance-gate": {"result": accepted_res},
            }
        )
    )
    assert res.allow_notify_stable_release is expect_notify
    assert res.allow_rollback_public is expect_rollback


def test_auto_release_workflow_spec_is_in_sync() -> None:
    report = auto_release_workflow_spec.check_workflow_drift()
    assert report.in_sync, report.issues
