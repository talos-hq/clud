"""Unit tests for CI workflow plan modules and `ci/ci_workflow_spec.py`."""

from __future__ import annotations

import json
from dataclasses import replace
from pathlib import Path

import pytest

from ci import build_target_plan, ci_plan, ci_workflow_spec, run_tests_plan
from ci.ci_plan import (
    CiGateStage,
    CiJob,
    CiMode,
    CiPlanInput,
    compute_ci_ok_gate_plan,
    compute_ci_ok_plan,
    compute_ci_plan,
    compute_pool_eligible,
    compute_static_preplan,
    evaluate_post_linux_build_gate,
    evaluate_post_macos_arm_gate,
    evaluate_pre_build_gate,
    evaluate_pre_lint_gate,
    with_selected_runners,
)
from ci.queue_proof import parse_reuse_proof
from ci.run_tests_plan import compute_run_tests_plan, compute_timeout_minutes
from ci.workflow_plan_dsl import (
    NeedResult,
    PoolMode,
    parse_needs,
    parse_plan,
    serialize_typed_plan,
)


def _plan_input(
    *,
    mode: CiMode = CiMode.MINIMAL,
    event_name: str = "pull_request",
    ref: str = "refs/pull/42/merge",
    candidate_sha: str = "",
    source_ref: str = "a" * 40,
    pool_eligible: bool = True,
    dell_pool: bool = True,
    dylints_changed: bool = False,
    skip_lint: bool = False,
    reuse: bool = False,
    run_linux_integration: bool = False,
    run_linux_harness: bool = False,
    run_hosted_macos_arm: bool = False,
) -> CiPlanInput:
    return CiPlanInput(
        mode=mode,
        event_name=event_name,
        ref=ref,
        candidate_sha=candidate_sha,
        source_ref=source_ref,
        pool_eligible=pool_eligible,
        dell_pool=dell_pool,
        dylints_changed=dylints_changed,
        skip_lint=skip_lint,
        reuse=reuse,
        run_linux_integration=run_linux_integration,
        run_linux_harness=run_linux_harness,
        run_hosted_macos_arm=run_hosted_macos_arm,
    )


def test_ci_plan_minimal_pr_selects_only_linux_x64_and_lint() -> None:
    plan = compute_ci_plan(
        CiPlanInput(
            mode=CiMode.MINIMAL,
            event_name="pull_request",
            ref="refs/pull/42/merge",
            candidate_sha="",
            source_ref="a" * 40,
            pool_eligible=True,
            dell_pool=True,
            dylints_changed=False,
            skip_lint=False,
            reuse=False,
            run_linux_integration=False,
            run_linux_harness=False,
            run_hosted_macos_arm=False,
            repository="talos-hq/clud",
            pr_head_repo="fork/clud",
            pr_number="42",
        )
    )
    assert plan.mode is CiMode.MINIMAL
    assert plan.source_repo == "fork/clud"
    assert plan.save_lint_cache is False
    assert plan.lint_cache_suffix == "pr-42"
    assert plan.run_lint is True
    assert plan.run_lint_pool is True
    assert plan.run_build_linux_x64 is True
    assert plan.run_dylint_crates is False
    assert plan.run_test_linux_x64_integration is False
    assert plan.run_test_linux_x64_harness is False
    assert plan.run_windows_x64 is False
    assert plan.run_macos_arm_build is False
    assert plan.run_linux_arm is False
    assert plan.run_windows_arm is False
    assert plan.run_macos_x64 is False
    assert plan.run_cache_maint is False
    assert plan.run_auto_tag is False
    assert plan.run_nightly_report is False
    assert plan.run_release_drift_alarm is False
    assert plan.run_queue_cache_janitor is False


@pytest.mark.parametrize(
    ("mode", "win_x64", "mac_arm", "lin_arm", "win_arm", "mac_x64", "integ", "harness"),
    [
        (CiMode.MINIMAL, False, False, False, False, False, False, False),
        (CiMode.WINDOWS, True, False, False, False, False, False, False),
        (CiMode.MACOS, False, True, False, False, True, False, False),
        (CiMode.WINDOWS_MACOS, True, True, False, False, True, False, False),
        (CiMode.EXTENDED, True, False, False, False, False, True, True),
        (CiMode.FULL, True, True, True, True, True, True, True),
    ],
)
def test_ci_plan_mode_matrix(
    mode: CiMode,
    win_x64: bool,
    mac_arm: bool,
    lin_arm: bool,
    win_arm: bool,
    mac_x64: bool,
    integ: bool,
    harness: bool,
) -> None:
    # A dispatch run: pull requests and merge groups never get native lanes.
    plan = compute_ci_plan(_plan_input(mode=mode, event_name="workflow_dispatch"))
    assert plan.run_windows_x64 is win_x64
    assert plan.run_macos_arm_build is mac_arm
    assert plan.run_linux_arm is lin_arm
    assert plan.run_windows_arm is win_arm
    assert plan.run_macos_x64 is mac_x64
    assert plan.run_test_linux_x64_integration is integ
    assert plan.run_test_linux_x64_harness is harness


def test_ci_plan_attested_skip_lint_and_main_push_flags() -> None:
    attested = compute_ci_plan(_plan_input(skip_lint=True))
    assert attested.run_lint is False
    assert attested.run_lint_pool is False
    assert attested.run_build_linux_x64 is True  # No repository evidence.


