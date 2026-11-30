"""The bridge's bulletin-board tools against a fake daemon API.

The real board lives in the clud daemon (`crates/clud-bin/src/daemon/board.rs`);
these tests only check that `board_post` / `board_read` send the agent's own id
and that `board_read` resumes from the cursor the previous read returned.
"""

from __future__ import annotations

import asyncio
import json
import urllib.parse
from pathlib import Path

import pytest

pytest.importorskip("mcp")


@pytest.fixture
def fake_api(bridge, monkeypatch):
    calls: list[tuple[str, str, object]] = []
    board: list[dict] = []

    async def discover():
        return bridge.DaemonEndpoint("http://127.0.0.1:1", "tok")

    async def api(endpoint, method, path, body=None, headers=None):
        del endpoint, headers
        calls.append((method, path, body))
        if method == "POST":
            message = {**body, "cursor": len(board) + 1}
            board.append(message)
            return 201, message
        after = int(path.split("after=")[1])
        page = [m for m in board if m["cursor"] > after]
        return 200, {"messages": page, "next_cursor": len(board)}

    monkeypatch.setattr(bridge, "_discover_api", discover)
    monkeypatch.setattr(bridge, "_api", api)
    monkeypatch.setattr(bridge, "_board_cursor", 0)
    monkeypatch.setattr(bridge, "_board_first_read_done", False)
    monkeypatch.setenv("CLUD_SESSION_ID", "sess-1")
    monkeypatch.delenv("CLUD_BOARD_ID", raising=False)
    monkeypatch.delenv(bridge.FIRST_READ_BROADCASTS_ENV_VAR, raising=False)
    return calls


def test_board_tools_are_discoverable(bridge) -> None:
    async def check() -> None:
        names = {tool.name for tool in await bridge.server.list_tools()}
        assert {"board_post", "board_read", "board_whoami"} <= names

    asyncio.run(check())


def test_post_carries_the_agents_id(bridge, fake_api) -> None:
    out = json.loads(asyncio.run(bridge.board_post("all", "hello")))
    assert out["from"] == "sess-1"
    assert fake_api[0] == (
        "POST",
        "/v1/board/messages",
        {"to": "all", "from": "sess-1", "body": "hello"},
    )


def test_read_resumes_from_the_last_cursor(bridge, fake_api) -> None:
    asyncio.run(bridge.board_post("sess-1", "first"))
    first = json.loads(asyncio.run(bridge.board_read()))
    assert [m["body"] for m in first["messages"]] == ["first"]
    assert "to=sess-1" in fake_api[-1][1]
    asyncio.run(bridge.board_post("sess-1", "second"))
    second = json.loads(asyncio.run(bridge.board_read()))
    assert [m["body"] for m in second["messages"]] == ["second"]


def test_board_id_override_wins(bridge, fake_api, monkeypatch) -> None:
    del fake_api
    monkeypatch.setenv("CLUD_BOARD_ID", "worker-7")
    assert json.loads(asyncio.run(bridge.board_whoami())) == {"ok": True, "id": "worker-7"}


def _seed_backlog(bridge, broadcasts: int, direct: int = 0) -> None:
    for i in range(broadcasts):
        asyncio.run(bridge.board_post("all", f"broadcast-{i}"))
    for i in range(direct):
        asyncio.run(bridge.board_post("sess-1", f"direct-{i}"))


def test_first_read_caps_the_broadcast_backlog(bridge, fake_api) -> None:
    del fake_api
    _seed_backlog(bridge, 20, direct=2)
    first = json.loads(asyncio.run(bridge.board_read()))
    bodies = [m["body"] for m in first["messages"]]
    # every message addressed to this agent survives, whatever its age
    assert [b for b in bodies if b.startswith("direct-")] == ["direct-0", "direct-1"]
    # and only the newest 8 broadcasts come with it
    assert [b for b in bodies if b.startswith("broadcast-")] == [
        f"broadcast-{i}" for i in range(12, 20)
    ]
    assert first["skipped_broadcasts"] == 12
    assert "board_read(after=0)" in first["note"]


def test_first_read_page_is_compact(bridge, fake_api) -> None:
    del fake_api
    _seed_backlog(bridge, 3)
    out = asyncio.run(bridge.board_read())
    assert "\n" not in out


def test_capped_first_read_does_not_replay_on_the_next_read(bridge, fake_api) -> None:
    del fake_api
    _seed_backlog(bridge, 20, direct=1)
    asyncio.run(bridge.board_read())
    second = json.loads(asyncio.run(bridge.board_read()))
    assert second["messages"] == []
    assert "skipped_broadcasts" not in second


