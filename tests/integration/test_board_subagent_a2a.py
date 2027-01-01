"""Agent-to-agent bulletin board, worktree occupancy, and bounded leases.

Tests drive the real MCP bridge (`src/clud/mcp_server.py`), the real `clud`
daemon, real `clud __cmd-scan` `SubagentStart`/`SubagentStop` hooks, and the
real `mock-agent` binary (`MOCK_AGENT_BOARD=1`) against an isolated daemon
state directory.
"""

from __future__ import annotations

import asyncio
import json
import time
import urllib.request
from contextlib import contextmanager
from pathlib import Path

import pytest

from tests import process
from tests._timeouts import scaled_deadline, scaled_urlopen
from tests.json_types import JsonValue
from tests.test_mcp_server import _FakeCtx

from ._daemon_helpers import daemon_env

pytestmark = pytest.mark.integration

pytest.importorskip("mcp")

PARENT = "main-agent"


def _read_until(bridge, predicate, timeout: float = 60.0) -> list[dict]:
    """board_read (long-polling) as the main agent until ``predicate`` holds."""
    seen: list[dict] = []
    deadline = scaled_deadline(timeout)
    while time.monotonic() < deadline:
        page = json.loads(asyncio.run(bridge.board_read(wait_seconds=5)))
        seen.extend(page.get("messages") or [])
        if any(predicate(m) for m in seen):
            return seen
    raise AssertionError(f"board never delivered the expected message; saw {seen}")


def _card(bridge, agent_id: str, parent: str = PARENT) -> dict:
    listing = json.loads(asyncio.run(bridge.board_agents(parent=parent)))
    cards = {c["id"]: c for c in listing["agents"]}
    assert agent_id in cards, listing
    return cards[agent_id]


def _wait_card_state(bridge, agent_id: str, expected: str, timeout: float = 15.0) -> dict:
    deadline = scaled_deadline(timeout)
    last = None
    while time.monotonic() < deadline:
        listing = json.loads(asyncio.run(bridge.board_agents()))
        by_id = {c["id"]: c for c in listing["agents"]}
        if agent_id in by_id:
            last = by_id[agent_id]
            if last.get("state") == expected:
                return last
        time.sleep(0.1)
    raise AssertionError(f"card {agent_id} never reached state={expected!r}; last={last}")


def _make_git_repo(root: Path, branch: str = "main", slug: str = "talos-hq/clud") -> Path:
    git_dir = root / ".git"
    git_dir.mkdir(parents=True, exist_ok=True)
    (git_dir / "HEAD").write_text(f"ref: refs/heads/{branch}\n", encoding="utf-8")
    (git_dir / "config").write_text(
        f'[remote "origin"]\n\turl = https://github.com/{slug}.git\n',
        encoding="utf-8",
    )
    return root


def _make_linked_worktree(main_repo: Path, wt_dir: Path, name: str, branch: str) -> Path:
    wt_git = main_repo / ".git" / "worktrees" / name
    wt_git.mkdir(parents=True, exist_ok=True)
    (wt_git / "HEAD").write_text(f"ref: refs/heads/{branch}\n", encoding="utf-8")
    (wt_git / "commondir").write_text("../..\n", encoding="utf-8")
    wt_dir.mkdir(parents=True, exist_ok=True)
    (wt_dir / ".git").write_text(f"gitdir: {wt_git}\n", encoding="utf-8")
    return wt_dir