def test_verified_pr_defers_builds_to_queue() -> None:
    inp = replace(
        _plan_input(
            skip_lint=True,
            mode=CiMode.WINDOWS_MACOS,
            dylints_changed=True,
            run_linux_integration=True,
            run_linux_harness=True,
        ),
        repository="org/repo",
        pr_head_repo="org/repo",
    )
    plan = compute_ci_plan(inp)
    assert not any(
        (
            plan.run_lint,
            plan.run_build_linux_x64,
            plan.run_dylint_crates,
            plan.run_windows_x64,
            plan.run_macos_arm_build,
            plan.run_macos_x64,
            plan.run_test_linux_x64_harness,
            plan.run_test_linux_x64_integration,
        )
    )
    static = {"result": "success", "outputs": {"plan": serialize_typed_plan(plan)}}
    assert compute_ci_ok_gate_plan(parse_needs({"static": static}))["required_jobs"] == [
        "static",
        "lint",
    ]
    failed = compute_ci_ok_gate_plan(
        parse_needs({"static": static, "build-linux-x64": {"result": "failure"}})
    )
    assert failed["required_jobs"] == ["static", "lint", "build-linux-x64"]
    for normal in (
        replace(inp, skip_lint=False),
        replace(inp, event_name="merge_group", skip_lint=False),
        replace(inp, candidate_sha="a" * 40),
        replace(inp, pr_head_repo="fork/repo"),
    ):
        assert compute_ci_plan(normal).run_build_linux_x64


def test_main_push_flags() -> None:

    main_push = compute_ci_plan(
        _plan_input(
            event_name="push",
            ref="refs/heads/main",
            reuse=True,
            dell_pool=False,
        )
    )
    assert main_push.skip_unit_reuse is True
    assert main_push.skip_lint_reuse is True
    assert main_push.run_lint is False
    assert main_push.run_lint_pool is False
    assert main_push.run_build_linux_x64 is True
    assert main_push.run_cache_maint is True
    assert main_push.run_auto_tag is True
    assert main_push.run_release_drift_alarm is True
    assert main_push.run_queue_cache_janitor is True
    assert main_push.save_lint_cache is True
    assert main_push.lint_cache_suffix == ""

    # On Dell pool, verified reuse ALSO skips duplicate non-full Lint and unit tests (#3602).
    main_dell = compute_ci_plan(
        _plan_input(event_name="push", ref="refs/heads/main", reuse=True, dell_pool=True)
    )
    assert main_dell.skip_unit_reuse is True
    assert main_dell.skip_lint_reuse is True
    assert main_dell.run_lint is False
    assert main_dell.run_build_linux_x64 is True

    # Full mode on main push never skips Lint via reuse.
    main_full = compute_ci_plan(
        _plan_input(
            mode=CiMode.FULL,
            event_name="push",
            ref="refs/heads/main",
            reuse=True,
            dell_pool=True,
        )
    )
    assert main_full.skip_lint_reuse is False
    assert main_full.run_lint is True

    # Candidate release call disables main-only maintenance/tagging/alarm/janitor and reuse skips.
    release_call = compute_ci_plan(
        _plan_input(
            mode=CiMode.FULL,
            event_name="push",
            ref="refs/heads/main",
            candidate_sha="b" * 40,
            reuse=True,
        )
    )
    assert release_call.skip_unit_reuse is False
    assert release_call.skip_lint_reuse is False
    assert release_call.run_lint is True
    assert release_call.run_cache_maint is False
    assert release_call.run_auto_tag is False
    assert release_call.run_release_drift_alarm is False
    assert release_call.run_queue_cache_janitor is False


def test_ci_plan_nightly_refuses_non_full_or_skips() -> None:
    nightly = compute_ci_plan(_plan_input(mode=CiMode.FULL, event_name="schedule"))
    assert nightly.run_nightly_report is True
    assert nightly.run_release_drift_alarm is True

    with pytest.raises(ValueError, match="not 'full'"):
        compute_ci_plan(_plan_input(mode=CiMode.MINIMAL, event_name="schedule"))
    with pytest.raises(ValueError, match="must not skip"):
        compute_ci_plan(_plan_input(mode=CiMode.FULL, event_name="schedule", skip_lint=True))


def test_pool_eligible_guards_forks_and_hosted_mode() -> None:
    assert compute_pool_eligible(
        forge_pool_labels='["self-hosted","forge-pool"]',
        pool_mode=PoolMode.AUTO,
        is_fork=False,
        event_name="pull_request",
        pr_head_repo="talos-hq/clud",
        repository="talos-hq/clud",
    )
    assert not compute_pool_eligible(
        forge_pool_labels='["self-hosted","forge-pool"]',
        pool_mode=PoolMode.HOSTED,
        is_fork=False,
        event_name="push",
        pr_head_repo="",
        repository="talos-hq/clud",
    )
    assert not compute_pool_eligible(
        forge_pool_labels='["self-hosted","forge-pool"]',
        pool_mode=PoolMode.AUTO,
        is_fork=False,
        event_name="pull_request",
        pr_head_repo="fork/clud",
        repository="talos-hq/clud",
    )


