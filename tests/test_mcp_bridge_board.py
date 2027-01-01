"""The bridge's bulletin-board tools against a fake daemon API.

The real board lives in the clud daemon (`crates/clud-bin/src/daemon/board.rs`);
these tests only check that `board_post` / `board_read` send the agent's own id
and that `board_read` resumes from the cursor the previous read returned.
"""

from __future__ import annotations

import asyncio
import json
import urllib.parse
from dataclasses import dataclass
from pathlib import Path

import pytest

from clud._json_node import parse_json_tree
from tests.json_types import JsonValue

pytest.importorskip("mcp")


@dataclass(frozen=True)
class _ApiCall:
    method: str
    path: str
    body: JsonValue = None


@pytest.fixture
def fake_api(bridge, monkeypatch):
    calls: list[_ApiCall] = []
    board: list[dict] = []

    async def discover():
        return bridge.DaemonEndpoint("http://127.0.0.1:1", "tok")

    async def api(endpoint, method, path, body=None, headers=None):
        del endpoint, headers
        calls.append(_ApiCall(method, path, body))
        if method is bridge.HttpMethod.POST:
            message = {**(body or {}), "cursor": len(board) + 1}
            board.append(message)
            return bridge.ApiResponse(201, parse_json_tree(message))
        after = int(path.split("after=")[1])
        page = [m for m in board if m["cursor"] > after]
        return bridge.ApiResponse(
            200, parse_json_tree({"messages": page, "next_cursor": len(board)})
        )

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
    assert fake_api[0] == _ApiCall(
        bridge.HttpMethod.POST,
        "/v1/board/messages",
        {"to": "all", "from": "sess-1", "body": "hello"},
    )


def test_read_resumes_from_the_last_cursor(bridge, fake_api) -> None:
    asyncio.run(bridge.board_post("sess-1", "first"))
    first = json.loads(asyncio.run(bridge.board_read()))
    assert [m["body"] for m in first["messages"]] == ["first"]
    assert "to=sess-1" in fake_api[-1].path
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
        if method is bridge.HttpMethod.POST:
            message = {**(body_ or {}), "cursor": len(board) + 1}
            board.append(message)
            return bridge.ApiResponse(201, parse_json_tree(message))
        paths.append(path)
        if len(paths) > bridge_after_polls and not board:
            board.append({"cursor": 1, "from": "clud", "to": "sess-1", "body": body})
        after = int(path.split("after=")[1])
        page = [m for m in board if m["cursor"] > after]
        return bridge.ApiResponse(
            200, parse_json_tree({"messages": page, "next_cursor": len(board)})
        )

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
        if path.startswith("/v1/board/repos"):
            fake_api.append(_ApiCall(method, path, body))
            return bridge.ApiResponse(200, parse_json_tree({"repos": []}))
        if path.startswith("/v1/board/agents"):
            fake_api.append(_ApiCall(method, path, body))
            if method is bridge.HttpMethod.POST:
                assert isinstance(body, dict)
                card = {**cards.get(body["id"], {}), **body}
                cards[body["id"]] = card
                conflicts = [
                    other
                    for cid, other in cards.items()
                    if cid != body["id"]
                    and other.get("state") == "active"
                    and other.get("worktree")
                    and other.get("worktree") == card.get("worktree")
                ]
                return bridge.ApiResponse(
                    200, parse_json_tree({**card, "conflicts": conflicts} if conflicts else card)
                )
            ident = path.removeprefix("/v1/board/agents").lstrip("/").split("?")[0]
            if ident:
                found = cards.get(urllib.parse.unquote(ident))
                return (
                    bridge.ApiResponse(200, parse_json_tree(found))
                    if found
                    else bridge.ApiResponse(404, parse_json_tree({"code": "not_found"}))
                )
            return bridge.ApiResponse(200, parse_json_tree({"agents": list(cards.values())}))
        return await message_api(endpoint, method, path, body, headers)

    monkeypatch.setattr(bridge, "_api", api)
    monkeypatch.setattr(bridge, "_sub_cursors", {})
    monkeypatch.setattr(bridge, "_sub_first_read_done", set())
    return cards