def test_explicit_after_zero_replays_the_whole_backlog(bridge, fake_api) -> None:
    del fake_api
    _seed_backlog(bridge, 20, direct=2)
    page = json.loads(asyncio.run(bridge.board_read(0)))
    assert len(page["messages"]) == 22
    assert "skipped_broadcasts" not in page


def test_negative_override_restores_the_full_first_read(bridge, fake_api, monkeypatch) -> None:
    del fake_api
    monkeypatch.setenv(bridge.FIRST_READ_BROADCASTS_ENV_VAR, "-1")
    _seed_backlog(bridge, 20)
    page = json.loads(asyncio.run(bridge.board_read()))
    assert len(page["messages"]) == 20
    assert "skipped_broadcasts" not in page


def test_zero_override_withholds_every_broadcast(bridge, fake_api, monkeypatch) -> None:
    del fake_api
    monkeypatch.setenv(bridge.FIRST_READ_BROADCASTS_ENV_VAR, "0")
    _seed_backlog(bridge, 20, direct=1)
    page = json.loads(asyncio.run(bridge.board_read()))
    assert [m["body"] for m in page["messages"]] == ["direct-0"]
    assert page["skipped_broadcasts"] == 20


def _late_message_api(bridge, monkeypatch, bridge_after_polls: int, body: str = "steer"):
    """A fake daemon that stays silent for N polls, then has one message.

    Returns the list of GET paths, so a test can prove the call actually waited
    (re-read the page) instead of returning the first empty page.
    """
    board: list[dict] = []
    paths: list[str] = []

    async def discover():
        return bridge.DaemonEndpoint("http://127.0.0.1:1", "tok")

    async def api(endpoint, method, path, body_=None, headers=None):
        del endpoint, headers
        if method == "POST":
            message = {**(body_ or {}), "cursor": len(board) + 1}
            board.append(message)
            return 201, message
        paths.append(path)
        if len(paths) > bridge_after_polls and not board:
            board.append({"cursor": 1, "from": "clud", "to": "sess-1", "body": body})
        after = int(path.split("after=")[1])
        page = [m for m in board if m["cursor"] > after]
        return 200, {"messages": page, "next_cursor": len(board)}

    monkeypatch.setattr(bridge, "_discover_api", discover)
    monkeypatch.setattr(bridge, "_api", api)
    monkeypatch.setattr(bridge, "_board_cursor", 0)
    monkeypatch.setattr(bridge, "_board_first_read_done", False)
    monkeypatch.setattr(bridge, "_WAIT_TICK_SECONDS", 0.01)
    monkeypatch.setenv("CLUD_SESSION_ID", "sess-1")
    monkeypatch.delenv("CLUD_BOARD_ID", raising=False)
    return paths


def test_a_waiting_message_is_returned_without_waiting(bridge, fake_api) -> None:
    asyncio.run(bridge.board_post("sess-1", "already here"))
    page = json.loads(asyncio.run(bridge.board_read(-1, 120)))
    assert [m["body"] for m in page["messages"]] == ["already here"]
    assert "note" not in page
    assert "waited_s" not in page


def test_read_blocks_until_a_message_arrives(bridge, monkeypatch) -> None:
    paths = _late_message_api(bridge, monkeypatch, bridge_after_polls=3)
    page = json.loads(asyncio.run(bridge.board_read(-1, 5)))
    assert [m["body"] for m in page["messages"]] == ["steer"]
    assert len(paths) >= 4, "the call returned an empty page instead of waiting"


def test_wait_advances_the_cursor_so_the_next_read_is_a_delta(bridge, monkeypatch) -> None:
    _late_message_api(bridge, monkeypatch, bridge_after_polls=2)
    asyncio.run(bridge.board_read(-1, 5))
    second = json.loads(asyncio.run(bridge.board_read()))
    assert second["messages"] == []
    assert "skipped_broadcasts" not in second


def test_empty_read_without_a_wait_offers_one(bridge, fake_api) -> None:
    del fake_api
    page = json.loads(asyncio.run(bridge.board_read()))
    assert page["messages"] == []
    assert page["next_wait_seconds"] == bridge.BOARD_POLL_REARM_SECONDS
    assert f"wait_seconds={bridge.BOARD_POLL_REARM_SECONDS}" in page["note"]


def test_expired_wait_reports_the_budget_and_rearms(bridge, monkeypatch) -> None:
    _late_message_api(bridge, monkeypatch, bridge_after_polls=10_000)
    page = json.loads(asyncio.run(bridge.board_read(-1, 1)))
    assert page["messages"] == []
    assert page["waited_s"] >= 1
    assert page["next_wait_seconds"] == 1
    assert "wait_seconds=1 blocks" in page["note"]


