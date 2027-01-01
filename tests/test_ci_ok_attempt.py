"""Unit tests for `ci/ci_ok_attempt.py`."""

from __future__ import annotations

import io
import json
from collections.abc import Callable
from email.message import Message
from pathlib import Path
from typing import TypeVar
from urllib.error import HTTPError

import pytest

from ci import ci_ok_attempt as attempt
from ci.ci_types import JsonObject, parse_object
from ci.queue_proof import parse_reuse_proof, verify_queue_proof
from tests.json_types import JsonValue

WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/ci.yml"


T = TypeVar("T")


class _Replies:
    """Feeds canned GitHub JSON through the caller's parser."""

    def __init__(self, reply: Callable[[str], JsonValue]) -> None:
        self._reply = reply

    def __call__(self, path: str, parse: Callable[[JsonObject], T], /) -> T:
        return parse(parse_object(self._reply(path)))


def test_ci_ok_wires_attempt_verifier_without_github_script() -> None:
    """`ci-ok` runs `ci.ci_ok_attempt` on ubuntu-24.04; `static` runs on forge-quick."""
    import yaml

    doc = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
    assert "vars.FORGE_QUICK_LABELS" in str(doc["jobs"]["static"]["runs-on"])
    ci_ok = doc["jobs"]["ci-ok"]
    # Full-repo checkout + uvx ci-lint precheck exceeds forge-quick's 256 MiB cgroup (#3549).
    assert ci_ok["runs-on"] == "ubuntu-24.04"
    steps = ci_ok["steps"]
    assert all("actions/github-script" not in str(s.get("uses", "")) for s in steps)
    guard = next(s for s in steps if s.get("name") == "Reject failed jobs in this run attempt")
    assert guard["if"] == "always()"
    assert guard["env"]["ALLOW_SUPERSEDED"] == "${{ !inputs.candidate_sha }}"
    assert "python -P -m ci.ci_ok_attempt" in str(guard["run"])


def _config(
    *,
    repo: str = "talos-hq/clud",
    run_id: int = 1000,
    attempt_num: int = 1,
    head_sha: str = "a" * 40,
    token: str = "tok",
    allow_superseded: bool = True,
) -> attempt.AttemptConfig:
    return attempt.AttemptConfig(
        repo=repo,
        run_id=run_id,
        attempt=attempt_num,
        head_sha=head_sha,
        token=token,
        allow_superseded=allow_superseded,
    )


def test_all_green_jobs_pass() -> None:
    cfg = _config()

    def fetch(path: str) -> JsonValue:
        assert path == "actions/runs/1000/attempts/1/jobs?per_page=100&page=1"
        return {
            "jobs": [
                {"name": "Lint", "conclusion": "success", "html_url": "https://example/1"},
                {"name": "Build", "conclusion": "skipped", "html_url": "https://example/2"},
                {"name": "CI OK", "conclusion": None, "html_url": "https://example/3"},
            ]
        }

    verdict = attempt.evaluate_attempt(cfg, _Replies(fetch))
    assert verdict.ok
    assert verdict.errors == ()
    assert verdict.notices == ()


def test_empty_jobs_fails() -> None:
    verdict = attempt.evaluate_attempt(_config(), _Replies(lambda _path: {"jobs": []}))
    assert not verdict.ok
    assert verdict.errors == ("No jobs returned for run 1000 attempt 1",)


@pytest.mark.parametrize(
    "conclusion",
    ["failure", "timed_out", "startup_failure", "action_required"],
)
def test_hard_failures_always_fail_even_when_superseded(conclusion: str) -> None:
    cfg = _config()

    def fetch(path: str) -> JsonValue:
        if path.startswith("actions/runs/1000/attempts/1/jobs"):
            return {
                "jobs": [
                    {
                        "name": "Build linux-x64",
                        "conclusion": conclusion,
                        "html_url": "https://example/fail",
                    },
                    {
                        "name": "Test linux-x64",
                        "conclusion": "cancelled",
                        "html_url": "https://example/cancel",
                    },
                ]
            }
        if path == "actions/runs/1000":
            return {"workflow_id": 42}
        if path.startswith("actions/workflows/42/runs"):
            return {"workflow_runs": [{"id": 1000}, {"id": 1005}]}
        raise AssertionError(f"unexpected path: {path}")

    verdict = attempt.evaluate_attempt(cfg, _Replies(fetch))
    assert not verdict.ok
    assert verdict.errors == (
        f"Build linux-x64: {conclusion} (run 1000 attempt 1; https://example/fail)",
    )
    assert len(verdict.notices) == 1
    assert "superseded by newer run(s) [1005]" in verdict.notices[0]


