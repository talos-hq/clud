"""Reconcile an immutable release tag and tag-ref dispatch after main CI (#2764)."""

from __future__ import annotations

import base64
import json
import re
from dataclasses import dataclass
from datetime import datetime, timezone
from enum import Enum
from pathlib import Path
from typing import TypedDict, cast
from urllib.error import HTTPError
from urllib.parse import urlencode
from urllib.request import Request, urlopen

import tomllib

from src.clud import _env as clud_env
from src.clud._env import EnvKey

WORKFLOW = "auto-release.yml"
SHA = re.compile(r"[0-9a-f]{40}")
VERSION = re.compile(r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)")


class GitObjectKind(Enum):
    COMMIT = "commit"
    TAG = "tag"
    OTHER = "other"


class ContentEncoding(Enum):
    BASE64 = "base64"
    OTHER = "other"


class WorkflowTrigger(Enum):
    PUSH = "push"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    OTHER = "other"


class PushEventDict(TypedDict, total=False):
    before: str
    after: str
    ref: str
    forced: bool
    deleted: bool


class GitObjectRefDict(TypedDict):
    type: str
    sha: str


class GitRefResponseDict(TypedDict):
    object: GitObjectRefDict


class ContentResponseDict(TypedDict, total=False):
    encoding: str
    content: str


class WorkflowRunDict(TypedDict, total=False):
    head_sha: str
    head_branch: str
    event: str
    html_url: str
    workflow_run_id: int


class WorkflowRunsListDict(TypedDict):
    workflow_runs: list[WorkflowRunDict]


class GitTagResponseDict(TypedDict):
    sha: str


class WorkspacePackageDict(TypedDict):
    version: str


class WorkspaceSectionDict(TypedDict):
    package: WorkspacePackageDict


class CargoDocDict(TypedDict):
    workspace: WorkspaceSectionDict


class ProjectSectionDict(TypedDict):
    version: str


class PyprojectDocDict(TypedDict):
    project: ProjectSectionDict


class ApiBodyDict(TypedDict, total=False):
    tag: str
    message: str
    object: str
    type: str
    tagger: dict[str, str]
    ref: str
    sha: str
    inputs: dict[str, str]
    return_run_details: bool


# stringly: edge
def _parse_git_object_kind(raw: object) -> GitObjectKind:
    if raw == GitObjectKind.COMMIT.value:
        return GitObjectKind.COMMIT
    if raw == GitObjectKind.TAG.value:
        return GitObjectKind.TAG
    return GitObjectKind.OTHER


# stringly: edge
def _parse_content_encoding(raw: object) -> ContentEncoding:
    return ContentEncoding.BASE64 if raw == ContentEncoding.BASE64.value else ContentEncoding.OTHER


# stringly: edge
def _parse_workflow_trigger(raw: object) -> WorkflowTrigger:
    if raw == WorkflowTrigger.PUSH.value:
        return WorkflowTrigger.PUSH
    if raw == WorkflowTrigger.WORKFLOW_DISPATCH.value:
        return WorkflowTrigger.WORKFLOW_DISPATCH
    return WorkflowTrigger.OTHER


@dataclass(frozen=True)
class PushEvent:
    """Typed boundary view of a GitHub `push` webhook payload (DCT)."""

    before: str
    after: str
    ref: str
    forced: bool
    deleted: bool


def parse_push_event(raw: object) -> PushEvent:
    if isinstance(raw, PushEvent):
        return raw
    if not isinstance(raw, dict):
        raise ValueError("push event payload must be a mapping")
    return PushEvent(
        before=str(raw.get("before") or ""),
        after=str(raw.get("after") or ""),
        ref=str(raw.get("ref") or ""),
        forced=bool(raw.get("forced", False)),
        deleted=bool(raw.get("deleted", False)),
    )


def parse_workspace_version(raw: object) -> str:
    doc = cast(CargoDocDict, raw)
    return str(doc["workspace"]["package"]["version"])


def parse_project_version(raw: object) -> str:
    doc = cast(PyprojectDocDict, raw)
    return str(doc["project"]["version"])


def parse_push_event_file(path: Path) -> PushEvent:
    return parse_push_event(cast(PushEventDict, json.loads(path.read_text())))


def parse_api_response(raw_bytes: bytes) -> WorkflowRunDict:
    return cast(WorkflowRunDict, json.loads(raw_bytes or b"{}"))


def api(path: str, *, body: ApiBodyDict | None = None) -> WorkflowRunDict:
    """Use this run's repository/token; unlike public_release.api, allow 204."""
    repo = clud_env.require(EnvKey.GITHUB_REPOSITORY)
    token = clud_env.require(EnvKey.GH_TOKEN)
    request = Request(
        f"https://api.github.com/repos/{repo}/{path}",
        data=json.dumps(body).encode() if body is not None else None,
        headers={
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {token}",
            "X-GitHub-Api-Version": "2022-11-28",
            "Content-Type": "application/json",
            "User-Agent": "clud-auto-tag",
        },
    )
    with urlopen(request, timeout=60) as response:
        return parse_api_response(response.read())


def optional(path: str) -> WorkflowRunDict | None:
    try:
        return api(path)
    except HTTPError as error:
        if error.code != 404:
            raise
        return None


def parse_toml_doc(raw_text: str) -> CargoDocDict:
    return cast(CargoDocDict, tomllib.loads(raw_text))


def document(path: str, sha: str) -> CargoDocDict:
    data = cast(ContentResponseDict, api(f"contents/{path}?ref={sha}"))
    if _parse_content_encoding(data.get("encoding")) is not ContentEncoding.BASE64:
        raise ValueError(f"Cannot read {path} at {sha}")
    content = data.get("content", "")
    return parse_toml_doc(base64.b64decode(content).decode())


