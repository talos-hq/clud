"""Unit tests for the CI target matrix.

The matrix is the contract between ci/ci_matrix.py and the `strategy: matrix:`
blocks in .github/workflows/ci.yml and auto-release.yml. A typo here is only
discoverable by pushing to CI, which is exactly the slow feedback loop the
redesign exists to eliminate -- so it is tested here instead.
"""

from __future__ import annotations

import json
import os
import re
from collections.abc import Mapping
from pathlib import Path
from textwrap import dedent
from typing import Any

import pytest
import tomllib
import yaml

from ci import process
from ci.ci_matrix import (
    SDIST_TARGET,
    SUITES,
    TARGETS,
    Mode,
    Strategy,
    TargetTier,
    build_matrix,
    exec_matrix,
    release_matrix,
    resolve_tier,
    selected,
    static_musl_matrix,
)
from ci.ci_types import JsonValue, StrMap
from ci.platforms import IS_LINUX

CI_YML = Path(__file__).resolve().parent.parent / ".github/workflows/ci.yml"
BUILD_YML = CI_YML.with_name("_build-target.yml")


def _include_rows(matrix: Mapping[str, JsonValue]) -> list[Any]:
    rows = matrix["include"]
    assert isinstance(rows, list)
    return rows


def test_final_gate_uses_shared_source_and_independent_skip_proofs() -> None:
    """#362 / #3548: the adopter declares typed policy; ci-lint owns skip acceptance."""
    text = CI_YML.read_text(encoding="utf-8")
    gate = text.split("\n  ci-ok:\n", 1)[1]
    assert "ci-lint gate" in gate
    assert "python -m ci.ci_plan gate-plan" in gate
    assert "--needs needs.json --reuse reuse-check.json --out gate-plan.json" in gate
    assert "--plan gate-plan.json" in gate
    assert "--attested-workflow ci.yml" in gate
    assert "--default-branch-reuse reuse-check.json" in gate
    assert '--event "$GITHUB_EVENT_PATH"' in gate
    assert "REUSE_EVIDENCE: ${{ needs.static.outputs.reuse_evidence }}" in gate
    assert "reuse_evidence: ${{ steps.reuse.outputs.evidence_json }}" in text
    assert "MINIMAL:" not in gate
    assert "for result in" not in gate


@pytest.mark.parametrize(
    "path",
    [
        BUILD_YML,
        CI_YML.with_name("rm-protection-docker.yml"),
        CI_YML.parent.parent.parent / "bosn.toml",
    ],
)
def test_builds_leave_compile_concurrency_to_soldr(path: Path) -> None:
    text = path.read_text(encoding="utf-8")
    assert not re.search(r"^\s*(?:SOLDR_JOBS|CARGO_BUILD_JOBS)\s*[:=]", text, re.MULTILINE)


def test_every_target_is_unique():
    triples = [target.triple for target in TARGETS]
    assert len(triples) == len(set(triples))


def test_core_tier_avoids_hosted_macos():
    """The ci-test tier may add Windows, but macOS is reserved for full CI."""
    core = selected(TargetTier.CORE)
    families = {triple.split("-")[2] for triple in (target.triple for target in core)}
    assert families == {"linux", "windows"}


def test_full_and_release_include_both_hosted_macos_architectures():
    from ci.ci_plan import CiMode, CiPlanInput, compute_ci_plan

    full = {target.triple for target in selected(TargetTier.FULL)}
    assert {"aarch64-apple-darwin", "x86_64-apple-darwin"} <= full
    release = {entry["target"] for entry in _include_rows(release_matrix())}
    assert {"aarch64-apple-darwin", "x86_64-apple-darwin"} <= release
    workflow = CI_YML.read_text(encoding="utf-8")
    arm = _job_block(workflow, "build-macos-arm")
    assert "needs: pre-build-gate" in arm
    assert "!cancelled()" in arm
    assert "needs.pre-build-gate.result == 'success'" in arm
    assert "fromJSON(needs.pre-build-gate.outputs.plan).allow_build_macos_arm" in arm
    full_plan = compute_ci_plan(
        CiPlanInput(
            mode=CiMode.FULL,
            event_name="schedule",
            ref="refs/heads/main",
            candidate_sha="",
            source_ref="a" * 40,
            pool_eligible=False,
            dell_pool=False,
            dylints_changed=False,
            skip_lint=False,
            reuse=False,
            run_linux_integration=False,
            run_linux_harness=False,
            run_hosted_macos_arm=True,
        )
    )
    assert full_plan.run_macos_arm_build
    assert full_plan.run_macos_x64
    gate = workflow.split("\n  ci-ok:\n", 1)[1]
    assert "- test-macos-arm" in gate
    assert "- test-macos-x64" in gate


def test_release_keeps_six_wheels_and_builds_two_separate_static_linux_assets() -> None:
    wheels = _include_rows(release_matrix())
    musl = _include_rows(static_musl_matrix())
    assert len(wheels) == 6
    assert {row["target"] for row in musl} == {
        "x86_64-unknown-linux-musl",
        "aarch64-unknown-linux-musl",
    }
    assert all(row["strategy"] == "soldr" for row in musl)
    assert all(row["artifact"].startswith("standalone-musl-") for row in musl)
    assert not any(row["artifact"].startswith("wheels-") for row in musl)
    assert all(row["runs-on"] == "ubuntu-24.04" for row in musl)


def test_full_tier_is_a_superset_of_core():
    core = {target.triple for target in selected(TargetTier.CORE)}
    full = {target.triple for target in selected(TargetTier.FULL)}
    assert core < full
    assert full == {target.triple for target in TARGETS}


def test_minimal_and_extended_modes_are_strict_subsets():
    minimal = {target.triple for target in selected(Mode.MINIMAL)}
    extended = {target.triple for target in selected(Mode.EXTENDED)}
    full = {target.triple for target in selected(Mode.FULL)}
    assert minimal == {"x86_64-unknown-linux-gnu"}
    assert minimal < extended < full


@pytest.mark.parametrize(
    ("event", "dispatch", "labels", "expected"),
    [
        ("pull_request", "", "", Mode.MINIMAL),
        ("pull_request", "", "ci-test", Mode.EXTENDED),
        ("push", "", "", Mode.MINIMAL),
        ("merge_group", "", "", Mode.MINIMAL),
        ("schedule", "", "", Mode.FULL),
    ],
)
def test_resolve_tier(event, dispatch, labels, expected):
    assert resolve_tier(event, dispatch, labels) is expected


@pytest.mark.parametrize(
    "labels",
    [
        "ci-full",
        "ci:full",
        "ci-test,ci-full",
        "ci-windows,ci-full",
        "ci-macos,ci-full",
        "ci-windows,ci:full",
    ],
)
def test_pr_ci_full_label_fails_closed(labels: str) -> None:
    """PR ci-full / ci:full is banned fail-closed (#3640, mirroring soldr#5819)."""
    with pytest.raises(
        ValueError,
        match=r"banned.*ci-windows.*ci-macos.*ci-test.*workflow_dispatch",
    ):
        resolve_tier("pull_request", "", labels)
    # Nightly schedule and verified workflow_dispatch still resolve Mode.FULL.
    assert resolve_tier("schedule", "", "") is Mode.FULL
    assert resolve_tier("workflow_dispatch", "full", "", "a" * 40, "a" * 40, True) is Mode.FULL


def test_full_dispatch_requires_exact_candidate_sha():
    assert resolve_tier("workflow_dispatch", "full", "", "a" * 40, "a" * 40, True) is Mode.FULL
    assert resolve_tier("workflow_dispatch", "full", "", "a" * 40, "b" * 40, True) is Mode.FULL
    with pytest.raises(ValueError, match="provenance"):
        resolve_tier("workflow_dispatch", "full", "", "a" * 40, "b" * 40, False)
    with pytest.raises(ValueError, match="candidate"):
        resolve_tier("workflow_dispatch", "full", "")


def test_pr_and_dispatch_source_ref_is_pinned_in_every_job():
    text = CI_YML.read_text(encoding="utf-8")
    assert "github.event.pull_request.head.sha" in text
    assert "git merge-base --is-ancestor" in text
    assert "git diff --quiet" in text
    for name in ("_build-target.yml", "_run-tests.yml"):
        reusable = CI_YML.with_name(name).read_text(encoding="utf-8")
        assert "source_ref:" in reusable, name
        assert "ref: ${{ inputs.source_ref || github.sha }}" in reusable, name
    # Every build/test reusable-workflow caller pins source_ref from a typed plan output.
    jobs = _ci_jobs()
    reusable_callers = [
        name
        for name, job in jobs.items()
        if str(job.get("uses", "")).startswith("./.github/workflows/_")
    ]
    assert len(reusable_callers) == 14
    for caller in reusable_callers:
        src_ref = str(jobs[caller].get("with", {}).get("source_ref", ""))
        assert ".outputs.plan" in src_ref, (caller, src_ref)
        assert ".source_ref" in src_ref, (caller, src_ref)
    # The one lint job and the dylint crate test job check out the same pinned SHA.
    for direct in ("lint", "dylint-crates"):
        block = _job_block(text, direct)
        assert ".outputs.plan).source_ref }}" in block, direct


def test_harness_suite_runs_in_extended_and_full_mode_and_is_gated():
    from ci.ci_plan import CiMode, CiPlanInput, compute_ci_plan

    text = CI_YML.read_text(encoding="utf-8")
    block = _job_block(text, "test-linux-x64-harness")
    assert "needs: post-linux-build-gate" in block
    assert "fromJSON(needs.post-linux-build-gate.outputs.plan).allow_harness" in block
    assert "suite: harness" in block
    assert "shard: [py1of3, py2of3, py3of3]" in block
    assert "shard: ${{ matrix.shard }}" in block
    for mode in (CiMode.EXTENDED, CiMode.FULL):
        assert compute_ci_plan(
            CiPlanInput(
                mode=mode,
                event_name="pull_request",
                ref="refs/pull/1/merge",
                candidate_sha="",
                source_ref="a" * 40,
                pool_eligible=False,
                dell_pool=False,
                dylints_changed=False,
                skip_lint=False,
                reuse=False,
                run_linux_integration=False,
                run_linux_harness=False,
                run_hosted_macos_arm=False,
            )
        ).run_test_linux_x64_harness
    gate = text.split("\n  ci-ok:\n", 1)[1]
    assert "- test-linux-x64-harness" in gate
    run_tests = CI_YML.with_name("_run-tests.yml").read_text(encoding="utf-8")
    assert "@anthropic-ai/claude-code@" in run_tests
    assert "fromJSON(steps.plan.outputs.plan).install_claude_code" in run_tests


def test_pinned_claude_code_never_installs_into_the_node_toolcache():
    # zackees/ci.yml#404: a bare `npm install -g` writes the shared Node
    # toolcache, which non-root runners do not own (EACCES).
    run_tests = CI_YML.with_name("_run-tests.yml").read_text(encoding="utf-8")
    step = run_tests.split("- name: Install pinned Claude Code\n", 1)[1]
    step = step.split("\n      - name:", 1)[0]
    assert '--prefix "$prefix"' in step
    assert 'prefix="$RUNNER_TEMP/' in step
    assert '"$prefix/bin" >> "$GITHUB_PATH"' in step
    assert "ACT" not in step
    assert "RUNNER_ENVIRONMENT" not in step