def test_wait_is_capped_below_the_client_deadline(bridge, monkeypatch) -> None:
    assert bridge.BOARD_MAX_WAIT_SECONDS == 540
    assert bridge._board_wait_budget(100_000) == 540.0
    monkeypatch.setattr(bridge, "BOARD_MAX_WAIT_SECONDS", 1)
    _late_message_api(bridge, monkeypatch, bridge_after_polls=10_000)
    page = json.loads(asyncio.run(bridge.board_read(-1, 100_000)))
    assert page["wait_seconds_capped_to"] == 1
    assert page["waited_s"] < 5, "a capped wait must not outlive the client deadline"


def test_negative_wait_is_rejected_before_the_daemon_is_called(bridge, fake_api) -> None:
    page = json.loads(asyncio.run(bridge.board_read(-1, -5)))
    assert page["code"] == "invalid_argument"
    assert fake_api == []


@pytest.fixture
def fake_directory(bridge, fake_api, monkeypatch):
    """Extend `fake_api` with the `/v1/board/agents` directory."""
    cards: dict[str, dict] = {}
    message_api = bridge._api

    async def api(endpoint, method, path, body=None, headers=None):
        if path.startswith("/v1/board/agents"):
            fake_api.append((method, path, body))
            if method == "POST":
                card = {**cards.get(body["id"], {}), **body}
                cards[body["id"]] = card
                return 200, card
            ident = path.removeprefix("/v1/board/agents").lstrip("/").split("?")[0]
            if ident:
                found = cards.get(urllib.parse.unquote(ident))
                return (200, found) if found else (404, {"code": "not_found"})
            return 200, {"agents": list(cards.values())}
        return await message_api(endpoint, method, path, body, headers)

    monkeypatch.setattr(bridge, "_api", api)
    monkeypatch.setattr(bridge, "_sub_cursors", {})
    monkeypatch.setattr(bridge, "_sub_first_read_done", set())
    return cards


def test_new_board_tools_are_discoverable(bridge) -> None:
    async def check() -> None:
        names = {tool.name for tool in await bridge.server.list_tools()}
        assert {"board_status", "board_agents"} <= names

    asyncio.run(check())


def test_status_fills_the_working_on_slot_with_cwd_and_parent(
    bridge, fake_directory, monkeypatch, tmp_path
) -> None:
    monkeypatch.setenv("CLUD_BOARD_PARENT", "boss")
    monkeypatch.chdir(tmp_path)
    card = json.loads(asyncio.run(bridge.board_status("writing tests")))
    assert card["id"] == "sess-1"
    assert card["working_on"] == "writing tests"
    assert card["parent"] == "boss"
    assert Path(card["cwd"]) == tmp_path
    who = json.loads(asyncio.run(bridge.board_whoami()))
    assert who["working_on"] == "writing tests"


def test_a_subagent_speaks_and_reads_as_itself(bridge, fake_api, fake_directory) -> None:
    sub = "sess-1/explore-abc"
    card = json.loads(asyncio.run(bridge.board_status("exploring", agent_id=sub)))
    assert card["parent"] == "sess-1"
    posted = json.loads(asyncio.run(bridge.board_post("sess-1", "found it", agent_id=sub)))
    assert posted["from"] == sub
    asyncio.run(bridge.board_post(sub, "next: fix it"))
    mail = json.loads(asyncio.run(bridge.board_read(agent_id=sub)))
    assert "to=sess-1%2Fexplore-abc" in fake_api[-1][1]
    assert [m["body"] for m in mail["messages"]][-1] == "next: fix it"
    # The subagent's cursor is its own: the parent's first read still starts at 0.
    assert bridge._board_cursor == 0
    listing = json.loads(asyncio.run(bridge.board_agents()))
    assert [c["id"] for c in listing["agents"]] == [sub]


def test_git_facts_read_slug_and_branch_without_git(bridge, tmp_path) -> None:
    git = tmp_path / ".git"
    git.mkdir()
    (git / "HEAD").write_text("ref: refs/heads/feat/board\n")
    (git / "config").write_text('[remote "origin"]\n\turl = git@github.com:zackees/clud.git\n')
    sub = tmp_path / "pkg"
    sub.mkdir()
    facts = bridge._git_facts(str(sub))
    assert facts.branch == "feat/board"
    assert facts.repo == "zackees/clud"
    assert bridge._github_slug("https://gitlab.com/a/b") == ""
