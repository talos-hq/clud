"""Version-on-main vs latest-stable-release drift alarm (#3400, forge-ci/ci.yml#632).

Compares `[workspace.package].version` on `main` against the latest published
non-prerelease GitHub Release. When unreleased drift persists past a
configurable grace window, opens or updates a single pinned issue labeled
`release-drift` (and closes it once the release catches up) instead of blocking
PR merges on `main`.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
from collections.abc import Mapping
from dataclasses import dataclass
from datetime import datetime, timezone
from http import HTTPMethod
from pathlib import Path
from typing import Literal, TypedDict
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

import tomllib

from ci.release_wire import parse_required_int, parse_str

DRIFT_LABEL = "release-drift"
ISSUE_TITLE = "Release drift: Cargo.toml on main is ahead of latest published stable release"
DEFAULT_GRACE_HOURS = 4.0


class LabelBody(TypedDict):
    name: str
    color: str
    description: str


class CommentBody(TypedDict):
    body: str


class IssueBody(TypedDict):
    title: str
    labels: list[str]
    body: str


class CloseBody(TypedDict):
    state: Literal["closed"]


@dataclass(frozen=True)
class DriftReport:
    """Comparison between `Cargo.toml` on `main` and the latest stable release."""

    main_version: str
    latest_release_tag: str | None
    latest_release_version: str | None
    drifted: bool
    age_hours: float | None
    grace_hours: float
    alarm_due: bool
    summary: str


def normalize_version(tag: str | None) -> str | None:
    if not tag:
        return None
    stripped = tag.strip()
    return stripped[1:] if stripped.startswith("v") else stripped


def parse_workspace_version(text: str) -> str:
    """Read `[workspace.package].version` from Cargo.toml."""
    return str(tomllib.loads(text)["workspace"]["package"]["version"]).strip()


def parse_commit_date(raw: bytes) -> str:
    """Date text of the first listed commit, or empty when none is reported."""
    commits: object = json.loads(raw)
    first = commits[0] if isinstance(commits, list) and commits else None
    commit = first.get("commit") if isinstance(first, Mapping) else None
    if not isinstance(commit, Mapping):
        return ""
    for role in ("committer", "author"):
        person = commit.get(role)
        if isinstance(person, Mapping) and (date := parse_str(person.get("date"))):
            return date
    return ""


def parse_stable_tag(raw: bytes) -> str | None:
    """Tag of a published stable release; drafts and prereleases have none."""
    release: object = json.loads(raw)
    if not isinstance(release, Mapping):
        raise ValueError("latest release must be a mapping")
    if release.get("draft") or release.get("prerelease"):
        return None
    return parse_str(release.get("tag_name")) or None


def parse_issue_number(raw: object) -> int:
    """Number of one issue object."""
    number = raw.get("number") if isinstance(raw, Mapping) else None
    return parse_required_int(number, "issue number")


def parse_created_issue(raw: bytes) -> int:
    """Number of a newly created issue response."""
    return parse_issue_number(json.loads(raw))


def parse_open_issues(raw: bytes) -> list[int]:
    """Issue numbers in a listing; GitHub also lists pull requests there."""
    rows: object = json.loads(raw)
    if not isinstance(rows, list):
        raise ValueError("issue listing must be a list")
    return [parse_issue_number(row) for row in rows if "pull_request" not in row]


def read_main_version(cargo_toml: Path) -> str:
    return parse_workspace_version(cargo_toml.read_text(encoding="utf-8"))


def version_bump_timestamp(sha: str) -> datetime | None:
    """Commit timestamp of the most recent `Cargo.toml` change at `sha`, via GitHub API."""
    query = (
        urlencode({"path": "Cargo.toml", "sha": sha, "per_page": 1})
        if sha
        else urlencode({"path": "Cargo.toml", "per_page": 1})
    )
    try:
        raw = parse_commit_date(api(f"commits?{query}"))
    except HTTPError:
        return None
    if not raw:
        return None
    try:
        parsed = datetime.fromisoformat(raw.replace("Z", "+00:00"))
    except ValueError:
        return None
    return parsed.astimezone(timezone.utc)


def api(
    path: str,
    *,
    method: HTTPMethod = HTTPMethod.GET,
    body: LabelBody | CommentBody | IssueBody | CloseBody | None = None,
) -> bytes:
    """Call the GitHub REST API for the current repository and return its body."""
    repo = os.environ["GITHUB_REPOSITORY"]
    request = Request(
        f"https://api.github.com/repos/{repo}/{path}",
        data=json.dumps(body).encode("utf-8") if body is not None else None,
        method=method,
        headers={
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {os.environ['GH_TOKEN']}",
            "X-GitHub-Api-Version": "2022-11-28",
            "Content-Type": "application/json",
            "User-Agent": "clud-release-drift",
        },
    )
    with urlopen(request, timeout=60) as response:
        return response.read()


def fetch_latest_stable_tag() -> str | None:
    """Return the tag of GitHub's latest stable release, or None without one."""
    try:
        return parse_stable_tag(api("releases/latest"))
    except HTTPError as exc:
        if exc.code == 404:
            return None
        raise


