"""Exercise the workflow's exact base helper bootstrap against a hostile checkout."""

from __future__ import annotations

import shutil
from pathlib import Path

import pytest
import yaml

from ci import process
from ci.platforms import IS_LINUX
from clud import _env

WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/ci.yml"


def test_verified_jobs_isolate_python_imports() -> None:
    jobs = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]
    assert (
        jobs["cancel-superseded"]["steps"][0]["with"]["ref"]
        == "${{ github.event.merge_group.base_sha }}"
    )
    cancel = jobs["cancel-superseded"]["steps"][-1]
    assert cancel["env"]["BASE_SHA"] == "${{ github.event.merge_group.base_sha }}"
    assert '[[ "$(git rev-parse HEAD)" == "$BASE_SHA" ]]' in cancel["run"]
    for job in ("static", "ci-ok"):
        steps = jobs[job]["steps"]
        bootstrap = next(step for step in steps if step.get("id") == "reviewed-helpers")
        assert (
            bootstrap["env"]["BASE_SHA"]
            == "${{ github.event.pull_request.base.sha || github.event.merge_group.base_sha }}"
        )
        for step in steps:
            script = step.get("run", "")
            if "-m ci." in script:
                assert steps.index(bootstrap) < steps.index(step)
                assert "python -P -m ci." in script
                assert "python -m ci." not in script


@pytest.mark.skipif(not IS_LINUX, reason="Linux workflow runners")
@pytest.mark.parametrize(("job", "event"), [("static", "pull_request"), ("ci-ok", "merge_group")])
def test_planner_uses_base_even_with_candidate_imports(
    tmp_path: Path, job: str, event: str
) -> None:
    steps = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"][job]["steps"]
    script = next(step["run"] for step in steps if step.get("id") == "reviewed-helpers")
    bash = shutil.which("bash")
    assert bash is not None
    candidate = tmp_path / "candidate"
    package = candidate / "ci"
    package.mkdir(parents=True)
    (package / "__init__.py").write_text("", encoding="utf-8")
    planner = package / "ci_plan.py"
    planner.write_text("print('trusted')", encoding="utf-8")
    setup = """
        git init -q
        git add ci
        git -c user.name=test -c user.email=test@example.org -c commit.gpgSign=false commit -qm base
        git rev-parse HEAD
    """
    base = process.run(
        [bash, "-ec", setup], cwd=candidate, capture_output=True, text=True, check=True
    ).stdout.strip()
    planner.write_text("raise RuntimeError('untrusted')", encoding="utf-8")
    (candidate / "sitecustomize.py").write_text("raise SystemExit(9)", encoding="utf-8")
    env_file = tmp_path / "env"
    env = _env.snapshot() | {
        "GITHUB_EVENT_NAME": event,
        "GITHUB_ENV": str(env_file),
        "RUNNER_TEMP": str(tmp_path),
        "GITHUB_WORKSPACE": str(candidate),
        "BASE_SHA": base,
    }
    command = [bash, "-ec", script]
    process.run(command, cwd=candidate, env=_env.child_env(env), check=True)
    key, _, value = env_file.read_text(encoding="utf-8").strip().partition("=")
    assert key == "PYTHONPATH"
    env[key] = value
    result = process.run(
        ["python", "-P", "-m", "ci.ci_plan"],
        cwd=candidate,
        env=_env.child_env(env),
        check=True,
        text=True,
        capture_output=True,
    )
    assert result.stdout.strip() == "trusted"
    env["BASE_SHA"] = ""
    assert process.run(command, cwd=candidate, env=_env.child_env(env), check=False).returncode != 0