def test_each_target_executes_both_test_suites_and_gate_checks_every_target():
    text = CI_YML.read_text(encoding="utf-8")
    gate = text.split("\n  ci-ok:\n", 1)[1]
    for name in ("windows-x64", "macos-arm", "linux-arm", "windows-arm", "macos-x64"):
        match = re.search(
            rf"^  test-{name}:\n(.*?)(?=^  [a-z0-9-]+:|\Z)",
            text,
            re.MULTILINE | re.DOTALL,
        )
        assert match, name
        block = match.group(1)
        if name == "macos-x64":
            # TEST-006 (#3423): Linux-hosted Tier 1 Darling + Tier 2 KVM.
            assert "suite: darling-unit" in block
            assert "suite: kvm-kernel" in block
        elif name == "linux-arm":
            assert "suite: unit" in block
            for shard in ("py1of3", "py2of3", "py3of3"):
                assert f"shard: {shard}" in block, (name, shard)
        elif name == "windows-arm":
            assert "suite: unit" in block
            for shard in ("py1of2", "py2of2"):
                assert f"shard: {shard}" in block, (name, shard)
        else:
            assert "suite: [unit, integration]" in block, name
        assert f"- test-{name}" in gate, name

    unit = text.split("\n  test-linux-x64-unit:\n", 1)[1].split(
        "\n  test-linux-x64-integration:\n", 1
    )[0]
    integration = text.split("\n  test-linux-x64-integration:\n", 1)[1].split(
        "\n  build-windows-x64:\n", 1
    )[0]
    assert "suite: unit" in unit
    assert "suite: integration" in integration
    assert "shard: [py1of3, py2of3, py3of3]" in integration
    assert "shard: ${{ matrix.shard }}" in integration
    assert "fromJSON(needs.post-linux-build-gate.outputs.plan).allow_integration" in integration
    assert "- test-linux-x64-unit" in gate
    assert "- test-linux-x64-integration" in gate


def test_unknown_ci_label_fails_closed():
    with pytest.raises(ValueError, match="unknown"):
        resolve_tier("pull_request", "", "ci-ful")


def test_workflow_binds_dispatch_and_labels_to_mode():
    text = CI_YML.read_text(encoding="utf-8")
    assert "types: [opened, synchronize, reopened, edited, labeled, unlabeled]" in text
    assert "candidate_sha:" in text
    assert "CANDIDATE_SHA: ${{ inputs.candidate_sha }}" in text
    assert "EVENT_SHA: ${{ github.sha }}" in text
    assert "run: python -m ci.ci_matrix" in text
    assert "plan: ${{ steps.plan.outputs.plan }}" in text
    assert "python -m ci.ci_plan plan" in text
    assert "--plan gate-plan.json" in text


def test_ci_ok_runs_pinned_ci_lint_precheck_and_ci_toml_is_rust_pypi_app():
    import tomllib

    ci_toml_text = (CI_YML.parents[2] / "ci.toml").read_text(encoding="utf-8")
    ci_toml = tomllib.loads(ci_toml_text)
    pin = str(ci_toml["linter"])
    assert re.fullmatch(r"forge-ci/ci\.yml@[0-9a-f]{40}", pin), pin
    sha = pin.removeprefix("forge-ci/ci.yml@")
    text = CI_YML.read_text(encoding="utf-8")
    # `CI OK` always runs; an attested PR skips `lint`, so the check cannot live there.
    ci_ok = _job_block(text, "ci-ok")
    assert f"repository: forge-ci/ci.yml\n          ref: {sha}" in ci_ok
    assert "path: .ci-lint" in ci_ok
    assert "ci_lint precheck --local --repo ." in ci_ok
    precheck, verify = ci_ok.split("- name: Check results", 1)
    assert (
        "RUN_PRECHECK: ${{ fromJSON(needs.static.outputs.plan || '{}').run_build_linux_x64 }}"
        in precheck
    )
    assert "env.RUN_PRECHECK == 'true'" in precheck.split("- name: Policy precheck (ci-lint)", 1)[1]
    assert "RUN_PRECHECK" not in verify
    assert "--attested-workflow ci.yml" in verify
    assert "--with ./.ci-lint ci-lint gate" in ci_ok
    assert "ci-lint precheck" not in _job_block(text, "lint")
    janitor = _job_block(text, "queue-cache-janitor")
    assert "auto-tag" in janitor
    assert "release-drift-alarm" in janitor

    # CT-004: every ci-lint pin across workflows must stay in sync with ci.toml.
    # `pool-select` has its own pin: the Dell runners allowlist that commit.
    for workflow in sorted(CI_YML.parent.glob("*.yml")):
        wf_text = workflow.read_text(encoding="utf-8")
        found_shas = set(re.findall(r"forge-ci/ci\.yml@([0-9a-f]{40})", wf_text))
        assert found_shas <= {sha}, f"{workflow.name} has stale forge-ci/ci.yml pins: {found_shas}"
        for match in re.finditer(
            r"repository:\s*forge-ci/ci\.yml\n\s+ref:\s*([0-9a-f]{40})", wf_text
        ):
            assert match.group(1) == sha, f"{workflow.name} checkout ref mismatch: {match.group(1)}"

    # Fleet policy alignment (forge-ci/ci.yml#709 / #710, talos-hq/clud#3501, #3549).
    assert "GEN-039" in ci_toml_text
    assert "GEN-041" in ci_toml_text
    assert "GEN-042" in ci_toml_text
    assert ci_toml["schema"] == 3
    assert ci_toml["profile"] == "rust-pypi-app"
    assert ci_toml["linter"] == pin
    assert ci_toml["repo"]["visibility"] == "public"
    assert ci_toml["local"]["runner"] == "soldr-host"
    binaries = set(ci_toml["rust"]["tests"]["binaries"])
    assert {"clud:test:integration", "tap-gate:test:cli", "mock-agent:test:ready"} <= binaries


def test_every_build_waits_for_mode_and_full_is_complete():
    text = CI_YML.read_text(encoding="utf-8")
    lint = _job_block(text, "lint")
    assert "mode == 'full'" not in lint
    assert "soldr lint rust --check --cross-dylint" in lint
    assert "Test dylint crates" not in lint
    dylint_crates = _job_block(text, "dylint-crates")
    assert "Test dylint crates" in dylint_crates
    assert "soldr cargo test --locked" in dylint_crates
    assert "- lint" in text.split("\n  ci-ok:\n", 1)[1]
    assert "- dylint-crates" in text.split("\n  ci-ok:\n", 1)[1]
    assert not (CI_YML.parent / "_dylint.yml").exists()
    for name in ("linux-x64", "windows-x64", "macos-arm", "linux-arm", "windows-arm", "macos-x64"):
        block = _job_block(text, f"build-{name}")
        assert "needs: pre-build-gate" in block, name
        field = f"allow_build_{name.replace('-', '_')}"
        assert f"fromJSON(needs.pre-build-gate.outputs.plan).{field}" in block, name
    pre_build = _job_block(text, "pre-build-gate")
    assert "needs: [static, cache-maint, pool-builds]" in pre_build
    assert "--plan gate-plan.json" in text


def test_every_target_cross_compiles_on_linux():
    """No native-builder fallback survives: one build host for all six triples.

    That is the whole point of build-once/run-everywhere -- a single triple
    escaping to its own native runner reintroduces the cold C++ build the
    redesign exists to delete.
    """
    include = _include_rows(build_matrix(selected(Mode.FULL)))
    assert len(include) == len(TARGETS)
    assert all(entry["runs-on"] == "ubuntu-24.04" for entry in include)


def test_darwin_and_windows_use_the_soldr_blessed_cross_path():
    """The legacy passthrough in soldr's docs/CROSS_COMPILE.md is
    `cargo xwin` / `cargo zigbuild`; (cross-lint: allow — named on purpose)
    `soldr build` is the blessed surface. Pinning this here keeps a future
    edit from silently regressing to a hand-installed cross wrapper."""
    include = _include_rows(build_matrix(selected(Mode.FULL)))
    crossed = [
        entry for entry in include if "apple" in entry["target"] or "windows" in entry["target"]
    ]
    assert len(crossed) == 4
    assert all(entry["strategy"] == "soldr" for entry in crossed)


def test_no_target_uses_a_hand_installed_cross_wrapper_for_msvc_or_darwin():
    for target in TARGETS:
        if "windows" in target.triple or "apple" in target.triple:
            assert target.strategy is Strategy.SOLDR, target.triple


def test_cross_argv_never_routes_apple_or_msvc_through_a_banned_tool():
    """The behavioural half of #637, and the half a text scan cannot do.

    `ci/banned_cross_tools.py` catches a literal command with a literal target.
    It cannot follow a target held in a variable — and `cargo_argv` takes the
    target as an argument, so every real invocation in this repo is exactly the
    shape the text scan is blind to.

    So ask the real function. For every triple in the matrix, with every
    strategy it could plausibly be given, assert the argv it produces names no
    banned wrapper when the target is Apple or MSVC. A future edit that routes
    a darwin build through zigbuild fails here even though no file contains the
    string `zigbuild --target aarch64-apple-darwin`.
    """
    from ci.xbuild import cargo_argv

    banned = ("xwin", "zigbuild", "zig", "cross", "osxcross")  # cross-lint: allow
    soldr_owned = [t for t in TARGETS if "apple" in t.triple or "windows" in t.triple]
    assert soldr_owned, "matrix has no crossed targets; this test would be vacuous"

    for target in soldr_owned:
        # Not just the strategy the matrix assigns today: a future edit could
        # change it, and the point is that no strategy may reach a banned tool
        # for these triples.
        for strategy in ("native", "zigbuild", "soldr"):
            for subcommand in (["build"], ["test", "--no-run"], ["clippy"]):
                if strategy == "zigbuild":
                    # Refused outright rather than silently producing a working
                    # zigbuild argv. Returning something safe would let the
                    # misconfiguration sit in the matrix unnoticed.
                    with pytest.raises(ValueError, match="soldr"):
                        cargo_argv(subcommand, target.triple, strategy)
                    continue
                argv = cargo_argv(subcommand, target.triple, strategy)
                assert not any(token in banned for token in argv), (
                    f"{target.triple} / {strategy} / {subcommand[0]} produced "
                    f"{argv}, which drives a banned cross tool"
                )


def test_gnu_linux_is_now_soldr_owned_and_refuses_zig():
    """soldr#2299 reversal: soldr 0.8.39's catalogue GNU toolchain replaced zig
    for *-unknown-linux-gnu, so routing a GNU/Linux build through zigbuild is
    refused, exactly as for Apple/MSVC. (Was the zig-stays-for-Linux counter-
    weight to #637.)"""
    from ci.xbuild import cargo_argv, is_soldr_owned

    assert is_soldr_owned("x86_64-unknown-linux-gnu")
    assert is_soldr_owned("aarch64-unknown-linux-gnu")
    with pytest.raises(ValueError, match="soldr"):
        cargo_argv(["build"], "aarch64-unknown-linux-gnu", "zigbuild")
    # The blessed surface is what a GNU/Linux build uses now.
    assert cargo_argv(["build"], "x86_64-unknown-linux-gnu", "soldr")[:2] == ["soldr", "build"]


def test_test_matrix_always_uses_native_runners():
    include = _include_rows(exec_matrix(selected(Mode.FULL)))
    assert len(include) == len(TARGETS) * len(SUITES)
    expected = {target.triple: target.exec_runs_on for target in TARGETS}
    for entry in include:
        assert entry["runs-on"] == expected[entry["target"]]
        assert entry["suite"] in SUITES


