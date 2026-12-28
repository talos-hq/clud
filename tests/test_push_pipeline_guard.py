"""Focused RED -> GREEN unit tests for `ci/push_pipeline_guard.py` & `ci/pipeline_health.py` (PIPE-001)."""

from __future__ import annotations

import json
from collections.abc import Sequence
from datetime import datetime, timedelta, timezone
from pathlib import Path

from ci import pipeline_health, push_pipeline_guard

NOW = datetime(2026, 12, 28, 12, 0, 0, tzinfo=timezone.utc)


def _run(
    run_id: int,
    *,
    workflow_file: str = "ci.yml",
    conclusion: pipeline_health.RunConclusion = pipeline_health.RunConclusion.SUCCESS,
    created_at: str = "2026-12-28T11:00:00Z",
    display_title: str = "ci",
) -> pipeline_health.WorkflowRun:
    return pipeline_health.WorkflowRun(
        run_id=run_id,
        name=workflow_file,
        workflow_file=workflow_file,
        event="push",
        head_branch="main",
        head_sha="a" * 40,
        status=pipeline_health.RunStatus.COMPLETED,
        conclusion=conclusion,
        html_url=f"https://github.com/talos-hq/clud/actions/runs/{run_id}",
        created_at=created_at,
        display_title=display_title,
    )


def _runs_json(
    run_id: int, conclusion: str, *, created_at: str = "2026-12-28T11:00:00Z", title: str = "ci"
) -> str:
    return json.dumps(
        {
            "workflow_runs": [
                {
                    "id": run_id,
                    "name": "CI",
                    "event": "push",
                    "head_branch": "main",
                    "head_sha": "a" * 40,
                    "status": "completed",
                    "conclusion": conclusion,
                    "html_url": f"https://github.com/talos-hq/clud/actions/runs/{run_id}",
                    "created_at": created_at,
                    "display_title": title,
                }
            ]
        }
    )


def test_all_green_signals_allow_push() -> None:
    def runner(args: Sequence[str], _timeout: float) -> pipeline_health.CommandOutput:
        return pipeline_health.CommandOutput(0, _runs_json(100, "success"), "")

    decision = push_pipeline_guard.evaluate_push_guard(
        push_pipeline_guard.GuardRequest(branch="feat/work"),
        runner=runner,
        clock=lambda: NOW,
    )
    assert decision.outcome is push_pipeline_guard.GuardOutcome.ALLOW_GREEN
    assert decision.exit_code == 0


def test_cb1_red_main_ci_blocks_push_and_honors_overrides() -> None:
    def runner(args: Sequence[str], _timeout: float) -> pipeline_health.CommandOutput:
        endpoint = args[2]
        if "ci.yml" in endpoint and "branch=main" in endpoint:
            return pipeline_health.CommandOutput(0, _runs_json(101, "failure"), "")
        return pipeline_health.CommandOutput(0, _runs_json(102, "success"), "")

    blocked = push_pipeline_guard.evaluate_push_guard(
        push_pipeline_guard.GuardRequest(branch="feat/new-feature"),
        runner=runner,
        clock=lambda: NOW,
    )
    assert blocked.outcome is push_pipeline_guard.GuardOutcome.BLOCK_RED_PIPELINE
    assert blocked.exit_code == 2
    assert "CB-1" in blocked.message
    assert "https://github.com/talos-hq/clud/actions/runs/101" in blocked.failing_urls

    # Override 1: --pipeline-fix
    via_flag = push_pipeline_guard.evaluate_push_guard(
        push_pipeline_guard.GuardRequest(branch="feat/new-feature", pipeline_fix=True),
        runner=runner,
        clock=lambda: NOW,
    )
    assert via_flag.outcome is push_pipeline_guard.GuardOutcome.ALLOW_OVERRIDE
    assert via_flag.override is push_pipeline_guard.OverrideKind.PIPELINE_FIX_FLAG
    assert via_flag.exit_code == 0

    # Override 2: fix/ci-* branch
    via_branch = push_pipeline_guard.evaluate_push_guard(
        push_pipeline_guard.GuardRequest(branch="fix/ci-unbreak-main"),
        runner=runner,
        clock=lambda: NOW,
    )
    assert via_branch.outcome is push_pipeline_guard.GuardOutcome.ALLOW_OVERRIDE
    assert via_branch.override is push_pipeline_guard.OverrideKind.FIX_BRANCH

    # Override 3: CLUD_ALLOW_RED_MAIN=1
    env_cfg = push_pipeline_guard.load_guard_env({"CLUD_ALLOW_RED_MAIN": "1"})
    via_env = push_pipeline_guard.evaluate_push_guard(
        push_pipeline_guard.GuardRequest(
            branch="feat/new-feature", allow_red_env=env_cfg.allow_red_main
        ),
        runner=runner,
        clock=lambda: NOW,
    )
    assert via_env.outcome is push_pipeline_guard.GuardOutcome.ALLOW_OVERRIDE
    assert via_env.override is push_pipeline_guard.OverrideKind.ENV_OVERRIDE


