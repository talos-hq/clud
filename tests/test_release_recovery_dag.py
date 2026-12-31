"""Publication must survive skipped recovery builders without bypassing gates."""

from __future__ import annotations

import re
from pathlib import Path
from typing import NamedTuple

import pytest

from ci import auto_release_workflow_spec, ci_plan, ci_workflow_spec, installer_plan, release_plan
from ci.workflow_plan_dsl import PoolMode, parse_needs, serialize_typed_plan

ROOT = Path(__file__).resolve().parent.parent
PUBLICATION = (
    "publish-candidate-catalog",
    "verify-candidate-public",
    "verify-candidate-installer",
    "verify-prior-public",
    "promote-release",
    "build-install-site",
    "deploy-install-site",
    "verify-promoted-public",
    "verify-published-installer",
    "notify-stable-release",
)
PUBLIC_ACCEPTANCE = (
    "public-host",
    "public-nixos",
    "public-distros",
    "catalog-unit",
    "resolver-unit",
    "catalog-site",
)


class _JobSpec(NamedTuple):
    needs: list[str]
    condition: str


def job(workflow: str, name: str) -> _JobSpec:
    text = (ROOT / ".github/workflows" / workflow).read_text(encoding="utf-8")
    jobs = dict(re.findall(r"(?ms)^  ([a-z][a-z0-9-]*):\n(.*?)(?=^  [a-z][a-z0-9-]*:\n|\Z)", text))
    body = jobs[name]
    needs = re.search(r"(?m)^    needs: (.+)$", body)
    dependencies = [v.strip() for v in needs[1].strip("[]").split(",")] if needs else []
    lines = body.splitlines()
    condition = "success()"
    for index, line in enumerate(lines):
        if line.startswith("    if: "):
            condition = line.removeprefix("    if: ")
            if condition in (">-", "|", ">"):
                parts = []
                for continuation in lines[index + 1 :]:
                    if not continuation.startswith("      "):
                        break
                    parts.append(continuation.strip())
                condition = " ".join(parts)
            break
    return _JobSpec(dependencies, condition.removeprefix("${{").removesuffix("}}").strip())


@pytest.mark.parametrize("name", PUBLICATION)
def test_recovery_publication_continues_after_skipped_builders(name: str) -> None:
    dependencies, condition = job("auto-release.yml", name)
    assert len(dependencies) == 1
    assert "!cancelled()" in condition, name
    dep = dependencies[0]
    assert f"needs.{dep}.result == 'success'" in condition, (name, condition)
    if name != "deploy-install-site":
        assert "always() && !cancelled()" in condition, (name, condition)
        assert f"fromJSON(needs.{dep}.outputs.plan)." in condition, (name, condition)


@pytest.mark.parametrize("name", PUBLIC_ACCEPTANCE)
def test_called_acceptance_retains_eligibility_after_skipped_builders(name: str) -> None:
    dependencies, condition = job("installer-check.yml", name)
    assert dependencies == ["plan"]
    assert "always() && !cancelled() && needs.plan.result == 'success'" in condition
    expected_flag = (
        "run_catalog_unit_suite"
        if name in ("catalog-unit", "resolver-unit", "catalog-site")
        else "run_public_lanes"
    )
    assert f"fromJSON(needs.plan.outputs.plan).{expected_flag}" in condition

    pr_full = installer_plan.compute_installer_plan(
        installer_plan.InstallerPlanInput(
            event_name="pull_request",
            mode=installer_plan.InstallerMode.RELEASED,
            release_tag="",
            pr_labels="ci-full",
            pr_head_sha="a" * 40,
            pr_head_repo="talos-hq/clud",
            github_sha="b" * 40,
            github_repository="talos-hq/clud",
        )
    )
    assert getattr(pr_full, expected_flag) is (
        name in ("catalog-unit", "resolver-unit", "catalog-site")
    )

    tag_call = installer_plan.compute_installer_plan(
        installer_plan.InstallerPlanInput(
            event_name="workflow_call",
            mode=installer_plan.InstallerMode.CANDIDATE,
            release_tag="v2.8.65",
            pr_labels="",
            pr_head_sha="",
            pr_head_repo="",
            github_sha="b" * 40,
            github_repository="talos-hq/clud",
        )
    )
    assert getattr(tag_call, expected_flag) is True


@pytest.mark.parametrize("name", ["publish-release", "publish-pypi"])
def test_publishers_honor_cancellation_even_when_all_proofs_pass(name: str) -> None:
    dependencies, condition = job("auto-release.yml", name)
    assert len(dependencies) == 1
    assert "always() && !cancelled()" in condition
    assert f"needs.{dependencies[0]}.result == 'success'" in condition


def test_notarize_only_proof_run_never_publishes() -> None:
    plan = release_plan.compute_release_plan(
        release_plan.ReleasePlanInput(
            candidate_sha="a" * 40,
            release_tag="notarize-proof-2.8.65",
            version="2.8.65",
            artifact_run="123",
            github_sha="b" * 40,
            notarize_only=True,
            resume_run_id="",
            forge_pool_labels="",
            pool_mode=PoolMode.AUTO,
            is_fork=False,
        )
    )
    assert plan.run_full_ci_gate is False
    assert plan.run_snapshot_public is False
    assert plan.run_static_musl is False
    assert auto_release_workflow_spec.check_workflow_drift().in_sync


