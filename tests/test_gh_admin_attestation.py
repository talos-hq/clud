"""Exercise the gh shim against real Git commits and the prooft CLI."""

from __future__ import annotations

import base64
import json
import os
import sys
from dataclasses import dataclass
from pathlib import Path

import pytest
from prooft import Repo

from ci.ci_types import EnvDict
from ci.platforms import IS_WINDOWS
from tests import process
from tests.test_gh_shim import _alias, _no_session, _session

pytestmark = pytest.mark.skipif(IS_WINDOWS, reason="POSIX recording gh fixture")

POLICY = """version: 1
mode: shadow
lanes:
  lint:
    inputs: ["source.txt"]
gates:
  rust/x86_64-unknown-linux-gnu/clippy: {lane: lint}
jobs:
  ci.yml:lint: [rust/x86_64-unknown-linux-gnu/clippy]
"""
GATE = "rust/x86_64-unknown-linux-gnu/clippy"
PR_URL = "https://github.com/example/project/pull/7"


def _git(repo: Path, *args: str) -> str:
    return process.run(
        ["git", "-C", str(repo), *args],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()


@dataclass(frozen=True)
class _MergeWorld:
    alias: Path
    repo: Path
    env: EnvDict


@pytest.fixture(params=[False, True], ids=["standalone", "session"])
def merge_world(tmp_path: Path, request: pytest.FixtureRequest) -> _MergeWorld:
    alias = _alias(tmp_path)
    repo = tmp_path / "repo"
    repo.mkdir()
    _git(repo, "init")
    _git(repo, "config", "user.name", "Test")
    _git(repo, "config", "user.email", "test@example.org")
    _git(repo, "config", "uploadpack.allowFilter", "true")
    (repo / "ci-attestations.yml").write_text(POLICY, encoding="utf-8")
    (repo / "source.txt").write_text("source\n", encoding="utf-8")
    _git(repo, "add", ".")
    _git(repo, "commit", "-m", "base")
    base = _git(repo, "rev-parse", "HEAD")
    _git(repo, "commit", "--allow-empty", "-m", "candidate")

    real = tmp_path / "real" / "gh"
    real.parent.mkdir()
    real.write_text(
        "#!/bin/sh\n"
        'if [ "$1" = --admin=true ]; then shift; fi\n'
        'case "$1 $2" in\n'
        '  "pr view") printf "%s\\n" "$TEST_PR_JSON" ;;\n'
        '  "api --hostname") printf "%s\\n" "$TEST_POLICY" ;;\n'
        '  "pr merge") printf "%s\\n" "$@" > "$TEST_MERGE_ARGS" ;;\n'
        "  *) exit 64 ;;\n"
        "esac\n",
        encoding="utf-8",
    )
    real.chmod(0o755)
    env = _no_session(os.environ.copy())
    env.update(
        PATH=os.pathsep.join(
            (
                str(alias.parent),
                str(real.parent),
                str(Path(sys.executable).parent),
                env.get("PATH", ""),
            )
        ),
        GIT_CONFIG_COUNT="1",
        GIT_CONFIG_KEY_0=f"url.{repo.as_uri()}.insteadOf",
        GIT_CONFIG_VALUE_0="https://github.com/example/project",
        GIT_ALLOW_PROTOCOL="file",
        TEST_BASE=base,
        TEST_POLICY=base64.b64encode(POLICY.encode()).decode(),
        TEST_MERGE_ARGS=str(tmp_path / "merge-args"),
    )
    if request.param:
        env.update(_session(alias))
        env["CLUD_GH_SHIM_TARGET"] = str(real)
    return _MergeWorld(alias=alias, repo=repo, env=env)


def _publish(repo: Path, env: dict[str, str], *, raced: bool = False) -> str:
    sha = _git(repo, "rev-parse", "HEAD")
    fetched = env["TEST_BASE"] if raced else sha
    _git(repo, "update-ref", "refs/pull/7/head", fetched)
    env["TEST_PR_JSON"] = json.dumps(
        dict(number=7, url=PR_URL, headRefOid=sha, baseRefOid=env["TEST_BASE"])
    )
    return sha


@pytest.mark.parametrize("scenario", ["attested", "skip", "non_admin"])
def test_allowed_merge(merge_world: _MergeWorld, scenario: str) -> None:
    alias, repo, env = merge_world.alias, merge_world.repo, merge_world.env
    args = ["pr", "merge", "7", "--merge"]
    if scenario != "non_admin":
        args.append("--admin")
    if scenario == "attested":
        Repo(repo).stamp([GATE])
        args[:0] = ["-Rexample/project"]
    if scenario == "skip":
        args.append("--skip-attestation")
    sha = _publish(repo, env)

    result = process.run(
        [str(alias), *args],
        env=env,
        cwd=repo,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == 0, result.stderr
    forwarded = Path(env["TEST_MERGE_ARGS"]).read_text(encoding="utf-8").splitlines()
    if scenario == "non_admin":
        assert forwarded == args
        return
    assert forwarded[:3] == ["pr", "merge", PR_URL]
    if scenario == "attested":
        assert forwarded[forwarded.index("--repo") + 1] == "example/project"
    assert "--skip-attestation" not in forwarded
    assert forwarded[forwarded.index("--match-head-commit") + 1] == sha
    assert ("WARNING" in result.stderr) == (scenario == "skip")


@pytest.mark.parametrize(
    "scenario", ["unattested", "wrong_tree", "raced", "stale_pin", "prefix_admin"]
)
def test_refused_merge(merge_world: _MergeWorld, scenario: str) -> None:
    alias, repo, env = merge_world.alias, merge_world.repo, merge_world.env
    if scenario == "wrong_tree":
        Repo(repo).stamp([GATE])
        (repo / "README.md").write_text("changed outside the lane inputs\n", encoding="utf-8")
        _git(repo, "add", "README.md")
        _git(repo, "commit", "--amend", "--no-edit")
        assert Repo(repo).verify().valid == (GATE,)
    sha = _publish(repo, env, raced=scenario == "raced")
    args = ["pr", "merge", "7", "--merge", "--admin"]
    if scenario == "prefix_admin":
        args = ["--admin=true", *args[:-1]]
    if scenario == "stale_pin":
        args.extend(("--match-head-commit", env["TEST_BASE"]))

    result = process.run(
        [str(alias), *args],
        env=env,
        cwd=repo,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode != 0
    assert not Path(env["TEST_MERGE_ARGS"]).exists()
    if scenario == "stale_pin":
        assert "differs from --match-head-commit" in result.stderr
        return
    assert (
        f"PR #7 head {sha} is not attested; run ./push (prooft) or pass --admin --skip-attestation"
    ) in result.stderr
    if scenario == "raced":
        assert "head changed during verification" in result.stderr
