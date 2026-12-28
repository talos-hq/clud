"""The release recomputes full CI on the exact candidate inside its own run."""

from __future__ import annotations

import re
from pathlib import Path

import pytest

WORKFLOWS = Path(__file__).resolve().parent.parent / ".github" / "workflows"


@pytest.mark.parametrize(
    ("upload_job", "deploy_job"),
    [("build-install-site", "deploy-install-site"), ("rollback-public", "rollback-public")],
)
def test_pages_deployment_selects_one_artifact_after_a_rerun(
    upload_job: str, deploy_job: str
) -> None:
    text = (WORKFLOWS / "auto-release.yml").read_text(encoding="utf-8")
    jobs = dict(re.findall(r"(?ms)^  ([a-z][a-z0-9-]*):\n(.*?)(?=^  [a-z][a-z0-9-]*:\n|\Z)", text))
    upload = re.split(
        r"uses: actions/upload-pages-artifact@[^\n]+\n", jobs[upload_job], maxsplit=1
    )[1]
    deploy = re.split(r"uses: actions/deploy-pages@[^\n]+\n", jobs[deploy_job], maxsplit=1)[1]
    upload_inputs = upload.split("\n      - ", 1)[0]
    deploy_inputs = deploy.split("\n      - ", 1)[0]
    upload_name = re.search(r"(?m)^          name: (.+)$", upload_inputs)
    deploy_name = re.search(r"(?m)^          artifact_name: (.+)$", deploy_inputs)
    # These are the actions' defaults when the workflow omits the inputs.
    producer = upload_name.group(1) if upload_name else "github-pages"
    consumer = deploy_name.group(1) if deploy_name else "github-pages"
    if "needs.build-install-site.outputs.pages_artifact" in consumer:
        output = re.search(r"(?m)^      pages_artifact: (.+)$", jobs[upload_job])
        assert output is not None
        consumer = output.group(1)
    artifacts: list[str] = []
    for attempt in (1, 2, 3):
        artifacts.append(producer.replace("${{ github.run_attempt }}", str(attempt)))
        selected = consumer.replace("${{ github.run_attempt }}", str(attempt))
        assert artifacts.count(selected) == 1, (
            f"{deploy_job} attempt {attempt} must find exactly one Pages artifact: {artifacts}"
        )


def test_pages_deployment_retry_reuses_the_successful_build_artifact() -> None:
    text = (WORKFLOWS / "auto-release.yml").read_text(encoding="utf-8")
    build = text.split("  build-install-site:\n", 1)[1].split("\n  deploy-install-site:", 1)[0]
    deploy = text.split("  deploy-install-site:\n", 1)[1].split("\n  verify-promoted-public:", 1)[0]
    # A failed-only rerun does not rerun a successful build. The consumer must
    # retain that producer's name instead of using its own, newer run_attempt.
    assert "pages_artifact: github-pages-${{ github.run_attempt }}" in build
    assert "artifact_name: ${{ needs.build-install-site.outputs.pages_artifact }}" in deploy


def test_ci_is_callable_with_a_candidate_that_resolves_the_full_tier() -> None:
    text = (WORKFLOWS / "ci.yml").read_text(encoding="utf-8")
    call = text.split("  workflow_call:\n", 1)[1].split("\n\n", 1)[0]
    assert "candidate_sha:" in call
    assert "required: true" in call
    # A call arrives as the caller's tag push; the candidate makes it a
    # dispatch for provenance and mode resolution, which selects full.
    mapping = "EVENT_NAME: ${{ inputs.candidate_sha && 'workflow_dispatch' || github.event_name }}"
    assert text.count(mapping) == 2
    assert "# ci-plan: ci/ci_plan.py::CiPlan" in text
    assert "IS_FORK: ${{ github.event.repository.fork }}" in text
    assert "github.event_name == 'workflow_dispatch'" not in text.split("\njobs:", 1)[1]