def test_new_board_tools_are_discoverable(bridge) -> None:
    async def check() -> None:
        names = {tool.name for tool in await bridge.server.list_tools()}
        assert {"board_status", "board_agents", "board_repos"} <= names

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
    assert "to=sess-1%2Fexplore-abc" in fake_api[-1].path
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
    assert Path(facts.worktree) == tmp_path.resolve()
    assert bridge._github_slug("https://gitlab.com/a/b") == ""


def test_board_status_lease_seconds_and_conflict_warning(
    bridge, fake_api, fake_directory, tmp_path, monkeypatch
) -> None:
    repo = tmp_path / "repo"
    (repo / ".git").mkdir(parents=True)
    (repo / ".git" / "HEAD").write_text("ref: refs/heads/main\n")
    (repo / ".git" / "config").write_text(
        '[remote "origin"]\n\turl = https://github.com/talos-hq/clud.git\n'
    )
    monkeypatch.chdir(repo)

    # Negative lease_seconds is rejected before contacting the daemon.
    bad = json.loads(asyncio.run(bridge.board_status("work", lease_seconds=-1)))
    assert bad["code"] == "invalid_argument"
    assert fake_api == []

    # Default lease_seconds=0 omits lease_ttl_ms on the wire.
    asyncio.run(bridge.board_status("step 1"))
    assert "lease_ttl_ms" not in fake_api[-1].body

    # Explicit lease_seconds>0 forwards lease_ttl_ms and warns on active peer conflict.
    fake_directory["other-worker"] = {
        "id": "other-worker",
        "worktree": str(repo.resolve()),
        "state": "active",
        "working_on": "editing tests",
    }
    res = json.loads(asyncio.run(bridge.board_status("step 2", lease_seconds=15)))
    assert fake_api[-1].body["lease_ttl_ms"] == 15_000
    assert [c["id"] for c in res["conflicts"]] == ["other-worker"]
    assert "other-worker" in res["warning"]


def test_subagent_status_preserves_own_worktree_git_facts_without_repeating_cwd(
    bridge, fake_directory, tmp_path, monkeypatch
) -> None:
    parent_repo = tmp_path / "parent-repo"
    (parent_repo / ".git").mkdir(parents=True)
    (parent_repo / ".git" / "HEAD").write_text("ref: refs/heads/parent-branch\n")
    (parent_repo / ".git" / "config").write_text(
        '[remote "origin"]\n\turl = https://github.com/org/parent.git\n'
    )
    sub_repo = tmp_path / "sub-repo"
    (sub_repo / ".git").mkdir(parents=True)
    (sub_repo / ".git" / "HEAD").write_text("ref: refs/heads/sub-branch\n")
    (sub_repo / ".git" / "config").write_text(
        '[remote "origin"]\n\turl = https://github.com/org/sub.git\n'
    )
    monkeypatch.chdir(parent_repo)

    sub = "sess-1/coder-1234"
    asyncio.run(bridge.board_status("step 1", agent_id=sub, cwd=str(sub_repo)))
    # Follow-up status update omitting cwd must keep sub_repo's git facts, not parent_repo's.
    card = json.loads(asyncio.run(bridge.board_status("step 2", agent_id=sub)))
    assert card["repo"] == "org/sub"
    assert card["branch"] == "sub-branch"
    assert Path(card["worktree"]) == sub_repo.resolve()