def test_release_matrix_ships_exactly_one_sdist():
    include = _include_rows(release_matrix())
    sdists = [entry for entry in include if entry["include-sdist"]]
    assert len(sdists) == 1
    assert sdists[0]["target"] == SDIST_TARGET


def test_macos_only_release_matrix_keeps_both_darwin_wheels(capsys, monkeypatch):
    """Auto Release's notarize_only builds both macOS wheels; smoke is in macos-release-attest."""
    from ci import ci_matrix

    monkeypatch.delenv("GITHUB_OUTPUT", raising=False)
    assert ci_matrix.main(["--release", "--macos-only"]) == 0
    outputs = dict(line.split("=", 1) for line in capsys.readouterr().out.splitlines())
    darwin = {"aarch64-apple-darwin", "x86_64-apple-darwin"}
    build = json.loads(outputs["build"])["include"]
    assert {row["target"] for row in build} == darwin
    assert {row["artifact"] for row in build} == {"wheels-macos-arm", "wheels-macos-x86"}
    # macOS wheel-smoke is consolidated into Tier 3 `macos-release-attest` (#3423).
    assert json.loads(outputs["smoke"])["include"] == []


def test_macos_three_tier_ci_and_timeout_floors() -> None:
    """#3423 / TEST-006: macos-x64 runs on Linux (Darling + KVM) and macOS timeouts >= 45m."""
    from ci.run_tests_plan import TestSuite, compute_timeout_minutes

    text = CI_YML.read_text(encoding="utf-8")
    x64 = _job_block(text, "test-macos-x64")
    assert "runs-on: ubuntu-24.04" in x64
    assert "macos-15-intel" not in x64
    assert "suite: darling-unit" in x64
    assert "suite: kvm-kernel" in x64
    arm = _job_block(text, "test-macos-arm")
    assert "needs: post-macos-arm-gate" in arm
    assert "fromJSON(needs.post-macos-arm-gate.outputs.plan).allow_test_macos_arm" in arm
    static_block = _job_block(text, "static")
    assert "ROUTING_JSON: ${{ steps.mode.outputs.routing }}" in static_block
    assert "SKIP_HOSTED_MACOS:" in static_block
    run_tests = CI_YML.with_name("_run-tests.yml").read_text(encoding="utf-8")
    assert "timeout-minutes: ${{ inputs.timeout-minutes }}" in run_tests
    assert compute_timeout_minutes("x86_64-apple-darwin", TestSuite.KVM_KERNEL) == 60
    assert compute_timeout_minutes("x86_64-apple-darwin", TestSuite.DARLING_UNIT) == 45
    assert compute_timeout_minutes("aarch64-apple-darwin", TestSuite.UNIT) == 60
    assert compute_timeout_minutes("aarch64-apple-darwin", TestSuite.INTEGRATION) == 60


def test_release_matrix_artifact_names_are_unique_and_complete():
    include = _include_rows(release_matrix())
    artifacts = [entry["artifact"] for entry in include]
    assert len(artifacts) == len(TARGETS) == len(set(artifacts))
    assert all(name.startswith("wheels-") for name in artifacts)


def test_release_matrix_uses_the_same_strategies_as_ci():
    """Release must ship what CI tested.

    If release built natively while CI only exercised cross-built binaries, CI
    would never have validated the artifact that ships.
    """

    def strategies(matrix):
        return {entry["target"]: entry["strategy"] for entry in matrix["include"]}

    assert strategies(build_matrix(selected(Mode.FULL))) == strategies(release_matrix())


def test_ci_never_runs_rust_doctests():
    """Rust doc-tests are retired; CI lint policy is Clippy + Dylint only."""
    build_target = (CI_YML.parent / "_build-target.yml").read_text(encoding="utf-8")
    ci_text = CI_YML.read_text(encoding="utf-8")
    assert "- name: Doc tests" not in build_target
    assert "doctest:" not in build_target
    assert "doctest:" not in ci_text


def test_ci_yml_covers_exactly_the_targets_table():
    """ci.yml spells out one build/test job pair per triple; keep them in sync.

    The pairs cannot be a matrix: `needs:` on a matrix job is all-or-nothing in
    GitHub Actions, so a single test matrix would make the fast Linux lane wait
    on the slowest cross-build. The cost of that workaround is hand-written
    YAML, and the cost of hand-written YAML is drift -- which is what this test
    exists to prevent.
    """
    text = CI_YML.read_text(encoding="utf-8")
    declared = set(re.findall(r"^      target: (\S+)$", text, re.MULTILINE))
    assert declared == {target.triple for target in TARGETS}

    # Every build job must have a matching test job that depends on it (directly or via its
    # Stage-1 post-build gate), or the triple gets compiled and then never exercised.
    jobs = _ci_jobs()
    build_jobs = {name.removeprefix("build-") for name in jobs if name.startswith("build-")}

    def _transitive_needs(job_id: str) -> set[str]:
        seen: set[str] = set()
        raw = jobs[job_id].get("needs")
        stack = [raw] if isinstance(raw, str) else list(raw or [])
        while stack:
            cur = stack.pop()
            if cur in seen:
                continue
            seen.add(cur)
            parent = jobs.get(cur, {}).get("needs")
            if isinstance(parent, str):
                stack.append(parent)
            elif isinstance(parent, list):
                stack.extend(parent)
        return seen

    test_builds = {
        dep.removeprefix("build-")
        for name in jobs
        if name.startswith("test-")
        for dep in _transitive_needs(name)
        if dep.startswith("build-")
    }
    assert build_jobs == test_builds
    assert len(build_jobs) == len(TARGETS)


def test_ci_yml_job_configuration_matches_the_targets_table():
    """The hand-written jobs must preserve every registry field, not just names."""
    text = CI_YML.read_text(encoding="utf-8")
    expected = {target.triple: target for target in TARGETS}

    build_blocks = re.findall(
        r"^  build-[a-z0-9-]+:\n(.*?)(?=^  [a-z0-9-]+:|\Z)",
        text,
        re.MULTILINE | re.DOTALL,
    )
    declared_builds = {}
    for block in build_blocks:
        triple = re.search(r"^      target: (\S+)$", block, re.MULTILINE)
        runner = re.search(r"^      runs-on: (\S+)$", block, re.MULTILINE)
        strategy = re.search(r"^      strategy: (\S+)$", block, re.MULTILINE)
        assert triple
        assert runner
        assert strategy
        declared_builds[triple.group(1)] = (runner.group(1), strategy.group(1))

    assert declared_builds == {
        triple: (target.build_runs_on, target.strategy.to_wire())
        for triple, target in expected.items()
    }

    test_blocks = re.findall(
        r"^  test-[a-z0-9-]+:\n(.*?)(?=^  [a-z0-9-]+:|\Z)",
        text,
        re.MULTILINE | re.DOTALL,
    )
    declared_exec = {}
    for block in test_blocks:
        triple = re.search(r"^      target: (\S+)$", block, re.MULTILINE)
        runner = re.search(r"^      runs-on: (\S+)$", block, re.MULTILINE)
        assert triple
        assert runner
        declared_exec[triple.group(1)] = runner.group(1)

    assert declared_exec == {triple: target.exec_runs_on for triple, target in expected.items()}


def test_ci_yml_never_requests_a_release_profile():
    """Requirement: only the release pipeline builds --release.

    _build-target.yml also guards this at run time on `github.workflow`, but a
    static check fails in `bash test` rather than after a runner has spun up.
    """
    assert "profile: release" not in CI_YML.read_text(encoding="utf-8")


def test_matrices_are_json_serializable_for_github_actions():
    """`fromJSON()` in the workflow needs valid, single-line JSON."""
    for matrix in (
        build_matrix(selected(Mode.FULL)),
        exec_matrix(selected(TargetTier.CORE)),
        release_matrix(),
        static_musl_matrix(),
    ):
        encoded = json.dumps(matrix, separators=(",", ":"))
        assert "\n" not in encoded
        assert json.loads(encoded) == matrix


def test_ci_windows_label_selects_linux_x64_and_windows_x64():
    """#1310 fast Windows iteration; #1652 keeps the routine Linux x64 lanes."""
    assert resolve_tier("pull_request", "", "ci-windows") is Mode.WINDOWS
    assert [t.triple for t in selected(Mode.WINDOWS)] == [
        "x86_64-unknown-linux-gnu",
        "x86_64-pc-windows-msvc",
    ]
    # Merge-gating tiers win when both labels are present; ci-full is banned on PRs.
    assert resolve_tier("pull_request", "", "ci-windows,ci-test") is Mode.EXTENDED
    with pytest.raises(ValueError, match="banned"):
        resolve_tier("pull_request", "", "ci-windows,ci-full")


def test_ci_macos_label_selects_linux_x64_and_both_darwin_triples():
    """Native macOS evidence without ci-full's Windows and Linux ARM lanes."""
    assert resolve_tier("pull_request", "", "ci-macos") is Mode.MACOS
    assert [t.triple for t in selected(Mode.MACOS)] == [
        "x86_64-unknown-linux-gnu",
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
    ]
    assert resolve_tier("pull_request", "", "ci-macos,ci-test") is Mode.EXTENDED
    with pytest.raises(ValueError, match="banned"):
        resolve_tier("pull_request", "", "ci-macos,ci-full")
    from ci.ci_plan import CiMode, CiPlanInput, compute_ci_plan

    assert resolve_tier("pull_request", "", "ci-macos,ci-windows") is Mode.WINDOWS_MACOS
    assert [t.triple for t in selected(Mode.WINDOWS_MACOS)] == [
        "x86_64-unknown-linux-gnu",
        "x86_64-pc-windows-msvc",
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
    ]
    plan = compute_ci_plan(
        CiPlanInput(
            mode=CiMode.MACOS,
            event_name="pull_request",
            ref="refs/pull/1/merge",
            candidate_sha="",
            source_ref="a" * 40,
            pool_eligible=False,
            dell_pool=False,
            dylints_changed=False,
            skip_lint=False,
            reuse=False,
            run_linux_integration=False,
            run_linux_harness=False,
            run_hosted_macos_arm=True,
        )
    )
    assert plan.run_macos_arm_build
    assert plan.run_macos_x64
    assert not plan.run_windows_x64
    assert not plan.run_windows_arm
    assert not plan.run_linux_arm
    assert not plan.run_test_linux_x64_integration


def test_refresh_workflows_disable_persist_credentials() -> None:
    """#3640: bot-push refresh workflows must set persist-credentials: false on checkout
    so github-actions[bot]'s contents:read extraheader does not override REFRESH_BOT_TOKEN."""
    for workflow_name in ("refresh-openrouter-catalog.yml", "refresh-model-contexts.yml"):
        workflow_path = CI_YML.with_name(workflow_name)
        doc = yaml.safe_load(workflow_path.read_text(encoding="utf-8"))
        assert isinstance(doc, dict), workflow_name
        jobs = doc.get("jobs")
        assert isinstance(jobs, dict), workflow_name
        assert jobs, workflow_name
        checkout_steps = [
            step
            for job in jobs.values()
            if isinstance(job, dict)
            for step in job.get("steps", [])
            if isinstance(step, dict) and str(step.get("uses", "")).startswith("actions/checkout@")
        ]
        assert checkout_steps, f"{workflow_name} has no actions/checkout step"
        for step in checkout_steps:
            with_cfg = step.get("with")
            assert isinstance(with_cfg, dict), (
                f"{workflow_name} checkout step must configure `with: persist-credentials: false`"
            )
            assert with_cfg.get("persist-credentials") is False, (
                f"{workflow_name} checkout step must set persist-credentials: false to avoid "
                "403 push failures when using REFRESH_BOT_TOKEN"
            )


