"""End-to-end integration tests for `#3055`: bounded board lease registration
and release for foreground Antigravity (`clud --antigravity`) and centralized
daemon sessions (`CLUD_EXPERIMENTAL_DAEMON=1`).
"""

from __future__ import annotations

import json
import os
import time
import urllib.request
from pathlib import Path

import pytest

from ci.ci_types import EnvDict
from ci.platforms import IS_WINDOWS
from tests import process
from tests._timeouts import scaled_deadline, scaled_urlopen

from ._daemon_helpers import copy_launcher, daemon_env

pytestmark = pytest.mark.integration


def _make_git_repo(root: Path, branch: str = "main", slug: str = "talos-hq/clud") -> Path:
    git_dir = root / ".git"
    git_dir.mkdir(parents=True, exist_ok=True)
    (git_dir / "HEAD").write_text(f"ref: refs/heads/{branch}\n", encoding="utf-8")
    (git_dir / "config").write_text(
        f'[remote "origin"]\n\turl = https://github.com/{slug}.git\n',
        encoding="utf-8",
    )
    return root


def _daemon_request(state_dir: Path, path: str, payload: dict | None = None) -> dict:
    info = json.loads((state_dir / "daemon.json").read_text(encoding="utf-8"))
    headers = {"Authorization": f"Bearer {info['api_token']}"}
    data = None
    method = "GET"
    if payload is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(payload).encode("utf-8")
        method = "POST"
    req = urllib.request.Request(
        f"http://127.0.0.1:{info['dashboard_port']}{path}",
        data=data,
        headers=headers,
        method=method,
    )
    with scaled_urlopen(req, timeout=10) as resp:
        return json.loads(resp.read())


def _wait_card_state(state_dir: Path, agent_id: str, expected: str, timeout: float = 15.0) -> dict:
    deadline = scaled_deadline(timeout)
    last = None
    while time.monotonic() < deadline:
        listing = _daemon_request(state_dir, "/v1/board/agents")
        by_id = {c["id"]: c for c in listing["agents"]}
        if agent_id in by_id:
            last = by_id[agent_id]
            if last.get("state") == expected:
                return last
        time.sleep(0.1)
    raise AssertionError(f"card {agent_id} never reached state={expected!r}; last={last}")


def _wait_file(path: Path, timeout: float = 20.0) -> None:
    deadline = scaled_deadline(timeout)
    while time.monotonic() < deadline:
        if path.is_file():
            return
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {path}")


def _clean_board_env(base: dict[str, str], state_dir: Path, home: Path) -> EnvDict:
    env = daemon_env(base, state_dir)
    home.mkdir(parents=True, exist_ok=True)
    env["HOME"] = str(home)
    env["USERPROFILE"] = str(home)
    for key in (
        "MOCK_AGENT_BOARD",
        "CLUD_EXPERIMENTAL_DAEMON",
        "IN_CLUD",
        "CLUD_SESSION_ID",
        "CLUD_BOARD_ID",
        "CLUD_BOARD_OWNER",
        "CLUD_BOARD_PARENT",
    ):
        env.pop(key, None)
    return env