def test_board_agents_and_repos_forward_filters(bridge, fake_api, fake_directory, tmp_path) -> None:
    del fake_directory
    target = tmp_path / "repo"
    target.mkdir()
    asyncio.run(
        bridge.board_agents(parent="boss", repo="talos-hq/clud", cwd=str(target), active_only=True)
    )
    agents_path = fake_api[-1].path
    assert agents_path.startswith("/v1/board/agents?")
    agents_qs = urllib.parse.parse_qs(urllib.parse.urlparse(agents_path).query)
    assert agents_qs["parent"] == ["boss"]
    assert agents_qs["repo"] == ["talos-hq/clud"]
    assert Path(agents_qs["cwd"][0]) == target.resolve()
    assert agents_qs["active_only"] == ["true"]

    asyncio.run(bridge.board_repos(repo="talos-hq/clud", cwd=str(target), active_only=True))
    repos_path = fake_api[-1].path
    assert repos_path.startswith("/v1/board/repos?")
    repos_qs = urllib.parse.parse_qs(urllib.parse.urlparse(repos_path).query)
    assert repos_qs["repo"] == ["talos-hq/clud"]
    assert Path(repos_qs["cwd"][0]) == target.resolve()
    assert repos_qs["active_only"] == ["true"]


def test_fallback_mcp_identity_when_env_vars_unset_and_shutdown_release(
    bridge, fake_api, fake_directory, tmp_path, monkeypatch
) -> None:
    del fake_directory
    monkeypatch.setenv("CLUD_BOARD_ID", "   ")
    monkeypatch.setenv("CLUD_SESSION_ID", "")
    monkeypatch.setattr(bridge, "_fallback_board_id", None)
    monkeypatch.setattr(bridge, "_fallback_lease_claimed", False)
    monkeypatch.setattr(bridge, "_fallback_lease_endpoint", None)

    # Fallback id is stable within the process even when env vars are whitespace-only.
    first_id = bridge._board_identity()
    second_id = bridge._board_identity()
    assert first_id == second_id
    assert first_id.startswith("mcp-")

    # board_post carries non-empty `from`.
    posted = json.loads(asyncio.run(bridge.board_post("all", "standalone ping")))
    assert posted["from"] == first_id

    # Clearing via board_status("") clears fallback tracking -> lifespan sends no extra POST.
    monkeypatch.chdir(tmp_path)
    asyncio.run(bridge.board_status("investigating logs"))
    assert bridge._fallback_lease_claimed is True
    assert bridge._fallback_lease_endpoint is not None
    asyncio.run(bridge.board_status(""))
    assert bridge._fallback_lease_claimed is False
    assert bridge._fallback_lease_endpoint is None

    async def _run_lifespan() -> None:
        async with bridge._gateway_lifespan(bridge.server):
            pass

    calls_before = len(fake_api)
    asyncio.run(_run_lifespan())
    assert len(fake_api) == calls_before

    # Re-claiming under fallback id and exiting lifespan releases via cached
    # endpoint WITHOUT calling _discover_api() again (never respawns daemon).
    asyncio.run(bridge.board_status("holding worktree"))

    async def _fail_discover():
        raise AssertionError("_discover_api must not be called during shutdown release")

    monkeypatch.setattr(bridge, "_discover_api", _fail_discover)
    asyncio.run(_run_lifespan())
    assert fake_api[-1] == _ApiCall(
        bridge.HttpMethod.POST,
        "/v1/board/agents",
        {"id": first_id, "release": True},
    )
    assert bridge._fallback_lease_claimed is False
    assert bridge._fallback_lease_endpoint is None

    # Explicit CLUD_SESSION_ID / CLUD_BOARD_ID override fallback immediately.
    monkeypatch.setenv("CLUD_SESSION_ID", "explicit-sess")
    assert bridge._board_identity() == "explicit-sess"
    monkeypatch.setenv("CLUD_BOARD_ID", "explicit-board")
    assert bridge._board_identity() == "explicit-board"