def evaluate_drift(
    *,
    main_version: str,
    latest_release_tag: str | None,
    bump_timestamp: datetime | None,
    now: datetime,
    grace_hours: float = DEFAULT_GRACE_HOURS,
) -> DriftReport:
    """Compare `main_version` to `latest_release_tag` against `grace_hours`."""
    latest_version = normalize_version(latest_release_tag)
    drifted = latest_version != main_version
    age_hours: float | None = None
    if bump_timestamp is not None:
        delta = (
            now.astimezone(timezone.utc) - bump_timestamp.astimezone(timezone.utc)
        ).total_seconds()
        age_hours = max(0.0, delta / 3600.0)

    if not drifted:
        summary = (
            f"Release in sync: main Cargo.toml version {main_version} matches "
            f"latest stable release {latest_release_tag}"
        )
        return DriftReport(
            main_version=main_version,
            latest_release_tag=latest_release_tag,
            latest_release_version=latest_version,
            drifted=False,
            age_hours=age_hours,
            grace_hours=grace_hours,
            alarm_due=False,
            summary=summary,
        )

    alarm_due = age_hours is None or age_hours >= grace_hours
    latest_desc = latest_release_tag or "(none)"
    age_desc = f"{age_hours:.1f}h" if age_hours is not None else "unknown age"
    state = "alarm due" if alarm_due else f"within {grace_hours:g}h grace window"
    summary = (
        f"Release drift detected ({state}): main Cargo.toml is at {main_version}, "
        f"but latest published stable release is {latest_desc} ({age_desc})."
    )
    return DriftReport(
        main_version=main_version,
        latest_release_tag=latest_release_tag,
        latest_release_version=latest_version,
        drifted=True,
        age_hours=age_hours,
        grace_hours=grace_hours,
        alarm_due=alarm_due,
        summary=summary,
    )


def _format_issue_body(report: DriftReport, *, repo: str, sha: str, run_url: str) -> str:
    latest_desc = report.latest_release_tag or "(none)"
    age_desc = f"{report.age_hours:.1f} hours" if report.age_hours is not None else "unknown"
    lines = [
        f"Unreleased version drift detected on `main` (`{sha}`):",
        "",
        f"- **`Cargo.toml` `[workspace.package].version` on `main`**: `{report.main_version}`",
        f"- **Latest published stable GitHub Release**: `{latest_desc}`",
        f"- **Observed drift age**: {age_desc} (grace window: {report.grace_hours:g}h)",
        f"- **Auto Release runs**: https://github.com/{repo}/actions/workflows/auto-release.yml",
    ]
    if run_url:
        lines.append(f"- **Detected by run**: {run_url}")
    lines.extend(
        [
            "",
            "This pinned alarm stays open while `main` is ahead of the latest published "
            "stable release (forge-ci/ci.yml#632) and closes automatically once a matching "
            "stable release is published.",
        ]
    )
    return "\n".join(lines) + "\n"


def _ensure_label() -> None:
    try:
        api(
            "labels",
            method=HTTPMethod.POST,
            body={
                "name": DRIFT_LABEL,
                "color": "D93F0B",
                "description": "Cargo.toml version on main is ahead of latest published release",
            },
        )
    except HTTPError as exc:
        if exc.code != 422:
            raise


def _open_drift_issues() -> list[int]:
    query = urlencode({"labels": DRIFT_LABEL, "state": "open", "per_page": 10})
    return parse_open_issues(api(f"issues?{query}"))


def reconcile(
    *,
    main_version: str,
    bump_timestamp: datetime | None,
    now: datetime,
    grace_hours: float,
    repo: str,
    sha: str,
    run_url: str = "",
) -> DriftReport:
    """Evaluate drift against GitHub Releases and reconcile the single alarm issue."""
    report = evaluate_drift(
        main_version=main_version,
        latest_release_tag=fetch_latest_stable_tag(),
        bump_timestamp=bump_timestamp,
        now=now,
        grace_hours=grace_hours,
    )
    print(report.summary, flush=True)

    open_issues = _open_drift_issues()
    if not report.drifted:
        for number in open_issues:
            api(
                f"issues/{number}/comments",
                method=HTTPMethod.POST,
                body={
                    "body": (
                        f"Resolved on `{sha}`: `main` (`{report.main_version}`) now matches "
                        f"latest published stable release `{report.latest_release_tag}`."
                    )
                },
            )
            api(f"issues/{number}", method=HTTPMethod.PATCH, body={"state": "closed"})
        return report

    if not report.alarm_due:
        print(f"::notice::{report.summary}", flush=True)
        return report

    body = _format_issue_body(report, repo=repo, sha=sha, run_url=run_url)
    if open_issues:
        number = open_issues[0]
        api(f"issues/{number}/comments", method=HTTPMethod.POST, body={"body": body})
        print(f"::warning::Updated release-drift issue #{number}: {report.summary}", flush=True)
    else:
        _ensure_label()
        created = parse_created_issue(
            api(
                "issues",
                method=HTTPMethod.POST,
                body={"title": ISSUE_TITLE, "labels": [DRIFT_LABEL], "body": body},
            )
        )
        print(
            f"::warning::Opened release-drift issue #{created}: {report.summary}",
            flush=True,
        )
    return report


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo-root", type=Path, default=Path("."))
    parser.add_argument(
        "--grace-hours",
        type=float,
        default=float(os.environ.get("RELEASE_DRIFT_GRACE_HOURS", str(DEFAULT_GRACE_HOURS))),
    )
    args = parser.parse_args(argv)

    repo_root = args.repo_root.resolve()
    main_version = read_main_version(repo_root / "Cargo.toml")
    repo = os.environ["GITHUB_REPOSITORY"]
    sha = os.environ.get("GITHUB_SHA", "")
    bump_ts = version_bump_timestamp(sha)
    run_id = os.environ.get("GITHUB_RUN_ID", "")
    server_url = os.environ.get("GITHUB_SERVER_URL", "https://github.com")
    run_url = f"{server_url}/{repo}/actions/runs/{run_id}" if run_id else ""

    reconcile(
        main_version=main_version,
        bump_timestamp=bump_ts,
        now=datetime.now(timezone.utc),
        grace_hours=args.grace_hours,
        repo=repo,
        sha=sha,
        run_url=run_url,
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