def test_ci_windows_mode_runs_and_gates_on_the_routine_linux_lanes():
    """#1652: with no merge queue, a green `CI OK` in windows mode must imply the
    routine (minimal) Linux lanes passed on the same run, hence the same SHA."""
    from ci.ci_plan import CiMode, CiPlanInput, compute_ci_plan

    plan = compute_ci_plan(
        CiPlanInput(
            mode=CiMode.WINDOWS,
            event_name="pull_request",
            ref="refs/pull/1/merge",
            candidate_sha="",
            source_ref="a" * 40,
            pool_eligible=False,
            dell_pool=False,
            dylints_changed=False,
            skip_lint=False,
            reuse=False,
            run_linux_integration=False,
            run_linux_harness=False,
            run_hosted_macos_arm=False,
        )
    )
    assert plan.run_lint
    assert plan.run_build_linux_x64
    assert plan.run_windows_x64
    assert not plan.run_test_linux_x64_integration
    text = CI_YML.read_text(encoding="utf-8")
    gate = text.split("\n  ci-ok:\n", 1)[1]
    for job in (
        "static",
        "lint",
        "build-linux-x64",
        "test-linux-x64-unit",
        "build-windows-x64",
        "test-windows-x64",
    ):
        assert f"- {job}" in gate, job


def test_unified_soldr_lint_runs_beside_builds_and_replaces_per_target_clippy():
    """One parallel `soldr lint --check --cross-dylint` job owns Clippy + Dylint.

    Replacing the 4-shard `_dylint.yml` matrix, separate `lint-linux-x64` job,
    and the per-target cross-build Clippy passes keeps the build jobs pure
    compiles while checking every target in `[workspace.metadata.soldr].targets`.
    """
    text = CI_YML.read_text(encoding="utf-8")
    assert "\n  lint-linux-x64:\n" not in text
    assert "\n  dylint:\n" not in text
    lint = _job_block(text, "lint")
    assert "soldr lint rust --check --cross-dylint" in lint
    assert "fromJSON(needs.pre-lint-gate.outputs.plan).allow_lint" in lint
    for build_job in (
        "build-linux-x64",
        "build-windows-x64",
        "build-macos-arm",
        "build-linux-arm",
        "build-windows-arm",
        "build-macos-x64",
    ):
        block = _job_block(text, build_job)
        assert "clippy:" not in block, build_job
    gate = text.split("\n  ci-ok:\n", 1)[1]
    assert "- lint" in gate
    reusable = (CI_YML.parent / "_build-target.yml").read_text(encoding="utf-8")
    assert "fromJSON(steps.plan.outputs.plan).build_binaries" in reusable
    assert "clippy" not in reusable.lower()
    setup = (CI_YML.parent.parent / "actions" / "setup-build" / "action.yml").read_text(
        encoding="utf-8"
    )
    # The caller's policy reaches setup-soldr unchanged: its `auto` already
    # skips every ref but the default branch (zackees/setup-soldr#587).
    assert "save-cache: ${{ inputs.save-cache }}" in setup


#: Commands that make a job a lint job. `dylint-crates` runs `cargo test` only.
_LINT_COMMANDS = re.compile(
    r"soldr lint|ruff|basedpyright|pyrighter|shellcheck"
    r"|ci/lint\.py|ci\.lint|cargo fmt|cargo clippy|bash lint"
)

#: The static half of `lint`, in order. Each command runs exactly once.
STATIC_LINT_COMMANDS = (
    "PYTHONPATH=. .venv/bin/python ci/lint.py --static-only --within-soldr-lint",
)


def _ci_jobs() -> dict:
    return yaml.safe_load(CI_YML.read_text(encoding="utf-8"))["jobs"]


def test_lint_is_the_only_lint_job() -> None:
    """Every lint command lives in `lint`, the one job lint attestations map to."""
    jobs = _ci_jobs()
    offenders = [
        (name, step.get("name"))
        for name, job in jobs.items()
        for step in job.get("steps", [])
        if _LINT_COMMANDS.search(str(step.get("run", "")))
    ]
    assert offenders
    assert {name for name, _ in offenders} == {"lint"}, offenders
    root = CI_YML.parent.parent.parent
    ci_toml = tomllib.loads((root / "ci.toml").read_text(encoding="utf-8"))
    assert ci_toml["lint"]["job"] == "lint"
    # No build waits for the long Rust lint; `CI OK` still requires it.
    for name, job in jobs.items():
        if name.startswith("build-"):
            assert "lint" not in job["needs"], name
    assert "lint" in jobs["ci-ok"]["needs"]
    assert "lint" in jobs["queue-cache-janitor"]["needs"]


def test_ci_ok_sees_every_job_whose_output_can_skip_a_gated_job() -> None:
    """The shared gate reads only `ci-ok`'s own needs, so an unseen selector fails the run."""
    jobs = _ci_jobs()
    gated = jobs["ci-ok"]["needs"]
    for job in gated:
        condition = str(jobs[job].get("if", ""))
        for producer in re.findall(r"needs\.([\w-]+)\.outputs\.", condition):
            assert producer in gated, f"{job} is skipped on {producer}'s output"


def test_static_checks_precede_the_rust_half_of_lint() -> None:
    """GEN-036: a Python, shell or guard failure stops the job before any toolchain."""
    steps = _ci_jobs()["lint"]["steps"]
    runs = [str(step.get("run", "")) for step in steps]
    positions = []
    for command in STATIC_LINT_COMMANDS:
        assert runs.count(command) == 1, command
        positions.append(runs.index(command))
    assert positions == sorted(positions)
    toolchain = next(
        index for index, step in enumerate(steps) if "setup-build" in str(step.get("uses", ""))
    )
    rust = next(index for index, run in enumerate(runs) if "soldr lint rust" in run)
    assert positions[-1] < toolchain < rust
    for step in steps[: rust + 1]:
        assert "continue-on-error" not in step, step.get("name")
        assert "if" not in step, step.get("name")
    # `soldr lint`'s repo extra is the static half again; the marker skips it.
    assert steps[rust]["env"]["CLUD_LINT_STATIC_DONE"] == "1"


def test_workflows_use_the_local_runner_signal_only_under_an_exception() -> None:
    """zackees/ci.yml ACT-003: stock actions work under bosn ci -> act2 as
    written. `ACT=true` is the local-runner signal for tuning a cache (size,
    pruning, compression), and actions read it themselves. A workflow may
    branch on it only where an action has no such knob, under a filed
    zackees/ci.yml exception named in the comment just above (#1740)."""
    github = CI_YML.parent.parent
    offenders = []
    for path in sorted(github.rglob("*.y*ml")):
        lines = path.read_text(encoding="utf-8").splitlines()
        for index, line in enumerate(lines):
            if "env.ACT" not in line:
                continue
            context = "\n".join(lines[max(0, index - 8) : index])
            if "zackees/ci.yml#" not in context:
                offenders.append(f"{path.relative_to(github)}:{index + 1}")
    assert offenders == [], offenders


ROUTINE_PR_JOBS = (
    "lint",
    "build-linux-x64",
    "test-linux-x64-unit",
)

# zackees/ci.yml GEN-021 (#162): a verified byte-identical merge may skip
# the VALIDATION lanes, but never the CACHE WRITERS. Lint and
# Build linux-x64 refresh the default-branch caches every PR restores from,
# so they run on every main push regardless of the reuse decision. This
# split is the load-bearing part of the wiring and is asserted, not assumed.
REUSE_SKIP_JOBS = ("test-linux-x64-unit",)
WRITER_JOBS = ("lint", "build-linux-x64")


def _job_block(text: str, job: str) -> str:
    return re.split(r"\n  [a-z][a-z0-9-]*:\n", text.split(f"\n  {job}:\n", 1)[1], maxsplit=1)[0]


def test_hosted_pr_checks_use_client_optional_standalone_attestation() -> None:
    """A stamp-free PR runs real hosted checks; valid standalone attestations skip only `lint`.

    `local-gate.toml` is retired in favor of standalone `ci-attestations.yml`
    (forge-ci/ci.yml#613, #621, #623). `ci-lint local-gate verify` exits 0 with
    `skip_lint=false` when unattested and fails closed on tampered trailers;
    `ci-ok` independently re-verifies any skipped `lint` job via
    `--attested-workflow ci.yml`.
    """
    from ci.ci_plan import CiMode, CiPlanInput, compute_ci_plan

    root = CI_YML.parent.parent.parent
    text = CI_YML.read_text(encoding="utf-8")
    assert not (root / "local-gate.toml").exists()
    attestations = (root / "ci-attestations.yml").read_text(encoding="utf-8")
    assert "ci.yml:lint:" in attestations
    assert "rust/all/lint" in attestations
    static = text.split("\n  static:\n", 1)[1].split("\n  cache-maint:\n", 1)[0]
    assert "python -m ci_lint local-gate verify --repo . --trust --github-output" in static
    assert "SKIP_LINT: ${{ steps.gate.outputs.skip_lint }}" in static
    gate = _job_block(text, "ci-ok")
    assert "--plan gate-plan.json --attested-workflow ci.yml --needs needs.json" in gate
    assert "continue-on-error" not in static
    assert "continue-on-error" not in gate
    # Valid standalone attestation skips only `lint`, never `build-linux-x64`.
    attested_plan = compute_ci_plan(
        CiPlanInput(
            mode=CiMode.MINIMAL,
            event_name="pull_request",
            ref="refs/pull/1/merge",
            candidate_sha="",
            source_ref="a" * 40,
            pool_eligible=False,
            dell_pool=False,
            dylints_changed=False,
            skip_lint=True,
            reuse=False,
            run_linux_integration=False,
            run_linux_harness=False,
            run_hosted_macos_arm=False,
        )
    )
    assert not attested_plan.run_lint
    assert attested_plan.run_build_linux_x64
    for job in ROUTINE_PR_JOBS:
        assert f"- {job}" in gate, job
        assert f"skip_{job}" not in gate, job