def test_board_read_sends_dedup_direct_and_wait_ms_for_default_cursor_only(
    bridge, fake_api
) -> None:
    asyncio.run(bridge.board_post("sess-1", "hi"))
    asyncio.run(bridge.board_read())
    default_path = fake_api[-1].path
    default_qs = urllib.parse.parse_qs(urllib.parse.urlparse(default_path).query)
    assert default_qs["dedup_direct"] == ["true"]
    assert "wait_ms" not in default_qs

    # Explicit after=0 replay omits dedup_direct so history replay stays intact.
    asyncio.run(bridge.board_read(after=0))
    replay_path = fake_api[-1].path
    replay_qs = urllib.parse.parse_qs(urllib.parse.urlparse(replay_path).query)
    assert "dedup_direct" not in replay_qs

    # Blocking wait passes server-side wait_ms bounded by the slice cap.
    asyncio.run(bridge.board_post("sess-1", "wake"))
    asyncio.run(bridge.board_read(wait_seconds=30))
    wait_path = fake_api[-1].path
    wait_qs = urllib.parse.parse_qs(urllib.parse.urlparse(wait_path).query)
    assert wait_qs["dedup_direct"] == ["true"]
    assert int(wait_qs["wait_ms"][0]) <= int(bridge._BOARD_LONG_POLL_SLICE_SECONDS * 1000)


def test_peek_unread_board_hint_reports_unread_without_consuming(bridge, monkeypatch) -> None:
    seen_paths: list[str] = []

    async def api(endpoint, method, path, body=None, headers=None):
        del endpoint, method, body, headers
        seen_paths.append(path)
        return bridge.ApiResponse(
            200,
            parse_json_tree(
                {
                    "messages": [
                        {"cursor": 4, "from": "hermes", "to": "sess-1", "body": "pivot"},
                        {"cursor": 7, "from": "clud", "to": "sess-1", "body": "status?"},
                    ],
                    "next_cursor": 7,
                }
            ),
        )

    monkeypatch.setattr(bridge, "_api", api)
    monkeypatch.setattr(bridge, "_board_cursor", 2)
    monkeypatch.setenv("CLUD_SESSION_ID", "sess-1")
    monkeypatch.delenv("CLUD_BOARD_ID", raising=False)

    hint = asyncio.run(
        bridge._peek_unread_board_hint(bridge.DaemonEndpoint("http://127.0.0.1:1", "tok"))
    )
    assert hint is not None
    assert hint["count"] == 2
    assert hint["senders"] == ["hermes", "clud"]
    assert hint["latest_cursor"] == 7
    qs = urllib.parse.parse_qs(urllib.parse.urlparse(seen_paths[0]).query)
    assert qs["direct_only"] == ["true"]
    assert qs["dedup_direct"] == ["true"]
    assert qs["peek"] == ["true"]
    assert qs["after"] == ["2"]
    # Cursor must remain untouched after a peek.
    assert bridge._board_cursor == 2


def test_peek_unread_board_hint_ignores_broadcasts_from_older_daemon(bridge, monkeypatch) -> None:
    async def api(endpoint, method, path, body=None, headers=None):
        del endpoint, method, path, body, headers
        return bridge.ApiResponse(
            200,
            parse_json_tree(
                {
                    "messages": [
                        {"cursor": 1, "from": "clud", "to": "all", "body": "broadcast only"},
                    ],
                    "next_cursor": 1,
                }
            ),
        )

    monkeypatch.setattr(bridge, "_api", api)
    monkeypatch.setenv("CLUD_SESSION_ID", "sess-1")
    monkeypatch.delenv("CLUD_BOARD_ID", raising=False)

    hint = asyncio.run(
        bridge._peek_unread_board_hint(bridge.DaemonEndpoint("http://127.0.0.1:1", "tok"))
    )
    assert hint is None


@pytest.mark.parametrize("tool", ["board_read", "board_repos"])
def test_board_tools_surface_a_hung_daemon_as_text(bridge, monkeypatch, tool):
    """#3191: a timed-out daemon API used to escape as an empty tool error."""

    async def discover():
        return bridge.DaemonEndpoint("http://127.0.0.1:1", "tok")

    async def api(endpoint, method, path, body=None, headers=None):
        del endpoint, method, path, body, headers
        raise TimeoutError()

    monkeypatch.setattr(bridge, "_discover_api", discover)
    monkeypatch.setattr(bridge, "_api", api)
    out = json.loads(asyncio.run(getattr(bridge, tool)()))
    assert "daemon API unreachable" in out["error"]
    assert "TimeoutError" in out["error"]
