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
from pathlib import Path
from textwrap import dedent

import pytest
import tomllib
import yaml

from ci import process
from ci.ci_matrix import (
    SDIST_TARGET,
    SUITES,
    TARGETS,
    build_matrix,
    exec_matrix,
    release_matrix,
    resolve_tier,
    selected,
    static_musl_matrix,
)
from ci.platforms import IS_LINUX

CI_YML = Path(__file__).resolve().parent.parent / ".github" / "workflows" / "ci.yml"
BUILD_YML = CI_YML.with_name("_build-target.yml")


def test_final_gate_uses_shared_source_and_independent_skip_proofs() -> None:
    """#362: the adopter declares policy; ci-lint owns skip acceptance."""
    text = CI_YML.read_text(encoding="utf-8")
    gate = text.split("\n  ci-ok:\n", 1)[1]
    assert "ci-lint gate" in gate
    assert "--workflow-plan ci.yml" in gate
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
    core = selected("core")
    families = {triple.split("-")[2] for triple in (target.triple for target in core)}
    assert families == {"linux", "windows"}


def test_full_and_release_include_both_hosted_macos_architectures():
    full = {target.triple for target in selected("full")}
    assert {"aarch64-apple-darwin", "x86_64-apple-darwin"} <= full
    release = {entry["target"] for entry in release_matrix()["include"]}
    assert {"aarch64-apple-darwin", "x86_64-apple-darwin"} <= release
    workflow = CI_YML.read_text(encoding="utf-8")
    arm = workflow.split("\n  build-macos-arm:\n", 1)[1].split("\n  test-macos-arm:\n", 1)[0]
    assert "needs.static.outputs.mode == 'full'" in arm
    assert "!cancelled()" in arm
    assert "needs.static.result == 'success'" in arm
    gate = workflow.split("\n  ci-ok:\n", 1)[1]
    assert "- test-macos-arm" in gate
    assert "- test-macos-x64" in gate


def test_release_keeps_six_wheels_and_builds_two_separate_static_linux_assets() -> None:
    wheels = release_matrix()["include"]
    musl = static_musl_matrix()["include"]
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
    core = {target.triple for target in selected("core")}
    full = {target.triple for target in selected("full")}
    assert core < full
    assert full == {target.triple for target in TARGETS}


def test_minimal_and_extended_modes_are_strict_subsets():
    minimal = {target.triple for target in selected("minimal")}
    extended = {target.triple for target in selected("extended")}
    full = {target.triple for target in selected("full")}
    assert minimal == {"x86_64-unknown-linux-gnu"}
    assert minimal < extended < full


@pytest.mark.parametrize(
    ("event", "dispatch", "labels", "expected"),
    [
        ("pull_request", "", "", "minimal"),
        ("pull_request", "", "ci-test", "extended"),
        ("pull_request", "", "ci-full", "full"),
        ("pull_request", "", "ci-test,ci-full", "full"),
        ("pull_request", "", "ci:full", "full"),
        ("push", "", "", "minimal"),
        ("merge_group", "", "", "minimal"),
        ("schedule", "", "", "full"),
    ],
)
def test_resolve_tier(event, dispatch, labels, expected):
    assert resolve_tier(event, dispatch, labels) == expected


def test_full_dispatch_requires_exact_candidate_sha():
    assert resolve_tier("workflow_dispatch", "full", "", "a" * 40, "a" * 40, True) == "full"
    assert resolve_tier("workflow_dispatch", "full", "", "a" * 40, "b" * 40, True) == "full"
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
    # 13 build/test jobs + the #1323 real-harness job.
    assert text.count("source_ref: ${{ needs.static.outputs.source_ref }}") == 14
    # The one lint job and the dylint crate test job check out the same pinned SHA.
    for direct in ("lint", "dylint-crates"):
        block = _job_block(text, direct)
        assert "ref: ${{ needs.static.outputs.source_ref }}" in block, direct


