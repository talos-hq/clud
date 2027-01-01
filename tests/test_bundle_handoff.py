"""The bundle upload runs beside the unit suite and its result is collected (#3749)."""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

from ci import bundle_handoff, process
from ci.ci_types import EnvDict
from ci.platforms import IS_WINDOWS
from src.clud import _env as clud_env

REPO_ROOT = Path(__file__).resolve().parents[1]

# Stands in for forge_artifact_transfer.py: waits for `go`, talks, exits as told.
FAKE_TRANSFER = """\
import pathlib, sys, time
deadline = time.monotonic() + 30
while not pathlib.Path("go").exists() and time.monotonic() < deadline:
    time.sleep(0.05)
print("fake transfer", *sys.argv[1:], flush=True)
sys.exit(int(pathlib.Path("exit-code").read_text()))
"""


def _job(tmp_path: Path, exit_code: int, *, archive: bool = True) -> EnvDict:
    (tmp_path / "bundle-archive").mkdir()
    if archive:
        (tmp_path / "bundle-archive" / "bundle.tar.zst").write_bytes(b"bundle")
    scripts = tmp_path / ".github" / "scripts"
    scripts.mkdir(parents=True)
    (scripts / "forge_artifact_transfer.py").write_text(FAKE_TRANSFER, encoding="utf-8")
    (tmp_path / "exit-code").write_text(str(exit_code), encoding="utf-8")
    (tmp_path / "go").touch()
    env = EnvDict(clud_env.snapshot())
    env.update(
        PYTHONPATH=str(REPO_ROOT),
        RUNNER_TEMP=str(tmp_path),
        GITHUB_OUTPUT=str(tmp_path / "output"),
        GITHUB_RUN_ID="11",
        GITHUB_RUN_ATTEMPT="2",
        TARGET="linux-x64",
        STARTED_PID="",
    )
    return env


def _step(tmp_path: Path, env: EnvDict, action: str) -> process.CompletedProcess[str]:
    return process.run(
        [sys.executable, "-m", "ci.bundle_handoff", action],
        cwd=tmp_path,
        env=clud_env.child_env(env),
        capture_output=True,
        text=True,
        timeout=60,
    )


def _output(tmp_path: Path, key: str) -> str:
    """The value of the one `key=value` line a step appended to GITHUB_OUTPUT."""
    lines = (tmp_path / "output").read_text(encoding="utf-8").splitlines()
    [value] = [line.partition("=")[2] for line in lines if line.startswith(f"{key}=")]
    return value


@pytest.mark.skipif(IS_WINDOWS, reason="`start` forks; the step is Linux only")
@pytest.mark.parametrize(("exit_code", "uploaded"), [(0, "true"), (3, "false")])
def test_detached_upload_reports_its_result_and_log(
    tmp_path: Path, exit_code: int, uploaded: str
) -> None:
    env = _job(tmp_path, exit_code)
    (tmp_path / "go").unlink()  # hold the transfer until `start` has returned
    result = _step(tmp_path, env, "start")
    output = f"{result.stdout}{result.stderr}"
    assert result.returncode == 0, output
    # `start` returned before the transfer finished: it runs beside the suite.
    assert not (tmp_path / bundle_handoff.RC_NAME).exists()

    (tmp_path / "go").touch()

    env["STARTED_PID"] = _output(tmp_path, "pid")
    result = _step(tmp_path, env, "finish")
    output = f"{result.stdout}{result.stderr}"
    assert result.returncode == 0, output
    assert "fake transfer handoff --oidc" in output
    assert "--key clud/11/2/bundle-linux-x64.tar" in output
    assert "--path bundle.tar.zst" in output
    assert _output(tmp_path, "uploaded") == uploaded
    assert ("::warning::" in output) is (exit_code != 0)


@pytest.mark.parametrize(("exit_code", "uploaded"), [(0, "true"), (3, "false")])
def test_finish_without_a_started_upload_uploads_itself(
    tmp_path: Path, exit_code: int, uploaded: str
) -> None:
    env = _job(tmp_path, exit_code)
    result = _step(tmp_path, env, "finish")
    output = f"{result.stdout}{result.stderr}"
    assert result.returncode == 0, output
    assert _output(tmp_path, "uploaded") == uploaded


def test_finish_fails_when_there_is_no_bundle(tmp_path: Path) -> None:
    env = _job(tmp_path, 0, archive=False)
    result = _step(tmp_path, env, "finish")
    assert result.returncode == 1
    assert "No bundle archive files found" in result.stdout
    assert not (tmp_path / "output").exists()
