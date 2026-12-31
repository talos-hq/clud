#!/usr/bin/env -S uv run --no-project --script
# /// script
# requires-python = ">=3.11"
# ///
"""Dispatch the repository's single authoritative release workflow."""

from __future__ import annotations

import argparse
import json
import shlex
import sys
import time
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Any

import tomllib

from ci import process
from ci.ci_types import StrMap
from ci.release_wire import parse_required_int, parse_required_str, parse_str


@dataclass(frozen=True)
class ProjectMeta:
    name: str
    version: str


@dataclass(frozen=True)
class HttpIncludeResponse:
    status: int
    headers: StrMap
    body: str


class RunStatus(Enum):
    COMPLETED = "completed"
    OTHER = "other"


@dataclass(frozen=True)
class RunState:
    """A release run; ``failure`` is GitHub's own wording for a run that did not succeed."""

    status: RunStatus
    failure: str | None
    html_url: str


@dataclass(frozen=True)
class RunLookup:
    etag: str | None
    run: RunState | None


ROOT = Path(__file__).resolve().parent.parent
RELEASE_WORKFLOW = "auto-release.yml"
# A release run that has not finished after this long is reported, not
# waited on forever.
RELEASE_WAIT_SEC = 3 * 60 * 60
RELEASE_POLL_SEC = 15


def log(message: str) -> None:
    print(message, file=sys.stderr, flush=True)


def run(
    command: list[str], *, timeout: int | float = 60, **kwargs: Any
) -> process.CompletedProcess[Any]:
    log(f"  $ {shlex.join(command)}")
    return process.run(command, check=True, timeout=timeout, **kwargs)


def run_capture(command: list[str], *, timeout: int | float = 60) -> str:
    log(f"  $ {shlex.join(command)}")
    result = process.run(
        command,
        check=True,
        capture_output=True,
        text=True,
        errors="replace",
        timeout=timeout,
    )
    return result.stdout.strip()


def run_capture_allow_failure(
    command: list[str], *, timeout: int | float = 60
) -> process.CompletedProcess[str]:
    return process.run(
        command,
        capture_output=True,
        text=True,
        errors="replace",
        timeout=timeout,
    )


def parse_project_meta(text: str) -> ProjectMeta:
    """Decode the `[project]` name and version of a pyproject.toml."""
    project = tomllib.loads(text)["project"]
    return ProjectMeta(
        name=parse_required_str(project["name"], "pyproject.toml project name"),
        version=parse_required_str(project["version"], "pyproject.toml project version"),
    )


def parse_run_ids(raw: str) -> list[int]:
    """Decode `gh run list --json databaseId`; no output means no runs."""
    rows: object = json.loads(raw or "[]")
    if not isinstance(rows, list):
        raise ValueError("gh run list must return a list")
    return [
        parse_required_int(
            row.get("databaseId") if isinstance(row, Mapping) else None, "run databaseId"
        )
        for row in rows
    ]


def parse_run_state(raw: str) -> RunState:
    """Decode a GitHub Actions run object."""
    doc: object = json.loads(raw)
    if not isinstance(doc, Mapping):
        raise ValueError("release run must be a mapping")
    completed = doc.get("status") == RunStatus.COMPLETED.value
    return RunState(
        status=RunStatus.COMPLETED if completed else RunStatus.OTHER,
        failure=None
        if doc.get("conclusion") == "success"
        else str(parse_str(doc.get("conclusion"))),
        html_url=parse_str(doc.get("html_url")) or "",
    )


def read_project_meta() -> ProjectMeta:
    return parse_project_meta((ROOT / "pyproject.toml").read_text(encoding="utf-8"))


def detect_repo() -> str:
    url = run_capture(["git", "remote", "get-url", "origin"])
    if url.startswith("git@"):
        url = url.split(":", 1)[1]
    elif "github.com/" in url:
        url = url.split("github.com/", 1)[1]
    return url.removesuffix(".git")


def detect_publish_ref() -> str:
    current = run_capture(["git", "rev-parse", "--abbrev-ref", "HEAD"])
    upstream = run_capture_allow_failure(
        ["git", "rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"]
    )
    if upstream.returncode == 0 and upstream.stdout.strip().startswith("origin/"):
        return upstream.stdout.strip().removeprefix("origin/")
    return current