def test_harness_suite_runs_in_extended_and_full_mode_and_is_gated():
    text = CI_YML.read_text(encoding="utf-8")
    after = text.split("\n  test-linux-x64-harness:\n", 1)[1]
    block = after.split("\n  build-windows-x64:\n", 1)[0]
    assert "needs.static.outputs.mode == 'extended'" in block
    assert "needs.static.outputs.mode == 'full'" in block
    assert "suite: harness" in block
    assert "shard: [py1of3, py2of3, py3of3]" in block
    assert "shard: ${{ matrix.shard }}" in block
    gate = text.split("\n  ci-ok:\n", 1)[1]
    assert "- test-linux-x64-harness" in gate
    run_tests = CI_YML.with_name("_run-tests.yml").read_text(encoding="utf-8")
    assert "@anthropic-ai/claude-code@" in run_tests
    assert "if: inputs.suite == 'harness'" in run_tests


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
    assert "needs.static.outputs.mode == 'extended'" in integration
    assert "needs.static.outputs.mode == 'full'" in integration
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
    assert "mode: ${{ steps.mode.outputs.tier }}" in text
    assert "--workflow-plan ci.yml" in text


def test_ci_ok_runs_pinned_ci_lint_precheck_and_ci_toml_is_rust_pypi_app():
    import tomllib

    ci_toml_text = (CI_YML.parents[2] / "ci.toml").read_text(encoding="utf-8")
    ci_toml = tomllib.loads(ci_toml_text)
    pin = str(ci_toml["linter"])
    assert re.fullmatch(r"forge-ci/ci\.yml@[0-9a-f]{40}", pin), pin
    sha = pin.removeprefix("forge-ci/ci.yml@")
    text = CI_YML.read_text(encoding="utf-8")
    precheck = f"uvx --from git+https://github.com/{pin} ci-lint precheck --local --repo ."
    gate_cmd = f"uvx --from git+https://github.com/{pin} ci-lint gate"
    # `CI OK` always runs; an attested PR skips `lint`, so the check cannot live there.
    ci_ok = _job_block(text, "ci-ok")
    assert precheck in ci_ok
    assert gate_cmd in ci_ok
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
        block = text.split(f"\n  build-{name}:\n", 1)[1].split("\n  test-", 1)[0]
        # Accept either `needs: static` or `needs: [static, ...]`: the
        # property under test is that every build WAITS FOR static's mode
        # output, not the exact scalar-vs-list spelling. `build-linux-x64`
        # legitimately lists `cache-maint` as a second dependency (the
        # pre-prune must precede its cache save), which a substring match on
        # the scalar form rejected while the behaviour was correct.
        assert "needs: static" in block or "needs: [static," in block, name
        # Same for the `if:` -- the property is that it consults static's
        # mode output. `always() && !cancelled() && ...` (needed to survive a
        # skipped `cache-maint`) no longer starts with `if: needs.static...`.
        assert "needs.static.outputs.mode" in block, name
    assert "--workflow-plan ci.yml" in text


def test_every_target_cross_compiles_on_linux():
    """No native-builder fallback survives: one build host for all six triples.

    That is the whole point of build-once/run-everywhere -- a single triple
    escaping to its own native runner reintroduces the cold C++ build the
    redesign exists to delete.
    """
    include = build_matrix(selected("full"))["include"]
    assert len(include) == len(TARGETS)
    assert all(entry["runs-on"] == "ubuntu-24.04" for entry in include)


def test_darwin_and_windows_use_the_soldr_blessed_cross_path():
    """The legacy passthrough in soldr's docs/CROSS_COMPILE.md is
    `cargo xwin` / `cargo zigbuild`; (cross-lint: allow — named on purpose)
    `soldr build` is the blessed surface. Pinning this here keeps a future
    edit from silently regressing to a hand-installed cross wrapper."""
    include = build_matrix(selected("full"))["include"]
    crossed = [
        entry for entry in include if "apple" in entry["target"] or "windows" in entry["target"]
    ]
    assert len(crossed) == 4
    assert all(entry["strategy"] == "soldr" for entry in crossed)


def test_no_target_uses_a_hand_installed_cross_wrapper_for_msvc_or_darwin():
    for target in TARGETS:
        if "windows" in target.triple or "apple" in target.triple:
            assert target.strategy == "soldr", target.triple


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
    include = exec_matrix(selected("full"))["include"]
    assert len(include) == len(TARGETS) * len(SUITES)
    expected = {target.triple: target.exec_runs_on for target in TARGETS}
    for entry in include:
        assert entry["runs-on"] == expected[entry["target"]]
        assert entry["suite"] in SUITES