def test_trusted_releases_route_onto_forge_ci_with_caching() -> None:
    """#3178/#3006: trusted Auto Release builds route via pool-select with caching."""
    text = (WORKFLOWS / "auto-release.yml").read_text(encoding="utf-8")
    preflight = text.split("  preflight:\n", 1)[1].split("\n  full-ci-gate:\n", 1)[0]
    assert "FORGE_POOL_LABELS: ${{ vars.FORGE_POOL_LABELS }}" in preflight
    assert "CLUD_LINUX_X64_POOL_MODE: ${{ vars.CLUD_LINUX_X64_POOL_MODE }}" in preflight
    assert "IS_FORK: ${{ github.event.repository.fork }}" in preflight

    pool = text.split("  pool-release:\n", 1)[1].split(
        "\n  # ci-plan: ci/release_plan.py::PoolReleasePlan\n", 1
    )[0]
    assert "forge-ci/ci.yml/actions/pool-select@dbe7551a381fc67dc0bbbf6c01d13574fc32a9f8" in pool
    # A declined lease stays on the Dells instead of moving to a hosted runner.
    assert "fallback: ${{ vars.FORGE_POOL_LABELS }}" in pool
    assert "fallback: ubuntu-24.04" not in pool

    build = text.split("  build:\n", 1)[1].split("\n  build-static-musl:\n", 1)[0]
    musl = text.split("  build-static-musl:\n", 1)[1].split(
        "\n  # ci-plan: ci/release_plan.py::PreSignGatePlan\n", 1
    )[0]
    assert (
        "runner-labels: ${{ fromJSON(needs.pre-build-gate.outputs.plan).build_runner_labels }}"
        in build
    )
    assert (
        "save-cache: ${{ fromJSON(needs.pre-build-gate.outputs.plan).build_save_cache }}" in build
    )
    expected_musl_runner = (
        "runner-labels: "
        "${{ fromJSON(needs.pre-build-gate.outputs.plan).static_musl_runner_labels }}"
    )
    assert expected_musl_runner in musl
    assert (
        "save-cache: ${{ fromJSON(needs.pre-build-gate.outputs.plan).static_musl_save_cache }}"
        in musl
    )


def test_a_release_run_consults_no_attestation_or_reuse() -> None:
    # #2202: release ignores attestations, always. Every step that can waive
    # a job keys on a PR or a main push and guards via `preplan` (`!candidate_sha`),
    # which a release tag-push call never satisfies.
    text = (WORKFLOWS / "ci.yml").read_text(encoding="utf-8")
    verify = text.split("- name: Verify lint attestations\n", 1)[1].split("\n      - ", 1)[0]
    assert "github.event_name == 'merge_group'" in verify
    assert "github.event_name == 'pull_request'" in verify
    assert (
        "VERIFY_ATTESTATIONS: ${{ fromJSON(steps.preplan.outputs.preplan).verify_attestations }}"
        in verify
    )
    reuse = text.split("- name: Default-branch reuse (enforce)\n", 1)[1].split("\n      - ", 1)[0]
    condition = reuse.split("if: ", 1)[1].split("\n", 1)[0]
    assert condition == "github.event_name == 'push' && github.ref == 'refs/heads/main'"


def test_release_workflow_gates_every_publish_path() -> None:
    text = (WORKFLOWS / "auto-release.yml").read_text(encoding="utf-8")
    assert "# ci-plan: ci/release_plan.py::ReleasePlan" in text
    assert "CANDIDATE_SHA: ${{ steps.meta.outputs.candidate_sha }}" in text
    gate = text.split("  full-ci-gate:\n", 1)[1].split("\n\n", 1)[0]
    assert "uses: ./.github/workflows/ci.yml" in gate
    assert "candidate_sha: ${{ fromJSON(needs.preflight.outputs.plan).candidate_sha }}" in gate
    assert "ci.release_gate" not in text
    assert "needs: [preflight, full-ci-gate]" in text
    assert "needs: [preflight, full-ci-gate, release-matrix, pool-release]" in text
    publish_gate_needs = (
        "needs: [preflight, full-ci-gate, snapshot-public, build, wheel-smoke, "
        "windows-signature-smoke, sign-macos, macos-release-attest, "
        "build-static-musl, verify-static-musl-arm64]"
    )
    assert publish_gate_needs in text
    assert "name: Publish final bytes as public prerelease" in text
    assert "prerelease: true" in text
    assert "make_latest: false" in text
    pypi_gate_needs = (
        "needs: [preflight, full-ci-gate, build, wheel-smoke, windows-signature-smoke, "
        "sign-macos, macos-release-attest, candidate-acceptance-gate, verify-prior-public]"
    )
    assert pypi_gate_needs in text
    smoke = text.split("  wheel-smoke:\n", 1)[1].split("\n\n", 1)[0]
    assert "needs: pre-smoke-gate" in smoke
    assert "uses: ./.github/workflows/_run-tests.yml" in smoke
    assert "suite: wheel-smoke" in smoke
    assert "needs: [preflight, publish-pypi, verify-prior-public]" in text
    assert "needs: [preflight, promote-release]" in text
    assert "mode: candidate" in text
    assert "mode: released" in text
    assert "rollback-public:" in text
    assert "python -m ci.public_release verify-rollback" in text
    rollback_block = text.split("  rollback-public:\n", 1)[1]
    assert "--timeout-secs 660" in rollback_block
    assert "--exclude-tag" in rollback_block
    assert rollback_block.index(
        "uses: actions/deploy-pages@d6db90164ac5ed86f2b6aed7e0febac5b3c0c03e"
    ) < rollback_block.index("python -m ci.public_release rollback")
    assert "--pages-deploy-outcome" in rollback_block
    assert "python -m ci.public_release report-channels" in rollback_block
    assert "name: Execute release static musl ARM64" in text
    installer = (WORKFLOWS / "installer-check.yml").read_text(encoding="utf-8")
    assert "# ci-plan: ci/installer_plan.py::InstallerPlan" in installer
    assert "candidate-build:" in installer
    assert "candidate-host:" in installer
    assert "candidate-aggregate:" in installer
    assert "public-host:" in installer
    assert "public-nixos:" in installer
    assert "public-distros:" in installer
    assert "fromJSON(needs.plan.outputs.plan).run_candidate_lanes" in installer
    assert "build-installer:" not in text
    assert "clud-installer-ape" not in text
    assert "build-ape:" not in installer
    assert "ape-host:" not in installer
    assert "ape-core-tests:" not in installer
    assert "linux-distro:" not in installer
    assert "source_ref: ${{ fromJSON(needs.pre-build-gate.outputs.plan).candidate_sha }}" in text
    assert "branches: [main]" not in text  # Main CI dispatches on an immutable tag ref.


