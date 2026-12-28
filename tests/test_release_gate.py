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
    # dispatch for provenance, dylints change filtering, and mode resolution,
    # which selects full.
    mapping = "EVENT_NAME: ${{ inputs.candidate_sha && 'workflow_dispatch' || github.event_name }}"
    assert text.count(mapping) == 3
    routing = text.split("pool_eligible: >-", 1)[1].split("reuse:", 1)[0]
    # #3178/#3006: trusted releases route onto Forge-CI Dell runners via pool-select;
    # attestation/reuse bypasses remain forbidden via !inputs.candidate_sha below.
    assert "!inputs.candidate_sha" not in routing
    assert "!github.event.repository.fork" in routing
    assert "github.event_name == 'workflow_dispatch'" not in text.split("\njobs:", 1)[1]


def test_trusted_releases_route_onto_forge_ci_with_caching() -> None:
    """#3178/#3006: trusted Auto Release builds route via pool-select with caching."""
    text = (WORKFLOWS / "auto-release.yml").read_text(encoding="utf-8")
    pool = text.split("  pool-release:\n", 1)[1].split("\n  build:\n", 1)[0]
    assert "forge-ci/ci.yml/actions/pool-select@dbe7551a381fc67dc0bbbf6c01d13574fc32a9f8" in pool
    assert "vars.FORGE_POOL_LABELS != ''" in pool
    assert "vars.CLUD_LINUX_X64_POOL_MODE != 'hosted'" in pool
    assert "!github.event.repository.fork" in pool
    # A declined lease stays on the Dells instead of moving to a hosted runner.
    assert "fallback: ${{ vars.FORGE_POOL_LABELS }}" in pool
    assert "fallback: ubuntu-24.04" not in pool

    build = text.split("  build:\n", 1)[1].split("\n  wheel-smoke:\n", 1)[0]
    musl = text.split("  build-static-musl:\n", 1)[1].split("\n  verify-static-musl-arm64:\n", 1)[0]
    assert "runner-labels: ${{ needs.pool-release.outputs.build }}" in build
    assert (
        "save-cache: ${{ needs.pool-release.outputs.build_pool == 'true' && 'true' || 'auto' }}"
        in build
    )
    assert "runner-labels: ${{ needs.pool-release.outputs.static_musl }}" in musl
    assert (
        "save-cache: ${{ needs.pool-release.outputs.static_musl_pool == 'true' "
        "&& 'true' || 'auto' }}" in musl
    )


def test_a_release_run_consults_no_attestation_or_reuse() -> None:
    # #2202: release ignores attestations, always. Every step that can waive
    # a job keys on a PR or a main push and guards on `!inputs.candidate_sha`,
    # which a release tag-push call never satisfies.
    text = (WORKFLOWS / "ci.yml").read_text(encoding="utf-8")
    verify = text.split("- name: Verify lint attestations\n", 1)[1].split("\n      - ", 1)[0]
    assert "!inputs.candidate_sha" in verify
    assert "github.event_name == 'merge_group'" in verify
    assert "github.event_name == 'pull_request'" in verify
    for step in (
        "Default-branch reuse (enforce)",
        "Select jobs to skip on a verified reuse",
    ):
        body = text.split(f"- name: {step}\n", 1)[1].split("\n      - ", 1)[0]
        condition = body.split("if: ", 1)[1].split("\n", 1)[0]
        assert condition in ("github.event_name == 'push' && github.ref == 'refs/heads/main'",), (
            step,
            condition,
        )