def test_foreground_antigravity_registers_active_lease_and_releases_on_exit(
    clud_binary: Path,
    mock_agent_binary: Path,
    mock_env: dict[str, str],
    tmp_path: Path,
) -> None:
    repo = _make_git_repo(tmp_path / "agy-repo")
    state_dir = tmp_path / "daemon-state"
    env = _clean_board_env(mock_env, state_dir, tmp_path / "home")

    agy_bin_dir = tmp_path / "agy-bin"
    agy_bin_dir.mkdir()
    agy_name = "agy.exe" if IS_WINDOWS else "agy"
    copy_launcher(mock_agent_binary, agy_bin_dir / agy_name)
    env["PATH"] = str(agy_bin_dir) + os.pathsep + env.get("PATH", "")

    started = process.run(
        [str(clud_binary), "daemon", "restart"],
        capture_output=True,
        text=True,
        timeout=60,
        env=env,
    )
    assert started.returncode == 0, started.stderr

    started_marker = tmp_path / "agy.started"
    gate_file = tmp_path / "agy.gate"
    agy_env = {**env, "CLUD_BOARD_ID": "agy-fg-1"}

    proc = None
    try:
        proc = process.Popen(
            [
                str(clud_binary),
                "--antigravity",
                "-p",
                "work on repo",
                "--",
                "--mock-started-file",
                str(started_marker),
                "--mock-wait-for-file",
                str(gate_file),
            ],
            cwd=str(repo),
            env=agy_env,
            stdout=process.PIPE,
            stderr=process.PIPE,
            text=True,
        )
        _wait_file(started_marker)
        active = _wait_card_state(state_dir, "agy-fg-1", "active", timeout=10.0)
        assert active["kind"] == "antigravity"
        assert Path(active["worktree"]).resolve() == repo.resolve()

        # Nested `clud` inside foreground Antigravity inherits IN_CLUD=1 +
        # CLUD_BOARD_ID=agy-fg-1 + CLUD_BOARD_OWNER=agy-fg-1; it must mint its
        # own child card and NEVER release agy-fg-1's active lease.
        nested_env = {
            **env,
            "IN_CLUD": "1",
            "CLUD_BOARD_ID": "agy-fg-1",
            "CLUD_BOARD_OWNER": "agy-fg-1",
            "CLUD_SESSION_ID": "agy-fg-1",
        }
        nested = process.run(
            [str(clud_binary), "--codex", "-p", "nested inside agy"],
            cwd=str(repo),
            capture_output=True,
            text=True,
            timeout=30,
            env=nested_env,
        )
        assert nested.returncode == 0, nested.stderr
        assert _wait_card_state(state_dir, "agy-fg-1", "active", timeout=5.0)["state"] == "active"

        children = _daemon_request(state_dir, "/v1/board/agents?parent=agy-fg-1")["agents"]
        assert len(children) == 1
        assert children[0]["id"] != "agy-fg-1"
        assert children[0]["state"] == "idle"

        # Release gate so foreground Antigravity exits and transitions to idle.
        gate_file.write_text("go\n", encoding="utf-8")
        _out, err = proc.communicate(timeout=30)
        assert proc.returncode == 0, err
        idle = _wait_card_state(state_dir, "agy-fg-1", "idle", timeout=10.0)
        assert idle["lease_remaining_ms"] == 0
    finally:
        if proc is not None and proc.poll() is None:
            gate_file.write_text("go\n", encoding="utf-8")
            proc.kill()
            proc.wait(timeout=10)
        process.run(
            [str(clud_binary), "daemon", "stop"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )


def test_centralized_daemon_session_registers_active_lease_and_releases_on_exit(
    clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
) -> None:
    repo = _make_git_repo(tmp_path / "cen-repo")
    state_dir = tmp_path / "daemon-state"
    env = _clean_board_env(mock_env, state_dir, tmp_path / "home")

    started = process.run(
        [str(clud_binary), "daemon", "restart"],
        capture_output=True,
        text=True,
        timeout=60,
        env=env,
    )
    assert started.returncode == 0, started.stderr

    started_marker = tmp_path / "cen.started"
    gate_file = tmp_path / "cen.gate"
    cen_env = {**env, "CLUD_EXPERIMENTAL_DAEMON": "1", "CLUD_BOARD_ID": "cen-worker-1"}

    proc = None
    try:
        proc = process.Popen(
            [
                str(clud_binary),
                "--claude",
                "-p",
                "centralized task",
                "--",
                "--mock-started-file",
                str(started_marker),
                "--mock-wait-for-file",
                str(gate_file),
            ],
            cwd=str(repo),
            env=cen_env,
            stdout=process.PIPE,
            stderr=process.PIPE,
            text=True,
        )
        _wait_file(started_marker)
        active = _wait_card_state(state_dir, "cen-worker-1", "active", timeout=10.0)
        assert active["kind"] == "claude"
        assert Path(active["worktree"]).resolve() == repo.resolve()

        # Release gate so centralized worker child exits and releases its lease.
        gate_file.write_text("go\n", encoding="utf-8")
        _out, err = proc.communicate(timeout=30)
        assert proc.returncode == 0, err
        idle = _wait_card_state(state_dir, "cen-worker-1", "idle", timeout=10.0)
        assert idle["lease_remaining_ms"] == 0

        # Nested centralized daemon session must mint its own child id under
        # parent and NEVER release the parent's active lease on exit.
        _daemon_request(
            state_dir,
            "/v1/board/agents",
            {
                "id": "cen-parent",
                "cwd": str(repo),
                "working_on": "holding repo",
                "active": True,
            },
        )
        nested_cen_env = {
            **env,
            "CLUD_EXPERIMENTAL_DAEMON": "1",
            "IN_CLUD": "1",
            "CLUD_BOARD_ID": "cen-parent",
            "CLUD_BOARD_OWNER": "cen-parent",
        }
        nested = process.run(
            [str(clud_binary), "--claude", "-p", "nested centralized task"],
            cwd=str(repo),
            capture_output=True,
            text=True,
            timeout=60,
            env=nested_cen_env,
        )
        assert nested.returncode == 0, nested.stderr
        assert _wait_card_state(state_dir, "cen-parent", "active", timeout=5.0)["state"] == "active"
        children = _daemon_request(state_dir, "/v1/board/agents?parent=cen-parent")["agents"]
        assert len(children) == 1
        assert children[0]["id"] != "cen-parent"
        assert children[0]["state"] == "idle"

        # Detached session killed via `clud kill` releases its board lease immediately.
        kill_started = tmp_path / "detach.started"
        kill_gate = tmp_path / "detach.gate"
        detach = process.run(
            [
                str(clud_binary),
                "--claude",
                "--detach",
                "-p",
                "detached kill test",
                "--",
                "--mock-started-file",
                str(kill_started),
                "--mock-wait-for-file",
                str(kill_gate),
            ],
            cwd=str(repo),
            capture_output=True,
            text=True,
            timeout=30,
            env={**env, "CLUD_BOARD_ID": "detached-kill-1"},
        )
        assert detach.returncode == 0, detach.stderr
        _wait_file(kill_started)
        assert (
            _wait_card_state(state_dir, "detached-kill-1", "active", timeout=10.0)["state"]
            == "active"
        )
        killed = process.run(
            [str(clud_binary), "kill", "--all"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        assert killed.returncode == 0, killed.stderr
        killed_card = _wait_card_state(state_dir, "detached-kill-1", "idle", timeout=10.0)
        assert killed_card["lease_remaining_ms"] == 0
    finally:
        if proc is not None and proc.poll() is None:
            gate_file.write_text("go\n", encoding="utf-8")
            proc.kill()
            proc.wait(timeout=10)
        process.run(
            [str(clud_binary), "daemon", "stop"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )


def test_saved_antigravity_default_harness_allows_daemon_api_info(
    clud_binary: Path,
    mock_env: dict[str, str],
    tmp_path: Path,
) -> None:
    """With saved Antigravity default, `daemon api-info --json` succeeds on all platforms."""
    home = tmp_path / "home"
    state_dir = tmp_path / "daemon-state"
    env = _clean_board_env(mock_env, state_dir, home)
    clud_dir = home / ".clud"
    clud_dir.mkdir(parents=True, exist_ok=True)
    (clud_dir / "settings.json").write_text(
        json.dumps({"backend": {"default": "claude"}, "harness": {"default": "antigravity"}}),
        encoding="utf-8",
    )

    try:
        api_info = process.run(
            [str(clud_binary), "daemon", "api-info", "--json"],
            capture_output=True,
            text=True,
            timeout=60,
            env=env,
        )
        assert api_info.returncode == 0, api_info.stderr
        parsed = json.loads(api_info.stdout)
        assert parsed["base_url"].startswith("http://127.0.0.1:")
        assert parsed["token"]
    finally:
        process.run(
            [str(clud_binary), "daemon", "stop"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )


def test_saved_antigravity_default_harness_allows_daemon_api_info_and_board_read(
    bridge,
    clud_binary: Path,
    mock_env: dict[str, str],
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """With saved Antigravity default, `daemon api-info --json` and MCP `board_read` succeed."""
    import asyncio

    home = tmp_path / "home"
    state_dir = tmp_path / "daemon-state"
    env = _clean_board_env(mock_env, state_dir, home)
    clud_dir = home / ".clud"
    clud_dir.mkdir(parents=True, exist_ok=True)
    (clud_dir / "settings.json").write_text(
        json.dumps({"backend": {"default": "claude"}, "harness": {"default": "antigravity"}}),
        encoding="utf-8",
    )

    try:
        api_info = process.run(
            [str(clud_binary), "daemon", "api-info", "--json"],
            capture_output=True,
            text=True,
            timeout=60,
            env=env,
        )
        assert api_info.returncode == 0, api_info.stderr
        parsed = json.loads(api_info.stdout)
        assert parsed["base_url"].startswith("http://127.0.0.1:")
        assert parsed["token"]

        for key in (
            "MOCK_AGENT_BOARD",
            "CLUD_EXPERIMENTAL_DAEMON",
            "IN_CLUD",
            "CLUD_SESSION_ID",
            "CLUD_BOARD_ID",
            "CLUD_BOARD_OWNER",
            "CLUD_BOARD_PARENT",
        ):
            monkeypatch.delenv(key, raising=False)
        for key, value in env.items():
            monkeypatch.setenv(key, value)
        monkeypatch.setenv("CLUD_BIN", str(clud_binary))
        monkeypatch.setenv("CLUD_BOARD_ID", "agy-mcp-reader")
        monkeypatch.setattr(bridge, "_board_cursor", 0)
        monkeypatch.setattr(bridge, "_board_first_read_done", False)
        page = json.loads(asyncio.run(bridge.board_read()))
        assert "messages" in page, page
        assert page.get("ok") is not False, page
    finally:
        process.run(
            [str(clud_binary), "daemon", "stop"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
