"""Release preflight tag/version validation (extracted from auto-release.yml)."""

from __future__ import annotations

import json
import os
import sys
from dataclasses import dataclass
from pathlib import Path

import tomllib

from ci import process


def _git_output(argv: list[str]) -> str:
    res = process.run(argv, capture_output=True, text=True, check=True, timeout=30)
    return (res.stdout or "").strip()


def _write_outputs(out_path: str, values: dict[str, str]) -> None:
    with Path(out_path).open("a", encoding="utf-8") as fh:
        for key, value in values.items():
            fh.write(f"{key}={value}\n")


def _read_workspace_version() -> str:
    cargo = tomllib.loads(Path("Cargo.toml").read_text(encoding="utf-8"))
    pyproject = tomllib.loads(Path("pyproject.toml").read_text(encoding="utf-8"))
    workspace_version = cargo["workspace"]["package"]["version"]
    project_version = pyproject["project"]["version"]
    if workspace_version != project_version:
        sys.exit(
            f"Version mismatch: Cargo.toml workspace={workspace_version}, "
            f"pyproject.toml project={project_version}"
        )
    return str(workspace_version)


@dataclass(frozen=True)
class ResolvedTag:
    raw_tag: str
    checkout_ref: str


def _resolve_raw_tag(env: dict[str, str], version: str) -> ResolvedTag:
    event_name = env["GITHUB_EVENT_NAME"]
    ref_type = env.get("GITHUB_REF_TYPE", "")
    if event_name == "push" and ref_type == "tag":
        raw_tag = env["GITHUB_REF_NAME"]
        checkout_ref = raw_tag
    else:
        raw_tag = env.get("RAW_TAG", "").strip() or version
        checkout_ref = env.get("GITHUB_SHA", "")

    if event_name == "workflow_dispatch" and ref_type == "tag":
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
            data = json.loads(result.stdout)
            if data.get("published_at"):
                if (
                    resume_run_id
                    and candidate == raw_tag
                    and data.get("prerelease") is True
                    and not data.get("draft")
                ):
                    continue
                sys.exit(
                    f"Release {candidate} is already published at "
                    f"{data['published_at']} -- refusing to re-publish."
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