def test_cb2_merge_queue_failure_blocks_and_recent_ejections_degrade() -> None:
    red_snap = pipeline_health.PipelineSnapshot(
        repo="talos-hq/clud",
        merge_group_runs=(_run(201, conclusion=pipeline_health.RunConclusion.FAILURE),),
    )
    red_report = pipeline_health.evaluate_snapshot(red_snap, now=NOW)
    assert red_report.verdict is pipeline_health.PipelineVerdict.RED_STOP_THE_LINE
    assert push_pipeline_guard.decide_from_report(red_report).exit_code == 2

    degraded_snap = pipeline_health.PipelineSnapshot(
        repo="talos-hq/clud",
        merge_queue_ejections=(
            pipeline_health.MergeQueueEjection(42, "2026-12-28T10:00:00Z", "flaky"),
        ),
    )
    degraded_report = pipeline_health.evaluate_snapshot(degraded_snap, now=NOW)
    assert degraded_report.verdict is pipeline_health.PipelineVerdict.DEGRADED
    assert "CB-2" in degraded_report.summary


def test_cb3_auto_release_failure_blocks_while_dry_run_is_ignored() -> None:
    dry_run_snap = pipeline_health.PipelineSnapshot(
        repo="talos-hq/clud",
        auto_release_runs=(
            _run(
                301,
                workflow_file="auto-release.yml",
                conclusion=pipeline_health.RunConclusion.FAILURE,
                display_title="Release dry run v2.8.89",
            ),
        ),
    )
    assert pipeline_health.evaluate_snapshot(dry_run_snap, now=NOW).verdict is (
        pipeline_health.PipelineVerdict.GREEN
    )

    real_snap = pipeline_health.PipelineSnapshot(
        repo="talos-hq/clud",
        auto_release_runs=(
            _run(
                302,
                workflow_file="auto-release.yml",
                conclusion=pipeline_health.RunConclusion.FAILURE,
                display_title="Auto Release v2.8.89",
            ),
        ),
    )
    report = pipeline_health.evaluate_snapshot(real_snap, now=NOW)
    assert report.verdict is pipeline_health.PipelineVerdict.RED_STOP_THE_LINE
    assert "CB-3" in report.summary