def test_default_branch_reuse_skips_validation_but_never_the_cache_writers() -> None:
    """zackees/ci.yml GEN-021 strategy (i).

    The whole point of keeping Lint and Build linux-x64 out of the reuse
    skip list is that they are the default-branch cache writers: every main
    push refreshes the caches that PRs restore from. If reuse could skip
    them, the caches would go stale for every downstream PR and the saving
    on the push would be paid back many times over on the PRs.
    """
    from ci.ci_plan import CiMode, CiPlanInput, compute_ci_plan

    text = CI_YML.read_text(encoding="utf-8")
    static = text.split("\n  static:\n", 1)[1].split("\n  cache-maint:\n", 1)[0]
    assert "if: github.event_name == 'push' && github.ref == 'refs/heads/main'" in static
    # Enforcement, not shadow, or the skips would never happen.
    assert "--mode enforce" in static
    assert "--mode shadow" not in static

    # Verified reuse on non-full main push skips validation (`skip_unit_reuse=True`)
    # and duplicate Lint (`skip_lint_reuse=True`) while keeping `build-linux-x64`
    # as the default-branch cache writer (#3602).
    reused = compute_ci_plan(
        CiPlanInput(
            mode=CiMode.MINIMAL,
            event_name="push",
            ref="refs/heads/main",
            candidate_sha="",
            source_ref="a" * 40,
            pool_eligible=False,
            dell_pool=False,
            dylints_changed=False,
            skip_lint=False,
            reuse=True,
            run_linux_integration=False,
            run_linux_harness=False,
            run_hosted_macos_arm=False,
        )
    )
    assert reused.skip_unit_reuse is True
    assert reused.skip_lint_reuse is True
    assert reused.run_lint is False
    assert reused.run_build_linux_x64 is True
    # Fail-closed: when reuse is false, validation and Lint are never skipped.
    not_reused = compute_ci_plan(
        CiPlanInput(
            mode=CiMode.MINIMAL,
            event_name="push",
            ref="refs/heads/main",
            candidate_sha="",
            source_ref="a" * 40,
            pool_eligible=False,
            dell_pool=False,
            dylints_changed=False,
            skip_lint=False,
            reuse=False,
            run_linux_integration=False,
            run_linux_harness=False,
            run_hosted_macos_arm=False,
        )
    )
    assert not_reused.skip_unit_reuse is False
    assert not_reused.skip_lint_reuse is False
    assert not_reused.run_lint is True


def test_preprune_is_ordered_before_writers_and_only_deletes_on_main_pushes() -> None:
    from ci.ci_plan import (
        CiMode,
        CiPlanInput,
        compute_ci_plan,
        evaluate_pre_build_gate,
        evaluate_pre_lint_gate,
    )
    from ci.workflow_plan_dsl import serialize_typed_plan

    text = CI_YML.read_text(encoding="utf-8")
    maintenance = _job_block(text, "cache-maint")
    assert "fromJSON(needs.static.outputs.plan).run_cache_maint" in maintenance
    assert "actions: write" in maintenance
    assert "uses: ./.github/actions/setup-exec" in maintenance
    assert '"$VENV_PY" -m ci.cache_lockfile_changed' in maintenance
    assert "--lockfile-changed --max-deletes 50" in maintenance

    jobs = _ci_jobs()
    assert jobs["lint"]["needs"] == "pre-lint-gate"
    assert jobs["pre-lint-gate"]["needs"] == ["static", "cache-maint", "lint-pool"]
    assert jobs["build-linux-x64"]["needs"] == "pre-build-gate"
    assert jobs["pre-build-gate"]["needs"] == ["static", "cache-maint", "pool-builds"]

    plan_json = serialize_typed_plan(
        compute_ci_plan(
            CiPlanInput(
                mode=CiMode.MINIMAL,
                event_name="push",
                ref="refs/heads/main",
                candidate_sha="",
                source_ref="a" * 40,
                pool_eligible=False,
                dell_pool=False,
                dylints_changed=False,
                skip_lint=False,
                reuse=False,
                run_linux_integration=False,
                run_linux_harness=False,
                run_hosted_macos_arm=False,
            )
        )
    )
    for cm_result, expected in (("success", True), ("skipped", True), ("failure", False)):
        lint_gate = evaluate_pre_lint_gate(
            {
                "static": {"result": "success", "outputs": {"plan": plan_json}},
                "cache-maint": {"result": cm_result, "outputs": {}},
                "lint-pool": {"result": "skipped", "outputs": {}},
            }
        )
        assert lint_gate.allow_lint is expected, cm_result
        build_gate = evaluate_pre_build_gate(
            {
                "static": {"result": "success", "outputs": {"plan": plan_json}},
                "cache-maint": {"result": cm_result, "outputs": {}},
                "pool-builds": {"result": "skipped", "outputs": {}},
            },
            forge_pool_labels="",
        )
        assert build_gate.allow_build_linux_x64 is expected, cm_result


def test_self_hosted_linux_x64_routing_stays_guarded() -> None:
    from ci.ci_plan import compute_pool_eligible
    from ci.run_tests_plan import TestSuite, compute_timeout_minutes

    text = CI_YML.read_text(encoding="utf-8")
    static = _job_block(text, "static")
    assert "FORGE_POOL_LABELS: ${{ vars.FORGE_POOL_LABELS }}" in static
    assert "CLUD_LINUX_X64_POOL_MODE: ${{ vars.CLUD_LINUX_X64_POOL_MODE }}" in static
    assert "IS_FORK: ${{ github.event.repository.fork }}" in static
    assert "PR_HEAD_REPO: ${{ github.event.pull_request.head.repo.full_name }}" in static
    assert compute_pool_eligible(
        forge_pool_labels='["self-hosted","forge-pool"]',
        pool_mode="",
        is_fork=False,
        event_name="pull_request",
        pr_head_repo="talos-hq/clud",
        repository="talos-hq/clud",
    )
    assert not compute_pool_eligible(
        forge_pool_labels='["self-hosted","forge-pool"]',
        pool_mode="hosted",
        is_fork=False,
        event_name="pull_request",
        pr_head_repo="talos-hq/clud",
        repository="talos-hq/clud",
    )
    assert not compute_pool_eligible(
        forge_pool_labels='["self-hosted","forge-pool"]',
        pool_mode="",
        is_fork=True,
        event_name="pull_request",
        pr_head_repo="other/clud",
        repository="talos-hq/clud",
    )
    assert not compute_pool_eligible(
        forge_pool_labels='["self-hosted","forge-pool"]',
        pool_mode="",
        is_fork=False,
        event_name="pull_request_target",
        pr_head_repo="talos-hq/clud",
        repository="talos-hq/clud",
    )
    # No legacy unleased JIT Dell labels remain anywhere in ci.yml or auto-release.yml (#3006).
    assert "clud-linux-x64" not in text

    pool_action = "forge-ci/ci.yml/actions/pool-select@dbe7551a381fc67dc0bbbf6c01d13574fc32a9f8"

    # Forge-ci first (#3006): `lint-pool` leases a Dell and, when Signal declines
    # (it always does for a pull request), queues on the shared Dell pool.
    lint_pool = _job_block(text, "lint-pool")
    assert pool_action in lint_pool
    assert "onboarded-labels: ${{ vars.FORGE_POOL_LABELS }}" in lint_pool
    assert "source: merge-queue" in lint_pool
    assert "lease-job: lint" in lint_pool
    assert "source: lease" in lint_pool
    assert "fallback: ${{ vars.FORGE_POOL_LABELS }}" in lint_pool
    assert "fallback: ubuntu-24.04" not in lint_pool
    lint = _job_block(text, "lint")
    assert (
        "runs-on: ${{ fromJSON(needs.pre-lint-gate.outputs.runner-labels || '\"ubuntu-24.04\"') }}"
        in lint
    )

    # #3006/#3181/#3424: `pool-builds` routes all Linux x64 compute jobs plus
    # trusted-ref `forge-darling` / `forge-kvm` capability lanes via Signal
    # `pool-select` with `ubuntu-24.04` fail-open fallback.
    build_pool = _job_block(text, "pool-builds")
    assert pool_action in build_pool
    assert "onboarded-labels: ${{ vars.FORGE_POOL_LABELS }}" in build_pool
    assert "source: merge-queue" in build_pool
    # Only the privileged Darling and KVM lanes may fall back to hosted.
    assert build_pool.count("fallback: ubuntu-24.04") == 2
    assert build_pool.count("source: lease") == build_pool.count(
        "fallback: ${{ vars.FORGE_POOL_LABELS }}"
    )
    # A lease expires after about two minutes, so jobs that wait for a build
    # must queue on the pool instead of holding one.
    assert "lease-job: test-linux-x64-" not in build_pool
    assert "labels: '[\"forge-darling\"]'" in build_pool
    assert "onboarded-labels: ${{ vars.FORGE_DARLING_LABELS }}" in build_pool
    assert "lease-job: test-macos-x64-darling" in build_pool
    assert "labels: '[\"forge-kvm\"]'" in build_pool
    assert "onboarded-labels: ${{ vars.FORGE_KVM_LABELS }}" in build_pool
    assert "lease-job: test-macos-x64-kvm" in build_pool
    build_lanes = {
        "build-linux-x64": "linux_x64",
        "build-windows-x64": "windows_x64",
        "build-macos-arm": "macos_arm",
        "build-linux-arm": "linux_arm",
        "build-windows-arm": "windows_arm",
        "build-macos-x64": "macos_x64",
    }
    for job, output_key in build_lanes.items():
        assert f"lease-job: {job}" in build_pool, job
        block = _job_block(text, job)
        assert (
            f"runner-labels: ${{{{ fromJSON(needs.pre-build-gate.outputs.plan).{output_key} }}}}"
            in block
        ), job

    # The one lint job is routed by `lint-pool`, never by `pool-builds`.
    assert "lease-job: lint" not in build_pool
    assert "lease-job: static" not in build_pool
    for job, output_key in (
        ("test-linux-x64-integration", "integration_runner"),
        ("test-linux-x64-harness", "harness_runner"),
    ):
        block = _job_block(text, job)
        expected_runner = (
            "runner-labels: "
            f"${{{{ fromJSON(needs.post-linux-build-gate.outputs.plan).{output_key} }}}}"
        )
        assert expected_runner in block, job

    # On the self-hosted Dell pool, build-linux-x64 runs the unsharded unit
    # suite inline and test-linux-x64-unit stays hosted-only.
    unit_block = _job_block(text, "test-linux-x64-unit")
    assert "fromJSON(needs.post-linux-build-gate.outputs.plan).allow_unit" in unit_block
    assert "runner-labels:" not in unit_block

    # Auto Release also routes build and build-static-musl through Signal pool-select (#3006).
    release_text = (CI_YML.parent / "auto-release.yml").read_text(encoding="utf-8")
    assert "clud-linux-x64" not in release_text
    release_pool = _job_block(release_text, "pool-release")
    assert pool_action in release_pool
    assert "onboarded-labels: ${{ vars.FORGE_POOL_LABELS }}" in release_pool
    # A lease is one runner, so the matrix of wheel builds cannot share one.
    assert "lease-job: release-build" not in release_pool
    assert "fallback: ${{ vars.FORGE_POOL_LABELS }}" in release_pool
    assert (
        "runner-labels: ${{ fromJSON(needs.pre-build-gate.outputs.plan).build_runner_labels }}"
        in _job_block(release_text, "build")
    )
    expected_musl = (
        "runner-labels: "
        "${{ fromJSON(needs.pre-build-gate.outputs.plan).static_musl_runner_labels }}"
    )
    assert expected_musl in _job_block(release_text, "build-static-musl")

    assert not CI_YML.with_name("_dylint.yml").exists()

    reusable = BUILD_YML.read_text(encoding="utf-8")
    assert "runs-on: ${{ fromJSON(inputs.runner-labels || toJSON(inputs.runs-on)) }}" in reusable
    # Every Linux builder prefers zstd -9; setup-exec ensures zstd on Linux, macOS, and Windows.
    assert "--prefer-zstd" in reusable
    # Full-history checkouts that only need commit/tree metadata avoid downloading historical blobs.
    ci_ok = _job_block(text, "ci-ok")
    assert "fetch-depth: 0" in ci_ok
    assert "filter: blob:none" in ci_ok
    # No lint check reads history, so the one lint job stays a shallow checkout.
    assert "fetch-depth:" not in lint
    # The reuse gate must resolve the Clippy caller to just the compiler job.
    assert re.findall(r"^  (\w[\w-]*):$", reusable.split("\njobs:\n", 1)[1], re.M) == ["build"]

    run_tests = CI_YML.with_name("_run-tests.yml").read_text(encoding="utf-8")
    assert "timeout-minutes: ${{ inputs.timeout-minutes }}" in run_tests
    assert (
        compute_timeout_minutes(
            "x86_64-unknown-linux-gnu", TestSuite.INTEGRATION, has_runner_labels=True
        )
        == 45
    )
    assert (
        compute_timeout_minutes(
            "x86_64-unknown-linux-gnu", TestSuite.HARNESS, has_runner_labels=True
        )
        == 45
    )