def test_static_preplan_gates_attestation_and_dylints(tmp_path: Path) -> None:
    changed = tmp_path / "changed.txt"
    changed.write_text("dylints/clud_dylints/src/lib.rs\n", encoding="utf-8")
    pre = compute_static_preplan(
        {
            "GITHUB_EVENT_NAME": "pull_request",
            "GITHUB_REF": "refs/pull/1/merge",
            "GITHUB_REPOSITORY": "talos-hq/clud",
            "PR_HEAD_REPO": "talos-hq/clud",
            "IS_FORK": "false",
            "FORGE_POOL_LABELS": '["self-hosted","forge-pool"]',
            "CHANGED_FILES": str(changed),
            "PR_LABELS": "documentation,ci-test",
        }
    )
    assert pre.need_ci_lint is True
    assert pre.verify_attestations is True
    assert pre.check_default_branch_reuse is False
    assert pre.dylints_changed is True
    assert pre.pool_eligible is True


def test_stage1_ci_gates_and_ci_ok_gate_plan() -> None:
    plan = compute_ci_plan(
        _plan_input(
            mode=CiMode.FULL,
            event_name="workflow_dispatch",
            run_hosted_macos_arm=True,
            dylints_changed=True,
        )
    )
    plan_json = serialize_typed_plan(plan)

    lint_gate = evaluate_pre_lint_gate(
        parse_needs(
            {
                "static": {"result": "success", "outputs": {"plan": plan_json}},
                "cache-maint": {"result": "skipped"},
                "lint-pool": {"result": "success", "outputs": {"runner-labels": '["self-hosted"]'}},
            }
        )
    )
    assert lint_gate.allow_lint is True
    assert lint_gate.runner_labels == '["self-hosted"]'

    # Failed cache-maint blocks lint
    lint_blocked = evaluate_pre_lint_gate(
        parse_needs(
            {
                "static": {"result": "success", "outputs": {"plan": plan_json}},
                "cache-maint": {"result": "failure"},
                "lint-pool": {"result": "success"},
            }
        )
    )
    assert lint_blocked.allow_lint is False

    # Pre-build gate survives skipped pool-builds and falls back cleanly
    pre_build = evaluate_pre_build_gate(
        parse_needs(
            {
                "static": {"result": "success", "outputs": {"plan": plan_json}},
                "cache-maint": {"result": "skipped"},
                "pool-builds": {"result": "skipped", "outputs": {}},
            }
        ),
        forge_pool_labels='["self-hosted","forge-pool"]',
    )
    assert pre_build.allow_build_linux_x64 is True
    assert pre_build.allow_build_windows_x64 is True
    assert pre_build.allow_build_macos_arm is True
    assert pre_build.allow_build_linux_arm is True
    assert pre_build.allow_build_windows_arm is True
    assert pre_build.allow_build_macos_x64 is True
    assert pre_build.linux_x64 == '"ubuntu-24.04"'
    assert pre_build.linux_x64_pool is False
    assert pre_build.run_hosted_linux_x64_unit is True

    # Dell pool runs ONLY fast Rust unit tests inline and offloads sharded Python unit
    # tests (py1of3..py3of3) to hosted ubuntu-24.04 concurrently (#3602).
    pre_build_dell = evaluate_pre_build_gate(
        parse_needs(
            {
                "static": {"result": "success", "outputs": {"plan": plan_json}},
                "cache-maint": {"result": "skipped"},
                "pool-builds": {
                    "result": "success",
                    "outputs": {"linux_x64": '["self-hosted","forge-pool"]'},
                },
            }
        ),
        forge_pool_labels='["self-hosted","forge-pool"]',
    )
    assert pre_build_dell.linux_x64_pool is True
    assert pre_build_dell.run_inline_unit_tests is True
    assert pre_build_dell.run_hosted_linux_x64_unit is True
    assert pre_build_dell.publish_linux_x64_bundle is True

    post_linux = evaluate_post_linux_build_gate(
        parse_needs(
            {
                "static": {"result": "success", "outputs": {"plan": plan_json}},
                "pre-build-gate": {
                    "result": "success",
                    "outputs": {"plan": serialize_typed_plan(pre_build_dell)},
                },
                "build-linux-x64": {"result": "success"},
            }
        )
    )
    assert post_linux.allow_unit is True
    assert post_linux.unit_shards == ("py1of3", "py2of3", "py3of3")
    assert post_linux.allow_integration is True
    assert post_linux.allow_harness is True

    post_linux_hosted = evaluate_post_linux_build_gate(
        parse_needs(
            {
                "static": {"result": "success", "outputs": {"plan": plan_json}},
                "pre-build-gate": {
                    "result": "success",
                    "outputs": {"plan": serialize_typed_plan(pre_build)},
                },
                "build-linux-x64": {"result": "success"},
            }
        )
    )
    assert post_linux_hosted.allow_unit is True
    assert post_linux_hosted.unit_shards == ("rust", "py1of3", "py2of3", "py3of3")

    post_macos = evaluate_post_macos_arm_gate(
        parse_needs(
            {
                "static": {"result": "success", "outputs": {"plan": plan_json}},
                "build-macos-arm": {"result": "success"},
            }
        )
    )
    assert post_macos.allow_test_macos_arm is True

    gate_plan = compute_ci_ok_gate_plan(
        parse_needs(
            {
                "static": {"result": "success", "outputs": {"plan": plan_json}},
                "pre-build-gate": {
                    "result": "success",
                    "outputs": {"plan": serialize_typed_plan(pre_build_dell)},
                },
            }
        )
    )
    req = set(gate_plan["required_jobs"])
    assert "test-linux-x64-unit" in req
    assert {"lint", "dylint-crates", "build-linux-x64", "test-macos-arm", "test-macos-x64"} <= req

    # Verified reuse on Dell main push skips both inline Rust and hosted Python unit shards.
    reused_plan_json = serialize_typed_plan(
        compute_ci_plan(
            _plan_input(
                event_name="push",
                ref="refs/heads/main",
                reuse=True,
                dell_pool=True,
            )
        )
    )
    pre_build_dell_reused = evaluate_pre_build_gate(
        parse_needs(
            {
                "static": {"result": "success", "outputs": {"plan": reused_plan_json}},
                "cache-maint": {"result": "skipped"},
                "pool-builds": {
                    "result": "success",
                    "outputs": {"linux_x64": '["self-hosted","forge-pool"]'},
                },
            }
        ),
        forge_pool_labels='["self-hosted","forge-pool"]',
    )
    assert pre_build_dell_reused.run_inline_unit_tests is False
    assert pre_build_dell_reused.run_hosted_linux_x64_unit is False
    assert pre_build_dell_reused.publish_linux_x64_bundle is False
    reuse_doc = {
        "reuse": True,
        "event_name": "push",
        "sha": "a" * 40,
        "jobs": [
            {"name": "Build linux-x64 / x86_64-unknown-linux-gnu", "conclusion": "success"},
            {
                "name": "Test linux-x64 (unit) (py1of3) / x86_64-unknown-linux-gnu unit",
                "conclusion": "success",
            },
            {
                "name": "Test linux-x64 (unit) (py2of3) / x86_64-unknown-linux-gnu unit",
                "conclusion": "success",
            },
            {
                "name": "Test linux-x64 (unit) (py3of3) / x86_64-unknown-linux-gnu unit",
                "conclusion": "success",
            },
        ],
    }
    reused_gate_plan = compute_ci_ok_gate_plan(
        parse_needs(
            {
                "static": {"result": "success", "outputs": {"plan": reused_plan_json}},
                "pre-build-gate": {
                    "result": "success",
                    "outputs": {"plan": serialize_typed_plan(pre_build_dell_reused)},
                },
            }
        ),
        reuse_proof=parse_reuse_proof(reuse_doc),
        push_sha="a" * 40,
    )
    reused_required = reused_gate_plan["required_jobs"]
    assert "test-linux-x64-unit" not in set(reused_required)

    ci_ok = compute_ci_ok_plan(
        parse_needs({"static": {"result": "success", "outputs": {"plan": plan_json}}}),
        verified=True,
    )
    assert ci_ok.verified is True
    assert ci_ok.allow_auto_tag is False


