"""Crush launch policy through the real clud CLI and a recording fake `crush`.

The fake sits on PATH, so clud never downloads the pinned archive here.
"""

from __future__ import annotations

import json
import os
import tempfile
from pathlib import Path

import pytest

from ci.platforms import IS_WINDOWS
from clud import _env
from tests import process
from tests.metered_consent import consent_for

pytestmark = [
    pytest.mark.integration,
    pytest.mark.skipif(IS_WINDOWS, reason="recording harness uses a POSIX script"),
]

FAKE = """#!/usr/bin/env python
import json, os, sys
if '--version' in sys.argv:
    print('crush version v1.2.1')
else:
    with open(os.environ['CRUSH_RECORD'], 'w', encoding='utf-8') as handle:
        json.dump({'argv': sys.argv[1:]}, handle)
    print('CRUSH_LAUNCHED')
"""


@pytest.fixture
def crush_env(tmp_path: Path):
    env = _env.snapshot()
    home = tmp_path / "home"
    home.mkdir()
    binary_dir = tmp_path / "bin"
    binary_dir.mkdir()
    executable = binary_dir / "crush"
    executable.write_text(FAKE, encoding="utf-8")
    executable.chmod(0o755)
    env.update(
        {
            "HOME": str(home),
            "USERPROFILE": str(home),
            "CLUD_NO_UNLOCK": "1",
            "CLUD_HOOK_HOME": str(home),
            "SOLDR_BROKER_AUTOSPAWN": "0",
            "XDG_CONFIG_HOME": str(home / "config"),
            "XDG_STATE_HOME": str(home / "state"),
            "XDG_CACHE_HOME": str(home / "cache"),
            "XDG_DATA_HOME": str(home / "data"),
            "PATH": str(binary_dir) + os.pathsep + env["PATH"],
            "CRUSH_RECORD": str(tmp_path / "record.json"),
            "CLUD_INTEGRATION_TESTS": "1",
        }
    )
    return env


def _run(clud: Path, env: dict[str, str], *args: str):
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as temp_dir:
        cwd = Path(temp_dir) / "cwd"
        cwd.mkdir()
        return process.run(
            [str(clud), "--crush", *args],
            env=_env.child_env(consent_for(env, args)),
            capture_output=True,
            text=True,
            timeout=60,
            cwd=cwd,
        )


def test_headless_prompt_runs_crush_run_with_the_prompt_after_double_dash(
    clud_binary: Path, crush_env
) -> None:
    result = _run(clud_binary, crush_env, "--prompt=-hello")
    assert result.returncode == 0, result.stdout + result.stderr
    record = json.loads(Path(crush_env["CRUSH_RECORD"]).read_text(encoding="utf-8"))
    assert record["argv"] == ["run", "--yolo", "--", "-hello"]


def test_native_passthrough_sits_before_the_prompt_separator(
    clud_binary: Path, crush_env
) -> None:
    result = _run(clud_binary, crush_env, "-p", "hi", "--", "--native-flag")
    assert result.returncode == 0, result.stdout + result.stderr
    record = json.loads(Path(crush_env["CRUSH_RECORD"]).read_text(encoding="utf-8"))
    assert record["argv"] == ["run", "--yolo", "--native-flag", "--", "hi"]


def test_dry_run_without_crush_on_path_downloads_nothing(
    clud_binary: Path, crush_env
) -> None:
    # Keep the fake out of PATH: a dry run must name the bare `crush` and
    # must not fetch, unpack or create anything under the managed harness dir.
    env = dict(crush_env)
    env["PATH"] = os.pathsep.join(
        entry
        for entry in env["PATH"].split(os.pathsep)
        if Path(entry, "crush").exists() is False
    )
    result = _run(clud_binary, env, "--dry-run", "-p", "hi")
    assert result.returncode == 0, result.stdout + result.stderr
    assert "crush" in (result.stdout + result.stderr)
    assert not Path(env["HOME"], ".clud", "harnesses").exists()


def test_safe_with_a_headless_prompt_is_refused(clud_binary: Path, crush_env) -> None:
    result = _run(clud_binary, crush_env, "--safe", "-p", "hi")
    assert result.returncode != 0
    assert "--safe" in result.stdout + result.stderr
    assert not Path(crush_env["CRUSH_RECORD"]).exists()