def test_release_matrix_ships_exactly_one_sdist():
    include = release_matrix()["include"]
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
    text = CI_YML.read_text(encoding="utf-8")
    x64 = _job_block(text, "test-macos-x64")
    assert "runs-on: ubuntu-24.04" in x64
    assert "macos-15-intel" not in x64
    assert "suite: darling-unit" in x64
    assert "suite: kvm-kernel" in x64
    arm = _job_block(text, "test-macos-arm")
    assert "needs.static.outputs.run_hosted_macos_arm == 'true'" in arm
    static_block = _job_block(text, "static")
    assert "run_hosted_macos_arm: ${{ steps.mode.outputs.run_hosted_macos_arm }}" in static_block
    assert "SKIP_HOSTED_MACOS:" in static_block
    run_tests = CI_YML.with_name("_run-tests.yml").read_text(encoding="utf-8")
    assert "inputs.suite == 'kvm-kernel' && 60" in run_tests
    assert "inputs.suite == 'darling-unit' && 45" in run_tests
    assert "contains(inputs.target, 'apple-darwin') && 60" in run_tests


def test_release_matrix_artifact_names_are_unique_and_complete():
    include = release_matrix()["include"]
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

    assert strategies(build_matrix(selected("full"))) == strategies(release_matrix())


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

    # Every build job must have a matching test job that depends on it, or the
    # triple gets compiled and then never exercised.
    build_jobs = set(re.findall(r"^  build-([a-z0-9-]+):$", text, re.MULTILINE))
    test_needs = set(
        re.findall(
            r"^    needs: \[static,(?: pool-builds,)? build-([a-z0-9-]+)\]$", text, re.MULTILINE
        )
    )
    assert build_jobs == test_needs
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
        triple: (target.build_runs_on, target.strategy) for triple, target in expected.items()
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
        build_matrix(selected("full")),
        exec_matrix(selected("core")),
        release_matrix(),
        static_musl_matrix(),
    ):
        encoded = json.dumps(matrix, separators=(",", ":"))
        assert "\n" not in encoded
        assert json.loads(encoded) == matrix


def test_ci_windows_label_selects_linux_x64_and_windows_x64():
    """#1310 fast Windows iteration; #1652 keeps the routine Linux x64 lanes."""
    assert resolve_tier("pull_request", "", "ci-windows") == "windows"
    assert [t.triple for t in selected("windows")] == [
        "x86_64-unknown-linux-gnu",
        "x86_64-pc-windows-msvc",
    ]
    # Merge-gating tiers win when both labels are present.
    assert resolve_tier("pull_request", "", "ci-windows,ci-test") == "extended"
    assert resolve_tier("pull_request", "", "ci-windows,ci-full") == "full"


def test_ci_macos_label_selects_linux_x64_and_both_darwin_triples():
    """Native macOS evidence without ci-full's Windows and Linux ARM lanes."""
    assert resolve_tier("pull_request", "", "ci-macos") == "macos"
    assert [t.triple for t in selected("macos")] == [
        "x86_64-unknown-linux-gnu",
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
    ]
    assert resolve_tier("pull_request", "", "ci-macos,ci-test") == "extended"
    assert resolve_tier("pull_request", "", "ci-macos,ci-full") == "full"
    with pytest.raises(ValueError, match="ci-full"):
        resolve_tier("pull_request", "", "ci-macos,ci-windows")
    text = CI_YML.read_text(encoding="utf-8")
    for job in ("build-macos-arm", "build-macos-x64"):
        block = text.split(f"\n  {job}:\n", 1)[1].split("\n\n", 1)[0]
        assert "needs.static.outputs.mode == 'macos'" in block, job
    for job in ("build-windows-x64", "build-windows-arm", "build-linux-arm"):
        block = text.split(f"\n  {job}:\n", 1)[1].split("\n\n", 1)[0]
        assert "'macos'" not in block, job
    integration = text.split("\n  test-linux-x64-integration:\n", 1)[1].split("\n\n", 1)[0]
    assert "'macos'" not in integration