def test_run_tests_plan_timeouts_and_flags() -> None:
    suite = run_tests_plan.TestSuite
    shard = run_tests_plan.TestShard
    assert compute_timeout_minutes("x86_64-apple-darwin", suite.KVM_KERNEL) == 60
    assert compute_timeout_minutes("x86_64-apple-darwin", suite.DARLING_UNIT) == 45
    assert compute_timeout_minutes("aarch64-apple-darwin", suite.UNIT) == 60
    assert compute_timeout_minutes("aarch64-pc-windows-msvc", suite.INTEGRATION) == 60
    assert compute_timeout_minutes("aarch64-pc-windows-msvc", suite.UNIT) == 45
    assert compute_timeout_minutes("x86_64-pc-windows-msvc", suite.UNIT) == 45
    assert compute_timeout_minutes("aarch64-unknown-linux-gnu", suite.INTEGRATION) == 45
    assert (
        compute_timeout_minutes(
            "x86_64-unknown-linux-gnu", suite.INTEGRATION, has_runner_labels=True
        )
        == 45
    )
    assert compute_timeout_minutes("x86_64-unknown-linux-gnu", suite.UNIT) == 20

    plan = compute_run_tests_plan(
        run_tests_plan.RunTestsPlanInput(
            target="x86_64-pc-windows-msvc",
            suite=suite.INTEGRATION,
            shard=shard.ALL,
            runner_labels="",
            runner_os="Windows",
            runner_env="github-hosted",
        )
    )
    assert plan.run_kitty_gui_smoke is True
    assert plan.is_standard_bundle is True
    assert plan.timeout_scale == 3
    assert plan.bundle_name == "bundle-x86_64-pc-windows-msvc"