def test_candidate_proof_is_bound_to_dispatch_title() -> None:
    text = (WORKFLOWS / "ci.yml").read_text(encoding="utf-8")
    assert "format('CI full {0}', inputs.candidate_sha)" in text


def test_tag_push_runs_public_reusable_jobs_and_fails_if_they_skip() -> None:
    installer = (WORKFLOWS / "installer-check.yml").read_text(encoding="utf-8")
    release = (WORKFLOWS / "auto-release.yml").read_text(encoding="utf-8")
    assert "github.event_name == 'workflow_call'" not in installer
    assert "github.event_name != 'workflow_call'" not in installer
    assert "candidate-acceptance-gate:" in release
    assert "released-acceptance-gate:" in release
    assert "needs.verify-candidate-installer.result" in release
    assert "needs.verify-published-installer.result" in release
    expected_if = (
        "if: ${{ always() && !cancelled() && needs.preflight.result == 'success' "
        "&& fromJSON(needs.preflight.outputs.plan).run_full_ci_gate }}"
    )
    for job in ("candidate-acceptance-gate", "released-acceptance-gate"):
        match = re.search(
            rf"(?ms)^  {job}:\n(.*?)(?=^  [a-z#][a-z0-9-]*|\Z)",
            release,
        )
        assert match is not None
        block = match.group(1)
        assert expected_if in block
        if job == "candidate-acceptance-gate":
            assert 'run: test "$RESULT" = success' in block
        else:
            assert "ci.macos_provisioning_retry gate" in block


def test_public_guest_evidence_capture_uses_runner_tools() -> None:
    installer = (WORKFLOWS / "installer-check.yml").read_text(encoding="utf-8")
    # The Ubuntu Actions runners for these guests do not include ripgrep.
    assert "rg -m1 'PUBLIC_NIXOS_EVIDENCE '" not in installer
    assert "rg -m1 'PUBLIC_DISTRO_EVIDENCE '" not in installer
    assert (
        "grep -m1 'PUBLIC_NIXOS_EVIDENCE ' public-nixos.log "
        "> public-nixos-evidence.txt" in installer
    )
    assert (
        "grep -m1 'PUBLIC_DISTRO_EVIDENCE ' public-distro.log "
        "> public-distro-evidence.txt" in installer
    )


def test_public_host_evidence_is_required() -> None:
    installer = (WORKFLOWS / "installer-check.yml").read_text(encoding="utf-8")
    match = re.search(r"(?ms)^  public-host:\n(.*?)(?=^  public-nixos:\n)", installer)
    assert match is not None
    upload = match.group(1).split("- name: Retain public host evidence\n", 1)[1]
    assert "if-no-files-found: error" in upload