def test_ci_windows_mode_runs_and_gates_on_the_routine_linux_lanes():
    """#1652: with no merge queue, a green `CI OK` in windows mode must imply the
    routine (minimal) Linux lanes passed on the same run, hence the same SHA."""
    text = CI_YML.read_text(encoding="utf-8")
    for job in ("lint", "build-linux-x64", "test-linux-x64-unit"):
        block = _job_block(text, job)
        assert "mode != 'windows'" not in block, job
    integration = text.split("\n  test-linux-x64-integration:\n", 1)[1].split("\n\n", 1)[0]
    assert "needs.static.outputs.mode == 'extended'" in integration
    assert "needs.static.outputs.mode == 'full'" in integration
    assert "needs.static.outputs.mode == 'windows'" not in integration
    windows = text.split("\n  build-windows-x64:\n", 1)[1].split("\n\n", 1)[0]
    assert "needs.static.outputs.mode == 'windows'" in windows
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
    assert "needs.static.outputs.mode != ''" in lint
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
    assert "inputs.compile &&" in reusable
    assert "clippy" not in reusable.lower()
    setup = (CI_YML.parent.parent / "actions" / "setup-build" / "action.yml").read_text(
        encoding="utf-8"
    )
    # The caller's policy reaches setup-soldr unchanged: its `auto` already
    # skips every ref but the default branch (zackees/setup-soldr#587).
    assert "save-cache: ${{ inputs.save-cache }}" in setup


#: Commands that make a job a lint job. `dylint-crates` runs `cargo test` only.
_LINT_COMMANDS = re.compile(
    r"soldr lint|ruff|basedpyright|shellcheck|ci/lint\.py|ci\.lint|cargo fmt|cargo clippy|bash lint"
)

#: The static half of `lint`, in order. Each command runs exactly once.
STATIC_LINT_COMMANDS = (".venv/bin/python ci/lint.py --static-only --within-soldr-lint",)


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
    root = CI_YML.parent.parent.parent
    text = CI_YML.read_text(encoding="utf-8")
    assert not (root / "local-gate.toml").exists()
    attestations = (root / "ci-attestations.yml").read_text(encoding="utf-8")
    assert "ci.yml:lint:" in attestations
    assert "rust/all/lint" in attestations
    static = text.split("\n  static:\n", 1)[1].split("\n  cache-maint:\n", 1)[0]
    assert "python -m ci_lint local-gate verify --repo . --trust --github-output" in static
    assert "skip_lint: ${{ steps.gate.outputs.skip_lint }}" in static
    gate = _job_block(text, "ci-ok")
    assert "--workflow-plan ci.yml --attested-workflow ci.yml --needs needs.json" in gate
    assert "continue-on-error" not in static
    assert "continue-on-error" not in gate
    for job in ROUTINE_PR_JOBS:
        block = _job_block(text, job)
        cond_match = re.search(r"^    if:(.*?)(?=^    [a-z][a-z0-9-]*:|\Z)", block, re.M | re.S)
        condition = cond_match.group(1) if cond_match else ""
        if job == "lint":
            assert "needs.static.outputs.skip_lint != 'true'" in condition
        else:
            assert "skip_lint" not in condition, job
        if job in REUSE_SKIP_JOBS:
            output = f"skip_{job}: ${{{{ steps.reuse_skip.outputs.skip_{job} }}}}"
            assert output in static, job
        else:
            assert f"steps.reuse_skip.outputs.skip_{job}" not in static, job
        assert f"- {job}" in gate, job
        assert f"skip_{job}" not in gate, job


def test_default_branch_reuse_skips_validation_but_never_the_cache_writers() -> None:
    """zackees/ci.yml GEN-021 strategy (i).

    The whole point of keeping Dylint and Build linux-x64 out of the reuse
    skip list is that they are the default-branch cache writers: every main
    push refreshes the caches that PRs restore from. If reuse could skip
    them, the caches would go stale for every downstream PR and the saving
    on the push would be paid back many times over on the PRs.

    So this asserts the negative directly -- the writers appear nowhere in
    the reuse-skip step -- rather than trusting the comment above it."""

    text = CI_YML.read_text(encoding="utf-8")
    static = text.split("\n  static:\n", 1)[1].split("\n  cache-maint:\n", 1)[0]
    step = static.split("- name: Select jobs to skip on a verified reuse", 1)[1]
    step = step.split("\n      - name:", 1)[0]

    for job in REUSE_SKIP_JOBS:
        assert job in step.split("for job in", 1)[1].split("; do", 1)[0], job
    for job in WRITER_JOBS:
        assert job not in step.split("for job in", 1)[1].split("; do", 1)[0], (
            f"{job} is a cache writer and must always run"
        )
        assert f"steps.reuse_skip.outputs.skip_{job}" not in static, job

    # And the step is fail-closed: it emits nothing unless the decision said so.
    assert 'if [ "$REUSE" != "true" ]; then' in step
    assert "if: github.event_name == 'push' && github.ref == 'refs/heads/main'" in step
    # Enforcement, not shadow, or the skips would never happen.
    assert "--mode enforce" in static
    assert "--mode shadow" not in static