@contextmanager
def _isolated_board_daemon(
    bridge, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path, monkeypatch
):
    state_dir = tmp_path / "daemon-state"
    env = daemon_env(mock_env, state_dir)
    env["MOCK_AGENT_BOARD"] = "1"
    started = process.run(
        [str(clud_binary), "daemon", "restart"],
        capture_output=True,
        text=True,
        timeout=60,
        env=env,
    )
    assert started.returncode == 0, started.stderr
    for key, value in env.items():
        monkeypatch.setenv(key, value)
    monkeypatch.setenv("CLUD_BIN", str(clud_binary))
    monkeypatch.setenv("CLUD_BOARD_ID", PARENT)
    monkeypatch.setattr(bridge, "_board_cursor", 0)
    monkeypatch.setattr(bridge, "_board_first_read_done", False)
    monkeypatch.setattr(bridge, "_sub_cursors", {})
    monkeypatch.setattr(bridge, "_sub_first_read_done", set())
    try:
        yield env
    finally:
        process.run(
            [str(clud_binary), "daemon", "stop"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )


def test_main_agent_and_codex_subagent_talk_over_the_board(
    bridge, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path, monkeypatch
) -> None:
    work = tmp_path / "work"
    work.mkdir()
    with _isolated_board_daemon(bridge, clud_binary, mock_env, tmp_path, monkeypatch):
        started_session = json.loads(
            asyncio.run(
                bridge.session_start("do the subtask", _FakeCtx(), backend="codex", cwd=str(work))
            )
        )
        session_id = started_session["session_id"]

        # The daemon pre-filed the sub-agent's card and marked it active on turn launch.
        card = _card(bridge, session_id)
        assert card["parent"] == PARENT
        assert card["kind"] == "codex"
        assert Path(card["cwd"]).resolve() == work.resolve()
        assert Path(card["worktree"]).resolve() == work.resolve()
        assert card["state"] == "active"
        assert card["lease_remaining_ms"] > 0

        # Sub-agent -> parent: it reports ready from its own id.
        seen = _read_until(bridge, lambda m: m["body"].startswith("ready:"))
        ready = next(m for m in seen if m["body"].startswith("ready:"))
        assert ready["from"] == session_id
        assert ready["to"] == PARENT
        assert _card(bridge, session_id)["working_on"] == "mock: waiting for instructions"

        # Parent -> sub-agent: an instruction reaches it and is acknowledged.
        posted = json.loads(asyncio.run(bridge.board_post(session_id, "build the widget")))
        assert posted["from"] == PARENT
        _read_until(bridge, lambda m: m["body"] == "ack: build the widget")

        # Turn completion transitions the sub-agent to idle immediately while
        # preserving its final working_on note for context.
        finished = _wait_card_state(bridge, session_id, "idle")
        assert finished["working_on"] == "mock: done with build the widget"
        assert finished["lease_remaining_ms"] == 0

        # The main agent's own "working on" slot, through the same directory.
        mine = json.loads(asyncio.run(bridge.board_status("supervising the widget")))
        assert mine["id"] == PARENT
        assert mine["working_on"] == "supervising the widget"
        assert mine["state"] == "active"


def test_repo_worktree_occupancy_conflicts_and_sibling_worktrees(
    bridge, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path, monkeypatch
) -> None:
    repo = _make_git_repo(tmp_path / "clud-main", branch="feat/board")
    sub_a = repo / "crates" / "a"
    sub_b = repo / "tests" / "b"
    sub_a.mkdir(parents=True)
    sub_b.mkdir(parents=True)
    wt2 = _make_linked_worktree(repo, tmp_path / "clud-wt2", "wt2", branch="feat/other")

    with _isolated_board_daemon(bridge, clud_binary, mock_env, tmp_path, monkeypatch):
        # Main agent claims sub_a inside clud-main.
        main_card = json.loads(asyncio.run(bridge.board_status("editing crate a", cwd=str(sub_a))))
        assert main_card["state"] == "active"
        assert main_card["repo"] == "talos-hq/clud"
        assert Path(main_card["worktree"]).resolve() == repo.resolve()
        assert "conflicts" not in main_card

        # Codex sub-agent starts in sub_b (same worktree) -> detects conflict with main-agent!
        started = json.loads(
            asyncio.run(
                bridge.session_start("edit tests", _FakeCtx(), backend="codex", cwd=str(sub_b))
            )
        )
        sub_id = started["session_id"]
        seen = _read_until(bridge, lambda m: m["from"] == sub_id and m["body"].startswith("ready:"))
        ready = next(m for m in seen if m["from"] == sub_id and m["body"].startswith("ready:"))
        assert f"conflicts=[{PARENT}]" in ready["body"]

        # board_repos shows one occupied worktree with both main and sub-agent active.
        repos = json.loads(asyncio.run(bridge.board_repos(repo="talos-hq/clud")))["repos"]
        assert len(repos) == 1
        assert repos[0]["occupied"] is True
        assert repos[0]["active_count"] == 2
        assert {a["id"] for a in repos[0]["agents"]} == {PARENT, sub_id}

        # Another worker in a sibling git worktree of the same repo sees ZERO conflict.
        wt2_card = json.loads(
            asyncio.run(
                bridge.board_status("isolated feature", agent_id="wt2-worker", cwd=str(wt2))
            )
        )
        assert wt2_card["repo"] == "talos-hq/clud"
        assert Path(wt2_card["worktree"]).resolve() == wt2.resolve()
        assert "conflicts" not in wt2_card
        assert "warning" not in wt2_card

        # board_repos(repo=...) now shows two distinct occupied worktrees.
        repos = json.loads(asyncio.run(bridge.board_repos(repo="talos-hq/clud")))["repos"]
        assert len(repos) == 2
        assert all(row["occupied"] for row in repos)

        # Finish sub-agent turn -> immediately drops out of active_only query for sub_a.
        asyncio.run(bridge.board_post(sub_id, "finish now"))
        _read_until(bridge, lambda m: m["from"] == sub_id and m["body"] == "ack: finish now")
        _wait_card_state(bridge, sub_id, "idle")
        active_in_main = json.loads(
            asyncio.run(bridge.board_agents(cwd=str(sub_a), active_only=True))
        )
        assert [a["id"] for a in active_in_main["agents"]] == [PARENT]


def test_idle_lease_expires_without_renewal_from_board_read_or_post(
    bridge, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path, monkeypatch
) -> None:
    repo = _make_git_repo(tmp_path / "lease-repo")
    with _isolated_board_daemon(bridge, clud_binary, mock_env, tmp_path, monkeypatch):
        # Worker A acquires a short 1-second lease.
        a = json.loads(
            asyncio.run(
                bridge.board_status(
                    "quick scan", agent_id="worker-a", cwd=str(repo), lease_seconds=1
                )
            )
        )
        assert a["state"] == "active"

        # Worker A posts on the board and long-polls board_read past its 1s TTL:
        # neither board_post nor board_read may renew the worktree lease.
        asyncio.run(bridge.board_post("all", "waiting on review", agent_id="worker-a"))
        asyncio.run(bridge.board_read(wait_seconds=2, agent_id="worker-a"))

        expired = _wait_card_state(bridge, "worker-a", "idle", timeout=5.0)
        assert expired["lease_remaining_ms"] == 0
        # Expiry occurs at `now_ms >= lease_expires_ms`; observing on the exact
        # boundary millisecond reports `idle_ms == 0` (#3411).
        assert expired["idle_ms"] >= 0
        if expired["idle_ms"] == 0:
            time.sleep(0.05)
            later = _wait_card_state(bridge, "worker-a", "idle", timeout=5.0)
            assert later["idle_ms"] > 0

        # Repo occupancy now shows idle, NOT occupied.
        rows = json.loads(asyncio.run(bridge.board_repos(cwd=str(repo))))["repos"]
        assert len(rows) == 1
        assert rows[0]["occupied"] is False
        assert rows[0]["active_count"] == 0
        assert rows[0]["idle_count"] == 1

        # Worker B enters the same worktree with zero conflicts, then explicitly clears.
        b = json.loads(
            asyncio.run(bridge.board_status("taking over", agent_id="worker-b", cwd=str(repo)))
        )
        assert b["state"] == "active"
        assert "conflicts" not in b
        assert "warning" not in b

        cleared = json.loads(
            asyncio.run(bridge.board_status("", agent_id="worker-b", cwd=str(repo)))
        )
        assert cleared["state"] == "idle"
        assert cleared["working_on"] == ""


def test_claude_subagent_start_and_stop_hooks_manage_worktree_leases(
    bridge, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path, monkeypatch
) -> None:
    repo = _make_git_repo(tmp_path / "hook-repo")
    with _isolated_board_daemon(bridge, clud_binary, mock_env, tmp_path, monkeypatch) as env:
        hook_env = {**env, "CLUD_BOARD_ID": PARENT}
        # Parent is active in hook-repo.
        asyncio.run(bridge.board_status("coordinating", cwd=str(repo)))

        # First Claude subagent starts -> active on board, NO warning about its own parent.
        start1 = process.run(
            [str(clud_binary), "__cmd-scan", "--event", "SubagentStart"],
            input=json.dumps(
                {
                    "hook_event_name": "SubagentStart",
                    "agent_id": "aaaa11112222",
                    "agent_type": "Explore",
                    "cwd": str(repo),
                }
            ),
            capture_output=True,
            text=True,
            timeout=15,
            env=hook_env,
        )
        assert start1.returncode == 0, start1.stderr
        ctx1 = json.loads(start1.stdout)["hookSpecificOutput"]["additionalContext"]
        sub1 = f"{PARENT}/explore-aaaa1111"
        assert sub1 in ctx1
        assert "WARNING:" not in ctx1

        active = json.loads(asyncio.run(bridge.board_agents(cwd=str(repo), active_only=True)))
        assert {a["id"] for a in active["agents"]} == {PARENT, sub1}

        # Second sibling subagent starts in the same worktree -> MUST warn about sub1!
        start2 = process.run(
            [str(clud_binary), "__cmd-scan", "--event", "SubagentStart"],
            input=json.dumps(
                {
                    "hook_event_name": "SubagentStart",
                    "agentId": "bbbb33334444",
                    "agentType": "general-purpose",
                    "cwd": str(repo),
                }
            ),
            capture_output=True,
            text=True,
            timeout=15,
            env=hook_env,
        )
        assert start2.returncode == 0, start2.stderr
        ctx2 = json.loads(start2.stdout)["hookSpecificOutput"]["additionalContext"]
        sub2 = f"{PARENT}/general-purpose-bbbb3333"
        assert "WARNING:" in ctx2
        assert sub1 in ctx2

        # SubagentStop omitting agent_type still releases sub1 via suffix fallback.
        stop1 = process.run(
            [str(clud_binary), "__cmd-scan", "--event", "SubagentStop"],
            input=json.dumps(
                {
                    "hook_event_name": "SubagentStop",
                    "agentId": "aaaa11112222",
                    "cwd": str(repo),
                }
            ),
            capture_output=True,
            text=True,
            timeout=15,
            env=hook_env,
        )
        assert stop1.returncode == 0, stop1.stderr
        assert _wait_card_state(bridge, sub1, "idle", timeout=5.0)["state"] == "idle"

        stop2 = process.run(
            [str(clud_binary), "__cmd-scan", "--event", "SubagentStop"],
            input=json.dumps(
                {
                    "hook_event_name": "SubagentStop",
                    "agent_id": "bbbb33334444",
                    "agent_type": "general-purpose",
                    "cwd": str(repo),
                }
            ),
            capture_output=True,
            text=True,
            timeout=15,
            env=hook_env,
        )
        assert stop2.returncode == 0, stop2.stderr
        assert _wait_card_state(bridge, sub2, "idle", timeout=5.0)["state"] == "idle"


def test_daemon_session_kill_releases_lease_immediately(
    bridge, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path, monkeypatch
) -> None:
    repo = _make_git_repo(tmp_path / "kill-repo")
    with _isolated_board_daemon(bridge, clud_binary, mock_env, tmp_path, monkeypatch):
        started = json.loads(
            asyncio.run(
                bridge.session_start("long task", _FakeCtx(), backend="codex", cwd=str(repo))
            )
        )
        session_id = started["session_id"]
        _read_until(bridge, lambda m: m["from"] == session_id and m["body"].startswith("ready:"))
        assert _card(bridge, session_id)["state"] == "active"

        asyncio.run(bridge.session_kill(session_id, _FakeCtx()))
        assert _wait_card_state(bridge, session_id, "idle", timeout=5.0)["state"] == "idle"
        active_repos = json.loads(asyncio.run(bridge.board_repos(cwd=str(repo), active_only=True)))[
            "repos"
        ]
        assert active_repos == []


def test_foreground_clud_registers_and_releases_board_lease_on_exit(
    bridge, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path, monkeypatch
) -> None:
    repo = _make_git_repo(tmp_path / "fg-repo")
    with _isolated_board_daemon(bridge, clud_binary, mock_env, tmp_path, monkeypatch) as env:
        fg_env = {**env}
        for key in (
            "MOCK_AGENT_BOARD",
            "CLUD_EXPERIMENTAL_DAEMON",
            "IN_CLUD",
            "CLUD_SESSION_ID",
            "CLUD_BOARD_OWNER",
            "CLUD_BOARD_PARENT",
        ):
            fg_env.pop(key, None)
        fg_env["CLUD_BOARD_ID"] = "fg-worker"
        result = process.run(
            [str(clud_binary), "--codex", "-p", "quick foreground task"],
            cwd=str(repo),
            capture_output=True,
            text=True,
            timeout=30,
            env=fg_env,
        )
        assert result.returncode == 0, result.stderr

        # Foreground clud registered fg-worker on start and released its lease on exit.
        card = _wait_card_state(bridge, "fg-worker", "idle", timeout=5.0)
        assert card["repo"] == "talos-hq/clud"
        assert Path(card["worktree"]).resolve() == repo.resolve()
        assert card["kind"] == "codex"
        assert card["last_active_ms"] > 0
        assert card["lease_remaining_ms"] == 0

        # Nested `clud` inside a CLUD_BOARD_ID-named parent must mint its own
        # child id and NEVER release the parent's active lease on exit.
        asyncio.run(bridge.board_status("holding repo", agent_id="fg-parent", cwd=str(repo)))
        nested_env = {
            **fg_env,
            "IN_CLUD": "1",
            "CLUD_BOARD_ID": "fg-parent",
            "CLUD_BOARD_OWNER": "fg-parent",
            "CLUD_SESSION_ID": "clud-outer-turn",
        }
        nested = process.run(
            [str(clud_binary), "--codex", "-p", "nested child task"],
            cwd=str(repo),
            capture_output=True,
            text=True,
            timeout=30,
            env=nested_env,
        )
        assert nested.returncode == 0, nested.stderr

        # Parent stays active; nested child was registered under parent and released.
        assert _wait_card_state(bridge, "fg-parent", "active", timeout=5.0)["state"] == "active"
        children = json.loads(asyncio.run(bridge.board_agents(parent="fg-parent")))["agents"]
        assert len(children) == 1
        assert children[0]["id"] != "fg-parent"
        assert children[0]["state"] == "idle"


def _run_hook(clud_binary: Path, event: str, payload: dict[str, JsonValue], env: dict[str, str]):
    result = process.run(
        [str(clud_binary), "__cmd-scan", "--event", event],
        input=json.dumps(payload),
        capture_output=True,
        text=True,
        timeout=15,
        env=env,
    )
    assert result.returncode == 0, f"{event} failed: {result.stderr}"
    return result


def _post_board_agent(state_dir: Path, payload: dict[str, JsonValue]) -> dict:
    info = json.loads((state_dir / "daemon.json").read_text(encoding="utf-8"))
    req = urllib.request.Request(
        f"http://127.0.0.1:{info['dashboard_port']}/v1/board/agents",
        data=json.dumps(payload).encode("utf-8"),
        headers={
            "Authorization": f"Bearer {info['api_token']}",
            "Content-Type": "application/json",
        },
        method="POST",
    )
    with scaled_urlopen(req, timeout=10) as resp:
        return json.loads(resp.read())


def _find_card(bridge, agent_id: str) -> dict:
    listing = json.loads(asyncio.run(bridge.board_agents()))
    by_id = {c["id"]: c for c in listing["agents"]}
    assert agent_id in by_id, listing
    return by_id[agent_id]


def test_interactive_pty_hooks_renew_move_warn_and_release_lease(
    bridge, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path, monkeypatch
) -> None:
    repo1 = _make_git_repo(tmp_path / "pty-repo-1")
    repo2 = _make_git_repo(tmp_path / "pty-repo-2")
    with _isolated_board_daemon(bridge, clud_binary, mock_env, tmp_path, monkeypatch) as env:
        hook_env = {**env, "CLUD_BOARD_ID": "pty-interactive-1"}
        hook_env.pop("CLUD_BOARD_PARENT", None)
        state_dir = Path(env["CLUD_DAEMON_STATE_DIR"])

        # 1. UserPromptSubmit acquires/renews the lease and records throttle stamp.
        _run_hook(
            clud_binary,
            "UserPromptSubmit",
            {"cwd": str(repo1), "prompt": "fix the parser"},
            hook_env,
        )
        card = _wait_card_state(bridge, "pty-interactive-1", "active", timeout=5.0)
        assert Path(card["worktree"]).resolve() == repo1.resolve()

        # Record working_on directly via daemon API (without attaching a parent).
        _post_board_agent(
            state_dir,
            {
                "id": "pty-interactive-1",
                "cwd": str(repo1),
                "working_on": "refactoring parser",
                "active": True,
            },
        )

        # 2. Externally release lease while throttle stamp stays fresh;
        #    PostToolUse MUST be suppressed and leave the card idle.
        _post_board_agent(state_dir, {"id": "pty-interactive-1", "release": True})
        assert _wait_card_state(bridge, "pty-interactive-1", "idle", timeout=5.0)["state"] == "idle"
        _run_hook(
            clud_binary,
            "PostToolUse",
            {"tool_name": "Bash", "tool_input": {"command": "echo ok"}, "cwd": str(repo1)},
            hook_env,
        )
        assert _find_card(bridge, "pty-interactive-1")["state"] == "idle"

        # 3. CwdChanged while idle moves worktree WITHOUT activating the lease.
        _run_hook(clud_binary, "CwdChanged", {"cwd": str(repo2)}, hook_env)
        moved_idle = _wait_card_state(bridge, "pty-interactive-1", "idle", timeout=5.0)
        assert Path(moved_idle["worktree"]).resolve() == repo2.resolve()

        # 4. Once throttle stamp expires, PostToolUseFailure renews to active.
        for stamp in (state_dir / "board-hook-throttle").glob("*.ts"):
            stamp.write_text("1", encoding="utf-8")
        _run_hook(
            clud_binary,
            "PostToolUseFailure",
            {"tool_name": "Bash", "tool_input": {"command": "false"}, "cwd": str(repo2)},
            hook_env,
        )
        assert (
            _wait_card_state(bridge, "pty-interactive-1", "active", timeout=5.0)["state"]
            == "active"
        )

        # 5. Another active agent occupies repo1; CwdChanged while active moves
        #    back to repo1, preserves active lease, and warns on stderr.
        _post_board_agent(
            state_dir,
            {
                "id": "peer-in-repo1",
                "cwd": str(repo1),
                "working_on": "editing repo1",
                "active": True,
            },
        )
        r_cwd = _run_hook(clud_binary, "CwdChanged", {"cwd": str(repo1)}, hook_env)
        assert "peer-in-repo1" in r_cwd.stderr
        moved_active = _wait_card_state(bridge, "pty-interactive-1", "active", timeout=5.0)
        assert Path(moved_active["worktree"]).resolve() == repo1.resolve()

        # 6. Stop releases lease immediately while preserving working_on and clears stamp.
        _run_hook(clud_binary, "Stop", {"cwd": str(repo1)}, hook_env)
        stopped = _wait_card_state(bridge, "pty-interactive-1", "idle", timeout=5.0)
        assert stopped["working_on"] == "refactoring parser"
        assert stopped["lease_remaining_ms"] == 0
        assert list((state_dir / "board-hook-throttle").glob("*.ts")) == []

        # 7. SessionEnd also releases an active lease and clears the throttle stamp.
        _run_hook(
            clud_binary,
            "UserPromptSubmit",
            {"cwd": str(repo1), "prompt": "third turn"},
            hook_env,
        )
        assert (
            _wait_card_state(bridge, "pty-interactive-1", "active", timeout=5.0)["state"]
            == "active"
        )
        _run_hook(clud_binary, "SessionEnd", {"cwd": str(repo1)}, hook_env)
        assert _wait_card_state(bridge, "pty-interactive-1", "idle", timeout=5.0)["state"] == "idle"
        assert list((state_dir / "board-hook-throttle").glob("*.ts")) == []


def test_interactive_pty_hooks_subagent_isolation_and_suffix_release(
    bridge, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path, monkeypatch
) -> None:
    repo = _make_git_repo(tmp_path / "sub-iso-repo")
    with _isolated_board_daemon(bridge, clud_binary, mock_env, tmp_path, monkeypatch) as env:
        hook_env = {**env, "CLUD_BOARD_ID": "pty-parent"}
        hook_env.pop("CLUD_BOARD_PARENT", None)

        # Parent is active in repo; register a real Explore subagent via SubagentStart.
        _run_hook(
            clud_binary,
            "UserPromptSubmit",
            {"cwd": str(repo), "prompt": "delegate"},
            hook_env,
        )
        assert _wait_card_state(bridge, "pty-parent", "active", timeout=5.0)["state"] == "active"
        _run_hook(
            clud_binary,
            "SubagentStart",
            {"agent_id": "sub12345678", "agent_type": "Explore", "cwd": str(repo)},
            hook_env,
        )
        sub_id = "pty-parent/explore-sub12345"
        assert _wait_card_state(bridge, sub_id, "active", timeout=5.0)["state"] == "active"

        # Subagent PostToolUse omitting agent_type must NOT create a ghost agent-* card.
        _run_hook(
            clud_binary,
            "PostToolUse",
            {"agent_id": "sub12345678", "tool_name": "Bash", "cwd": str(repo)},
            hook_env,
        )
        all_ids = [a["id"] for a in json.loads(asyncio.run(bridge.board_agents()))["agents"]]
        assert "pty-parent/agent-sub12345" not in all_ids

        # Subagent CwdChanged into parent's worktree excludes its own parent from warning.
        r_sub_cwd = _run_hook(
            clud_binary,
            "CwdChanged",
            {"agent_id": "sub12345678", "agent_type": "Explore", "cwd": str(repo)},
            hook_env,
        )
        assert "pty-parent" not in r_sub_cwd.stderr

        # Subagent Stop omitting agent_type releases the real subagent via suffix
        # fallback while leaving parent active.
        _run_hook(clud_binary, "Stop", {"agent_id": "sub12345678"}, hook_env)
        assert _wait_card_state(bridge, sub_id, "idle", timeout=5.0)["state"] == "idle"
        assert _find_card(bridge, "pty-parent")["state"] == "active"
