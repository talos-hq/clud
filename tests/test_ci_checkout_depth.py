"""Exercise the CI mode comparison graph on real shallow Git clones."""

from __future__ import annotations

from pathlib import Path

import pytest
import yaml

from ci import process
from ci.platforms import IS_LINUX
from clud import _env

WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/ci.yml"


def test_depth_is_bounded_only_for_public_same_repo_prs_to_main() -> None:
    jobs = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]
    checkout = jobs["static"]["steps"][0]["with"]
    assert checkout["filter"] == "blob:none"
    assert checkout["fetch-depth"] == (
        "${{ github.event_name == 'pull_request' && !github.event.repository.private"
        " && github.event.pull_request.head.repo.full_name == github.repository"
        " && github.event.pull_request.base.ref == 'main' && 12 || 0 }}"
    )
    assert jobs["ci-ok"]["steps"][0]["with"]["fetch-depth"] == 0


_SETUP = """
git init -q -b main upstream
git -C upstream config user.email test@example.org
git -C upstream config user.name test
git -C upstream config commit.gpgsign false
git -C upstream config uploadpack.allowfilter true
for i in {1..14}; do git -C upstream commit -qm "main $i" --allow-empty; done
git -C upstream switch -qc candidate
echo change >upstream/pr
git -C upstream add pr
git -C upstream commit -qm change
if [[ "$CASE" == long ]]; then
  for i in {1..13}; do git -C upstream commit -qm "extra $i" --allow-empty; done
fi
git -C upstream switch -q main
if [[ "$CASE" == diverged || "$CASE" == updated ]]; then
  echo upstream >upstream/base
  git -C upstream add base
  git -C upstream commit -qm advance
fi
if [[ "$CASE" == updated ]]; then
  git -C upstream switch -q candidate
  git -C upstream merge --quiet --no-edit main
fi
export HEAD_SHA=$(git -C upstream rev-parse candidate)
export BASE_SHA=$(git -C upstream rev-parse main)
if [[ "$CASE" == untrusted ]]; then BASE_SHA=$HEAD_SHA; fi
git clone --quiet --depth=12 --filter=blob:none -b candidate "file://$PWD/upstream" clone
cd clone
"""


@pytest.mark.skipif(not IS_LINUX, reason="Linux workflow runners")
@pytest.mark.parametrize("case", ["short", "long", "diverged", "updated", "untrusted"])
def test_reviewed_diff_uses_exact_history(tmp_path: Path, case: str) -> None:
    steps = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]["static"]["steps"]
    diff = next(step["run"] for step in steps if step.get("name", "").startswith("List the pull"))
    env = _env.snapshot() | {
        "CASE": case,
        "GITHUB_EVENT_NAME": "pull_request",
        "GITHUB_ENV": str(tmp_path / "env"),
        "RUNNER_TEMP": str(tmp_path),
        "GITHUB_REPOSITORY": "example/repo",
        "GIT_ALLOW_PROTOCOL": "file",
    }
    result = process.run(
        ["bash", "-ec", _SETUP + diff],
        cwd=tmp_path,
        env=_env.child_env(env),
        check=False,
        capture_output=True,
        text=True,
    )
    paths = tmp_path / "changed-files.txt"
    if case == "untrusted":
        assert result.returncode != 0
        assert not paths.exists()
        return
    assert result.returncode == 0, result.stderr
    assert paths.read_text(encoding="utf-8") == "pr\n"
    assert (tmp_path / "clone/.git/shallow").exists() == (case == "short")