def test_preprune_is_ordered_before_writers_and_only_deletes_on_main_pushes() -> None:
    text = CI_YML.read_text(encoding="utf-8")
    static = _job_block(text, "static")
    assert "lockfile_changed: ${{ steps.lockfile.outputs.changed }}" in static
    assert "python -m ci.cache_lockfile_changed --print-base" in static
    assert "python -m ci.cache_lockfile_changed --changed-files" in static
    assert "python -m ci.cache_lockfile_changed --force-changed" in static
    lockfile_step = static.split("- name: Detect lockfile changes", 1)[1].split(
        "\n      - name:", 1
    )[0]
    assert "if: github.event_name == 'push' && github.ref == 'refs/heads/main'" in lockfile_step

    maintenance = text.split("\n  cache-maint:\n", 1)[1].split("\n  lint-pool:\n", 1)[0]
    assert "if: ${{ needs.static.outputs.lockfile_changed == 'true' }}" in maintenance
    assert "actions: write" in maintenance
    assert "uses: ./.github/actions/setup-exec" in maintenance
    assert '"$VENV_PY" -m ci.cache_lockfile_changed' in maintenance
    assert "--lockfile-changed --max-deletes 50" in maintenance
    for job, expected_needs in (
        ("lint", "needs: [static, cache-maint, lint-pool]"),
        ("build-linux-x64", "needs: [static, cache-maint, pool-builds]"),
    ):
        block = _job_block(text, job)
        assert expected_needs in block, job
        assert "always() && !cancelled()" in block, job
        assert "needs.static.result == 'success'" in block, job
        assert "needs.cache-maint.result == 'success'" in block, job
        assert "needs.cache-maint.result == 'skipped'" in block, job


def test_self_hosted_linux_x64_routing_stays_guarded() -> None:
    text = CI_YML.read_text(encoding="utf-8")
    static = _job_block(text, "static")
    assert "vars.FORGE_POOL_LABELS != ''" in static
    assert "vars.CLUD_LINUX_X64_POOL_MODE != 'hosted'" in static
    assert "!github.event.repository.fork" in static
    assert "github.event_name != 'pull_request_target'" in static
    assert "github.event.pull_request.head.repo.full_name == github.repository" in static
    # No legacy unleased JIT Dell labels remain anywhere in ci.yml or auto-release.yml (#3006).
    assert "clud-linux-x64" not in text

    pool_action = "forge-ci/ci.yml/actions/pool-select@dbe7551a381fc67dc0bbbf6c01d13574fc32a9f8"

    # Forge-ci first (#3006/#3568): `lint-pool` leases a Dell and, when Signal
    # declines, queues on the shared Dell pool. Dead `source: merge-queue`
    # steps (no-op outside forge-ci org) are removed, and routine minimal
    # same-repo PRs bypass the declined Signal lease via `pr_pool_bypass`.
    lint_pool = _job_block(text, "lint-pool")
    assert pool_action in lint_pool
    assert "onboarded-labels: ${{ vars.FORGE_POOL_LABELS }}" in lint_pool
    assert "source: merge-queue" not in lint_pool
    assert "lease-job: lint" in lint_pool
    assert "source: lease" in lint_pool
    assert "fallback: ${{ vars.FORGE_POOL_LABELS }}" in lint_pool
    assert "fallback: ubuntu-24.04" not in lint_pool
    assert "needs.static.outputs.pr_pool_bypass != 'true'" in lint_pool
    lint = _job_block(text, "lint")
    assert (
        "runs-on: ${{ fromJSON(needs.lint-pool.outputs.runner-labels || "
        "needs.static.outputs.pool_labels || '\"ubuntu-24.04\"') }}"
    ) in lint

    # #3006/#3181/#3424/#3568: `pool-builds` routes Linux x64 compute jobs plus
    # trusted-ref `forge-darling` / `forge-kvm` capability lanes via Signal
    # `pool-select` with `ubuntu-24.04` fail-open fallback. `dylint-crates`
    # uses `FORGE_POOL_LABELS` directly without a blocking Signal lease.
    build_pool = _job_block(text, "pool-builds")
    assert pool_action in build_pool
    assert "onboarded-labels: ${{ vars.FORGE_POOL_LABELS }}" in build_pool
    assert "source: merge-queue" not in build_pool
    assert "lease-job: dylint-crates" not in build_pool
    assert "dylint_crates: ${{ needs.static.outputs.pool_labels }}" in build_pool
    assert "needs.static.outputs.pr_pool_bypass != 'true'" in build_pool
    # Only the privileged Darling and KVM lanes may fall back to hosted.
    assert build_pool.count("fallback: ubuntu-24.04") == 2
    assert build_pool.count("source: lease") == build_pool.count(
        "fallback: ${{ vars.FORGE_POOL_LABELS }}"
    )
    assert "contains(steps.linux-x64.outputs.runs-on, 'self-hosted')" in build_pool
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
        assert f"needs.pool-builds.outputs.{output_key}" in block, job

    # The one lint job is routed by `lint-pool`, never by `pool-builds`.
    assert "lease-job: lint" not in build_pool
    assert "lease-job: static" not in build_pool
    for job, output_key in (
        ("test-linux-x64-integration", "linux_x64_integration"),
        ("test-linux-x64-harness", "linux_x64_harness"),
    ):
        block = _job_block(text, job)
        assert f"needs.pool-builds.outputs.{output_key}" in block, job

    # On the self-hosted Dell pool, build-linux-x64 runs the unsharded unit
    # suite inline and test-linux-x64-unit stays hosted-only.
    unit_block = _job_block(text, "test-linux-x64-unit")
    assert "needs.pool-builds.outputs.linux_x64_pool != 'true'" in unit_block
    assert "needs.static.outputs.pr_pool_bypass != 'true'" in unit_block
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
    assert "runner-labels: ${{ needs.pool-release.outputs.build }}" in _job_block(
        release_text, "build"
    )
    assert "runner-labels: ${{ needs.pool-release.outputs.static_musl }}" in _job_block(
        release_text, "build-static-musl"
    )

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
    assert (
        "(inputs.runner-labels != '' "
        "&& (inputs.suite == 'integration' || inputs.suite == 'harness')) && 45" in run_tests
    )
    assert "!contains(inputs.runner-labels, 'ubuntu-24.04')" not in run_tests