def changed_version(before: object, after: object, project: object) -> str | None:
    previous = parse_workspace_version(before)
    version = parse_workspace_version(after)
    if previous == version:
        return None
    if version != parse_project_version(project):
        raise ValueError("Version mismatch: Cargo.toml workspace and pyproject.toml project")
    if not VERSION.fullmatch(version):
        raise ValueError(f"Automatic release requires a stable version: {version!r}")
    return version


def tag_target(tag: str) -> str | None:
    ref = optional(f"git/ref/tags/{tag}")
    if ref is None:
        return None
    obj = cast(GitRefResponseDict, ref)["object"]
    for _depth in range(5):
        kind = _parse_git_object_kind(obj["type"])
        if kind is GitObjectKind.COMMIT:
            return str(obj["sha"])
        if kind is not GitObjectKind.TAG:
            break
        obj = cast(GitRefResponseDict, api(f"git/tags/{obj['sha']}"))["object"]
    raise ValueError(f"Tag {tag} does not resolve to a commit")


def existing_tag(version: str, sha: str) -> str | None:
    found: list[str] = []
    for tag in (version, f"v{version}"):
        target = tag_target(tag)
        if target is not None:
            if target != sha:
                raise ValueError(f"Conflicting tag {tag}: {target}; validated main SHA is {sha}")
            found.append(tag)
    return found[0] if found else None


def ensure_tag(version: str, sha: str) -> str:
    tag = existing_tag(version, sha)
    if tag:
        print(f"Tag {tag} already exists at {sha}; skipping tag creation")
        return tag
    annotation = cast(
        GitTagResponseDict,
        api(
            "git/tags",
            body={
                "tag": version,
                "message": f"Release {version}",
                "object": sha,
                "type": "commit",
                "tagger": {
                    "name": "github-actions[bot]",
                    "email": "41898282+github-actions[bot]@users.noreply.github.com",
                    "date": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
                },
            },
        ),
    )
    try:
        api("git/refs", body={"ref": f"refs/tags/{version}", "sha": annotation["sha"]})
    except HTTPError as error:
        # Another creator may have won. Re-read both spellings; never update a ref.
        if error.code != 422 or not existing_tag(version, sha):
            raise
    tag = existing_tag(version, sha)
    if not tag:
        raise ValueError("Created tag was not visible; refusing an unbound dispatch")
    return tag


def release_run(tag: str, sha: str) -> WorkflowRunDict | None:
    for page in range(1, 11):
        query = urlencode({"head_sha": sha, "per_page": 100, "page": page})
        rows = cast(WorkflowRunsListDict, api(f"actions/workflows/{WORKFLOW}/runs?{query}"))[
            "workflow_runs"
        ]
        for run in rows:
            if (
                run.get("head_sha") == sha
                and run.get("head_branch") == tag
                and _parse_workflow_trigger(run.get("event"))
                in (WorkflowTrigger.PUSH, WorkflowTrigger.WORKFLOW_DISPATCH)
            ):
                return run
        if len(rows) < 100:
            return None
    raise ValueError("Release run lookup exceeded 1000 runs; refusing duplicate dispatch")


def handoff(version: str, sha: str) -> WorkflowRunDict | None:
    existing_tag(version, sha)
    # Check both aliases before creating anything, including an orphaned release.
    for alias in (version, f"v{version}"):
        if optional(f"releases/tags/{alias}") is not None:
            print(f"Release {alias} already exists; leaving it immutable")
            return None
    tag = ensure_tag(version, sha)
    run = release_run(tag, sha)
    if run:
        print(f"Auto Release already handed off: {run.get('html_url', '')}")
        return run
    # A default-token tag push cannot trigger Auto Release. Dispatch against the
    # immutable tag ref, so both workflow provenance and checkout pin this SHA.
    run = api(
        f"actions/workflows/{WORKFLOW}/dispatches",
        body={"ref": f"refs/tags/{tag}", "inputs": {"tag": tag}, "return_run_details": True},
    )
    if not run.get("workflow_run_id"):
        raise ValueError("Dispatch did not return a run ID; reconcile before retrying")
    print(f"Auto Release dispatched: {run.get('html_url', '')} (tag {tag}, SHA {sha})")
    return run


def reconcile(event: object, sha: str) -> WorkflowRunDict | None:
    if (
        _parse_workflow_trigger(clud_env.get(EnvKey.GITHUB_EVENT_NAME)) is not WorkflowTrigger.PUSH
        or clud_env.get(EnvKey.GITHUB_REF, "") != "refs/heads/main"
        or not clud_env.flag(EnvKey.CI_VERIFIED)
        or clud_env.get(EnvKey.CANDIDATE_SHA)
    ):
        raise ValueError("Auto-tag requires executed, successful post-merge main CI")
    parsed = parse_push_event(event)
    if (
        not SHA.fullmatch(sha)
        or parsed.after != sha
        or parsed.ref != "refs/heads/main"
        or not SHA.fullmatch(parsed.before)
        or parsed.before == "0" * 40
        or parsed.forced
        or parsed.deleted
    ):
        raise ValueError("Auto-tag requires an existing, non-forced main push range")
    version = changed_version(
        document("Cargo.toml", parsed.before),
        document("Cargo.toml", sha),
        cast(PyprojectDocDict, document("pyproject.toml", sha)),
    )
    if version is None:
        print("Workspace version unchanged; no release handoff")
        return None
    return handoff(version, sha)


def main() -> None:
    event = parse_push_event_file(Path(clud_env.require(EnvKey.GITHUB_EVENT_PATH)))
    reconcile(event, clud_env.require(EnvKey.GITHUB_SHA))


if __name__ == "__main__":
    main()