def test_cb4_cancelled_pr_checks_and_cb5_scheduled_streaks_degrade() -> None:
    cb4_report = pipeline_health.evaluate_snapshot(
        pipeline_health.PipelineSnapshot(
            repo="talos-hq/clud",
            cancelled_pr_checks=(
                pipeline_health.CancelledPrCheck(
                    12, "PR", "Lint", "https://github.com/talos-hq/clud/runs/1"
                ),
            ),
        ),
        now=NOW,
    )
    assert cb4_report.verdict is pipeline_health.PipelineVerdict.DEGRADED
    assert "CB-4" in cb4_report.summary

    spec = pipeline_health.ScheduledWorkflowSpec(
        "ci.yml", "CI (scheduled)", pipeline_health.Cadence.DAILY
    )
    cb5_report = pipeline_health.evaluate_snapshot(
        pipeline_health.PipelineSnapshot(
            repo="talos-hq/clud",
            scheduled_runs=(
                pipeline_health.ScheduledSuiteHistory(
                    spec=spec,
                    runs=(
                        _run(501, conclusion=pipeline_health.RunConclusion.FAILURE),
                        _run(502, conclusion=pipeline_health.RunConclusion.FAILURE),
                        _run(503, conclusion=pipeline_health.RunConclusion.FAILURE),
                    ),
                ),
            ),
        ),
        now=NOW,
    )
    assert cb5_report.verdict is pipeline_health.PipelineVerdict.DEGRADED
    assert "CB-5" in cb5_report.summary


def test_cb6_release_blackout_and_expired_patch_lease_block(tmp_path: Path) -> None:
    lease_file = tmp_path / "fleet-patch-lease.toml"
    old_start = (NOW - timedelta(hours=50)).isoformat()
    lease_file.write_text(f'active = true\nstarted_at = "{old_start}"\nreason = "hotfix"\n')
    lease = pipeline_health.load_patch_lease(lease_file)
    report = pipeline_health.evaluate_snapshot(
        pipeline_health.PipelineSnapshot(repo="talos-hq/clud", patch_lease=lease),
        now=NOW,
    )
    assert report.verdict is pipeline_health.PipelineVerdict.RED_STOP_THE_LINE
    assert "CB-6" in report.summary

    blackout_report = pipeline_health.evaluate_snapshot(
        pipeline_health.PipelineSnapshot(
            repo="talos-hq/clud",
            auto_release_runs=(
                _run(
                    601,
                    workflow_file="auto-release.yml",
                    conclusion=pipeline_health.RunConclusion.FAILURE,
                    created_at=(NOW - timedelta(hours=30)).isoformat(),
                ),
            ),
        ),
        now=NOW,
    )
    assert any(
        s.code is pipeline_health.SignalCode.CB6_RELEASE_BLACKOUT_OR_PATCH_LEASE
        and s.level is pipeline_health.SignalLevel.RED
        for s in blackout_report.signals
    )


def test_api_timeout_fails_open() -> None:
    def timed_out(_args: Sequence[str], timeout: float) -> pipeline_health.CommandOutput:
        return pipeline_health.CommandOutput(124, "", f"command timed out after {timeout:.1f}s")

    decision = push_pipeline_guard.evaluate_push_guard(
        push_pipeline_guard.GuardRequest(branch="feat/offline"),
        runner=timed_out,
        clock=lambda: NOW,
    )
    assert decision.outcome is push_pipeline_guard.GuardOutcome.ALLOW_FAIL_OPEN
    assert decision.exit_code == 0
    assert "fail-open" in decision.message


def test_dry_run_prove_only_and_remote_gate_skip_guard() -> None:
    called = False

    def should_not_run(_args: Sequence[str], _timeout: float) -> pipeline_health.CommandOutput:
        nonlocal called
        called = True
        return pipeline_health.CommandOutput(0, "{}", "")

    for req in (
        push_pipeline_guard.GuardRequest(argv=("--dry-run",), branch="feat/x"),
        push_pipeline_guard.GuardRequest(argv=("--prove-only",), branch="feat/x"),
        push_pipeline_guard.GuardRequest(remote_gate_active=True, branch="feat/x"),
    ):
        dec = push_pipeline_guard.evaluate_push_guard(req, runner=should_not_run)
        assert dec.outcome is push_pipeline_guard.GuardOutcome.SKIPPED
        assert dec.exit_code == 0
    assert not called