def test_run_tests_timeout_gives_ubuntu_fallback_integration_and_harness_45_minutes() -> None:
    """When Dell pool-select falls back to ubuntu-24.04, unsharded Linux integration
    and harness still need the 45-minute budget (4-vCPU ubuntu-24.04 hit 56% at 20m)."""
    run_tests = CI_YML.with_name("_run-tests.yml").read_text(encoding="utf-8")
    match = re.search(r"^\s*timeout-minutes:\s*\$\{\{\s*(.+?)\s*\}\}$", run_tests, re.M)
    assert match is not None
    expr = match.group(1)

    def eval_timeout(*, runner_labels: str, target: str, suite: str) -> int:
        py_expr = (
            expr.replace("&&", " and ")
            .replace("||", " or ")
            .replace("!contains(", "not contains(")
            .replace("inputs.runner-labels", "runner_labels")
            .replace("inputs.target", "target")
            .replace("inputs.suite", "suite")
        )
        ns = {
            "runner_labels": runner_labels,
            "target": target,
            "suite": suite,
            "contains": lambda haystack, needle: needle in haystack,
        }
        result = eval(py_expr, {"__builtins__": {}}, ns)
        assert isinstance(result, int)
        return result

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
    text = CI_YML.read_text(encoding="utf-8")
    unit = text.split("\n  test-linux-x64-unit:\n", 1)[1].split(
        "\n  test-linux-x64-integration:", 1
    )[0]
    assert "needs.build-linux-x64.result == 'success'" in unit