def test_run_tests_timeout_gives_ubuntu_fallback_integration_and_harness_45_minutes() -> None:
    """When Dell pool-select falls back to ubuntu-24.04, unsharded Linux integration
    and harness still need the 45-minute budget (4-vCPU ubuntu-24.04 hit 56% at 20m)."""
    from ci.run_tests_plan import compute_timeout_minutes, parse_test_suite

    run_tests = CI_YML.with_name("_run-tests.yml").read_text(encoding="utf-8")
    assert "timeout-minutes: ${{ inputs.timeout-minutes }}" in run_tests

    def eval_timeout(*, runner_labels: str, target: str, suite: str) -> int:
        return compute_timeout_minutes(
            target,
            parse_test_suite(suite),
            has_runner_labels=bool(runner_labels),
        )

    assert (
        eval_timeout(
            runner_labels='["self-hosted","linux","x64"]',
            target="x86_64-unknown-linux-gnu",
            suite="integration",
        )
        == 45
    )
    assert (
        eval_timeout(
            runner_labels='"ubuntu-24.04"',
            target="x86_64-unknown-linux-gnu",
            suite="integration",
        )
        == 45
    )
    assert (
        eval_timeout(
            runner_labels='"ubuntu-24.04"',
            target="x86_64-unknown-linux-gnu",
            suite="harness",
        )
        == 45
    )
    assert (
        eval_timeout(
            runner_labels="",
            target="x86_64-apple-darwin",
            suite="integration",
        )
        == 60
    )
    assert (
        eval_timeout(
            runner_labels='"ubuntu-24.04"',
            target="x86_64-apple-darwin",
            suite="darling-unit",
        )
        == 45
    )
    assert (
        eval_timeout(
            runner_labels='"ubuntu-24.04"',
            target="x86_64-apple-darwin",
            suite="kvm-kernel",
        )
        == 60
    )
    assert (
        eval_timeout(
            runner_labels="",
            target="x86_64-pc-windows-msvc",
            suite="integration",
        )
        == 45
    )
    assert (
        eval_timeout(
            runner_labels="",
            target="x86_64-pc-windows-msvc",
            suite="unit",
        )
        == 45
    )
    assert (
        eval_timeout(
            runner_labels="",
            target="aarch64-pc-windows-msvc",
            suite="unit",
        )
        == 45
    )
    assert (
        eval_timeout(
            runner_labels="",
            target="aarch64-pc-windows-msvc",
            suite="integration",
        )
        == 60
    )
    assert (
        eval_timeout(
            runner_labels="",
            target="aarch64-unknown-linux-gnu",
            suite="unit",
        )
        == 45
    )
    assert (
        eval_timeout(
            runner_labels="",
            target="aarch64-unknown-linux-gnu",
            suite="integration",
        )
        == 45
    )
    assert (
        eval_timeout(
            runner_labels="",
            target="x86_64-unknown-linux-gnu",
            suite="unit",
        )
        == 20
    )


def test_linux_x64_unit_shards_require_the_bundle_producer_to_pass() -> None:
    from ci.ci_plan import (
        CiMode,
        CiPlanInput,
        compute_ci_plan,
        evaluate_post_linux_build_gate,
        evaluate_pre_build_gate,
    )
    from ci.workflow_plan_dsl import serialize_typed_plan

    jobs = _ci_jobs()
    assert jobs["test-linux-x64-unit"]["needs"] == "post-linux-build-gate"
    assert "build-linux-x64" in jobs["post-linux-build-gate"]["needs"]
    static_json = serialize_typed_plan(
        compute_ci_plan(
            CiPlanInput(
                mode=CiMode.MINIMAL,
                event_name="pull_request",
                ref="refs/pull/1/merge",
                candidate_sha="",
                source_ref="a" * 40,
                pool_eligible=False,
                dell_pool=False,
                dylints_changed=False,
                skip_lint=False,
                reuse=False,
                run_linux_integration=False,
                run_linux_harness=False,
                run_hosted_macos_arm=False,
            )
        )
    )
    pre_build_json = serialize_typed_plan(
        evaluate_pre_build_gate(
            {
                "static": {"result": "success", "outputs": {"plan": static_json}},
                "cache-maint": {"result": "skipped", "outputs": {}},
                "pool-builds": {"result": "skipped", "outputs": {}},
            },
            forge_pool_labels="",
        )
    )
    assert evaluate_post_linux_build_gate(
        {
            "static": {"result": "success", "outputs": {"plan": static_json}},
            "pre-build-gate": {"result": "success", "outputs": {"plan": pre_build_json}},
            "build-linux-x64": {"result": "success", "outputs": {}},
        }
    ).allow_unit
    assert not evaluate_post_linux_build_gate(
        {
            "static": {"result": "success", "outputs": {"plan": static_json}},
            "pre-build-gate": {"result": "success", "outputs": {"plan": pre_build_json}},
            "build-linux-x64": {"result": "failure", "outputs": {}},
        }
    ).allow_unit


def test_linux_x64_publishes_the_bundle_when_any_tests_need_it() -> None:
    text = CI_YML.read_text(encoding="utf-8")
    build = _job_block(text, "build-linux-x64")
    assert (
        "run-unit-tests: ${{ fromJSON(needs.pre-build-gate.outputs.plan).run_inline_unit_tests }}"
        in build
    )
    expected_publish = (
        "publish-bundle: "
        "${{ fromJSON(needs.pre-build-gate.outputs.plan).publish_linux_x64_bundle }}"
    )
    assert expected_publish in build
    reusable = BUILD_YML.read_text(encoding="utf-8")
    publish_input = reusable.split("\n      publish-bundle:\n", 1)[1].split(
        "\n      run-unit-tests:", 1
    )[0]
    assert "default: true" in publish_input
    inline_input = reusable.split("\n      run-unit-tests:\n", 1)[1].split(
        "\n      wheel-artifact:", 1
    )[0]
    assert "default: false" in inline_input
    inline_condition = "if: ${{ fromJSON(steps.plan.outputs.plan).run_inline_unit_tests }}"
    for step in (
        "Stage local test bundle",
        "Run unit suite",
        "Verify unit suite executed tests (TEST-001 / TEST-002)",
    ):
        assert f"- name: {step}\n        {inline_condition}" in reusable
    # #3602: Dell runs ONLY the fast Rust unit shard inline (~2m) while hosted
    # ubuntu-24.04 runs the 3 sharded Python unit jobs (py1of3..py3of3).
    assert '"$VENV_PY" -m ci.run_bundle --bundle bundle --suite unit --shard rust' in reusable
    assert '"$VENV_PY" -m ci.suite_check --suite unit --shard rust --logs-dir logs' in reusable
    assert 'CLUD_TEST_NO_SECRET_UI: "1"' in reusable
    assert 'CLUD_TEST_REQUIRE_SECRET_CONSUMER: "1"' in reusable
    assert reusable.index("- name: Run unit suite") < reusable.index("- name: Pack bundle")
    publish_condition = "if: ${{ fromJSON(steps.plan.outputs.plan).publish_test_bundle }}"
    for step in ("Pack bundle", "Upload bundle"):
        assert f"- name: {step}\n        {publish_condition}" in reusable


def test_dell_linux_build_uses_local_packages_instead_of_a_remote_venv() -> None:
    build = BUILD_YML.read_text(encoding="utf-8")
    assert "local-uv-cache: ${{ fromJSON(steps.plan.outputs.plan).setup_local_uv_cache }}" in build
    setup = (CI_YML.parent.parent / "actions" / "setup-build" / "action.yml").read_text(
        encoding="utf-8"
    )
    assert 'cache_dir="$tool_cache/clud-uv/$GITHUB_REPOSITORY_ID"' in setup
    assert 'printf \'UV_CACHE_DIR=%s\\n\' "$cache_dir" >> "$GITHUB_ENV"' in setup
    for step in ("Restore venv", "Save venv"):
        block = setup.split(f"- name: {step}\n", 1)[1].split("\n    - name:", 1)[0]
        assert "steps.local-uv-cache.outputs.enabled != 'true'" in block


def test_only_dell_linux_compiles_opt_in_to_a_local_cook_peer() -> None:
    build = BUILD_YML.read_text(encoding="utf-8")
    assert (
        "local-cook-peer: ${{ fromJSON(steps.plan.outputs.plan).setup_local_cook_peer }}" in build
    )
    assert (
        "cook-all-targets: ${{ fromJSON(steps.plan.outputs.plan).setup_cook_all_targets }}" in build
    )
    setup = (CI_YML.parent.parent / "actions" / "setup-build" / "action.yml").read_text(
        encoding="utf-8"
    )
    assert "persistent-cook-peer-root: ${{ steps.local-cook-peer.outputs.root }}" in setup


def test_forge_env_node_cache_domain_is_wired_into_lint_and_builds() -> None:
    """#3177/#3415/#3420: lint delegates setup-soldr + probe/select to setup-build."""
    ci_text = CI_YML.read_text(encoding="utf-8")
    lint_job = _job_block(ci_text, "lint")
    assert "uses: ./.github/actions/setup-build" in lint_job
    assert "uses: forge-ci/setup-soldr@" not in lint_job
    assert "actions/setup-python" not in lint_job
    assert 'sync-python: "false"' in lint_job
    assert "uv run --no-project --python 3.13 python -m ci.forge_env attach-dylint" in lint_job
    assert "uv run --no-project --python 3.13 python -m ci.forge_env release" in lint_job
    assert (
        lint_job.index("uses: ./.github/actions/setup-build")
        < lint_job.index("uv run --no-project --python 3.13 python -m ci.forge_env attach-dylint")
        < lint_job.index("soldr lint rust --check --cross-dylint")
        < lint_job.index("uv run --no-project --python 3.13 python -m ci.forge_env release")
    )
    assert 'CARGO_INCREMENTAL: "0"' in lint_job
    # #3482 B4: keep dev/test debug settings in manifests, not workflow-only
    # CARGO_PROFILE_* env vars that soldr hashes into verdict and Dylint keys.
    import yaml

    ci_doc = yaml.safe_load(ci_text)
    for job_name in ("lint", "dylint-crates"):
        job_env = ci_doc["jobs"][job_name].get("env") or {}
        assert "CARGO_PROFILE_DEV_DEBUG" not in job_env, job_name
        assert "CARGO_PROFILE_TEST_DEBUG" not in job_env, job_name

    setup = (CI_YML.parent.parent / "actions" / "setup-build" / "action.yml").read_text(
        encoding="utf-8"
    )
    assert "-m ci.forge_env probe" in setup
    assert "-m ci.forge_env select" in setup
    assert "if: inputs.cook != 'true'" in setup
    assert (
        setup.index("-m ci.forge_env probe")
        < setup.index("uses: forge-ci/setup-soldr@")
        < setup.index("-m ci.forge_env select")
        < setup.index("- name: Prepare cross toolchain")
    )

    build_text = BUILD_YML.read_text(encoding="utf-8")
    assert "-m ci.forge_env release" in build_text
    build_env = yaml.safe_load(build_text)["jobs"]["build"].get("env") or {}
    assert "CARGO_PROFILE_DEV_DEBUG" not in build_env
    assert "CARGO_PROFILE_TEST_DEBUG" not in build_env


