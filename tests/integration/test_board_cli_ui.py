"""E2E tests for `clud board` CLI subcommands and `clud ui` live board occupancy (#3057).

Drives the real `clud` binary and an isolated daemon: verifies `clud board repos`,
`clud board agents`, `clud board release`, `clud ui --json` / `/state.json`
`board_repos` active -> idle transitions, and clean failure when no daemon is running.
"""

from __future__ import annotations

import json
import urllib.request
from contextlib import contextmanager
from pathlib import Path

import pytest

from tests import process
from tests._timeouts import scaled_urlopen

from ._daemon_helpers import daemon_env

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


def _read_daemon_info(state_dir: Path) -> dict:
    return json.loads((state_dir / "daemon.json").read_text(encoding="utf-8"))


def _post_board_agent(state_dir: Path, payload: dict) -> dict:
    info = _read_daemon_info(state_dir)
    port = info["dashboard_port"]
    token = info["api_token"]
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}/v1/board/agents",
        data=json.dumps(payload).encode("utf-8"),
        headers={
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
        },
        method="POST",
    )
    with scaled_urlopen(req, timeout=10) as resp:
        return json.loads(resp.read().decode("utf-8"))


def _fetch_dashboard_state(state_dir: Path) -> dict:
    info = _read_daemon_info(state_dir)
    port = info["dashboard_port"]
    token = info["dashboard_token"]
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}/state.json",
        headers={"Cookie": f"clud_dashboard_token={token}"},
        method="GET",
    )
    with scaled_urlopen(req, timeout=10) as resp:
        return json.loads(resp.read().decode("utf-8"))