def test_linux_x64_publishes_the_bundle_when_any_tests_need_it() -> None:
    text = CI_YML.read_text(encoding="utf-8")
    build = " ".join(
        text.split("\n  build-linux-x64:\n", 1)[1].split("\n  test-linux-x64-unit:", 1)[0].split()
    )
    assert (
        "run-unit-tests: >- ${{ (needs.pool-builds.outputs.linux_x64_pool == 'true' "
        "|| needs.static.outputs.pr_pool_bypass == 'true') "
        "&& needs.static.outputs.skip_test-linux-x64-unit != 'true' }}" in build
    )
    assert (
        "publish-bundle: >- ${{ (needs.pool-builds.outputs.linux_x64_pool != 'true' "
        "&& needs.static.outputs.pr_pool_bypass != 'true' "
        "&& needs.static.outputs.skip_test-linux-x64-unit != 'true') "
        "|| needs.static.outputs.mode == 'extended' || needs.static.outputs.mode == 'full' "
        "|| needs.static.outputs.run_linux_integration == 'true' "
        "|| needs.static.outputs.run_linux_harness == 'true' }}" in build
    )
    reusable = BUILD_YML.read_text(encoding="utf-8")
    publish_input = reusable.split("\n      publish-bundle:\n", 1)[1].split(
        "\n      run-unit-tests:", 1
    )[0]
    assert "default: true" in publish_input
    inline_input = reusable.split("\n      run-unit-tests:\n", 1)[1].split(
        "\n      wheel-artifact:", 1
    )[0]
    assert "default: false" in inline_input
    inline_condition = (
        "if: ${{ inputs.run-unit-tests && inputs.bundle "
        "&& inputs.target == 'x86_64-unknown-linux-gnu' && runner.os == 'Linux' }}"
    )
    for step in (
        "Set up Linux native window runtime",
        "Install pinned GitLab CLI for secret acceptance",
        "Stage local test bundle",
        "Run unit suite",
    ):
        assert f"- name: {step}\n        {inline_condition}" in reusable
    assert '"$VENV_PY" -m ci.run_bundle --bundle bundle --suite unit --shard all' in reusable
    assert 'CLUD_TEST_NO_SECRET_UI: "1"' in reusable
    assert 'CLUD_TEST_REQUIRE_SECRET_CONSUMER: "1"' in reusable
    assert reusable.index("- name: Run unit suite") < reusable.index("- name: Pack bundle")
    publish_condition = "if: ${{ inputs.bundle && inputs.publish-bundle }}"
    for step in ("Pack bundle", "Upload bundle"):
        assert f"- name: {step}\n        {publish_condition}" in reusable


def test_dell_linux_build_uses_local_packages_instead_of_a_remote_venv() -> None:
    build = " ".join(BUILD_YML.read_text(encoding="utf-8").split())
    assert (
        "local-uv-cache: >- ${{ inputs.runner-labels != '' "
        "&& runner.environment == 'self-hosted' && runner.os == 'Linux' }}" in build
    )
    setup = (CI_YML.parent.parent / "actions" / "setup-build" / "action.yml").read_text(
        encoding="utf-8"
    )
    assert 'cache_dir="$tool_cache/clud-uv/$GITHUB_REPOSITORY_ID"' in setup
    assert 'printf \'UV_CACHE_DIR=%s\\n\' "$cache_dir" >> "$GITHUB_ENV"' in setup
    for step in ("Restore venv", "Save venv"):
        block = setup.split(f"- name: {step}\n", 1)[1].split("\n    - name:", 1)[0]
        assert "steps.local-uv-cache.outputs.enabled != 'true'" in block


def test_only_dell_linux_compiles_opt_in_to_a_local_cook_peer() -> None:
    build = " ".join(BUILD_YML.read_text(encoding="utf-8").split())
    assert (
        "local-cook-peer: >- ${{ inputs.runner-labels != '' "
        "&& runner.environment == 'self-hosted' && runner.os == 'Linux' "
        "&& inputs.compile }}" in build
    )
    assert (
        "cook-all-targets: ${{ inputs.bundle && inputs.target == 'x86_64-unknown-linux-gnu' }}"
        in build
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
    """#3175/#3482 B4: root and excluded manifests declare lean dev/test debuginfo."""
    import tomllib

    repo_root = CI_YML.parents[2]
    for rel in ("Cargo.toml", "dylints/clud_dylints/Cargo.toml", "clud-webterm/Cargo.toml"):
        manifest = tomllib.loads((repo_root / rel).read_text(encoding="utf-8"))
        dev = manifest["profile"]["dev"]
        assert dev["debug"] == "line-tables-only", rel
        assert dev["package"]["*"]["debug"] is False, rel
        assert manifest["profile"]["test"]["package"]["*"]["debug"] is False, rel


def test_build_target_wires_webterm_companion_cache() -> None:
    """#3179: desktop target wheel builds wire CLUD_WEBTERM_CACHE_DIR before Build wheel."""
    build_text = BUILD_YML.read_text(encoding="utf-8")
    assert "CLUD_WEBTERM_CACHE_DIR=" in build_text
    assert build_text.index("Prepare clud-webterm binary cache") < build_text.index(
        "- name: Build wheel"
    )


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
) -> dict[str, str]:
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
    return dict(line.split("=", 1) for line in lines if "=" in line and not line.startswith("::"))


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
    assert out["run_linux_integration"] == "true"
    assert out["run_linux_harness"] == "false"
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
    assert out["run_linux_integration"] == "false"
    assert out["run_linux_harness"] == "true"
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
    assert out["run_linux_integration"] == "false"
    assert out["run_linux_harness"] == "false"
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
    assert out["run_linux_integration"] == "true"
    assert out["run_linux_harness"] == "true"
    assert "windows" not in out["build"]
    assert "apple-darwin" not in out["build"]


