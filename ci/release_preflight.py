"""Release preflight tag/version validation (extracted from auto-release.yml)."""

from __future__ import annotations

import json
import os
import sys
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

import tomllib

from ci import process
from ci.release_wire import WorkflowEvent, parse_required_str, parse_workflow_event


def _git_output(argv: list[str]) -> str:
    res = process.run(argv, capture_output=True, text=True, check=True, timeout=30)
    return (res.stdout or "").strip()


def _write_outputs(out_path: str, values: dict[str, str]) -> None:
    with Path(out_path).open("a", encoding="utf-8") as fh:
        for key, value in values.items():
            fh.write(f"{key}={value}\n")


def parse_cargo_version(text: str) -> str:
    """Read `[workspace.package].version` from Cargo.toml."""
    return parse_required_str(
        tomllib.loads(text)["workspace"]["package"]["version"], "Cargo.toml workspace version"
    )


def parse_project_version(text: str) -> str:
    """Read `[project].version` from pyproject.toml."""
    return parse_required_str(
        tomllib.loads(text)["project"]["version"], "pyproject.toml project version"
    )


def _read_workspace_version() -> str:
    workspace_version = parse_cargo_version(Path("Cargo.toml").read_text(encoding="utf-8"))
    project_version = parse_project_version(Path("pyproject.toml").read_text(encoding="utf-8"))
    if workspace_version != project_version:
        sys.exit(
            f"Version mismatch: Cargo.toml workspace={workspace_version}, "
            f"pyproject.toml project={project_version}"
        )
    return workspace_version


@dataclass(frozen=True)
class ResolvedTag:
    raw_tag: str
    checkout_ref: str


class RefType(Enum):
    TAG = "tag"
    OTHER = "other"


def parse_ref_type(raw: str) -> RefType:
    """Classify `GITHUB_REF_TYPE`; branches and an unset value are not tags."""
    return RefType.TAG if raw == RefType.TAG.value else RefType.OTHER


@dataclass(frozen=True)
class PublishedRelease:
    """Publication facts of an existing GitHub Release."""

    published_at: str
    prerelease: bool
    draft: bool


def parse_published_release(raw: str) -> PublishedRelease:
    """Decode a `gh api` release response; a draft has an empty `published_at`."""
    doc: object = json.loads(raw)
    if not isinstance(doc, Mapping):
        raise ValueError("release payload must be a mapping")
    return PublishedRelease(
        published_at=str(doc.get("published_at") or ""),
        prerelease=doc.get("prerelease") is True,
        draft=bool(doc.get("draft")),
    )


def _resolve_raw_tag(env: dict[str, str], version: str) -> ResolvedTag:
    event = parse_workflow_event(env["GITHUB_EVENT_NAME"])
    ref_type = parse_ref_type(env.get("GITHUB_REF_TYPE", ""))
    if event is WorkflowEvent.PUSH and ref_type is RefType.TAG:
        raw_tag = env["GITHUB_REF_NAME"]
        checkout_ref = raw_tag
    else:
        raw_tag = env.get("RAW_TAG", "").strip() or version
        checkout_ref = env.get("GITHUB_SHA", "")

    if event is WorkflowEvent.WORKFLOW_DISPATCH and ref_type is RefType.TAG:
        if raw_tag != env["GITHUB_REF_NAME"]:
            sys.exit("Dispatch tag input must equal the selected tag ref")
        checkout_ref = raw_tag
    return ResolvedTag(raw_tag=raw_tag, checkout_ref=checkout_ref)


def _check_not_already_published(
    repo: str, raw_tag: str, normalized: str, resume_run_id: str
) -> None:
    seen: set[str] = set()
    for candidate in (raw_tag, normalized, f"v{normalized}"):
        if not candidate or candidate in seen:
            continue
        seen.add(candidate)
        result = process.run(
            ["gh", "api", f"repos/{repo}/releases/tags/{candidate}"],
            capture_output=True,
            text=True,
            check=False,
            timeout=60,
        )
        if result.returncode == 0 and (result.stdout or "").strip():
            release = parse_published_release(str(result.stdout))
            if release.published_at:
                if (
                    resume_run_id
                    and candidate == raw_tag
                    and release.prerelease
                    and not release.draft
                ):
                    continue
                sys.exit(
                    f"Release {candidate} is already published at "
                    f"{release.published_at} -- refusing to re-publish."
                )


def main() -> int:
    env = dict(os.environ)
    version = _read_workspace_version()
    resolved = _resolve_raw_tag(env, version)
    raw_tag, checkout_ref = resolved.raw_tag, resolved.checkout_ref
    candidate_sha = _git_output(["git", "rev-parse", "HEAD"])
    out_path = env["GITHUB_OUTPUT"]

    from src.clud import _env as clud_env
    from src.clud._env import EnvKey

    if clud_env.flag(EnvKey.NOTARIZE_ONLY, env):
        if env.get("RAW_TAG", "").strip() or env.get("RESUME_RUN_ID", "").strip():
            sys.exit("notarize_only takes no tag or resume_run_id")
        _write_outputs(
            out_path,
            {
                "checkout_ref": candidate_sha,
                "candidate_sha": candidate_sha,
                "release_tag": f"notarize-proof-{version}",
                "version": version,
                "artifact_run": env["GITHUB_RUN_ID"],
            },
        )
        print(f"notarize_only proof run of {candidate_sha} (version {version})")
        return 0

    existing_tag = process.run(
        ["git", "rev-parse", "--verify", f"refs/tags/{raw_tag}^{{commit}}"],
        capture_output=True,
        text=True,
        check=False,
        timeout=30,
    )
    existing_sha = (existing_tag.stdout or "").strip()
    resume_run_id = env.get("RESUME_RUN_ID", "").strip()
    artifact_run = env["GITHUB_RUN_ID"]
    if resume_run_id:
        from ci import release_resume

        if existing_tag.returncode != 0:
            sys.exit("Recovery requires the unchanged original tag")
        release_resume.validate_run(resume_run_id, raw_tag, existing_sha)
        release_resume.validate_harness(existing_sha, candidate_sha)
        candidate_sha = existing_sha
        checkout_ref = existing_sha
        artifact_run = resume_run_id

    if existing_tag.returncode == 0 and existing_sha != candidate_sha and not resume_run_id:
        sys.exit(f"Tag {raw_tag!r} points to a different candidate SHA")

    normalized = raw_tag[1:] if raw_tag.startswith("v") else raw_tag
    if normalized != version:
        sys.exit(
            f"Tag {raw_tag!r} does not match workspace version {version!r}. "
            "Bump Cargo.toml [workspace.package].version and pyproject.toml "
            "[project].version, commit, and re-tag."
        )

    _check_not_already_published(env["GITHUB_REPOSITORY"], raw_tag, normalized, resume_run_id)
    _write_outputs(
        out_path,
        {
            "checkout_ref": checkout_ref,
            "candidate_sha": candidate_sha,
            "release_tag": raw_tag,
            "version": version,
            "artifact_run": artifact_run,
        },
    )
    print(f"Resolved release tag={raw_tag} version={version} ref={checkout_ref}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
