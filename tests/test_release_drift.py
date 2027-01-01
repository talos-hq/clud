"""Unit tests for the version-on-main release-drift alarm (#3400, forge-ci/ci.yml#632)."""

from __future__ import annotations

import json
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from email.message import Message
from pathlib import Path
from urllib.error import HTTPError

import pytest
import yaml

from ci import release_drift

ROOT = Path(__file__).resolve().parents[1]
NOW = datetime(2026, 12, 23, 20, 0, 0, tzinfo=timezone.utc)


def test_evaluate_drift_passes_on_matching_versions() -> None:
    report = release_drift.evaluate_drift(
        main_version="2.8.86",
        latest_release_tag="v2.8.86",
        bump_timestamp=NOW - timedelta(hours=12),
        now=NOW,
        grace_hours=4.0,
    )
    assert not report.drifted
    assert not report.alarm_due
    assert "2.8.86" in report.summary


def test_evaluate_drift_reports_both_versions_on_mismatch() -> None:
    report = release_drift.evaluate_drift(
        main_version="2.8.86",
        latest_release_tag="2.8.78",
        bump_timestamp=NOW - timedelta(hours=48),
        now=NOW,
        grace_hours=4.0,
    )
    assert report.drifted
    assert report.alarm_due
    assert "2.8.86" in report.summary
    assert "2.8.78" in report.summary
    assert report.age_hours == pytest.approx(48.0)


def test_evaluate_drift_respects_grace_window() -> None:
    report = release_drift.evaluate_drift(
        main_version="2.8.86",
        latest_release_tag="v2.8.85",
        bump_timestamp=NOW - timedelta(hours=1),
        now=NOW,
        grace_hours=4.0,
    )
    assert report.drifted
    assert not report.alarm_due
    assert "2.8.86" in report.summary
    assert "2.8.85" in report.summary


@dataclass(frozen=True)
class _ApiCall:
    method: str
    path: str
    body: dict | None


class FakeGitHub:
    def __init__(self, *, latest_tag: str, open_issues: list[dict] | None = None) -> None:
        self.latest_tag = latest_tag
        self.open_issues = list(open_issues or [])
        self.calls: list[_ApiCall] = []

    def __call__(self, path: str, *, method: str = "GET", body: dict | None = None) -> bytes:
        return json.dumps(self._reply(path, method, body)).encode()

    def _reply(self, path: str, method: str, body: dict | None):
        self.calls.append(_ApiCall(method, path, body))
        if path == "releases/latest":
            if not self.latest_tag:
                raise HTTPError(path, 404, "Not Found", Message(), None)
            return {
                "tag_name": self.latest_tag,
                "draft": False,
                "prerelease": False,
                "published_at": "2026-12-08T00:00:00Z",
                "html_url": f"https://github.com/talos-hq/clud/releases/tag/{self.latest_tag}",
            }
        if path.startswith("issues?"):
            return list(self.open_issues)
        if method == "POST" and path == "labels":
            assert body is not None
            return {"name": body["name"]}
        if method == "POST" and path == "issues":
            assert body is not None
            created = {"number": 9999, "title": body["title"], "body": body["body"]}
            self.open_issues.append(created)
            return created
        if method == "POST" and path.endswith("/comments"):
            assert body is not None
            return {"id": 1, "body": body["body"]}
        if method == "PATCH" and path.startswith("issues/"):
            assert body is not None
            self.open_issues.clear()
            return {"state": body["state"]}
        raise AssertionError(f"unexpected call: {method} {path}")


def test_github_payload_decoding() -> None:
    commit = {"commit": {"committer": {"date": ""}, "author": {"date": "2026-12-01T00:00:00Z"}}}
    assert release_drift.parse_commit_date(json.dumps([commit]).encode()) == "2026-12-01T00:00:00Z"
    assert release_drift.parse_commit_date(b"[]") == ""
    assert release_drift.parse_stable_tag(b'{"tag_name": "v1", "prerelease": true}') is None
    assert release_drift.parse_stable_tag(b'{"tag_name": "v1"}') == "v1"
    rows = [{"number": 1, "pull_request": {}}, {"number": 2}]
    assert release_drift.parse_open_issues(json.dumps(rows).encode()) == [2]


def test_reconcile_opens_updates_and_closes_single_pinned_issue(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    gh = FakeGitHub(latest_tag="2.8.78")
    monkeypatch.setattr(release_drift, "api", gh)

    # First drifted run past grace window opens one pinned issue mentioning both versions.
    report = release_drift.reconcile(
        main_version="2.8.86",
        bump_timestamp=NOW - timedelta(hours=24),
        now=NOW,
        grace_hours=4.0,
        repo="talos-hq/clud",
        sha="a" * 40,
    )
    assert report.alarm_due
    created = [c for c in gh.calls if c.method == "POST" and c.path == "issues"]
    assert len(created) == 1
    created_body = created[0].body
    assert created_body is not None
    assert "2.8.86" in created_body["body"]
    assert "2.8.78" in created_body["body"]

    # Second drifted run comments on the existing issue instead of creating a duplicate.
    release_drift.reconcile(
        main_version="2.8.86",
        bump_timestamp=NOW - timedelta(hours=36),
        now=NOW,
        grace_hours=4.0,
        repo="talos-hq/clud",
        sha="b" * 40,
    )
    assert len([c for c in gh.calls if c.method == "POST" and c.path == "issues"]) == 1
    assert (
        len([c for c in gh.calls if c.method == "POST" and c.path == "issues/9999/comments"]) == 1
    )

    # Once release catches up, the alarm closes the open issue cleanly.
    gh.latest_tag = "2.8.86"
    resolved = release_drift.reconcile(
        main_version="2.8.86",
        bump_timestamp=NOW - timedelta(hours=36),
        now=NOW,
        grace_hours=4.0,
        repo="talos-hq/clud",
        sha="c" * 40,
    )
    assert not resolved.drifted
    assert any(
        c.method == "PATCH"
        and c.path == "issues/9999"
        and c.body is not None
        and c.body["state"] == "closed"
        for c in gh.calls
    )


def test_ci_yml_wires_release_drift_alarm_without_blocking_prs() -> None:
    from ci.ci_plan import CiMode, CiPlanInput, compute_ci_plan

    ci = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8"))
    alarm = ci["jobs"]["release-drift-alarm"]
    assert alarm["needs"] == "static"
    assert "fromJSON(needs.static.outputs.plan).run_release_drift_alarm" in alarm["if"]
    assert alarm["permissions"] == {"contents": "read", "issues": "write"}
    assert "release-drift-alarm" not in ci["jobs"]["ci-ok"]["needs"]
    assert any("ci.release_drift" in step.get("run", "") for step in alarm["steps"])

    def _runs(*, event_name: str, ref: str, candidate_sha: str) -> bool:
        return compute_ci_plan(
            CiPlanInput(
                mode=CiMode.FULL if event_name == "schedule" else CiMode.MINIMAL,
                event_name=event_name,
                ref=ref,
                candidate_sha=candidate_sha,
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
        ).run_release_drift_alarm

    assert _runs(event_name="schedule", ref="refs/heads/main", candidate_sha="")
    assert _runs(event_name="push", ref="refs/heads/main", candidate_sha="")
    assert not _runs(event_name="push", ref="refs/heads/main", candidate_sha="a" * 40)
    assert not _runs(event_name="pull_request", ref="refs/pull/1/merge", candidate_sha="")
