"""Exit-code, supersession, head-gate, and CodeRabbit tests split from test_pr_merge_watch.py."""

from __future__ import annotations

import base64
import importlib.util
import json
import sys
from datetime import datetime
from pathlib import Path

import pytest

from tests.test_pr_merge_watch import (
    CI_YML,
    FIXTURES,
    SCRIPT,
    by_name,
    gate_snapshot,
    judge,
    load_case,
    run_watch,
    scoped_cancel,
)


@pytest.fixture
def watcher():
    name = "clud_test_pr_merge_watch_supersession"
    spec = importlib.util.spec_from_file_location(name, SCRIPT)
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    try:
        yield module
    finally:
        sys.modules.pop(name, None)


# ---- exit codes ----


def test_new_exit_codes_are_distinct_and_documented(watcher) -> None:
    assert watcher.EXIT_APPROVAL_REQUIRED == 5
    assert watcher.EXIT_NEVER_REPORTED == 6
    assert watcher.EXIT_STALE == 7
    codes = [
        watcher.EXIT_GREEN,
        watcher.EXIT_REQUIRED_FAIL,
        watcher.EXIT_REVIEW_ACTIVITY,
        watcher.EXIT_PR_CLOSED,
        watcher.EXIT_TIMEOUT,
        watcher.EXIT_APPROVAL_REQUIRED,
        watcher.EXIT_NEVER_REPORTED,
        watcher.EXIT_STALE,
    ]
    assert len(set(codes)) == len(codes)
    doc = watcher.__doc__
    for code in ("5  approval required", "6  never reported", "7  stale"):
        assert code in doc
    assert "Supersession rule" in doc


def test_help_states_the_supersession_rule(watcher, capsys) -> None:
    with pytest.raises(SystemExit):
        watcher.parse_args(["--help"])
    out = capsys.readouterr().out
    assert "supersession rule" in out
    assert "7 stale" in out


# ---- #1329 regression ----