def test_excluded_manifests_own_lean_dev_and_test_profiles() -> None:
    """#3175/#3482/#3551: root inherits test from dev (RUST-041); excluded keep lean profiles."""
    import tomllib

    repo_root = CI_YML.parents[2]
    for rel in ("Cargo.toml", "dylints/clud_dylints/Cargo.toml", "clud-webterm/Cargo.toml"):
        manifest = tomllib.loads((repo_root / rel).read_text(encoding="utf-8"))
        dev = manifest["profile"]["dev"]
        assert dev["debug"] == "line-tables-only", rel
        assert dev["package"]["*"]["debug"] is False, rel
        if rel == "Cargo.toml":
            # RUST-041: Cargo's [profile.test] inherits [profile.dev]; avoid redundant overrides.
            assert "test" not in manifest["profile"], rel
        else:
            assert manifest["profile"]["test"]["package"]["*"]["debug"] is False, rel


def test_build_target_wires_webterm_companion_cache() -> None:
    """#3179: desktop target wheel builds wire CLUD_WEBTERM_CACHE_DIR before Build wheel."""
    build_text = BUILD_YML.read_text(encoding="utf-8")
    assert "-m ci.build_target_plan prepare-webterm-cache" in build_text
    assert build_text.index("Prepare clud-webterm binary cache") < build_text.index(
        "- name: Build wheel"
    )
    plan_mod = (CI_YML.parents[2] / "ci" / "build_target_plan.py").read_text(encoding="utf-8")
    assert "CLUD_WEBTERM_CACHE_DIR" in plan_mod


def test_cancel_superseded_runs_on_forge_quick_with_allowlisted_actions() -> None:
    """#3181/#3096/#3098: cancel-superseded uses fork-safe forge-quick with system Python."""
    text = CI_YML.read_text(encoding="utf-8")
    cancel = _job_block(text, "cancel-superseded")
    assert "vars.FORGE_QUICK_LABELS != ''" in cancel
    assert "fromJSON(vars.FORGE_QUICK_LABELS) || 'ubuntu-24.04'" in cancel
    assert "uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1" in cancel
    assert "actions/setup-python" not in cancel
    # python-name-lint: allow-next-line -- soldrix-quick ships system Python
    assert "python3 -m ci.cancel_superseded" in cancel


def test_python_sync_finishes_before_starting_the_soldr_cache_daemon() -> None:
    setup = (CI_YML.parent.parent / "actions" / "setup-build" / "action.yml").read_text(
        encoding="utf-8"
    )
    assert (
        setup.index("- name: Restore venv")
        < setup.index("run: bash ci/sync_build_python.sh")
        < setup.index("- name: Setup soldr")
    )


@pytest.mark.skipif(not IS_LINUX, reason="Dell runner shell contract")
@pytest.mark.parametrize(
    ("runner", "physical_runner", "peer"),
    [
        ("dell-fsx3mn2-dyn-talos-hq-1", "dell-fsx3mn2-dyn-talos-hq-1", 2),
        ("dell-fsx3mn2-dyn-talos-hq-2", "dell-fsx3mn2-dyn-talos-hq-2", 1),
        (
            "dell-fsx3mn2-dyn-talos-hq-6-jit-37dd95ce84b6235f",
            "dell-fsx3mn2-dyn-talos-hq-6-jit-37dd95ce84b6235f",
            2,
        ),
        ("dell-fsx3mn2-dyn-talos-hq-1", "dell-fsx3mn2-dyn-talos-hq-2", None),
        ("dell-fsx3mn2-dyn-other-1", "dell-fsx3mn2-dyn-other-1", None),
    ],
)
def test_local_cook_peer_stays_on_the_same_host_and_lane(
    tmp_path: Path, runner: str, physical_runner: str, peer: int | None
) -> None:
    setup = (CI_YML.parent.parent / "actions" / "setup-build" / "action.yml").read_text(
        encoding="utf-8"
    )
    step = setup.split("- name: Select local Rust cook peer\n", 1)[1]
    shell = dedent(step.split("run: |\n", 1)[1].split("\n\n", 1)[0])
    output = tmp_path / "output"
    output.touch()
    for slot in (1, 2):
        slot_root = tmp_path / "slots" / f"dell-fsx3mn2-dyn-talos-hq-{slot}"
        cook_store = slot_root / "setup-soldr" / f"linux-x64-u{os.getuid()}" / "cook-store"
        cook_store.mkdir(parents=True)
        if slot == 2:
            (cook_store / "cook-base-v4-xbuild-x86_64-pc-windows-msvc.tar.zst").write_bytes(b"ok")
    process.run(
        ["bash", "-c", shell],
        check=True,
        env=os.environ
        | {
            "RUNNER_NAME": runner,
            "OBS_RUNNER_NAME": physical_runner,
            "OBS_RUNNER_CACHE": str(tmp_path),
            "COOK_TARGET": "x86_64-pc-windows-msvc",
            "GITHUB_OUTPUT": str(output),
        },
    )
    selected = output.read_text(encoding="utf-8")
    if peer is None:
        assert selected == ""
    else:
        assert selected == (
            f"root={tmp_path}/slots/dell-fsx3mn2-dyn-talos-hq-{peer}"
            f"/setup-soldr/linux-x64-u{os.getuid()}\n"
        )


def _extract_claude_install_shell() -> str:
    run_tests = CI_YML.with_name("_run-tests.yml").read_text(encoding="utf-8")
    step = run_tests.split("- name: Install pinned Claude Code\n", 1)[1]
    return dedent(step.split("run: |\n", 1)[1].split("\n\n", 1)[0])


@pytest.mark.skipif(not IS_LINUX, reason="Dell runner shell contract")
def test_harness_claude_install_falls_back_from_broken_npm_mirror(tmp_path: Path) -> None:
    """#3059: Dell Layer-B npm_config_registry returning 405 must fall back to npmjs.org."""
    shell = _extract_claude_install_shell()
    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    log = tmp_path / "npm.log"
    npm_shim = fake_bin / "npm"
    npm_shim.write_text(
        dedent(
            f"""\
            #!/usr/bin/env bash
            set -euo pipefail
            printf '%s|%s\\n' "${{npm_config_registry:-}}" "$*" >> "{log}"
            if [[ "${{npm_config_registry:-}}" == http://172.17.0.1:7879/* ]]; then
              echo "npm error 405 Method Not Allowed" >&2
              exit 1
            fi
            prefix=""
            usercfg=""
            globalcfg=""
            while [[ $# -gt 0 ]]; do
              if [[ "$1" == "--prefix" ]]; then
                prefix="$2"
                shift 2
              elif [[ "$1" == --userconfig=* ]]; then
                usercfg="${{1#--userconfig=}}"
                shift
              elif [[ "$1" == --globalconfig=* ]]; then
                globalcfg="${{1#--globalconfig=}}"
                shift
              else
                shift
              fi
            done
            if [[ -n "$usercfg" && "$usercfg" == "$globalcfg" ]]; then
              echo "double-loading config $globalcfg" >&2
              exit 1
            fi
            mkdir -p "$prefix/bin"
            printf '#!/usr/bin/env bash\\necho 2.1.306\\n' > "$prefix/bin/claude"
            chmod +x "$prefix/bin/claude"
            """
        ),
        encoding="utf-8",
    )
    npm_shim.chmod(0o755)
    runner_temp = tmp_path / "temp"
    runner_temp.mkdir()
    gh_path = tmp_path / "github_path"
    gh_path.touch()

    env = {k: v for k, v in os.environ.items() if k != "npm_config_registry"} | {
        "PATH": f"{fake_bin}:{os.environ.get('PATH', '')}",
        "RUNNER_TEMP": str(runner_temp),
        "GITHUB_PATH": str(gh_path),
        "npm_config_registry": "http://172.17.0.1:7879/npm/",
    }
    res = process.run(
        ["bash", "-euo", "pipefail", "-c", shell],
        check=True,
        capture_output=True,
        text=True,
        env=env,
    )
    assert "2.1.306" in res.stdout
    calls = log.read_text(encoding="utf-8").splitlines()
    assert len(calls) == 2
    assert calls[0].startswith("http://172.17.0.1:7879/npm/|")
    assert calls[1].startswith("|")
    expected_user = runner_temp / "npm-empty-userconfig"
    expected_global = runner_temp / "npm-empty-globalconfig"
    assert f"--userconfig={expected_user}" in calls[1]
    assert f"--globalconfig={expected_global}" in calls[1]
    assert expected_user.exists()
    assert expected_user.read_text(encoding="utf-8") == ""
    assert expected_global.exists()
    assert expected_global.read_text(encoding="utf-8") == ""
    assert str(runner_temp / "clud-npm-global" / "bin") in gh_path.read_text(encoding="utf-8")


@pytest.mark.skipif(not IS_LINUX, reason="Dell runner shell contract")
def test_harness_claude_install_fails_without_fallback_when_already_upstream(
    tmp_path: Path,
) -> None:
    """When npm_config_registry is unset or already npmjs.org, failures propagate immediately."""
    shell = _extract_claude_install_shell()
    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    log = tmp_path / "npm.log"
    npm_shim = fake_bin / "npm"
    npm_shim.write_text(
        f'#!/usr/bin/env bash\necho call >> "{log}"\nexit 1\n',
        encoding="utf-8",
    )
    npm_shim.chmod(0o755)
    runner_temp = tmp_path / "temp"
    runner_temp.mkdir()
    gh_path = tmp_path / "github_path"
    gh_path.touch()

    env = {k: v for k, v in os.environ.items() if k != "npm_config_registry"} | {
        "PATH": f"{fake_bin}:{os.environ.get('PATH', '')}",
        "RUNNER_TEMP": str(runner_temp),
        "GITHUB_PATH": str(gh_path),
    }
    res = process.run(
        ["bash", "-euo", "pipefail", "-c", shell],
        check=False,
        capture_output=True,
        text=True,
        env=env,
    )
    assert res.returncode == 1
    assert len(log.read_text(encoding="utf-8").splitlines()) == 1


def _run_matrix_cli(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    *,
    event_name: str,
    changed: list[str],
    pr_labels: str = "",
) -> StrMap:
    from ci import ci_matrix

    listing = tmp_path / "changed-files.txt"
    listing.write_text("\n".join(changed) + "\n", encoding="utf-8")
    monkeypatch.delenv("GITHUB_OUTPUT", raising=False)
    monkeypatch.chdir(tmp_path)
    argv = ["--event-name", event_name, "--changed-files", str(listing)]
    if pr_labels:
        argv.extend(["--pr-labels", pr_labels])
    assert ci_matrix.main(argv) == 0
    lines = capsys.readouterr().out.splitlines()
    return StrMap(line.split("=", 1) for line in lines if "=" in line and not line.startswith("::"))