def test_build_target_plan_guards_and_webterm_cache(tmp_path: Path) -> None:
    # Rejects release profile from non-Auto-Release caller
    with pytest.raises(ValueError, match="only Auto Release"):
        build_target_plan.compute_build_target_plan(
            build_target_plan.BuildTargetPlanInput(
                target="x86_64-unknown-linux-gnu",
                strategy=build_target_plan.BuildStrategy.SOLDR,
                profile=build_target_plan.BuildProfile.RELEASE,
                compile_bins=True,
                bundle=False,
                publish_bundle=False,
                run_unit_tests=False,
                wheel_artifact="wheels-linux-x86",
                standalone_artifact="",
                candidate_artifact="",
                include_sdist=True,
                sign_windows=False,
                runner_labels="",
                save_cache="auto",
                workflow_ref="talos-hq/clud/.github/workflows/ci.yml@refs/heads/main",
                repository="talos-hq/clud",
                ref="refs/heads/main",
                event_name="push",
                runner_os="Linux",
                runner_env="github-hosted",
            )
        )

    # Rejects PR candidate mixed with wheel/bundle/release
    with pytest.raises(ValueError, match="dev-profile direct executable"):
        build_target_plan.compute_build_target_plan(
            build_target_plan.BuildTargetPlanInput(
                target="x86_64-unknown-linux-musl",
                strategy=build_target_plan.BuildStrategy.SOLDR,
                profile=build_target_plan.BuildProfile.DEV,
                compile_bins=True,
                bundle=True,
                publish_bundle=False,
                run_unit_tests=False,
                wheel_artifact="",
                standalone_artifact="",
                candidate_artifact="candidate-x86_64",
                include_sdist=False,
                sign_windows=False,
                runner_labels="",
                save_cache="auto",
                workflow_ref="talos-hq/clud/.github/workflows/installer-check.yml@refs/pull/1/merge",
                repository="talos-hq/clud",
                ref="refs/pull/1/merge",
                event_name="pull_request",
                runner_os="Linux",
                runner_env="github-hosted",
            )
        )

    # Valid Linux x64 Dell inline unit build
    plan = build_target_plan.compute_build_target_plan(
        build_target_plan.BuildTargetPlanInput(
            target="x86_64-unknown-linux-gnu",
            strategy=build_target_plan.BuildStrategy.SOLDR,
            profile=build_target_plan.BuildProfile.DEV,
            compile_bins=True,
            bundle=True,
            publish_bundle=False,
            run_unit_tests=True,
            wheel_artifact="",
            standalone_artifact="",
            candidate_artifact="",
            include_sdist=False,
            sign_windows=False,
            runner_labels='["self-hosted","forge-pool"]',
            save_cache="auto",
            workflow_ref="talos-hq/clud/.github/workflows/ci.yml@refs/heads/main",
            repository="talos-hq/clud",
            ref="refs/heads/main",
            event_name="push",
            runner_os="Linux",
            runner_env="self-hosted",
        )
    )
    assert plan.run_inline_unit_tests is True
    assert plan.publish_test_bundle is False
    assert plan.setup_save_cache == "false"
    assert plan.setup_local_uv_cache is True
    assert plan.setup_local_cook_peer is True
    assert plan.timeout_scale == 6

    cache = build_target_plan.resolve_webterm_cache(
        {"RUNNER_OS": "Linux", "RUNNER_TEMP": str(tmp_path)}
    )
    assert cache.persistent is False
    assert cache.target_dir == "/tmp/clud-webterm-target"
    assert Path(cache.cache_dir).is_dir()


def test_ci_workflow_spec_is_in_sync() -> None:
    report = ci_workflow_spec.check_workflow_drift()
    assert report.in_sync, report.issues
    assert json.loads(serialize_typed_plan(compute_ci_plan(_plan_input())))["mode"] == "minimal"
    assert ci_plan.main(["preplan"]) == 0


def test_linux_x64_integration_and_harness_route_to_hosted_ubuntu_not_dell_pool() -> None:
    """#3633: keep Dell forge-pool for Rust builds + Lint; run 6 Linux test shards hosted."""
    plan = compute_ci_plan(
        _plan_input(
            mode=CiMode.EXTENDED,
            pool_eligible=True,
            dell_pool=True,
            run_linux_integration=True,
            run_linux_harness=True,
        )
    )
    plan_json = serialize_typed_plan(plan)
    pre_build = evaluate_pre_build_gate(
        parse_needs(
            {
                "static": {"result": "success", "outputs": {"plan": plan_json}},
                "cache-maint": {"result": "skipped"},
                "pool-builds": {
                    "result": "success",
                    "outputs": {
                        "linux_x64": '["self-hosted","forge-pool"]',
                        "windows_x64": '["self-hosted","forge-pool"]',
                    },
                },
            }
        ),
        forge_pool_labels='["self-hosted","forge-pool"]',
    )
    assert pre_build.linux_x64 == '["self-hosted","forge-pool"]'
    assert pre_build.windows_x64 == '["self-hosted","forge-pool"]'
    assert pre_build.linux_x64_integration == '"ubuntu-24.04"'
    assert pre_build.linux_x64_harness == '"ubuntu-24.04"'

    post_linux = evaluate_post_linux_build_gate(
        parse_needs(
            {
                "static": {"result": "success", "outputs": {"plan": plan_json}},
                "pre-build-gate": {
                    "result": "success",
                    "outputs": {"plan": serialize_typed_plan(pre_build)},
                },
                "build-linux-x64": {"result": "success"},
            }
        )
    )
    assert post_linux.allow_integration is True
    assert post_linux.allow_harness is True
    assert post_linux.integration_runner == '"ubuntu-24.04"'
    assert post_linux.harness_runner == '"ubuntu-24.04"'