def test_regression_1329_cancelled_then_superseded_static_checks_pass(
    watcher, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = json.loads((FIXTURES / "regression_1329.json").read_text(encoding="utf-8"))
    verdict = judge(watcher, case)
    assert verdict.state is watcher.VerdictState.PASS
    assert verdict.failing == []

    code, _polls, cancels = run_watch(watcher, tmp_path, monkeypatch, [case], case["required"])
    assert code == watcher.EXIT_GREEN
    assert cancels == []


# ---- C: concurrency and supersession ----


def test_c1_cancelled_run_waits_on_its_in_progress_replacement(watcher) -> None:
    verdict = judge(watcher, load_case("concurrency", "C1"))
    assert verdict.state is watcher.VerdictState.PENDING
    assert verdict.failing == []
    assert verdict.failing_run_ids == {}


def test_c2_replacement_green_passes(watcher, tmp_path, monkeypatch) -> None:
    case = load_case("concurrency", "C2")
    assert judge(watcher, case).state is watcher.VerdictState.PASS
    code, _polls, cancels = run_watch(watcher, tmp_path, monkeypatch, [case], case["required"])
    assert code == watcher.EXIT_GREEN
    assert cancels == []


def test_c3_replacement_fails_and_cancels_only_it(watcher, tmp_path, monkeypatch) -> None:
    case = load_case("concurrency", "C3")
    verdict = judge(watcher, case)
    assert verdict.state is watcher.VerdictState.FAIL
    assert [j.name for j in verdict.failing] == ["Static checks"]
    assert verdict.failing_run_ids == {CI_YML: 101}
    # Run 100 is completed and run 102 is newer than the failing run.
    assert scoped_cancel(watcher, monkeypatch, case, verdict.failing_run_ids) == [101]


def test_c3_watch_exits_one_with_the_scoped_cancel(watcher, tmp_path, monkeypatch) -> None:
    case = load_case("concurrency", "C3")
    settled = json.loads(json.dumps(case))
    for run in settled["workflow_runs"]:
        if run["id"] == 101:
            run.update(status="completed", conclusion="failure")
    code, polls, cancels = run_watch(
        watcher, tmp_path, monkeypatch, [case, settled], case["required"]
    )
    assert polls == 2
    assert code == watcher.EXIT_REQUIRED_FAIL
    assert [c["kwargs"]["scope"] for c in cancels] == [{CI_YML: 101}]


def test_c4_cancelled_with_queued_replacement_is_pending(watcher) -> None:
    assert judge(watcher, load_case("concurrency", "C4")).state is watcher.VerdictState.PENDING


def test_c5_cancelled_with_no_newer_run_fails(watcher, tmp_path, monkeypatch) -> None:
    case = load_case("concurrency", "C5")
    verdict = judge(watcher, case)
    assert verdict.state is watcher.VerdictState.FAIL
    assert verdict.cancellation_derived
    code, _polls, _cancels = run_watch(watcher, tmp_path, monkeypatch, [case], case["required"])
    assert code == watcher.EXIT_REQUIRED_FAIL


def test_c6_cancelled_pending_run_is_ignored(watcher) -> None:
    verdict = judge(watcher, load_case("concurrency", "C6"))
    (refresh,) = by_name(verdict, "refresh")
    assert refresh.check_run_id == 9101  # A, still running, is what is judged
    assert refresh.state is watcher.JudgmentState.PENDING
    assert verdict.failing == []


def test_c7_job_level_cancel_replaced_by_newer_green_job(watcher) -> None:
    verdict = judge(watcher, load_case("concurrency", "C7"))
    assert verdict.state is watcher.VerdictState.PASS
    assert by_name(verdict, "J")[0].check_run_id == 9003


def test_c8_job_level_cancel_without_newer_job_fails(watcher) -> None:
    verdict = judge(watcher, load_case("concurrency", "C8"))
    assert verdict.state is watcher.VerdictState.FAIL
    assert [j.name for j in verdict.failing] == ["J"]


def test_c9_no_concurrency_newest_run_per_check_counts(watcher) -> None:
    verdict = judge(watcher, load_case("concurrency", "C9"))
    assert verdict.state is watcher.VerdictState.PASS
    assert by_name(verdict, "test")[0].check_run_id == 9002


def test_c10_same_job_name_in_two_workflows_is_judged_separately(watcher) -> None:
    verdict = judge(watcher, load_case("concurrency", "C10"))
    tests = by_name(verdict, "test")
    assert sorted(j.workflow for j in tests) == [CI_YML, ".github/workflows/lint.yml"]
    assert verdict.state is watcher.VerdictState.FAIL
    assert [j.workflow for j in verdict.failing] == [CI_YML]


def test_c11_dispatch_and_pr_runs_newest_counts_and_mismatch_logged(watcher) -> None:
    verdict = judge(watcher, load_case("concurrency", "C11"))
    assert verdict.state is watcher.VerdictState.PASS
    assert any("workflow_dispatch" in note and "pull_request" in note for note in verdict.notes)


# ---- R: re-runs ----


def test_r1_rerun_all_green_passes(watcher) -> None:
    assert judge(watcher, load_case("reruns", "R1")).state is watcher.VerdictState.PASS


def test_r2_rerun_failed_jobs_green_passes(watcher) -> None:
    assert judge(watcher, load_case("reruns", "R2")).state is watcher.VerdictState.PASS


def test_r3_rerun_in_progress_is_pending(watcher) -> None:
    verdict = judge(watcher, load_case("reruns", "R3"))
    assert verdict.state is watcher.VerdictState.PENDING
    assert verdict.failing == []


def test_r4_cancelled_attempt_then_green_attempt_passes(watcher) -> None:
    assert judge(watcher, load_case("reruns", "R4")).state is watcher.VerdictState.PASS


# ---- H: head commit changes ----


def test_h1_old_commits_cancelled_checks_are_ignored(watcher) -> None:
    verdict = judge(watcher, load_case("head", "H1"))
    assert verdict.state is watcher.VerdictState.PASS
    assert [j.check_run_id for j in verdict.judgments] == [9002]


def test_h2_head_change_mid_watch_resets_verdict(watcher, tmp_path, monkeypatch) -> None:
    case = load_case("head", "H2")
    code, polls, cancels = run_watch(
        watcher,
        tmp_path,
        monkeypatch,
        case["polls"],
        case["required"],
        reread=[case["reread_head"]],
    )
    assert code == watcher.EXIT_GREEN
    assert polls == 2
    assert cancels == []


# ---- T: terminal results ----


@pytest.mark.parametrize("conclusion", ["failure", "timed_out"])
def test_t1_failure_or_timed_out_fails(watcher, conclusion: str) -> None:
    case = load_case("terminal", "T1")
    case["check_runs"][0]["conclusion"] = conclusion
    verdict = judge(watcher, case)
    assert verdict.state is watcher.VerdictState.FAIL
    assert not verdict.cancellation_derived


def test_t2_startup_failure_fails_as_a_broken_workflow(watcher) -> None:
    verdict = judge(watcher, load_case("terminal", "T2"))
    assert verdict.state is watcher.VerdictState.FAIL
    assert [j.workflow_broken for j in verdict.failing] == [True]


def test_t3_action_required_is_approval_required(watcher) -> None:
    assert (
        judge(watcher, load_case("terminal", "T3")).state is watcher.VerdictState.APPROVAL_REQUIRED
    )


def test_t4_skipped_not_required_is_ignored(watcher) -> None:
    verdict = judge(watcher, load_case("terminal", "T4"))
    assert verdict.state is watcher.VerdictState.PASS
    (docs,) = by_name(verdict, "docs")
    assert not docs.required


def test_t5_skipped_required_is_pending(watcher) -> None:
    # #1639: a skip proves nothing ran on the head; it never reads as green.
    assert judge(watcher, load_case("terminal", "T5")).state is watcher.VerdictState.PENDING


def test_t6_neutral_passes(watcher) -> None:
    assert judge(watcher, load_case("terminal", "T6")).state is watcher.VerdictState.PASS


def test_t7_stale_is_stale_not_pending(watcher) -> None:
    assert judge(watcher, load_case("terminal", "T7")).state is watcher.VerdictState.STALE


def test_t8_always_gate_failure_from_a_superseded_run_is_ignored(watcher) -> None:
    verdict = judge(watcher, load_case("terminal", "T8"))
    assert verdict.state is watcher.VerdictState.PENDING
    assert verdict.failing == []
    assert by_name(verdict, "CI OK")[0].state is watcher.JudgmentState.PENDING


# ---- S: non-Actions sources ----


def test_s1_commit_status_newest_per_context_counts(watcher) -> None:
    verdict = judge(watcher, load_case("sources", "S1"))
    assert verdict.state is watcher.VerdictState.PASS
    (rabbit,) = by_name(verdict, "CodeRabbit")
    assert rabbit.state is watcher.JudgmentState.PASS


def test_s2_merge_group_run_is_not_part_of_the_verdict(watcher) -> None:
    verdict = judge(watcher, load_case("sources", "S2"))
    assert verdict.state is watcher.VerdictState.PASS
    assert [j.check_run_id for j in verdict.judgments] == [9001]


# ---- A: review findings ----


def test_a1_rerun_of_older_run_failing_again_fails(watcher) -> None:
    verdict = judge(watcher, load_case("review", "A1"))
    assert verdict.state is watcher.VerdictState.FAIL
    assert verdict.failing[0].check_run_id == 9003


def test_a2_rerun_of_older_run_green_passes(watcher) -> None:
    assert judge(watcher, load_case("review", "A2")).state is watcher.VerdictState.PASS


def test_a3_newer_skip_does_not_hide_older_failure(watcher) -> None:
    verdict = judge(watcher, load_case("review", "A3"))
    assert verdict.state is watcher.VerdictState.FAIL
    assert verdict.failing[0].check_run_id == 9001


def test_a4_newer_skip_replaces_older_cancellation(watcher) -> None:
    verdict = judge(watcher, load_case("review", "A4"))
    # The skip still replaces the cancellation (no failure), but a skip alone
    # is no green verdict (#1639).
    assert verdict.failing == []
    assert verdict.state is watcher.VerdictState.PENDING


def test_a5_cancelled_run_on_old_head_restarts_on_new_head(watcher, tmp_path, monkeypatch) -> None:
    case = load_case("review", "A5")
    code, polls, cancels = run_watch(
        watcher,
        tmp_path,
        monkeypatch,
        case["polls"],
        case["required"],
        reread=[case["reread_head"]],
    )
    assert code == watcher.EXIT_GREEN
    assert polls == 2
    assert cancels == []


def test_a6_required_check_never_reported_exits_six(watcher, tmp_path, monkeypatch) -> None:
    case = load_case("review", "A6")
    verdict = judge(watcher, case)
    assert verdict.state is watcher.VerdictState.NEVER_REPORTED
    assert verdict.missing == ["docs"]
    code, _polls, _cancels = run_watch(watcher, tmp_path, monkeypatch, [case], case["required"])
    assert code == watcher.EXIT_NEVER_REPORTED


def test_a7_two_files_with_the_same_display_name_are_judged_separately(watcher) -> None:
    verdict = judge(watcher, load_case("review", "A7"))
    assert sorted(j.workflow for j in by_name(verdict, "test")) == [
        ".github/workflows/ci-nightly.yml",
        CI_YML,
    ]
    assert verdict.state is watcher.VerdictState.FAIL


def test_a8_every_page_is_read_and_the_newest_wins(watcher, monkeypatch) -> None:
    case = load_case("review", "A8")
    filler = case["page1_filler"]
    page1 = [case["page1_first"]] + [
        {**filler, "id": filler["id"] + n, "name": f"shard-{n}"} for n in range(99)
    ]
    requested: list[str] = []

    def fake_gh_json(*args):
        path = args[-1]
        requested.append(path)
        if "/check-runs" in path:
            page = 1 if path.endswith("page=1") else 2
            return {"total_count": 101, "check_runs": page1 if page == 1 else case["page2"]}
        return {"total_count": 2, "workflow_runs": case["workflow_runs"]}

    monkeypatch.setattr(watcher, "gh_json", fake_gh_json)
    head = watcher.fetch_head_checks("zackees/clud", case["head_sha"])
    assert head is not None
    assert len(head.check_runs) == 101
    assert any("/check-runs" in p and p.endswith("page=2") for p in requested)
    assert any("filter=all" in p for p in requested)
    verdict = watcher.judge_check_runs(
        head.check_runs, head.workflow_runs, case["head_sha"], set(case["required"])
    )
    assert verdict.state is watcher.VerdictState.PASS
    assert by_name(verdict, "linux")[0].check_run_id == 9500


def test_a9_action_required_exits_five_immediately(watcher, tmp_path, monkeypatch) -> None:
    case = load_case("review", "A9")
    assert judge(watcher, case).state is watcher.VerdictState.APPROVAL_REQUIRED
    code, polls, _cancels = run_watch(watcher, tmp_path, monkeypatch, [case], case["required"])
    assert code == watcher.EXIT_APPROVAL_REQUIRED
    assert polls == 1


def test_a10_stale_exits_seven_with_rerun_needed(watcher, tmp_path, monkeypatch, capsys) -> None:
    case = load_case("review", "A10")
    code, _polls, _cancels = run_watch(watcher, tmp_path, monkeypatch, [case], case["required"])
    assert code == watcher.EXIT_STALE
    assert "re-run needed" in capsys.readouterr().out


def test_a11_required_skipped_is_pending(watcher) -> None:
    # #1639: a skipped required check is no verdict.
    assert judge(watcher, load_case("review", "A11")).state is watcher.VerdictState.PENDING


def test_a12_fail_fast_siblings_are_not_reported(watcher) -> None:
    verdict = judge(watcher, load_case("review", "A12"))
    assert verdict.state is watcher.VerdictState.FAIL
    assert [j.name for j in verdict.failing] == ["L1"]


def test_a13_other_prs_run_on_the_shared_commit_is_ignored(watcher) -> None:
    case = load_case("review", "A13")
    verdict = judge(watcher, case)
    assert verdict.state is watcher.VerdictState.PASS
    assert [j.check_run_id for j in verdict.judgments] == [9001]


def test_a14_cancel_scope_is_the_failing_workflow_at_or_below_the_run(watcher, monkeypatch) -> None:
    case = load_case("review", "A14")
    verdict = judge(watcher, case)
    assert verdict.state is watcher.VerdictState.FAIL
    assert verdict.failing_run_ids == {CI_YML: 200}
    # 201 is newer than the failing run; 300 is another workflow.
    assert scoped_cancel(watcher, monkeypatch, case, verdict.failing_run_ids) == [198, 200]


# ---- #1710: a concurrency-superseded run is not the PR's result ----
#
# zackees/bosn#348: `opened` + `labeled` started two runs of ci.yml in the
# same second; concurrency cancelled the one with the HIGHER id and number.


def test_1710_superseded_run_failures_wait_on_the_live_lower_id_run(watcher) -> None:
    verdict = judge(watcher, load_case("superseded", "P1"))
    assert verdict.state is watcher.VerdictState.PENDING
    assert verdict.failing == []
    assert verdict.failing_run_ids == {}


def test_1710_live_lower_id_run_green_is_green_and_cancels_nothing(
    watcher, tmp_path, monkeypatch
) -> None:
    case = load_case("superseded", "P2")
    assert judge(watcher, case).state is watcher.VerdictState.PASS
    polls = [load_case("superseded", "P1"), case]
    code, _polls, cancels = run_watch(watcher, tmp_path, monkeypatch, polls, case["required"])
    assert code == watcher.EXIT_GREEN
    assert cancels == []


def test_1710_failures_while_the_concurrency_cancel_is_in_flight_are_pending(watcher) -> None:
    verdict = judge(watcher, load_case("superseded", "P3"))
    assert verdict.state is watcher.VerdictState.PENDING
    assert verdict.failing == []


def test_1710_cancel_never_takes_a_same_second_sibling_of_the_failing_run(
    watcher, monkeypatch
) -> None:
    case = load_case("superseded", "P4")
    verdict = judge(watcher, case)
    assert verdict.state is watcher.VerdictState.FAIL
    assert verdict.failing_run_ids == {CI_YML: 36970308306}
    # 36970308260 has a lower id but the same created_at: not provably older.
    assert scoped_cancel(watcher, monkeypatch, case, verdict.failing_run_ids) == [36970308306]


# FastLED/fbuild#1707 (#2059): the superseded run read `completed/failure`
# before GitHub settled its conclusion on `cancelled`. Its aggregator failures
# were judged real and the cancel scope took the older, live sibling.


def test_2059_superseded_run_read_as_failure_waits_on_the_live_sibling(
    watcher, monkeypatch
) -> None:
    case = load_case("superseded", "P5")
    verdict = judge(watcher, case)
    assert verdict.state is watcher.VerdictState.PENDING
    assert verdict.failing_run_ids == {}


def test_2059_failure_with_a_cancelled_job_and_no_sibling_still_fails(watcher) -> None:
    verdict = judge(watcher, load_case("superseded", "P6"))
    assert verdict.state is watcher.VerdictState.FAIL
    assert verdict.failing_run_ids == {CI_YML: 36970308306}


# ---- a tier-skipped required check in a run that finished green ----
#
# zackees/bosn#360 was green and ready but never merged: its `ci-test` tier
# skips the protected `Full CI coverage (exact candidate SHA)` job, and the
# watcher read every skipped protected check as pending, forever. GitHub
# treats that skip as satisfied, because the run that skipped it succeeded.

FULL_CI = "Full CI coverage (exact candidate SHA)"
LIVE_360 = 36982154027


def _b360_with_live_run(**fields) -> dict:
    case = load_case("skipped_tier", "B360")
    for run in case["workflow_runs"]:
        if run["id"] == LIVE_360:
            run.update(fields)
    return case


def test_required_check_skipped_by_a_run_that_succeeded_is_green(watcher) -> None:
    case = load_case("skipped_tier", "B360")
    verdict = judge(watcher, case)
    assert verdict.state is watcher.VerdictState.PASS
    (full,) = by_name(verdict, FULL_CI)
    assert full.required
    assert full.conclusion is watcher.CheckConclusion.SKIPPED
    assert full.wire_text == "skipped"
    assert verdict.failing == []


def test_required_check_skipped_by_a_run_still_in_progress_is_pending(watcher) -> None:
    case = _b360_with_live_run(status="in_progress", conclusion=None)
    assert judge(watcher, case).state is watcher.VerdictState.PENDING


def test_required_check_skipped_by_a_run_that_did_not_succeed_is_pending(watcher) -> None:
    case = _b360_with_live_run(conclusion="failure")
    assert judge(watcher, case).state is watcher.VerdictState.PENDING


# ---- #1449 regression ----


def _rerun_poll(*, attempt: int, status: str, check: dict) -> dict:
    run = {
        "id": 36235999882,
        "name": "CI",
        "path": CI_YML,
        "workflow_id": 1,
        "run_attempt": attempt,
        "run_started_at": "2026-09-26T10:59:22Z",
        "event": "pull_request",
        "head_branch": "feat",
        "head_sha": "48e7b20",
        "status": status,
        "conclusion": None if status != "completed" else "success",
        "check_suite_id": 7,
    }
    return {"head_sha": "48e7b20", "check_runs": [check], "workflow_runs": [run]}


def _ci_ok(check_id: int, conclusion: str, completed_at: str) -> dict:
    return {
        "id": check_id,
        "name": "CI OK",
        "head_sha": "48e7b20",
        "status": "completed",
        "conclusion": conclusion,
        "completed_at": completed_at,
        "details_url": f"https://github.com/zackees/clud/actions/runs/36235999882/job/{check_id}",
        "check_suite": {"id": 7},
    }


def test_1449_stale_failed_check_during_rerun_is_pending_not_cancelled(
    watcher, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    stale = _rerun_poll(
        attempt=2,
        status="in_progress",
        check=_ci_ok(108391482097, "failure", "2026-09-26T10:40:00Z"),
    )
    verdict = watcher.judge_check_runs(
        watcher.parse_checks(stale["check_runs"]),
        watcher.parse_workflow_runs(stale["workflow_runs"]),
        "48e7b20",
        {"CI OK"},
    )
    assert verdict.state is watcher.VerdictState.PENDING
    assert verdict.failing == []
    green = _rerun_poll(
        attempt=2,
        status="completed",
        check=_ci_ok(108391700000, "success", "2026-09-26T11:20:00Z"),
    )
    code, polls, cancels = run_watch(watcher, tmp_path, monkeypatch, [stale, green], {"CI OK"})
    assert cancels == []
    assert polls == 2
    assert code == watcher.EXIT_GREEN


def test_1449_failure_in_the_current_attempt_still_fails(watcher) -> None:
    poll = _rerun_poll(
        attempt=2,
        status="completed",
        check=_ci_ok(108391700000, "failure", "2026-09-26T11:20:00Z"),
    )
    verdict = watcher.judge_check_runs(
        watcher.parse_checks(poll["check_runs"]),
        watcher.parse_workflow_runs(poll["workflow_runs"]),
        "48e7b20",
        {"CI OK"},
    )
    assert verdict.state is watcher.VerdictState.FAIL


def test_1449_no_cancel_when_the_run_was_rerun_after_the_verdict(
    watcher, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    failed = _rerun_poll(
        attempt=1,
        status="completed",
        check=_ci_ok(108391482097, "failure", "2026-09-26T10:40:00Z"),
    )
    failed["workflow_runs"][0]["conclusion"] = "failure"
    verdict = watcher.judge_check_runs(
        watcher.parse_checks(failed["check_runs"]),
        watcher.parse_workflow_runs(failed["workflow_runs"]),
        "48e7b20",
        {"CI OK"},
    )
    assert verdict.state is watcher.VerdictState.FAIL
    rerun = {**failed["workflow_runs"][0], "run_attempt": 2, "status": "queued"}
    monkeypatch.setattr(watcher, "gh_json", lambda *args: rerun)
    cancels: list = []
    monkeypatch.setattr(watcher, "cancel_pr_runs", lambda *a, **k: cancels.append(a) or 1)
    log = watcher.WatchLog.create(1447, "zackees/clud", root=tmp_path)
    snapshot = watcher.PRSnapshot(1447, watcher.PRState.OPEN, "MERGEABLE", "48e7b20", "main")
    opts = watcher.CancelOptions({"fail"}, watcher.CancelMode.RUNS, 30, False, False, True, False)
    acted = watcher._act_on_verdict(
        verdict, 1447, "zackees/clud", "zackees/clud", snapshot, opts, log
    )
    assert acted is False
    assert cancels == []


@pytest.mark.parametrize(
    ("status", "attempt", "job_status", "keep"),
    [
        ("completed", 1, "queued", True),
        ("completed", 1, "in_progress", True),
        ("completed", 2, "completed", True),
        ("queued", 1, "completed", True),
        ("completed", 1, "completed", False),
    ],
)
def test_2512_fresh_run_and_latest_jobs_before_cancel(
    watcher, monkeypatch, status, attempt, job_status, keep
):
    failed = _rerun_poll(
        attempt=1,
        status="completed",
        check=_ci_ok(108391482097, "failure", "2026-09-26T10:40:00Z"),
    )
    verdict = watcher.judge_check_runs(
        watcher.parse_checks(failed["check_runs"]),
        watcher.parse_workflow_runs(failed["workflow_runs"]),
        "48e7b20",
        {"CI OK"},
    )
    assert verdict.state is watcher.VerdictState.FAIL
    run_id = failed["workflow_runs"][0]["id"]
    reads = []

    def jobs(path, key):
        reads.append((path, key))
        return [{"status": job_status}]

    monkeypatch.setattr(watcher, "paginate", jobs)
    monkeypatch.setattr(watcher, "gh_json", lambda *a: {"status": status, "run_attempt": attempt})
    assert watcher._rerun_since_verdict(verdict, "talos-hq/clud") == (run_id if keep else None)
    if status == "completed" and attempt == 1:
        assert reads == [(f"repos/talos-hq/clud/actions/runs/{run_id}/attempts/1/jobs", "jobs")]


@pytest.mark.parametrize("job_status", ["queued", "in_progress"])
def test_2512_active_jobs_wait_for_next_poll(watcher, tmp_path, monkeypatch, job_status):
    failed = _rerun_poll(
        attempt=1,
        status="completed",
        check=_ci_ok(108391482097, "failure", "2026-09-26T10:40:00Z"),
    )
    green = _rerun_poll(
        attempt=2,
        status="completed",
        check=_ci_ok(108391700000, "success", "2026-09-26T11:20:00Z"),
    )
    code, polls, cancels = run_watch(
        watcher,
        tmp_path,
        monkeypatch,
        [failed, green],
        {"CI OK"},
        jobs=[{"status": job_status}],
    )
    assert code == watcher.EXIT_GREEN
    assert polls == 2
    assert cancels == []


def test_2512_rerun_during_diagnosis_is_rechecked(watcher, tmp_path, monkeypatch):
    failed = _rerun_poll(
        attempt=1,
        status="completed",
        check=_ci_ok(108391482097, "failure", "2026-09-26T10:40:00Z"),
    )
    verdict = watcher.judge_check_runs(
        watcher.parse_checks(failed["check_runs"]),
        watcher.parse_workflow_runs(failed["workflow_runs"]),
        "48e7b20",
        {"CI OK"},
    )
    run = {"run_attempt": 1, "status": "completed"}
    monkeypatch.setattr(watcher, "gh_json", lambda *a: dict(run))
    monkeypatch.setattr(watcher, "paginate", lambda *a: [{"status": "completed"}])
    diagnosed = []

    def diagnose(check, repo):
        diagnosed.append(check)
        run.update(run_attempt=2, status="queued")
        return watcher.FailureReport(check, None, "", None)

    monkeypatch.setattr(watcher, "_build_failure_report", diagnose)
    cancels = []
    monkeypatch.setattr(watcher, "cancel_pr_runs", lambda *a, **k: cancels.append(a))
    snapshot = watcher.PRSnapshot(2512, watcher.PRState.OPEN, "MERGEABLE", "48e7b20", "main")
    opts = watcher.CancelOptions({"fail"}, watcher.CancelMode.RUNS, 30, False, False, True, False)
    assert (
        watcher._act_on_verdict(verdict, 2512, "talos-hq/clud", "talos-hq/clud", snapshot, opts)
        is False
    )
    assert diagnosed
    assert cancels == []


@pytest.mark.parametrize("stale_source", ["run", "jobs"])
def test_2512_broker_stale_reads_cannot_authorize_cancel(watcher, monkeypatch, stale_source):
    failed = _rerun_poll(
        attempt=1,
        status="completed",
        check=_ci_ok(108391482097, "failure", "2026-09-26T10:40:00Z"),
    )
    verdict = watcher.judge_check_runs(
        watcher.parse_checks(failed["check_runs"]),
        watcher.parse_workflow_runs(failed["workflow_runs"]),
        "48e7b20",
        {"CI OK"},
    )

    def run(*args):
        watcher.STALE_READS += int(stale_source == "run")
        return {"status": "completed", "run_attempt": 1}

    def jobs(*args):
        watcher.STALE_READS += int(stale_source == "jobs")
        return [{"status": "completed"}]

    monkeypatch.setattr(watcher, "gh_json", run)
    monkeypatch.setattr(watcher, "paginate", jobs)
    assert watcher._rerun_since_verdict(verdict, "talos-hq/clud") == 36235999882


def test_usage_error_exits_64_not_the_review_verdict_code(watcher, capsys) -> None:
    """#1331: argparse's exit 2 is also "new review activity"; a bad flag must not read as one."""
    assert watcher.EXIT_USAGE == 64
    assert watcher.EXIT_USAGE != watcher.EXIT_REVIEW_ACTIVITY
    with pytest.raises(SystemExit) as raised:
        watcher.parse_args(["--pr", "527"])
    assert raised.value.code == 64
    assert "unrecognized arguments" in capsys.readouterr().err
    # An omitted PR is the current branch's (refs #1741); a second one is not.
    with pytest.raises(SystemExit) as raised:
        watcher.parse_args(["527", "528"])
    assert raised.value.code == 64


# ---- #1332: wait for CodeRabbit to finish the head commit ----
#
# Driven by recorded `commits/{sha}/statuses` shapes in
# tests/fixtures/pr_merge_watch/coderabbit.json. A fake clock stands in for
# time.monotonic/time.sleep, so no test actually sleeps.

CODERABBIT_STATUSES = json.loads((FIXTURES / "coderabbit.json").read_text(encoding="utf-8"))


def coderabbit_watch(
    watcher,
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    statuses,
    *,
    observations=None,
    probe=None,
    coderabbit_wait: int | None = 600,
    timeout: int = 3600,
    required: frozenset[str] | None = frozenset({"linux"}),
    extra_rows=(),
    suppressed: bool = False,
    age: float = 0.0,
) -> dict:
    """Run `watch()` with green CI; `statuses(poll)` names the fixture each
    statuses read returns (None = the read failed). `coderabbit_wait` defaults
    to an explicit 600 s opt-in; pass None to run with the CLI default.
    `age` is how old the pending status already was when the watch began."""
    clock = {"now": 1000.0}
    monkeypatch.setattr(watcher.time, "monotonic", lambda: clock["now"])
    created = datetime.fromisoformat("2026-09-28T18:02:11+00:00").timestamp()
    monkeypatch.setattr(watcher, "_wall_now", lambda: created + clock["now"] - 1000.0 + age)

    def sleep(seconds: float) -> None:
        clock["now"] += seconds

    monkeypatch.setattr(watcher.time, "sleep", sleep)
    monkeypatch.setattr(
        watcher.PRSnapshot,
        "fetch",
        lambda *args: watcher.PRSnapshot(527, watcher.PRState.OPEN, "MERGEABLE", "abc123", "main"),
    )
    monkeypatch.setattr(
        watcher,
        "fetch_required_check_names",
        lambda *args: set(required) if required is not None else None,
    )
    monkeypatch.setattr(watcher, "emit_progress_report", lambda *args: None)
    state = {"polls": 0, "status_reads": []}
    probe_state = watcher.CodeRabbitProbeState.DETECTED if probe is None else probe

    def gates(*_args, **_kwargs):
        state["polls"] += 1
        observation = observations(state["polls"]) if observations else None
        return gate_snapshot(
            watcher,
            [watcher.CheckRow("linux", "pass", watcher.CheckRowState.SUCCESS), *extra_rows],
            probe=watcher.CodeRabbitProbe(probe_state, 1),
            coderabbit=observation,
        )

    monkeypatch.setattr(watcher, "fetch_gate_snapshot", gates)

    def gh_json(*args):
        assert args[0] == "api"
        assert args[1].startswith("repos/zackees/clud/commits/abc123/statuses")
        state["status_reads"].append(clock["now"] - 1000.0)
        name = statuses(state["polls"])
        return None if name is None else CODERABBIT_STATUSES[name]

    monkeypatch.setattr(watcher, "gh_json", gh_json)
    config_reads: list = []

    def suppression(repo, ref):
        config_reads.append((repo, ref))
        return suppressed

    monkeypatch.setattr(watcher, "fetch_coderabbit_suppressed", suppression)
    state["config_reads"] = config_reads
    cancels: list = []
    monkeypatch.setattr(
        watcher, "cancel_pr_runs", lambda *args, **kwargs: cancels.append(args) or 1
    )
    log = watcher.WatchLog.create(527, "zackees/clud", root=tmp_path)
    opts = watcher.CancelOptions(
        {"fail", "review", "closed"}, watcher.CancelMode.RUNS, 30, False, False, True, False
    )
    wait = {} if coderabbit_wait is None else {"coderabbit_wait": coderabbit_wait}
    with pytest.raises(SystemExit) as exc:
        watcher.watch(
            watcher.WatchConfig(527, "zackees/clud", 20, timeout, None, opts, log, **wait)
        )
    state["code"] = exc.value.code
    state["elapsed"] = clock["now"] - 1000.0
    state["cancels"] = cancels
    state["events"] = [
        json.loads(line) for line in log.path.read_text(encoding="utf-8").splitlines()
    ]
    return state


def _green_event(state: dict) -> dict:
    return [e for e in state["events"] if e["event"] == "green"][-1]


@pytest.mark.parametrize(
    ("fixture", "expected"),
    [
        ("pending", "pending"),
        ("completed", "completed"),
        ("rate_limited", "rate_limited"),
        ("skipped", "skipped"),
    ],
)
def test_coderabbit_status_outcome_reads_the_newest_status(
    watcher, fixture: str, expected: str
) -> None:
    status = watcher.newest_coderabbit_status(
        watcher.parse_commit_statuses(CODERABBIT_STATUSES[fixture])
    )
    assert status is not None
    note = watcher.coderabbit_status_outcome(status)
    assert note.outcome is watcher.CodeRabbitOutcome(expected)
    assert note.text == expected


def test_no_coderabbit_status_on_the_head_is_absent(watcher) -> None:
    assert (
        watcher.newest_coderabbit_status(
            watcher.parse_commit_statuses(CODERABBIT_STATUSES["absent"])
        )
        is None
    )


def test_coderabbit_wait_is_on_by_default(watcher) -> None:
    # An active CodeRabbit is waited for; `0` opts out for a local bosn gate.
    assert watcher.parse_args(["527"]).coderabbit_wait == 900
    assert watcher.parse_args(["527", "--coderabbit-wait", "0"]).coderabbit_wait == 0
    assert watcher.parse_args(["527", "--coderabbit-wait", "90"]).coderabbit_wait == 90


def test_green_waits_while_coderabbit_is_pending_then_goes_green(
    watcher, tmp_path, monkeypatch, capsys
) -> None:
    state = coderabbit_watch(
        watcher, tmp_path, monkeypatch, lambda poll: "pending" if poll < 3 else "completed"
    )
    assert state["code"] == watcher.EXIT_GREEN
    assert state["polls"] == 4  # one confirming poll re-reads the new threads
    assert state["elapsed"] == pytest.approx(60)
    assert _green_event(state)["coderabbit"] == "completed"
    waits = [e for e in state["events"] if e["event"] == "coderabbit_wait"]
    assert [w["state"] for w in waits] == ["pending"]  # logged once, not every poll
    assert "coderabbit=completed" in capsys.readouterr().out
    assert state["cancels"] == []


def test_new_coderabbit_thread_during_the_wait_exits_two(watcher, tmp_path, monkeypatch) -> None:
    thread = watcher.CodeRabbitObservation(
        watcher.CodeRabbitState.ACTIONABLE,
        actionable=True,
        unresolved_threads=1,
        ids=frozenset({4242}),
    )
    state = coderabbit_watch(
        watcher,
        tmp_path,
        monkeypatch,
        lambda poll: "pending",
        observations=lambda poll: (
            thread if poll >= 2 else watcher.CodeRabbitObservation(watcher.CodeRabbitState.QUIET)
        ),
    )
    assert state["code"] == watcher.EXIT_REVIEW_ACTIVITY
    assert state["polls"] == 2
    assert not [e for e in state["events"] if e["event"] == "green"]


def test_thread_posted_as_the_review_completes_exits_two_not_green(
    watcher, tmp_path, monkeypatch
) -> None:
    thread = watcher.CodeRabbitObservation(
        watcher.CodeRabbitState.ACTIONABLE,
        actionable=True,
        unresolved_threads=1,
        ids=frozenset({77}),
    )
    state = coderabbit_watch(
        watcher,
        tmp_path,
        monkeypatch,
        lambda poll: "pending" if poll < 3 else "completed",
        observations=lambda poll: (
            thread if poll >= 4 else watcher.CodeRabbitObservation(watcher.CodeRabbitState.QUIET)
        ),
    )
    assert state["code"] == watcher.EXIT_REVIEW_ACTIVITY
    assert not [e for e in state["events"] if e["event"] == "green"]


@pytest.mark.parametrize("fixture", ["rate_limited", "skipped"])
def test_rate_limited_or_skipped_review_is_finished_and_green_with_a_note(
    watcher, tmp_path, monkeypatch, capsys, fixture: str
) -> None:
    state = coderabbit_watch(watcher, tmp_path, monkeypatch, lambda poll: fixture)
    assert state["code"] == watcher.EXIT_GREEN
    assert state["polls"] == 1
    assert _green_event(state)["coderabbit"] == fixture
    assert f"coderabbit={fixture}" in capsys.readouterr().out
    assert state["cancels"] == []


def test_no_coderabbit_status_gets_a_short_grace_then_is_absent(
    watcher, tmp_path, monkeypatch, capsys
) -> None:
    # CodeRabbit is active but has not started on the head: wait the grace.
    state = coderabbit_watch(watcher, tmp_path, monkeypatch, lambda poll: "absent")
    assert state["code"] == watcher.EXIT_GREEN
    assert state["elapsed"] == pytest.approx(watcher.CODERABBIT_ABSENT_GRACE_SEC)
    assert _green_event(state)["coderabbit"] == "absent"
    assert "coderabbit=absent" in capsys.readouterr().out


def test_an_unreadable_status_is_not_mistaken_for_absent(watcher, tmp_path, monkeypatch) -> None:
    state = coderabbit_watch(
        watcher, tmp_path, monkeypatch, lambda poll: None if poll < 10 else "completed"
    )
    assert state["code"] == watcher.EXIT_GREEN
    assert _green_event(state)["coderabbit"] == "completed"
    assert state["polls"] == 11  # plus the confirming poll


def test_coderabbit_wait_cap_goes_green_with_timeout_and_never_cancels(
    watcher, tmp_path, monkeypatch, capsys
) -> None:
    state = coderabbit_watch(
        watcher, tmp_path, monkeypatch, lambda poll: "pending", coderabbit_wait=100
    )
    assert state["code"] == watcher.EXIT_GREEN
    assert _green_event(state)["coderabbit"] == "timeout"
    assert state["status_reads"][-1] == pytest.approx(100)
    assert "coderabbit=timeout" in capsys.readouterr().out
    assert state["cancels"] == []
    assert not [e for e in state["events"] if e["event"] == "timeout"]


def test_watch_timeout_during_the_coderabbit_wait_exits_four_not_green(
    watcher, tmp_path, monkeypatch
) -> None:
    # A short (chaperone) watch never merges around a review still running.
    state = coderabbit_watch(watcher, tmp_path, monkeypatch, lambda poll: "pending", timeout=90)
    assert state["code"] == watcher.EXIT_TIMEOUT
    assert not [e for e in state["events"] if e["event"] == "green"]
    assert state["cancels"] == []


def test_an_unreadable_status_ends_within_one_watch_not_a_rewatch_loop(
    watcher, tmp_path, monkeypatch
) -> None:
    # No status age to share: the wait is bounded by this watch's --timeout.
    state = coderabbit_watch(
        watcher, tmp_path, monkeypatch, lambda poll: None, coderabbit_wait=900, timeout=540
    )
    assert state["code"] == watcher.EXIT_GREEN
    assert _green_event(state)["coderabbit"] == "timeout"


def test_a_rewatch_counts_the_review_age_toward_the_cap(watcher, tmp_path, monkeypatch) -> None:
    # The pending status is already 590 s old: a fresh watch waits ~10 s more.
    state = coderabbit_watch(watcher, tmp_path, monkeypatch, lambda poll: "pending", age=590.0)
    assert state["code"] == watcher.EXIT_GREEN
    assert _green_event(state)["coderabbit"] == "timeout"
    assert state["elapsed"] <= 20


def test_coderabbit_not_detected_reads_no_status_and_goes_green_at_once(
    watcher, tmp_path, monkeypatch
) -> None:
    state = coderabbit_watch(
        watcher,
        tmp_path,
        monkeypatch,
        lambda poll: "pending",
        probe=watcher.CodeRabbitProbeState.NOT_DETECTED,
    )
    assert state["code"] == watcher.EXIT_GREEN
    assert state["polls"] == 1
    assert state["status_reads"] == []
    assert state["config_reads"] == []
    assert _green_event(state)["coderabbit"] == "absent"


# ---- CodeRabbit never stalls green (bosn -> act has no CodeRabbit) ----


def test_suppressed_repo_is_green_with_no_wait_and_no_status_read(
    watcher, tmp_path, monkeypatch, capsys
) -> None:
    # Even with an explicit opt-in and a pending status, a repo whose
    # .coderabbit.yaml disables auto review is never waited on.
    state = coderabbit_watch(
        watcher, tmp_path, monkeypatch, lambda poll: "pending", suppressed=True
    )
    assert state["code"] == watcher.EXIT_GREEN
    assert state["polls"] == 1
    assert state["elapsed"] == pytest.approx(0)
    assert state["status_reads"] == []
    assert state["config_reads"] == [("zackees/clud", "main")]
    assert _green_event(state)["coderabbit"] == "suppressed"
    assert "coderabbit=suppressed" in capsys.readouterr().out


def test_default_waits_for_a_pending_coderabbit_review(watcher, tmp_path, monkeypatch) -> None:
    # No --coderabbit-wait: green waits for the review, never merging around it.
    state = coderabbit_watch(
        watcher,
        tmp_path,
        monkeypatch,
        lambda poll: "pending" if poll < 5 else "completed",
        coderabbit_wait=None,
    )
    assert state["code"] == watcher.EXIT_GREEN
    assert state["polls"] == 6
    assert _green_event(state)["coderabbit"] == "completed"


def test_coderabbit_wait_zero_never_waits_on_a_pending_review(
    watcher, tmp_path, monkeypatch, capsys
) -> None:
    # `--coderabbit-wait 0`: a head validated by a local bosn -> act gate.
    state = coderabbit_watch(
        watcher, tmp_path, monkeypatch, lambda poll: "pending", coderabbit_wait=0
    )
    assert state["code"] == watcher.EXIT_GREEN
    assert state["polls"] == 1
    assert state["elapsed"] == pytest.approx(0)
    assert _green_event(state)["coderabbit"] == "pending"
    assert not [e for e in state["events"] if e["event"] == "coderabbit_wait"]
    assert "coderabbit=pending" in capsys.readouterr().out


def test_wait_zero_with_no_status_is_absent_at_once(watcher, tmp_path, monkeypatch) -> None:
    state = coderabbit_watch(
        watcher, tmp_path, monkeypatch, lambda poll: "absent", coderabbit_wait=0
    )
    assert state["code"] == watcher.EXIT_GREEN
    assert state["polls"] == 1
    assert _green_event(state)["coderabbit"] == "absent"


def test_explicit_opt_in_still_waits_for_a_pending_review(watcher, tmp_path, monkeypatch) -> None:
    state = coderabbit_watch(
        watcher,
        tmp_path,
        monkeypatch,
        lambda poll: "pending" if poll < 4 else "completed",
        coderabbit_wait=300,
    )
    assert state["code"] == watcher.EXIT_GREEN
    assert state["polls"] == 5
    assert state["elapsed"] == pytest.approx(80)
    assert _green_event(state)["coderabbit"] == "completed"
    assert [e["state"] for e in state["events"] if e["event"] == "coderabbit_wait"] == ["pending"]


@pytest.mark.parametrize(
    ("text", "disabled"),
    [
        ("reviews:\n  auto_review:\n    enabled: false\n", True),
        (
            "# fleet policy\nreviews:\n  profile: chill\n  auto_review:\n"
            "    drafts: false\n    enabled: False  # no CodeRabbit\n",
            True,
        ),
        ("reviews:\n  auto_review: { enabled: false }\n", True),
        ("reviews:\n  auto_review:\n    enabled: true\n", False),
        ("reviews:\n  auto_review:\n    drafts: false\n", False),
        ("language: en-US\nchat:\n  auto_reply: true\n", False),
        ("auto_review:\n  enabled: false\n", False),  # not under `reviews`
        ("", False),
    ],
)
def test_coderabbit_config_disables_auto_review(watcher, text: str, disabled: bool) -> None:
    assert watcher.coderabbit_config_disables_auto_review(text) is disabled


def test_fetch_coderabbit_suppressed_reads_the_config_on_the_base_ref(watcher, monkeypatch) -> None:
    body = base64.b64encode(b"reviews:\n  auto_review:\n    enabled: false\n").decode()
    calls: list = []

    def gh_json(*args):
        calls.append(args)
        if args[1] == "repos/o/r/contents/.coderabbit.yaml?ref=main":
            return {"content": body, "encoding": "base64"}
        return None

    monkeypatch.setattr(watcher, "gh_json", gh_json)
    assert watcher.fetch_coderabbit_suppressed("o/r", "main") is True
    assert len(calls) == 1


def test_no_coderabbit_config_is_not_suppressed(watcher, monkeypatch) -> None:
    monkeypatch.setattr(watcher, "gh_json", lambda *args: None)
    assert watcher.fetch_coderabbit_suppressed("o/r", "main") is False


def test_a_pending_coderabbit_status_is_the_review_gate_not_a_ci_check(
    watcher, tmp_path, monkeypatch
) -> None:
    """Without branch protection every check is required; CodeRabbit's own
    status is judged by the gate instead, so a stuck review ends green with
    `coderabbit=timeout` rather than holding CI pending until exit 4."""
    state = coderabbit_watch(
        watcher,
        tmp_path,
        monkeypatch,
        lambda poll: "pending",
        probe=watcher.CodeRabbitProbeState.NOT_DETECTED,
        required=None,
        extra_rows=(watcher.CheckRow("CodeRabbit", "pending", watcher.CheckRowState.PENDING),),
        coderabbit_wait=60,
    )
    assert state["code"] == watcher.EXIT_GREEN
    assert _green_event(state)["coderabbit"] == "timeout"
    assert state["cancels"] == []