def test_cancelled_without_newer_run_fails_as_uncovered() -> None:
    cfg = _config()

    def fetch(path: str) -> JsonValue:
        if path.startswith("actions/runs/1000/attempts/1/jobs"):
            return {
                "jobs": [
                    {
                        "name": "Test windows-x64",
                        "conclusion": "cancelled",
                        "html_url": "https://example/win",
                    }
                ]
            }
        if path == "actions/runs/1000":
            return {"workflow_id": 7}
        if path.startswith("actions/workflows/7/runs"):
            return {"workflow_runs": [{"id": 999}, {"id": 1000}]}
        raise AssertionError(f"unexpected path: {path}")

    verdict = attempt.evaluate_attempt(cfg, _Replies(fetch))
    assert not verdict.ok
    assert verdict.notices == ()
    assert verdict.errors == (
        "Test windows-x64: uncovered (cancelled in run 1000 attempt 1; https://example/win)",
    )


def test_cancelled_with_newer_run_passes_with_notice() -> None:
    cfg = _config()

    def fetch(path: str) -> JsonValue:
        if path.startswith("actions/runs/1000/attempts/1/jobs"):
            return {
                "jobs": [
                    {
                        "name": "Test windows-x64",
                        "conclusion": "cancelled",
                        "html_url": "https://example/win",
                    }
                ]
            }
        if path == "actions/runs/1000":
            return {"workflow_id": 7}
        if path.startswith("actions/workflows/7/runs"):
            return {"workflow_runs": [{"id": 1000}, {"id": 1002}, {"id": 1003}]}
        raise AssertionError(f"unexpected path: {path}")

    verdict = attempt.evaluate_attempt(cfg, _Replies(fetch))
    assert verdict.ok
    assert verdict.errors == ()
    assert verdict.notices == (
        "Test windows-x64: cancelled in run 1000 attempt 1, "
        f"superseded by newer run(s) [1002, 1003] on {'a' * 40}",
    )


def test_release_mode_never_queries_other_runs() -> None:
    cfg = _config(allow_superseded=False)

    def fetch(path: str) -> JsonValue:
        assert path.startswith("actions/runs/1000/attempts/1/jobs"), path
        return {
            "jobs": [
                {
                    "name": "Build linux-x64",
                    "conclusion": "cancelled",
                    "html_url": "https://example/rel",
                }
            ]
        }

    verdict = attempt.evaluate_attempt(cfg, _Replies(fetch))
    assert not verdict.ok
    assert verdict.notices == ()
    assert verdict.errors == (
        "Build linux-x64: uncovered (cancelled in run 1000 attempt 1; https://example/rel)",
    )


def test_paginate_items_fetches_all_pages() -> None:
    pages: dict[int, JsonValue] = {
        1: {"jobs": [{"name": f"j{i}", "conclusion": "success"} for i in range(100)]},
        2: {"jobs": [{"name": "j100", "conclusion": "failure", "html_url": "https://example/100"}]},
    }

    def fetch(path: str) -> JsonValue:
        page = int(path.rsplit("page=", 1)[1])
        return pages[page]

    verdict = attempt.evaluate_attempt(_config(), _Replies(fetch))
    assert not verdict.ok
    assert verdict.errors == ("j100: failure (run 1000 attempt 1; https://example/100)",)


def test_fetch_repo_json_retries_transient_502(monkeypatch: pytest.MonkeyPatch) -> None:
    calls = 0

    class _Resp:
        def __enter__(self) -> _Resp:
            return self

        def __exit__(self, *_args: object) -> None:
            return None

        def read(self) -> bytes:
            return json.dumps({"ok": True}).encode("utf-8")

    def fake_urlopen(_req: object, timeout: int = 30) -> _Resp:
        nonlocal calls
        assert timeout == 30
        calls += 1
        if calls < 2:
            raise HTTPError(
                "https://api.github.com/x", 502, "Bad Gateway", Message(), io.BytesIO(b"")
            )
        return _Resp()

    sleeps: list[float] = []
    monkeypatch.setattr(attempt, "urlopen", fake_urlopen)
    data = attempt.fetch_repo_json(
        _config(), "actions/runs/1000", lambda raw: raw.members, retries=3, sleep_fn=sleeps.append
    )
    assert data == {"ok": True}
    assert calls == 2
    assert sleeps == [1.0]