def ensure_clean_and_pushed() -> None:
    dirty = run_capture(["git", "status", "--porcelain"])
    if dirty:
        raise SystemExit(f"working tree is dirty:\n{dirty}")

    local_sha = run_capture(["git", "rev-parse", "HEAD"])
    remote_sha = run_capture(["git", "rev-parse", "@{u}"])
    if local_sha != remote_sha:
        raise SystemExit(
            f"local HEAD {local_sha[:12]} differs from upstream {remote_sha[:12]}; push first"
        )


def trigger(repo: str, version: str) -> int:
    branch = detect_publish_ref()
    existing_raw = run_capture(
        [
            "gh",
            "run",
            "list",
            "--repo",
            repo,
            "--workflow",
            RELEASE_WORKFLOW,
            "--limit",
            "5",
            "--json",
            "databaseId",
        ]
    )
    existing = set(parse_run_ids(existing_raw))

    run(
        [
            "gh",
            "workflow",
            "run",
            RELEASE_WORKFLOW,
            "--repo",
            repo,
            "--ref",
            branch,
            "-f",
            f"tag={version}",
        ]
    )

    for _ in range(30):  # ci-lint: allow GHAPI-001 bounded retry: 30 tries, 2 s apart
        time.sleep(2)
        result = run_capture(
            [
                "gh",
                "run",
                "list",
                "--repo",
                repo,
                "--workflow",
                RELEASE_WORKFLOW,
                "--limit",
                "10",
                "--json",
                "databaseId,status",
            ]
        )
        for run_id in parse_run_ids(result):
            if run_id not in existing:
                return run_id
    raise SystemExit(f"timed out waiting for {RELEASE_WORKFLOW} to start")


def split_include(text: str) -> HttpIncludeResponse:
    """`gh api -i` output -> `HttpIncludeResponse`."""
    head, _, body = text.replace("\r\n", "\n").partition("\n\n")
    lines = head.split("\n")
    parts = lines[0].split()
    status = int(parts[1]) if len(parts) > 1 and parts[1].isdigit() else 0
    headers = StrMap()
    for line in lines[1:]:
        name, sep, value = line.partition(":")
        if sep:
            headers[name.strip().lower()] = value.strip()
    return HttpIncludeResponse(status=status, headers=headers, body=body)


def read_run(repo: str, run_id: int, etag: str | None) -> RunLookup:
    """The run object, revalidated with its ETag: `RunLookup(etag, None)` while it
    is unchanged (a `304`, which GitHub does not charge), else the new ETag
    and run. Raises SystemExit when GitHub cannot be read."""
    command = ["gh", "api", "-i", f"repos/{repo}/actions/runs/{run_id}"]
    if etag:
        command += ["-H", f"If-None-Match: {etag}"]
    # gh exits 1 on a 304: judge by the status line, not the exit code.
    result = run_capture_allow_failure(command)
    parsed = split_include(result.stdout)
    if parsed.status == 304 and etag:
        return RunLookup(etag=etag, run=None)
    if parsed.status != 200:
        raise SystemExit(f"could not read run {run_id}: {result.stderr.strip() or parsed.status}")
    return RunLookup(etag=parsed.headers.get("etag"), run=parse_run_state(parsed.body))


def wait_for_run(repo: str, run_id: int) -> None:
    started = time.time()
    etag: str | None = None
    while time.time() - started < RELEASE_WAIT_SEC:
        lookup = read_run(repo, run_id, etag)
        etag, state = lookup.etag, lookup.run
        if state is not None and state.status is RunStatus.COMPLETED:
            if state.failure is not None:
                raise SystemExit(f"release failed: {state.failure} {state.html_url}".rstrip())
            log(f"  {RELEASE_WORKFLOW} completed in {int(time.time() - started)}s")
            return
        time.sleep(RELEASE_POLL_SEC)
    raise SystemExit(f"run {run_id} did not finish within {RELEASE_WAIT_SEC}s")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Publish clud through GitHub Actions")
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="describe the release dispatch without starting a workflow",
    )
    args = parser.parse_args(argv)
    meta = read_project_meta()
    name, version = meta.name, meta.version

    if args.dry_run:
        log(
            f"Dry run: would dispatch {RELEASE_WORKFLOW} for {name} {version}; "
            "no workflow was started and nothing was published."
        )
        return 0

    try:
        run_capture(["gh", "--version"])
    except FileNotFoundError as exc:
        raise SystemExit("gh CLI is required for remote publish flow") from exc

    ensure_clean_and_pushed()
    repo = detect_repo()
    log(f"Publishing {name} {version} through {RELEASE_WORKFLOW}")
    wait_for_run(repo, trigger(repo, version))
    return 0


if __name__ == "__main__":
    sys.exit(main())