def test_test_004_integration_edit_selects_linux_integration_only(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    out = _run_matrix_cli(
        tmp_path,
        monkeypatch,
        capsys,
        event_name="pull_request",
        changed=["tests/integration/test_daemon_restart.py"],
    )
    assert out["tier"] == "minimal"
    routing = json.loads(out["routing"])
    assert routing["run_linux_integration"] is True
    assert routing["run_linux_harness"] is False
    assert out["auto_windows"] == "[]"
    assert out["auto_macos"] == "[]"


def test_test_004_harness_edit_selects_linux_harness_only(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    out = _run_matrix_cli(
        tmp_path,
        monkeypatch,
        capsys,
        event_name="pull_request",
        changed=["tests/harness/test_grind.py"],
    )
    assert out["tier"] == "minimal"
    routing = json.loads(out["routing"])
    assert routing["run_linux_integration"] is False
    assert routing["run_linux_harness"] is True
    assert out["auto_windows"] == "[]"
    assert out["auto_macos"] == "[]"


def test_test_004_platform_unix_routes_to_macos_not_windows(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    out = _run_matrix_cli(
        tmp_path,
        monkeypatch,
        capsys,
        event_name="pull_request",
        changed=["crates/clud-bin/src/platform/unix/host.rs"],
    )
    assert out["tier"] == "macos"
    assert "aarch64-apple-darwin" in out["build"]
    assert "x86_64-apple-darwin" in out["build"]
    assert "x86_64-pc-windows-msvc" not in out["build"]
    assert out["auto_windows"] == "[]"
    assert "platform/unix/host.rs" in out["auto_macos"]


def test_test_004_platform_windows_routes_to_windows_not_macos(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    out = _run_matrix_cli(
        tmp_path,
        monkeypatch,
        capsys,
        event_name="pull_request",
        changed=["crates/clud-bin/src/platform/windows/console_input.rs"],
    )
    assert out["tier"] == "windows"
    assert "x86_64-pc-windows-msvc" in out["build"]
    assert "apple-darwin" not in out["build"]
    assert "platform/windows/console_input.rs" in out["auto_windows"]
    assert out["auto_macos"] == "[]"


def test_test_004_docs_and_isolated_unit_edits_stay_minimal(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    out = _run_matrix_cli(
        tmp_path,
        monkeypatch,
        capsys,
        event_name="pull_request",
        changed=["docs/architecture/ci.md", "crates/clud-bin/src/args.rs"],
    )
    assert out["tier"] == "minimal"
    routing = json.loads(out["routing"])
    assert routing["run_linux_integration"] is False
    assert routing["run_linux_harness"] is False
    assert out["auto_windows"] == "[]"
    assert out["auto_macos"] == "[]"


def test_test_004_merge_group_honors_linux_integration_and_harness_without_native_os(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    out = _run_matrix_cli(
        tmp_path,
        monkeypatch,
        capsys,
        event_name="merge_group",
        changed=[
            "tests/integration/test_daemon_restart.py",
            "tests/harness/test_grind.py",
            "crates/clud-bin/src/platform/windows/console_input.rs",
            "crates/clud-bin/src/platform/unix/host.rs",
        ],
    )
    assert out["tier"] == "minimal"
    routing = json.loads(out["routing"])
    assert routing["tier"] == "minimal"
    assert routing["run_linux_integration"] is True
    assert routing["run_linux_harness"] is True
    assert routing["run_windows_x64"] is False
    assert routing["run_macos_arm_build"] is False
    assert routing["run_windows_arm"] is False
    assert routing["run_linux_arm"] is False
    assert "windows" not in out["build"]
    assert "apple-darwin" not in out["build"]


def test_test_004_pr_touching_windows_and_macos_never_leaks_arm_lanes(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    """Cross-OS PRs select windows+macos via structured JSON, never Mode.FULL / windows-arm."""
    out = _run_matrix_cli(
        tmp_path,
        monkeypatch,
        capsys,
        event_name="pull_request",
        changed=[
            "crates/clud-bin/src/platform/windows/console_input.rs",
            "crates/clud-bin/src/platform/unix/host.rs",
        ],
    )
    assert out["tier"] == "windows+macos"
    routing = json.loads(out["routing"])
    assert routing["tier"] == "windows+macos"
    assert routing["run_windows_x64"] is True
    assert routing["run_macos_arm_build"] is True
    assert routing["run_macos_x64"] is True
    assert routing["run_windows_arm"] is False
    assert routing["run_linux_arm"] is False
    assert "aarch64-pc-windows-msvc" not in out["build"]
    assert "aarch64-unknown-linux-gnu" not in out["build"]
    assert "x86_64-pc-windows-msvc" in out["build"]
    assert "aarch64-apple-darwin" in out["build"]
    assert "x86_64-apple-darwin" in out["build"]


def test_test_004_workflow_wiring_and_suite_check() -> None:
    ci_text = CI_YML.read_text(encoding="utf-8")
    static = _job_block(ci_text, "static")
    assert "github.event_name == 'merge_group'" in static
    assert "github.event.merge_group.base_sha" in static
    assert "ROUTING_JSON: ${{ steps.mode.outputs.routing }}" in static

    integration = _job_block(ci_text, "test-linux-x64-integration")
    assert "fromJSON(needs.post-linux-build-gate.outputs.plan).allow_integration" in integration
    harness = _job_block(ci_text, "test-linux-x64-harness")
    assert "fromJSON(needs.post-linux-build-gate.outputs.plan).allow_harness" in harness
    build_linux = _job_block(ci_text, "build-linux-x64")
    expected_publish = (
        "publish-bundle: "
        "${{ fromJSON(needs.pre-build-gate.outputs.plan).publish_linux_x64_bundle }}"
    )
    assert expected_publish in build_linux

    run_tests = CI_YML.with_name("_run-tests.yml").read_text(encoding="utf-8")
    assert "-m ci.suite_check" in run_tests
    build_target = BUILD_YML.read_text(encoding="utf-8")
    assert "-m ci.suite_check" in build_target


def test_test_004_every_routing_pattern_matches_a_tracked_file() -> None:
    from fnmatch import fnmatchcase

    from ci.path_routing import (
        HARNESS_PATHS,
        INTEGRATION_PATHS,
        MACOS_PATHS,
        WINDOWS_EXTRA_PATHS,
    )

    repo = CI_YML.parent.parent.parent
    tracked = [
        p.relative_to(repo).as_posix()
        for top in ("crates", "testbins", "tests", "ci")
        if (repo / top).is_dir()
        for p in (repo / top).rglob("*")
        if p.is_file()
    ]
    for group_name, patterns in (
        ("INTEGRATION_PATHS", INTEGRATION_PATHS),
        ("HARNESS_PATHS", HARNESS_PATHS),
        ("MACOS_PATHS", MACOS_PATHS),
        ("WINDOWS_EXTRA_PATHS", WINDOWS_EXTRA_PATHS),
    ):
        for pattern in patterns:
            assert any(fnmatchcase(path, pattern) for path in tracked), (group_name, pattern)


def test_default_branch_reuse_uses_forge_pool_labels_not_retired_runner_var() -> None:
    """Default-branch reuse must match pool_eligible (FORGE_POOL_LABELS) so ci-lint gate
    never rejects a skipped test-linux-x64-unit when hosted fallback runs on main push."""
    from ci.ci_plan import CiMode, CiPlanInput, compute_ci_plan

    text = CI_YML.read_text(encoding="utf-8")
    assert "CLUD_LINUX_X64_BUILD_RUNNER" not in text
    static = _job_block(text, "static")
    assert "FORGE_POOL_LABELS: ${{ vars.FORGE_POOL_LABELS }}" in static
    assert "DELL_POOL: ${{ fromJSON(steps.preplan.outputs.preplan).dell_pool }}" in static
    # Verified reuse skips unit tests and duplicate non-full Lint on Dell and hosted (#3602).
    dell_reused = compute_ci_plan(
        CiPlanInput(
            mode=CiMode.MINIMAL,
            event_name="push",
            ref="refs/heads/main",
            candidate_sha="",
            source_ref="a" * 40,
            pool_eligible=True,
            dell_pool=True,
            dylints_changed=False,
            skip_lint=False,
            reuse=True,
            run_linux_integration=False,
            run_linux_harness=False,
            run_hosted_macos_arm=False,
        )
    )
    assert dell_reused.skip_unit_reuse is True
    assert dell_reused.skip_lint_reuse is True
    assert dell_reused.run_lint is False
    # Hosted fallback on main push also skips test-linux-x64-unit and duplicate Lint.
    hosted_reused = compute_ci_plan(
        CiPlanInput(
            mode=CiMode.MINIMAL,
            event_name="push",
            ref="refs/heads/main",
            candidate_sha="",
            source_ref="a" * 40,
            pool_eligible=False,
            dell_pool=False,
            dylints_changed=False,
            skip_lint=False,
            reuse=True,
            run_linux_integration=False,
            run_linux_harness=False,
            run_hosted_macos_arm=False,
        )
    )
    assert hosted_reused.skip_unit_reuse is True
    assert hosted_reused.skip_lint_reuse is True
    assert hosted_reused.run_lint is False


class WorkflowDoc(dict[str, object]):
    """Parsed YAML workflow document."""


class WorkflowDocs(dict[str, WorkflowDoc]):
    """Workflow filename to parsed YAML document mapping."""


def _callee_required_permissions(doc: WorkflowDoc) -> StrMap:
    rank = {"none": 0, "read": 1, "write": 2}
    top = doc.get("permissions")
    top_perms = top if isinstance(top, dict) else {}
    needed = StrMap()
    jobs = doc.get("jobs")
    if not isinstance(jobs, dict):
        return needed
    for cjob in jobs.values():
        if not isinstance(cjob, dict):
            continue
        perms = cjob.get("permissions")
        active = perms if isinstance(perms, dict) else top_perms
        for scope, level in active.items():
            if rank.get(str(level), 0) > rank.get(needed.get(str(scope), "none"), 0):
                needed[str(scope)] = str(level)
    return needed


def test_reusable_workflow_callers_grant_all_callee_permissions() -> None:
    """GitHub Actions fails at parse time (`startup_failure`) when a reusable
    workflow caller omits any permission scope requested by a callee job."""
    import yaml

    wf_dir = CI_YML.parent
    docs = WorkflowDocs(
        {
            path.name: WorkflowDoc(loaded)
            for path in sorted(wf_dir.glob("*.yml"))
            if isinstance((loaded := yaml.safe_load(path.read_text(encoding="utf-8"))), dict)
        }
    )
    rank = {"none": 0, "read": 1, "write": 2}
    errors: list[str] = []
    for caller_name, doc in docs.items():
        top = doc.get("permissions")
        top_perms = top if isinstance(top, dict) else {}
        jobs = doc.get("jobs")
        if not isinstance(jobs, dict):
            continue
        for jid, job in jobs.items():
            uses = job.get("uses") if isinstance(job, dict) else None
            if not isinstance(uses, str) or not uses.startswith("./.github/workflows/"):
                continue
            callee_name = uses.split("/")[-1]
            caller_perms = job.get("permissions") if "permissions" in job else top_perms
            caller_map = caller_perms if isinstance(caller_perms, dict) else {}
            for scope, level in _callee_required_permissions(docs[callee_name]).items():
                got = str(caller_map.get(scope, "none"))
                if rank.get(got, 0) < rank.get(level, 0):
                    errors.append(
                        f"{caller_name}:{jid} grants {scope}={got} < {callee_name} needs {level}"
                    )
    assert errors == []