@contextmanager
def _isolated_daemon(clud_binary: Path, mock_env: dict[str, str], tmp_path: Path):
    state_dir = tmp_path / "daemon-state"
    env = daemon_env(mock_env, state_dir)
    started = process.run(
        [str(clud_binary), "daemon", "restart"],
        capture_output=True,
        text=True,
        timeout=60,
        env=env,
    )
    assert started.returncode == 0, started.stderr
    try:
        yield state_dir, env
    finally:
        process.run(
            [str(clud_binary), "daemon", "stop"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )


def test_board_cli_repos_agents_release_and_dashboard_state(
    clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
):
    repo_a = _make_git_repo(tmp_path / "repo-a", branch="feat/board-ui", slug="talos-hq/clud")
    repo_b = _make_git_repo(tmp_path / "repo-b", branch="main", slug="talos-hq/other")

    with _isolated_daemon(clud_binary, mock_env, tmp_path) as (state_dir, env):
        _post_board_agent(
            state_dir,
            {
                "id": "agent-a",
                "cwd": str(repo_a),
                "kind": "claude",
                "working_on": "building board CLI",
                "active": True,
            },
        )
        _post_board_agent(
            state_dir,
            {
                "id": "agent-a/explore-1",
                "parent": "agent-a",
                "cwd": str(repo_a),
                "kind": "Explore",
                "working_on": "scanning dashboard",
                "active": True,
            },
        )
        _post_board_agent(
            state_dir,
            {
                "id": "agent-b",
                "cwd": str(repo_a),
                "kind": "codex",
                "working_on": "editing same checkout",
                "active": True,
            },
        )
        _post_board_agent(
            state_dir,
            {
                "id": "agent-other",
                "cwd": str(repo_b),
                "kind": "claude",
                "working_on": "other repo work",
                "active": True,
            },
        )

        # 1. `clud board repos --json` returns both worktrees with occupancy details.
        repos_json = process.run(
            [str(clud_binary), "board", "repos", "--json"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        assert repos_json.returncode == 0, repos_json.stderr
        repos_data = json.loads(repos_json.stdout)
        by_repo = {row["repo"]: row for row in repos_data["repos"]}
        assert "talos-hq/clud" in by_repo
        assert "talos-hq/other" in by_repo
        clud_row = by_repo["talos-hq/clud"]
        assert clud_row["occupied"] is True
        assert clud_row["active_count"] == 3
        assert {a["id"] for a in clud_row["agents"]} == {
            "agent-a",
            "agent-a/explore-1",
            "agent-b",
        }

        # 2. Human-readable `clud board repos --repo ... --cwd ...` highlights conflict & subagent.
        repos_human = process.run(
            [
                str(clud_binary),
                "board",
                "repos",
                "--repo",
                "talos-hq/clud",
                "--cwd",
                str(repo_a),
            ],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        assert repos_human.returncode == 0, repos_human.stderr
        assert "talos-hq/clud" in repos_human.stdout
        assert "CONFLICT (3 active, 0 idle)" in repos_human.stdout
        assert "-> agent-a/explore-1" in repos_human.stdout
        assert "building board CLI" in repos_human.stdout

        # 3. `clud board agents --parent agent-a --active --json` returns only the active child.
        agents_json = process.run(
            [
                str(clud_binary),
                "board",
                "agents",
                "--parent",
                "agent-a",
                "--active",
                "--json",
            ],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        assert agents_json.returncode == 0, agents_json.stderr
        agents_data = json.loads(agents_json.stdout)
        assert agents_data["active_count"] == 1
        assert [a["id"] for a in agents_data["agents"]] == ["agent-a/explore-1"]

        # 4. `/state.json` and `clud ui --json` surface `board_repos` live active occupancy.
        dash_state = _fetch_dashboard_state(state_dir)
        dash_by_repo = {row["repo"]: row for row in dash_state["board_repos"]}
        assert dash_by_repo["talos-hq/clud"]["occupied"] is True
        assert dash_by_repo["talos-hq/clud"]["active_count"] == 3

        ui_json = process.run(
            [str(clud_binary), "ui", "--json"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        assert ui_json.returncode == 0, ui_json.stderr
        ui_state = json.loads(ui_json.stdout)
        assert any(
            row["repo"] == "talos-hq/clud" and row["active_count"] == 3
            for row in ui_state["board_repos"]
        )

        # 5. `clud board release <id>` releases leases cleanly (JSON + human output).
        rel_b = process.run(
            [str(clud_binary), "board", "release", "agent-b", "--json"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        assert rel_b.returncode == 0, rel_b.stderr
        rel_b_data = json.loads(rel_b.stdout)
        assert rel_b_data["id"] == "agent-b"
        assert rel_b_data["state"] == "idle"
        assert rel_b_data["working_on"] == "editing same checkout"

        for agent_id in ("agent-a", "agent-a/explore-1"):
            rel = process.run(
                [str(clud_binary), "board", "release", agent_id],
                capture_output=True,
                text=True,
                timeout=30,
                env=env,
            )
            assert rel.returncode == 0, rel.stderr
            assert f"released board lease for {agent_id}" in rel.stdout

        # 6. `--active` now excludes the released worktree while `/state.json` shows idle.
        active_repos = process.run(
            [
                str(clud_binary),
                "board",
                "repos",
                "--repo",
                "talos-hq/clud",
                "--active",
                "--json",
            ],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        assert active_repos.returncode == 0, active_repos.stderr
        assert json.loads(active_repos.stdout)["repos"] == []

        dash_after = _fetch_dashboard_state(state_dir)
        clud_after = next(
            row for row in dash_after["board_repos"] if row["repo"] == "talos-hq/clud"
        )
        assert clud_after["occupied"] is False
        assert clud_after["active_count"] == 0
        assert clud_after["idle_count"] == 3
        assert all(a["state"] == "idle" for a in clud_after["agents"])


def test_board_cli_errors_cleanly_without_daemon_or_empty_id(
    clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
):
    empty_state = tmp_path / "no-daemon-state"
    empty_state.mkdir(parents=True, exist_ok=True)
    env = daemon_env(mock_env, empty_state)

    no_daemon = process.run(
        [
            str(clud_binary),
            "--daemon-state-dir",
            str(empty_state),
            "board",
            "repos",
            "--json",
        ],
        capture_output=True,
        text=True,
        timeout=30,
        env=env,
    )
    assert no_daemon.returncode == 1
    assert no_daemon.stdout == ""
    assert "daemon is not running" in no_daemon.stderr

    empty_id = process.run(
        [str(clud_binary), "board", "release", "   "],
        capture_output=True,
        text=True,
        timeout=30,
        env=env,
    )
    assert empty_id.returncode == 2
    assert "must not be empty" in empty_id.stderr