def test_test_004_workflow_wiring_and_suite_check() -> None:
    ci_text = CI_YML.read_text(encoding="utf-8")
    static = _job_block(ci_text, "static")
    assert "github.event_name == 'merge_group'" in static
    assert "github.event.merge_group.base_sha" in static
    assert "run_linux_integration: ${{ steps.mode.outputs.run_linux_integration }}" in static
    assert "run_linux_harness: ${{ steps.mode.outputs.run_linux_harness }}" in static

    integration = _job_block(ci_text, "test-linux-x64-integration")
    assert "needs.static.outputs.run_linux_integration == 'true'" in integration
    harness = _job_block(ci_text, "test-linux-x64-harness")
    assert "needs.static.outputs.run_linux_harness == 'true'" in harness
    build_linux = _job_block(ci_text, "build-linux-x64")
    assert "needs.static.outputs.run_linux_integration == 'true'" in build_linux
    assert "needs.static.outputs.run_linux_harness == 'true'" in build_linux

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
    text = CI_YML.read_text(encoding="utf-8")
    assert "CLUD_LINUX_X64_BUILD_RUNNER" not in text
    reuse_step = text.split("- name: Default-branch reuse (enforce)\n", 1)[1].split(
        "- name: Select jobs to skip on a verified reuse\n", 1
    )[0]
    assert "vars.FORGE_POOL_LABELS != ''" in reuse_step
    reuse_skip = text.split("- name: Select jobs to skip on a verified reuse\n", 1)[1].split(
        "# The nightly run exists to execute every lane.", 1
    )[0]
    assert "vars.FORGE_POOL_LABELS != ''" in reuse_skip
    assert 'if [ "$job" = "test-linux-x64-unit" ] && [ "$DELL_POOL" = "true" ]; then' in reuse_skip


def _callee_required_permissions(doc: dict[str, object]) -> dict[str, str]:
    rank = {"none": 0, "read": 1, "write": 2}
    top = doc.get("permissions")
    top_perms = top if isinstance(top, dict) else {}
    needed: dict[str, str] = {}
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
    docs: dict[str, dict[str, object]] = {
        path.name: loaded
        for path in sorted(wf_dir.glob("*.yml"))
        if isinstance((loaded := yaml.safe_load(path.read_text(encoding="utf-8"))), dict)
    }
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


def test_preflight_trims_shallow_pr_checkout_and_bypasses_declined_pr_leases() -> None:
    """#3568: shallow checkout for PR/merge_group with unshallow fallback, and PR lease bypass."""
    text = CI_YML.read_text(encoding="utf-8")
    static = _job_block(text, "static")
    assert (
        "fetch-depth: ${{ (github.event_name == 'pull_request' "
        "|| github.event_name == 'merge_group') && !inputs.candidate_sha && 2 || 0 }}"
    ) in static
    assert "--unshallow" in static
    assert "pr_pool_bypass: ${{ steps.pr_pool.outputs.bypass }}" in static
    assert "pool_labels: ${{ steps.pr_pool.outputs.labels }}" in static
    pr_pool_step = static.split("- name: Resolve pool routing defaults", 1)[1].split(
        "\n      - name:", 1
    )[0]
    assert "PR_LEASES: ${{ vars.FORGE_POOL_PR_LEASES }}" in pr_pool_step
    assert '"$EVENT_NAME" == "pull_request"' in pr_pool_step
    assert '"$TIER" == "minimal"' in pr_pool_step
    assert '*"self-hosted"*' in pr_pool_step
    assert '"$PR_LEASES" != "true"' in pr_pool_step

    # Every pool consumer falls back to pool_labels when pool-builds skips on minimal PRs.
    for job in (
        "dylint-crates",
        "build-linux-x64",
        "test-linux-x64-integration",
        "test-linux-x64-harness",
    ):
        block = _job_block(text, job)
        assert "needs.static.outputs.pool_labels" in block, job