def test_only_a_proof_run_builds_after_a_skipped_ci_gate() -> None:
    for notarize_only, expected in ((True, True), (False, False)):
        plan_json = serialize_typed_plan(
            release_plan.compute_release_plan(
                release_plan.ReleasePlanInput(
                    candidate_sha="a" * 40,
                    release_tag="v2.8.65",
                    version="2.8.65",
                    artifact_run="123",
                    github_sha="b" * 40,
                    notarize_only=notarize_only,
                    resume_run_id="",
                    forge_pool_labels="",
                    pool_mode=PoolMode.AUTO,
                    is_fork=False,
                )
            )
        )
        pf = {"result": "success", "outputs": {"plan": plan_json}}
        pre_matrix = release_plan.evaluate_pre_matrix_gate(
            parse_needs({"preflight": pf, "full-ci-gate": {"result": "skipped"}})
        )
        assert pre_matrix.allow_release_matrix is expected
        pre_build = release_plan.evaluate_pre_build_gate(
            parse_needs(
                {
                    "preflight": pf,
                    "full-ci-gate": {"result": "skipped"},
                    "release-matrix": {"result": "success"},
                    "pool-release": {"result": "skipped"},
                }
            )
        )
        assert pre_build.allow_build is expected
        # Failed or cancelled full-ci-gate is ALWAYS denied, even for notarize_only.
        for bad_state in ("failure", "cancelled"):
            assert (
                release_plan.evaluate_pre_build_gate(
                    parse_needs(
                        {
                            "preflight": pf,
                            "full-ci-gate": {"result": bad_state},
                            "release-matrix": {"result": "success"},
                            "pool-release": {"result": "skipped"},
                        }
                    )
                ).allow_build
                is False
            )


PROOF_CHAIN = ("sign-macos", "macos-release-attest")


@pytest.mark.parametrize("name", PROOF_CHAIN)
def test_proof_chain_runs_past_the_skipped_gate_only_on_success(name: str) -> None:
    dependencies, condition = job("auto-release.yml", name)
    assert len(dependencies) == 1
    assert f"always() && !cancelled() && needs.{dependencies[0]}.result == 'success'" in condition


CROSS_BUILD_JOBS = (
    "build-windows-x64",
    "build-macos-arm",
    "build-linux-arm",
    "build-windows-arm",
    "build-macos-x64",
)


@pytest.mark.parametrize("name", CROSS_BUILD_JOBS)
def test_ci_cross_builds_survive_skipped_pool_builds(name: str) -> None:
    """#3400 (WF-004): cross-build jobs consume Stage-1 `pre-build-gate` (`PoolBuildsPlan`)
    so a skipped `pool-builds` falls back cleanly without triggering a skip cascade."""
    dependencies, condition = job("ci.yml", name)
    assert dependencies == ["pre-build-gate"]
    assert "always() && !cancelled() && needs.pre-build-gate.result == 'success'" in condition
    assert ci_workflow_spec.check_workflow_drift().in_sync

    plan_json = serialize_typed_plan(
        ci_plan.compute_ci_plan(
            ci_plan.CiPlanInput(
                mode=ci_plan.CiMode.FULL,
                event_name="workflow_dispatch",
                ref="refs/heads/main",
                candidate_sha="a" * 40,
                source_ref="a" * 40,
                pool_eligible=True,
                dell_pool=True,
                dylints_changed=False,
                skip_lint=False,
                reuse=False,
                run_linux_integration=True,
                run_linux_harness=True,
                run_hosted_macos_arm=False,
            )
        )
    )
    gate = ci_plan.evaluate_pre_build_gate(
        parse_needs(
            {
                "static": {"result": "success", "outputs": {"plan": plan_json}},
                "cache-maint": {"result": "skipped"},
                "pool-builds": {"result": "skipped", "outputs": {}},
            }
        ),
        forge_pool_labels='["self-hosted","forge-pool"]',
    )
    assert getattr(gate, f"allow_{name.replace('-', '_')}") is True


def test_release_consolidates_hosted_macos_and_retries_provisioning_before_rollback() -> None:
    """#3423 / TEST-006: <= 2 hosted macOS jobs, >= 45m timeouts, retry before rollback."""
    release = (ROOT / ".github/workflows/auto-release.yml").read_text(encoding="utf-8")
    installer = (ROOT / ".github/workflows/installer-check.yml").read_text(encoding="utf-8")
    assert "\n  macos-release-attest:\n" in release
    for retired in (
        "notarize-macos",
        "macos-signature-smoke",
        "package-macos",
        "macos-installer-gate",
    ):
        assert f"\n  {retired}:\n" not in release
    assert "skip_hosted_macos: true" in release
    assert "macos-15-intel" not in release
    attest = release.split("\n  macos-release-attest:\n", 1)[1].split(
        "\n  # ci-plan: ci/release_plan.py::PrePublishReleaseGatePlan\n", 1
    )[0]
    assert "runs-on: macos-15" in attest
    assert "timeout-minutes: 90" in attest
    macos_probe = installer.split("\n  public-host-macos:\n", 1)[1].split("\n  public-nixos:\n", 1)[
        0
    ]
    assert "runs-on: macos-15" in macos_probe
    assert "timeout-minutes: 45" in macos_probe
    assert "fromJSON(needs.plan.outputs.plan).run_public_macos" in macos_probe
    assert "check-published-installer-provisioning" in release
    assert "retry-published-installer" in release
    deps, _cond = job("auto-release.yml", "released-acceptance-gate")
    assert deps == [
        "preflight",
        "verify-published-installer",
        "check-published-installer-provisioning",
        "retry-published-installer",
    ]