def test_queue_proof_binds_live_jobs_to_one_run() -> None:
    sha = "a" * 40
    names = ["queue-rust", "queue-python", "queue-policy", "CI OK"]
    rows = [
        {"name": name, "job_id": i, "run_id": 99, "conclusion": "success"}
        for i, name in enumerate(names, 1)
    ]
    proof = {"run_id": 99, "jobs": rows}
    live = [
        {**row, "id": row["job_id"], "head_sha": sha, "completed_at": "2026-12-30T10:25:00Z"}
        for row in rows
    ]

    def fetch(path: str) -> JsonValue:
        if path == "actions/runs/99":
            return {
                "event": "merge_group",
                "head_sha": sha,
                "conclusion": "success",
                "path": ".github/workflows/ci.yml",
                "head_repository": {"full_name": "org/repo"},
            }
        assert path.startswith("actions/runs/99/jobs?filter=latest")
        return json.loads(json.dumps({"jobs": live}))

    from datetime import datetime

    now = datetime.fromisoformat("2026-12-30T11:00:00Z")
    verify_queue_proof(parse_reuse_proof(proof), sha, "org/repo", _Replies(fetch), now)
    for invalid in (rows[:-1], rows + rows[:1], [{**rows[0], "run_id": 42}, *rows[1:]]):
        with pytest.raises(ValueError, match="queue"):
            verify_queue_proof(
                parse_reuse_proof({**proof, "jobs": invalid}), sha, "org/repo", _Replies(fetch), now
            )
    for change in (
        {"conclusion": "failure"},
        {"head_sha": "b" * 40},
        {"run_id": 42},
        {"id": 1},
        {"completed_at": "2026-12-28T11:00:00Z"},
    ):
        live[-1] = {**live[-1], **change}
        with pytest.raises(ValueError, match="queue"):
            verify_queue_proof(parse_reuse_proof(proof), sha, "org/repo", _Replies(fetch), now)
        live[-1] = {**rows[-1], "id": 4, "head_sha": sha, "completed_at": "2026-12-30T10:25:00Z"}

    # CI OK binds the selected lanes. Also reject any failed or unrelated
    # live job even if the four core job IDs still match.
    native = {**live[0], "name": "Test Windows x64", "id": 101}
    live.append(native)
    verify_queue_proof(parse_reuse_proof(proof), sha, "org/repo", _Replies(fetch), now)
    for change in ({"conclusion": "failure"}, {"run_id": 42}, {"head_sha": "b" * 40}):
        live[-1] = {**native, **change}
        with pytest.raises(ValueError, match="queue"):
            verify_queue_proof(parse_reuse_proof(proof), sha, "org/repo", _Replies(fetch), now)


def test_queue_routes_using_the_merge_group_and_reads_labels_only_in_queue() -> None:
    import yaml

    jobs = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]
    static = jobs["static"]
    assert static["permissions"]["pull-requests"] == "read"
    steps = static["steps"]
    mode = next(step for step in steps if step.get("id") == "mode")
    assert mode["env"]["MERGE_REF"] == "${{ github.ref }}"
    assert mode["env"]["MERGE_BASE"] == "${{ github.event.merge_group.base_sha }}"
    assert (
        mode["env"]["GH_TOKEN"] == "${{ github.event_name == 'merge_group' && github.token || '' }}"
    )
    assert any(
        "MERGE_PARENTS=$(git show -s --format=%P HEAD)" in step.get("run", "")
        for step in steps[: steps.index(mode)]
    )
    precheck = next(
        step
        for step in jobs["ci-ok"]["steps"]
        if step.get("name", "").startswith("Policy precheck")
    )
    verify = next(step for step in steps if step.get("id") == "gate")
    assert steps.index(verify) < steps.index(mode)
    assert 'if git fetch --no-tags --quiet origin "refs/pull/' in verify["run"]
    assert 'echo "MERGE_PR_HEAD=$(git rev-parse FETCH_HEAD)"' in verify["run"]
    assert "run_queue_tests" in jobs["ci-ok"]["env"]["QUEUE_POLICY"]
    assert "env.QUEUE_POLICY != 'true'" in precheck["if"]