def test_static_checkout_hydrates_workflows_without_installs_for_gate_010() -> None:
    """#3633: [GATE-010] needs full .github/workflows/ blobs + YAML parser on forge-quick."""
    repo_root = Path(__file__).resolve().parents[1]
    ci_yml = (repo_root / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    static_block = ci_yml.split("\n  static:\n", 1)[1].split("\n  cache-maint:\n", 1)[0]
    checkout_step = static_block.split("- name: Checkout source\n", 1)[1].split(
        "\n      - name:", 1
    )[0]
    assert ".github/workflows/\n" in checkout_step
    assert ".github/workflows/ci.yml" not in checkout_step

    verify_step = static_block.split("- name: Verify lint attestations\n", 1)[1].split(
        "\n      - name:", 1
    )[0]
    assert "BASE_SHA:" in verify_step
    assert ".github/workflows" in verify_step
    assert "uv run" not in verify_step
    assert "PYTHONPATH=.ci-lint python -P -m ci_lint local-gate" in verify_step
    assert "ci_lint local-gate verify --repo . --trust --github-output" in verify_step


def test_ci_ok_uses_shallow_ci_lint_checkout_instead_of_uvx_git_clone() -> None:
    """#3633: CI OK checks out pinned forge-ci/ci.yml into .ci-lint instead of uvx git+ clone."""
    import tomllib

    repo_root = Path(__file__).resolve().parents[1]
    ci_toml = tomllib.loads((repo_root / "ci.toml").read_text(encoding="utf-8"))
    pin_sha = str(ci_toml["linter"]).removeprefix("forge-ci/ci.yml@")
    ci_yml = (repo_root / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    ci_ok = ci_yml.split("\n  ci-ok:\n", 1)[1].split("\n  auto-tag:\n", 1)[0]

    assert "uvx --from git+https://github.com/forge-ci/ci.yml" not in ci_ok
    assert "repository: forge-ci/ci.yml" in ci_ok
    assert f"ref: {pin_sha}" in ci_ok
    assert "path: .ci-lint" in ci_ok
    assert "ci_lint precheck --local --repo ." in ci_ok
    assert "python -P -m ci_lint gate" in ci_ok
    assert "--with ./.ci-lint" not in ci_ok
    setup = ci_ok.split("- name: Set up uv", 1)[1].split("uses:", 1)[0]
    assert "env.RUN_PRECHECK == 'true'" in setup
    assert "uv run" not in ci_ok.split("- name: Check results", 1)[1]


def test_setup_build_matches_soldr_queue_bootstrap() -> None:
    """Use the same verified dev bootstrap as the Soldr queue."""
    repo_root = Path(__file__).resolve().parents[1]
    action_yml = (repo_root / ".github" / "actions" / "setup-build" / "action.yml").read_text(
        encoding="utf-8"
    )
    assert "uses: forge-ci/setup-soldr@fefe6822a8832d7db550ea2baae70b17c0760dcd" in action_yml


def test_verified_queue_needs_both_unit_suites_without_packaging() -> None:
    inp = replace(
        _plan_input(event_name="merge_group", skip_lint=True),
        repository="org/repo",
    )
    plan = compute_ci_plan(inp)
    assert not plan.run_build_linux_x64
    assert not plan.run_lint_pool
    assert not plan.run_windows_x64
    assert not plan.run_test_linux_x64_harness
    static = {"result": "success", "outputs": {"plan": serialize_typed_plan(plan)}}
    assert compute_ci_ok_gate_plan(parse_needs({"static": static}))["required_jobs"] == [
        "static",
        "lint",
        "queue-rust",
        "queue-python",
        "queue-policy",
    ]
    assert compute_ci_plan(replace(inp, skip_lint=False)).run_lint
    assert compute_ci_plan(replace(inp, candidate_sha="a" * 40)).run_build_linux_x64


@pytest.mark.parametrize(
    ("selection", "expected"),
    [
        (_plan_input(run_linux_integration=True), "test-linux-x64-integration"),
        (_plan_input(run_linux_harness=True), "test-linux-x64-harness"),
        (replace(_plan_input(), run_linux_arm=True), "test-linux-arm"),
    ],
)
def test_verified_queue_keeps_selected_coverage_without_duplicate_units(
    selection: CiPlanInput, expected: str
) -> None:
    inp = replace(selection, repository="org/repo", pr_head_repo="org/repo", skip_lint=True)
    pr = compute_ci_plan(inp)
    assert not any(value for key, value in vars(pr).items() if key.startswith("run_"))
    plan = compute_ci_plan(replace(inp, event_name="merge_group", dylints_changed=True))
    assert plan.run_queue_tests
    assert plan.run_pre_build_gate
    assert plan.run_build_linux_x64
    assert not plan.run_lint
    needs = {
        "static": {"result": "success", "outputs": {"plan": serialize_typed_plan(plan)}},
        "pool-builds": {"result": "success", "outputs": {"linux_x64": '["self-hosted"]'}},
        "cache-maint": {"result": "skipped"},
    }
    needs["lint-pool"] = {"result": "skipped"}
    assert not evaluate_pre_lint_gate(parse_needs(needs)).allow_lint
    pre = evaluate_pre_build_gate(parse_needs(needs), forge_pool_labels="")
    assert pre.linux_x64_pool
    assert pre.allow_build_linux_x64
    assert not pre.run_inline_unit_tests
    assert not pre.run_hosted_linux_x64_unit
    needs["pre-build-gate"] = {"result": "success", "outputs": {"plan": serialize_typed_plan(pre)}}
    needs["build-linux-x64"] = {"result": "success"}
    post = evaluate_post_linux_build_gate(parse_needs(needs))
    assert not post.allow_unit
    assert post.allow_harness == inp.run_linux_harness
    assert post.allow_integration == inp.run_linux_integration
    assert pre.publish_linux_x64_bundle == (inp.run_linux_harness or inp.run_linux_integration)
    required = compute_ci_ok_gate_plan(parse_needs(needs))["required_jobs"]
    assert isinstance(required, list)
    assert expected in required
    assert "test-linux-x64-unit" not in required
    assert {"queue-rust", "queue-python", "queue-policy", "dylint-crates"} <= set(required)


def test_attestation_overrides_pr_matrix_and_main_job_name_matches_proof() -> None:
    plan = compute_ci_plan(
        replace(
            _plan_input(skip_lint=True, mode=CiMode.FULL),
            repository="org/repo",
            pr_head_repo="org/repo",
        )
    )
    assert not any(value for key, value in vars(plan).items() if key.startswith("run_"))
    workflow = Path(".github/workflows/ci.yml").read_text(encoding="utf-8")
    assert "  lint:\n    name: lint\n" in workflow
    assert "--required-job 'lint'" in workflow


def test_main_reuses_only_an_exact_verified_queue_run() -> None:
    inp = replace(_plan_input(event_name="push", ref="refs/heads/main"), queue_reuse=True)
    plan = compute_ci_plan(inp)
    assert not plan.run_build_linux_x64
    assert not plan.run_lint
    needs = {"static": {"result": "success", "outputs": {"plan": serialize_typed_plan(plan)}}}
    sha = "a" * 40
    doc = {"reuse": True, "event_name": "push", "ref": inp.ref, "sha": sha, "proving_sha": sha}
    assert compute_ci_ok_gate_plan(
        parse_needs(needs), reuse_proof=parse_reuse_proof(doc), push_sha=sha
    )["required_jobs"] == [
        "static",
        "queue-rust",
        "queue-python",
        "queue-policy",
    ]
    with pytest.raises(ValueError, match="exact main commit"):
        compute_ci_ok_gate_plan(
            parse_needs(needs), reuse_proof=parse_reuse_proof(doc), push_sha="b" * 40
        )
    for candidate in (replace(inp, candidate_sha=sha), replace(inp, mode=CiMode.FULL)):
        assert compute_ci_plan(candidate).run_build_linux_x64


def test_queue_uses_private_home_and_preserves_shared_toolchains() -> None:
    workflow = Path(".github/workflows/ci.yml").read_text(encoding="utf-8")
    rust = workflow.split("\n  queue-rust:\n", 1)[1].split("\n  queue-python:", 1)[0]
    assert 'ci-tests: "true"' in rust
    private = rust.index('HOME=$(mktemp -d "$RUNNER_TEMP/clud-home.XXXXXX")')
    assert rust.index('cat > "$runner"') < private < rust.index('exec "$@"')
    assert rust.index("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER") < rust.index(
        "soldr cargo test --locked"
    )
    ci_ok = workflow.split("\n  ci-ok:\n", 1)[1].split("\n  auto-tag:", 1)[0]
    assert ci_ok.count("uses: actions/checkout@") == 2
    assert ci_ok.index("Checkout verified source") < ci_ok.index("python -P -m ci.ci_ok_attempt")
    assert workflow.count("!/ci_lint/tests/") == 3


def test_changed_dylints_require_queue_ui_tests_without_product_build() -> None:
    inp = replace(
        _plan_input(event_name="merge_group", skip_lint=True, dylints_changed=True),
        repository="org/repo",
    )
    plan = compute_ci_plan(inp)
    assert plan.run_dylint_crates
    assert not plan.run_build_linux_x64
    needs = {
        "static": {"result": "success", "outputs": {"plan": serialize_typed_plan(plan)}},
        "pool-builds": {"result": "skipped"},
        "cache-maint": {"result": "skipped"},
    }
    gate = evaluate_pre_build_gate(parse_needs(needs), forge_pool_labels="")
    assert gate.allow_dylint_crates
    assert not gate.allow_build_linux_x64
    required = compute_ci_ok_gate_plan(parse_needs(needs))["required_jobs"]
    assert isinstance(required, list)
    assert "dylint-crates" in required
    workflow = Path(".github/workflows/ci.yml").read_text(encoding="utf-8")
    gate_job = workflow.split("\n  pre-build-gate:\n", 1)[1].split("runs-on:", 1)[0]
    assert plan.run_pre_build_gate
    assert ".run_pre_build_gate" in gate_job
    assert not compute_ci_plan(replace(inp, dylints_changed=False)).run_dylint_crates


_NATIVE_FLAGS = (
    "run_windows_x64",
    "run_windows_arm",
    "run_macos_arm_build",
    "run_macos_x64",
    "run_hosted_macos_arm",
)


def _every_native_request(event_name: str) -> CiPlanInput:
    """Labels and path routing all asking for every native Windows and macOS lane."""
    return replace(
        _plan_input(
            mode=CiMode.WINDOWS_MACOS,
            event_name=event_name,
            run_hosted_macos_arm=True,
        ),
        run_windows_x64=True,
        run_windows_arm=True,
        run_macos_arm_build=True,
        run_macos_x64=True,
        repository="org/repo",
        pr_head_repo="org/repo",
    )


@pytest.mark.parametrize("event_name", ["pull_request", "merge_group"])
@pytest.mark.parametrize("skip_lint", [False, True])
def test_pr_and_queue_never_build_windows_or_macos(event_name: str, skip_lint: bool) -> None:
    """GEN-047: no label, path rule or missing proof turns on a native lane."""
    plan = compute_ci_plan(replace(_every_native_request(event_name), skip_lint=skip_lint))
    assert {flag: getattr(plan, flag) for flag in _NATIVE_FLAGS} == dict.fromkeys(
        _NATIVE_FLAGS, False
    )


def test_native_only_request_does_not_make_a_verified_queue_build() -> None:
    plan = compute_ci_plan(replace(_every_native_request("merge_group"), skip_lint=True))
    assert plan.run_queue_tests
    assert not plan.run_build_linux_x64
    static = {"result": "success", "outputs": {"plan": serialize_typed_plan(plan)}}
    assert compute_ci_ok_gate_plan(parse_needs({"static": static}))["required_jobs"] == [
        "static",
        "lint",
        "queue-rust",
        "queue-python",
        "queue-policy",
    ]


def test_release_candidate_and_nightly_keep_every_native_lane() -> None:
    """The release path and the nightly run are where the native suites live."""
    for inp in (
        replace(_every_native_request("schedule"), mode=CiMode.FULL, ref="refs/heads/main"),
        replace(_every_native_request("workflow_dispatch"), candidate_sha="a" * 40),
        replace(_every_native_request("push"), candidate_sha="a" * 40, ref="refs/heads/main"),
    ):
        plan = compute_ci_plan(inp)
        assert all(getattr(plan, flag) for flag in _NATIVE_FLAGS), inp.event_name
        static = {"result": "success", "outputs": {"plan": serialize_typed_plan(plan)}}
        required = compute_ci_ok_gate_plan(parse_needs({"static": static}))["required_jobs"]
        assert isinstance(required, list)
        assert {"build-windows-x64", "test-windows-x64", "test-windows-arm"} <= set(required)


def test_ordinary_push_never_builds_windows_or_macos() -> None:
    """Only a push that carries a release candidate SHA may run native lanes."""
    inp = replace(_every_native_request("push"), ref="refs/heads/main")
    plan = compute_ci_plan(inp)
    assert {flag: getattr(plan, flag) for flag in _NATIVE_FLAGS} == dict.fromkeys(
        _NATIVE_FLAGS, False
    )


def test_gate_reads_the_selectors_that_ran_in_its_own_job() -> None:
    needs = parse_needs({"static": {"result": "success"}})
    merged = with_selected_runners(CiGateStage.PRE_LINT, needs, '{"runner-labels": "[1]"}')
    selected = merged.of(CiJob.LINT_POOL)
    assert selected.result is NeedResult.SUCCESS
    assert selected.outputs.text("runner-labels") == "[1]"
    assert merged.of(CiJob.STATIC).result is NeedResult.SUCCESS
    assert with_selected_runners(CiGateStage.POST_LINUX_BUILD, needs, "") is needs
    with pytest.raises(ValueError, match="--selected-runners"):
        with_selected_runners(CiGateStage.PRE_BUILD, needs, "")


def test_each_gate_job_selects_its_runners_without_a_selector_job() -> None:
    text = (Path(__file__).resolve().parents[1] / ".github/workflows/ci.yml").read_text(
        encoding="utf-8"
    )
    assert "\n  lint-pool:\n" not in text
    assert "\n  pool-builds:\n" not in text


def test_a_plan_decodes_back_to_what_was_serialized() -> None:
    plan = compute_ci_plan(_plan_input())
    assert (
        parse_plan(serialize_typed_plan(plan), replace(plan, source_ref="", run_lint=False)) == plan
    )


def test_fields_a_plan_lacks_take_the_stated_defaults() -> None:
    plan = compute_ci_plan(_plan_input())
    decoded = parse_plan('{"run_lint":null,"timeout_macos_arm":7,"unknown":1}', plan)
    assert decoded == replace(plan, timeout_macos_arm=7)


@pytest.mark.parametrize("value", ['"true"', "1", "[]"])
def test_a_flag_that_is_not_a_boolean_fails_the_gate(value: str) -> None:
    needs = parse_needs(
        {"static": {"result": "success", "outputs": {"plan": f'{{"skip_lint":{value}}}'}}}
    )
    with pytest.raises(TypeError, match="must be a boolean"):
        compute_ci_ok_gate_plan(needs)


def test_a_corrupt_pre_build_plan_fails_the_gate() -> None:
    needs = parse_needs({"pre-build-gate": {"result": "success", "outputs": {"plan": "{bad"}}})
    with pytest.raises(json.JSONDecodeError):
        compute_ci_ok_gate_plan(needs)
