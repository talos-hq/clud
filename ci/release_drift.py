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
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

import tomllib

DRIFT_LABEL = "release-drift"
ISSUE_TITLE = "Release drift: Cargo.toml on main is ahead of latest published stable release"
DEFAULT_GRACE_HOURS = 4.0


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


def read_main_version(cargo_toml: Path) -> str:
    data = tomllib.loads(cargo_toml.read_text(encoding="utf-8"))
    return str(data["workspace"]["package"]["version"]).strip()


def version_bump_timestamp(sha: str) -> datetime | None:
    """Commit timestamp of the most recent `Cargo.toml` change at `sha`, via GitHub API."""
    query = (
        urlencode({"path": "Cargo.toml", "sha": sha, "per_page": 1})
        if sha
        else urlencode({"path": "Cargo.toml", "per_page": 1})
    )
    try:
        commits = api(f"commits?{query}")
    except HTTPError:
        return None
    if not commits:
        return None
    raw = (
        commits[0].get("commit", {}).get("committer", {}).get("date")
        or commits[0].get("commit", {}).get("author", {}).get("date")
        or ""
    )
    if not raw:
        return None
    try:
        parsed = datetime.fromisoformat(raw.replace("Z", "+00:00"))
    except ValueError:
        return None
    return parsed.astimezone(timezone.utc)


def api(path: str, *, method: str = "GET", body: dict | None = None):
    """Call the GitHub REST API for the current repository."""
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
        payload = response.read()
        return json.loads(payload) if payload else {}


def fetch_latest_stable_release() -> dict | None:
    """Return GitHub's latest published non-prerelease release, or None on 404."""
    try:
        release = api("releases/latest")
    except HTTPError as exc:
        if exc.code == 404:
            return None
        raise
    if release.get("draft") or release.get("prerelease"):
        return None
    return release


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
            method="POST",
            body={
                "name": DRIFT_LABEL,
                "color": "D93F0B",
                "description": "Cargo.toml version on main is ahead of latest published release",
            },
        )
    except HTTPError as exc:
        if exc.code != 422:
            raise


def _open_drift_issues() -> list[dict]:
    query = urlencode({"labels": DRIFT_LABEL, "state": "open", "per_page": 10})
    rows = api(f"issues?{query}")
    return [row for row in rows if "pull_request" not in row]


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
    latest = fetch_latest_stable_release()
    latest_tag = str(latest["tag_name"]) if latest and latest.get("tag_name") else None
    report = evaluate_drift(
        main_version=main_version,
        latest_release_tag=latest_tag,
        bump_timestamp=bump_timestamp,
        now=now,
        grace_hours=grace_hours,
    )
    print(report.summary, flush=True)

    open_issues = _open_drift_issues()
    if not report.drifted:
        for issue in open_issues:
            number = issue["number"]
            api(
                f"issues/{number}/comments",
                method="POST",
                body={
                    "body": (
                        f"Resolved on `{sha}`: `main` (`{report.main_version}`) now matches "
                        f"latest published stable release `{report.latest_release_tag}`."
                    )
                },
            )
            api(f"issues/{number}", method="PATCH", body={"state": "closed"})
        return report

    if not report.alarm_due:
        print(f"::notice::{report.summary}", flush=True)
        return report

    body = _format_issue_body(report, repo=repo, sha=sha, run_url=run_url)
    if open_issues:
        number = open_issues[0]["number"]
        api(f"issues/{number}/comments", method="POST", body={"body": body})
        print(f"::warning::Updated release-drift issue #{number}: {report.summary}", flush=True)
    else:
        _ensure_label()
        created = api(
            "issues",
            method="POST",
            body={"title": ISSUE_TITLE, "labels": [DRIFT_LABEL], "body": body},
        )
        print(
            f"::warning::Opened release-drift issue #{created['number']}: {report.summary}",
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
