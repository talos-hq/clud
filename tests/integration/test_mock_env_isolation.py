"""Regression tests for mock_env network and MCP venv isolation (#3406)."""

from __future__ import annotations

import json
import os
import stat
import sys
import tempfile
from pathlib import Path

import pytest

from tests import process
from tests.integration._daemon_helpers import copy_launcher

pytestmark = pytest.mark.integration


def test_mock_env_sets_offline_manifest_and_mcp_bridge_isolation(
    mock_env: dict[str, str],
) -> None:
    assert mock_env.get("CLUD_MODEL_MANIFEST") == "0"
    assert mock_env.get("CLUD_SERVER_SETTINGS") == "0"
    bridge_py = mock_env.get("CLUD_MCP_BRIDGE_PYTHON")
    assert bridge_py, f"CLUD_MCP_BRIDGE_PYTHON missing: {bridge_py!r}"
    assert Path(bridge_py).is_file(), f"unexpected CLUD_MCP_BRIDGE_PYTHON={bridge_py!r}"


def test_mock_env_launch_never_runs_mcp_venv_install_or_manifest_fetch(
    clud_binary: Path,
    mock_env: dict[str, str],
    tmp_path: Path,
) -> None:
    """Copying `clud` to a temp dir under `mock_env` must not run `uv pip install mcp`
    or fetch remote `models-manifest.json`."""
    trap_dir = tmp_path / "trap-bin"
    trap_dir.mkdir()
    marker = tmp_path / "uv-invocations.log"

    if sys.platform == "win32":
        trap_uv = trap_dir / "uv.cmd"
        trap_uv.write_text(
            f'@echo off\r\necho %* >> "{marker}"\r\nexit /b 99\r\n',
            encoding="utf-8",
        )
    else:
        trap_uv = trap_dir / "uv"
        trap_uv.write_text(
            f'#!/bin/sh\necho "$@" >> "{marker}"\nexit 99\n',
            encoding="utf-8",
        )
        trap_uv.chmod(trap_uv.stat().st_mode | stat.S_IEXEC)

    env = dict(mock_env)
    env["PATH"] = str(trap_dir) + os.pathsep + env["PATH"]

    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as temp_dir:
        launch = Path(temp_dir) / clud_binary.name
        copy_launcher(clud_binary, launch)
        cwd = Path(temp_dir) / "cwd"
        cwd.mkdir()

        # 1. Claude launch: must use CLUD_MCP_BRIDGE_PYTHON and never build a bridge venv.
        dry = process.run(
            [str(launch), "--dry-run", "--no-daemon", "-p", "hello"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
            cwd=cwd,
        )
        assert dry.returncode == 0, dry.stderr
        plan = json.loads(dry.stdout)
        mcp_args = [a for a in plan["command"] if a.startswith("--mcp-config=")]
        assert mcp_args, plan["command"]
        clud_server = json.loads(mcp_args[0].split("=", 1)[1])["mcpServers"]["clud"]
        assert clud_server["command"] == mock_env["CLUD_MCP_BRIDGE_PYTHON"]

        result = process.run(
            [str(launch), "--no-daemon", "-p", "hello", "--", "--mock-exit", "0"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
            cwd=cwd,
        )
        assert result.returncode == 0, result.stderr

        # 2. Codex launch without --model: must not attempt remote models-manifest.json fetch.
        codex_dry = process.run(
            [str(launch), "--dry-run", "--codex", "--no-daemon", "-p", "hello"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
            cwd=cwd,
        )
        assert codex_dry.returncode == 0, codex_dry.stderr

    home = Path(mock_env["HOME"])
    attempt_file = home / ".clud" / "cache" / "models" / "manifest.json.last-attempt"
    assert not attempt_file.exists(), (
        "mock_env should disable remote models-manifest.json fetches"
    )
    bridge_state = home / ".clud" / "state" / "mcp-bridge"
    venv_dirs = list(bridge_state.glob("venv-*")) if bridge_state.is_dir() else []
    assert not venv_dirs, f"unexpected MCP bridge venv created: {venv_dirs}"

    if marker.exists():
        invocations = marker.read_text(encoding="utf-8").splitlines()
        bad = [
            line
            for line in invocations
            if "pip install" in line or line.startswith("venv ") or "mcp>=" in line
        ]
        assert not bad, f"uv tried to materialize MCP bridge venv under mock_env: {bad}"
