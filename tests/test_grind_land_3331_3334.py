"""Landing goal PRs and the feature PR safely (#3331, #3332, #3334).

- #3331: a repository whose `./push` opens drafts left a stack root's goal PR
  a draft; its chaperone's merge failed with "Pull Request is still a draft",
  the chain reported stuck and every stacked dependent became parent_failed.
- #3332: `feature_merge: auto` readied and enqueued the feature PR although no
  goal had landed on the feature branch, which also made GitHub refuse every
  goal-PR merge into it (405 "protected head branch of a queued pull request").
- #3334: a stacked goal's fixer was told to `rebase --onto` a full SHA a model
  had reconstructed from a short one; it did not exist.

These execute the production `grind-run.js` in the controlled host
`tests/fixtures/grind_workflow_probe.mjs` with scripted replies.
"""

from __future__ import annotations

from pathlib import Path
from typing import Any

from tests.test_grind_worker_stacking_2873 import (
    FIXED,
    GREEN,
    MERGED,
    _calls,
    _chain_graph,
    _goal,
    _head,
    _ok,
    _prompts,
    _pushed,
    _slow,
    _verdict,
    probe,
)

DRAFT_STUCK = _verdict(
    "stuck", failure_log="GraphQL: Pull Request is still a draft (mergePullRequest)"
)


# ---- #3331: a draft goal PR is readied, never reported stuck ---------------------


def test_the_enqueue_step_readies_a_draft_goal_pr(tmp_path: Path) -> None:
    out = _ok(probe(tmp_path, {"work:A": [_pushed("A")], "chaperone:A": [MERGED]}, goals=("A",)))
    watch = _prompts(out, "chaperone:A")[0]
    assert "github/pr_merge.py" in watch
    assert "--ready" in watch
    assert "draft" in watch


def test_still_a_draft_is_fixable_not_stuck(tmp_path: Path) -> None:
    out = _ok(
        probe(
            tmp_path,
            {"work:A": [_pushed("A")], "chaperone:A": [DRAFT_STUCK, MERGED]},
            goals=("A",),
        )
    )
    a = _goal(out, "A")
    assert a["merged"] is True, a
    watches = _prompts(out, "chaperone:A")
    assert len(watches) == 2
    assert "still a draft" in watches[1]
    assert "--ready" in watches[1]
    # Readying a draft is not a fix round.
    assert not _calls(out, "chaperone-fix:A")


def test_a_draft_that_never_readies_is_still_bounded(tmp_path: Path) -> None:
    out = _ok(
        probe(
            tmp_path,
            {"work:A": [_pushed("A")], "chaperone:A": [DRAFT_STUCK] * 6},
            goals=("A",),
        )
    )
    a = _goal(out, "A")
    assert a["merged"] is False
    assert a["status"] == "stuck"
    assert len(_prompts(out, "chaperone:A")) <= 3


def test_a_draft_stack_root_lands_and_its_dependent_is_rebased_not_failed(
    tmp_path: Path,
) -> None:
    out = _ok(
        probe(
            tmp_path,
            {
                "work:A": [_pushed("A")],
                "work:B": [_pushed("B", base=_head("A"))],
                "chaperone:A": [_slow(DRAFT_STUCK, 200), _slow(MERGED, 200)],
                "chaperone:B": [GREEN, MERGED],
                "chaperone-fix:B": [FIXED],
            },
            goals=("A", "B"),
            graph=_chain_graph()[:2],
        )
    )
    fix = _prompts(out, "chaperone-fix:B")[0]
    assert "parent_merged_needs_rebase" in fix
    assert "parent_failed" not in fix
    assert _goal(out, "A")["merged"] is True
    assert _goal(out, "B")["merged"] is True


def _feature(tmp_path: Path, children: list[str]) -> dict[str, Any]:
    return {
        "feature": {"branch": "grind/meta-1-x", "worktree": str(tmp_path), "pr": "77"},
        "plan": {
            "schema": "grind-plan/v1",
            "run_id": "x",
            "meta": "1",
            "repo": "o/r",
            "stages": [{"stage": "feature", "group": "x", "children": children}],
        },
        "feature_merge": "auto",
    }