def test_release_workflow_gates_every_publish_path() -> None:
    text = (WORKFLOWS / "auto-release.yml").read_text(encoding="utf-8")
    assert "candidate_sha: ${{ steps.meta.outputs.candidate_sha }}" in text
    gate = text.split("  full-ci-gate:\n", 1)[1].split("\n\n", 1)[0]
    assert "uses: ./.github/workflows/ci.yml" in gate
    assert "candidate_sha: ${{ needs.preflight.outputs.candidate_sha }}" in gate
    assert "ci.release_gate" not in text
    assert "needs: [preflight, full-ci-gate]" in text
    assert "needs: [preflight, full-ci-gate, release-matrix]" in text
    publish_needs = (
        "needs: [preflight, full-ci-gate, snapshot-public, build, wheel-smoke, "
        "windows-signature-smoke, sign-macos, macos-release-attest, "
        "build-static-musl, verify-static-musl-arm64]"
    )
    assert publish_needs in text
    assert "name: Publish final bytes as public prerelease" in text
    assert "prerelease: true" in text
    assert "make_latest: false" in text
    pypi_needs = (
        "needs: [preflight, full-ci-gate, build, wheel-smoke, windows-signature-smoke, "
        "sign-macos, macos-release-attest, candidate-acceptance-gate, verify-prior-public]"
    )
    assert pypi_needs in text
    # #1545: the release wheel is pip-installed and run before either publish.
    smoke = text.split("  wheel-smoke:\n", 1)[1].split("\n\n", 1)[0]
    assert "needs: [preflight, release-matrix, build, sign-macos]" in smoke
    assert "uses: ./.github/workflows/_run-tests.yml" in smoke
    assert "suite: wheel-smoke" in smoke
    assert "needs: [preflight, publish-pypi, verify-prior-public]" in text
    assert "needs: [preflight, promote-release]" in text
    assert "mode: candidate" in text
    assert "mode: released" in text
    assert "rollback-public:" in text
    assert "python -m ci.public_release verify-rollback" in text
    rollback_block = text.split("  rollback-public:\n", 1)[1]
    # #3390: verify-rollback must cover Fastly's 600s max-age TTL instead of a 60s loop.
    assert "--timeout-secs 660" in rollback_block
    # #3116: Pages rollback must stage & deploy BEFORE demoting GitHub Releases,
    # pass the deploy outcome to rollback, and always report channel sync state.
    assert "--exclude-tag" in rollback_block
    assert rollback_block.index(
        "uses: actions/deploy-pages@d6db90164ac5ed86f2b6aed7e0febac5b3c0c03e"
    ) < rollback_block.index("python -m ci.public_release rollback")
    assert "--pages-deploy-outcome" in rollback_block
    assert "python -m ci.public_release report-channels" in rollback_block
    assert "name: Execute release static musl ARM64" in text
    installer = (WORKFLOWS / "installer-check.yml").read_text(encoding="utf-8")
    assert "candidate-build:" in installer
    assert "candidate-host:" in installer
    assert "candidate-aggregate:" in installer
    assert "public-host:" in installer
    assert "public-nixos:" in installer
    assert "public-distros:" in installer
    assert "if: ${{ !cancelled() && github.event_name == 'pull_request' &&" in installer
    assert "contains(github.event.pull_request.labels.*.name, 'ci-full')" in installer
    assert "contains(github.event.pull_request.labels.*.name, 'ci:full')" in installer
    assert "build-installer:" not in text
    assert "clud-installer-ape" not in text
    assert "build-ape:" not in installer
    assert "ape-host:" not in installer
    assert "ape-core-tests:" not in installer
    assert "linux-distro:" not in installer
    assert "source_ref: ${{ needs.preflight.outputs.candidate_sha }}" in text
    assert "ref: ${{ needs.preflight.outputs.candidate_sha }}" in text
    assert "branches: [main]" not in text  # Main CI dispatches on an immutable tag ref.


def test_candidate_proof_is_bound_to_dispatch_title() -> None:
    text = (WORKFLOWS / "ci.yml").read_text(encoding="utf-8")
    assert "format('CI full {0}', inputs.candidate_sha)" in text


def test_tag_push_runs_public_reusable_jobs_and_fails_if_they_skip() -> None:
    installer = (WORKFLOWS / "installer-check.yml").read_text(encoding="utf-8")
    release = (WORKFLOWS / "auto-release.yml").read_text(encoding="utf-8")
    # Reusable jobs inherit the caller's event (a tag push), so event_name
    # cannot identify a workflow_call inside the called workflow.
    assert "github.event_name == 'workflow_call'" not in installer
    assert "github.event_name != 'workflow_call'" not in installer
    assert "candidate-acceptance-gate:" in release
    assert "released-acceptance-gate:" in release
    assert "needs.verify-candidate-installer.result" in release
    assert "needs.verify-published-installer.result" in release
    for job in ("candidate-acceptance-gate", "released-acceptance-gate"):
        match = re.search(
            rf"(?ms)^  {job}:\n(.*?)(?=^  [a-z][a-z0-9-]*:\n|\Z)",
            release,
        )
        assert match is not None
        block = match.group(1)
        # Only Auto Release's notarize_only proof run (which publishes nothing) skips it.
        assert "if: ${{ always() && !inputs.notarize_only }}" in block
        if job == "candidate-acceptance-gate":
            assert 'run: test "$RESULT" = success' in block
        else:
            assert "python -m ci.macos_provisioning_retry gate" in block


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