def test_a_feature_goal_pr_is_readied_before_it_merges_into_the_feature_branch(
    tmp_path: Path,
) -> None:
    out = _ok(probe(tmp_path, {}, goals=("g1",), **_feature(tmp_path, ["g1"])))
    watch = _prompts(out, "chaperone:g1")[0]
    ready = watch.index("gh pr ready")
    merge = watch.index("gh pr merge <n> --merge")
    assert ready < merge


# ---- #3332: the feature PR is enqueued only once its goals landed --------------


def test_auto_never_lands_the_feature_pr_while_a_goal_has_not_landed(tmp_path: Path) -> None:
    out = _ok(
        probe(
            tmp_path,
            {
                "work:g1": [_pushed("g1")],
                "work:g2": [_pushed("h2")],
                "chaperone:g1": [MERGED],
                "chaperone:g2": [_verdict("stuck", failure_log="closed")],
            },
            goals=("g1", "g2"),
            **_feature(tmp_path, ["g1", "g2"]),
        )
    )
    assert not _calls(out, "land:feature")
    feature = out["result"]["feature"]
    assert feature["merged"] is False
    assert "g2" in feature["note"]
    assert "draft" in feature["note"]


def test_auto_never_lands_an_empty_feature_pr(tmp_path: Path) -> None:
    covered = {"status": "covered", "covered_by": "#5", "summary": "covered"}
    out = _ok(
        probe(
            tmp_path,
            {"work:g1": [covered]},
            goals=("g1",),
            **_feature(tmp_path, ["g1"]),
        )
    )
    assert not _calls(out, "land:feature")
    note = out["result"]["feature"]["note"]
    assert "no goal landed" in note


def test_auto_lands_the_feature_pr_once_every_goal_landed_after_checking_its_diff(
    tmp_path: Path,
) -> None:
    out = _ok(
        probe(
            tmp_path,
            {
                "work:g1": [_pushed("g1")],
                "work:g2": [_pushed("h2")],
                "chaperone:g1": [MERGED],
                "chaperone:g2": [MERGED],
            },
            goals=("g1", "g2"),
            **_feature(tmp_path, ["g1", "g2"]),
        )
    )
    land = _prompts(out, "land:feature")
    assert len(land) == 1
    prompt = land[0]
    diff = prompt.index("gh pr diff 77 --repo o/r --name-only")
    assert diff < prompt.index("gh pr ready 77 --repo o/r")
    assert "never ready or merge an empty feature PR" in prompt


# ---- #3334: the stack cut point comes from structured results, verbatim --------


HALLUCINATED = _head("A")[:9] + "1" * 31


def test_the_rebase_cut_is_the_parents_recorded_head_not_the_workers_retyped_sha(
    tmp_path: Path,
) -> None:
    out = _ok(
        probe(
            tmp_path,
            {
                "work:A": [_pushed("A")],
                "work:B": [_pushed("B", base=HALLUCINATED)],
                "chaperone:A": [_slow(MERGED, 300)],
                "chaperone:B": [GREEN, MERGED],
                "chaperone-fix:B": [FIXED],
            },
            goals=("A", "B"),
            graph=_chain_graph()[:2],
        )
    )
    fix = _prompts(out, "chaperone-fix:B")[0]
    assert f"rebase --onto origin/main {_head('A')}" in fix
    assert HALLUCINATED not in fix
    # The fixer proves the commit exists before rebasing and fails closed.
    assert f"cat-file -e {_head('A')}^{{commit}}" in fix
    assert "pushed=false" in fix
    journal = "\n".join(out["logs"])
    assert HALLUCINATED in journal
    assert "ignored" in journal


def test_a_short_or_malformed_parent_head_is_never_passed_on(tmp_path: Path) -> None:
    short = dict(_pushed("A"), head_sha=_head("A")[:9])
    out = _ok(
        probe(
            tmp_path,
            {
                "work:A": [short],
                "work:B": [_pushed("B", base=_head("A")[:9])],
                "chaperone:A": [_slow(MERGED, 300)],
                "chaperone:B": [GREEN, MERGED],
                "chaperone-fix:B": [FIXED],
            },
            goals=("A", "B"),
            graph=_chain_graph()[:2],
        )
    )
    worker = _prompts(out, "work:B")[0]
    assert "git rev-parse HEAD" in worker
    fix = _prompts(out, "chaperone-fix:B")[0]
    assert f"rebase --onto origin/main {_head('A')[:9]}" not in fix
    assert "headRefOid" in fix
    assert "git -C" in fix
    assert "rev-parse" in fix
