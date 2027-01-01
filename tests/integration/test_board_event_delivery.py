"""E2E experiments and verification for event-driven board delivery (#2955).

Drives the real `clud` binary (`clud __cmd-scan --event PostToolUse`), the real
isolated `clud` daemon (`Condvar` long-poll + coordinated per-recipient dedup),
and the real MCP bridge (`src/clud/mcp_server.py`) to verify:

1. Focused repro: direct message arrives during a tool call; baseline (hook off)
   requires a separate `board_read` turn, whereas opt-in `CLUD_BOARD_HOOK_DELIVER=1`
   delivers it ONCE via `PostToolUse` `additionalContext` with sender attribution
   and message ID — and emits ZERO stdout bytes when the inbox is empty.
2. Concurrency & race safety: parallel `PostToolUse` hook invocations racing
   with a simultaneous manual `board_read()` deliver every direct message
   EXACTLY ONCE (0 duplicates, 0 dropped).
3. Broadcasts & authorized sender filtering (`CLUD_BOARD_HOOK_SENDERS`): hook
   delivers only authorized direct messages while broadcasts and unlisted
   senders remain explicitly readable via `board_read`.
4. Parent/subagent isolation: subagent `PostToolUse` delivers only its own
   `<parent>/<type>-<short>` mail, and an untyped subagent never steals its
   parent's mail.
5. Event-driven `board_read(wait_seconds=...)`: daemon `Condvar` wakes the
   waiting bridge promptly when a message posts instead of 1s polling ticks.
6. Piggyback unread direct-mail hint on `session_wait` for supervisors waiting
   on a child session (absent when inbox is empty).
"""

from __future__ import annotations

import asyncio
import concurrent.futures
import json
import threading
import time
import urllib.request
from contextlib import contextmanager
from pathlib import Path

import pytest

from tests import process
from tests._timeouts import scaled_float, scaled_urlopen
from tests.json_types import JsonValue
from tests.test_mcp_server import _FakeCtx

from ._daemon_helpers import daemon_env

pytestmark = pytest.mark.integration

pytest.importorskip("mcp")


def _read_daemon_info(state_dir: Path) -> dict:
    return json.loads((state_dir / "daemon.json").read_text(encoding="utf-8"))


def _post_message(state_dir: Path, sender: str, recipient: str, body: str) -> dict:
    info = _read_daemon_info(state_dir)
    port = info["dashboard_port"]
    token = info["api_token"]
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}/v1/board/messages",
        data=json.dumps({"from": sender, "to": recipient, "body": body}).encode("utf-8"),
        headers={
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
        },
        method="POST",
    )
    with scaled_urlopen(req, timeout=10) as resp:
        return json.loads(resp.read().decode("utf-8"))


def _run_post_tool_use(
    clud_binary: Path,
    env: dict[str, str],
    cwd: Path,
    *,
    tool_name: str = "Bash",
    command: str = "echo ok",
    agent_id: str | None = None,
    agent_type: str | None = None,
    event: str = "PostToolUse",
):
    payload: dict[str, JsonValue] = {
        "session_id": env.get("CLUD_SESSION_ID", "sess-hook"),
        "cwd": str(cwd),
        "tool_name": tool_name,
        "tool_input": {"command": command},
    }
    if agent_id is not None:
        payload["agent_id"] = agent_id
    if agent_type is not None:
        payload["agent_type"] = agent_type
    return process.run(
        [str(clud_binary), "__cmd-scan", "--event", event],
        input=json.dumps(payload),
        capture_output=True,
        text=True,
        timeout=30,
        env=env,
    )


@contextmanager
def _isolated_board_env(
    bridge, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path, monkeypatch
):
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
    for key, value in env.items():
        monkeypatch.setenv(key, value)
    monkeypatch.setenv("CLUD_BIN", str(clud_binary))
    monkeypatch.setattr(bridge, "_board_cursor", 0)
    monkeypatch.setattr(bridge, "_board_first_read_done", False)
    monkeypatch.setattr(bridge, "_sub_cursors", {})
    monkeypatch.setattr(bridge, "_sub_first_read_done", set())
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


def test_post_tool_use_direct_delivery_zero_empty_output_and_dedup(
    bridge, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path, monkeypatch
):
    work = tmp_path / "work"
    work.mkdir()
    with _isolated_board_env(bridge, clud_binary, mock_env, tmp_path, monkeypatch) as (
        state_dir,
        base_env,
    ):
        agent_id = "worker-repro"
        monkeypatch.setenv("CLUD_BOARD_ID", agent_id)
        hook_env = {**base_env, "CLUD_BOARD_ID": agent_id}

        # 1. Baseline (opt-out): PostToolUse emits nothing; message waits for board_read.
        msg_base = _post_message(state_dir, "hermes", agent_id, "baseline steer")
        baseline = _run_post_tool_use(clud_binary, hook_env, work)
        assert baseline.returncode == 0
        assert baseline.stdout == ""
        manual_base = json.loads(asyncio.run(bridge.board_read()))
        assert [m["cursor"] for m in manual_base["messages"]] == [msg_base["cursor"]]

        # 2. Opt-in with empty inbox: exact zero stdout bytes.
        opt_in_env = {**hook_env, "CLUD_BOARD_HOOK_DELIVER": "1"}
        empty = _run_post_tool_use(clud_binary, opt_in_env, work)
        assert empty.returncode == 0
        assert empty.stdout == ""

        # 3. Direct message arrives during a tool call -> delivered once on PostToolUse.
        msg_hook = _post_message(state_dir, "hermes", agent_id, "switch to branch feat/x")
        delivered = _run_post_tool_use(clud_binary, opt_in_env, work)
        assert delivered.returncode == 0
        parsed = json.loads(delivered.stdout)
        ctx = parsed["hookSpecificOutput"]["additionalContext"]
        assert f"[#{msg_hook['cursor']} from hermes] switch to branch feat/x" in ctx

        # 4. Subsequent PostToolUse AND subsequent manual board_read see ZERO duplicates.
        again = _run_post_tool_use(clud_binary, opt_in_env, work)
        assert again.returncode == 0
        assert again.stdout == ""
        manual_after = json.loads(asyncio.run(bridge.board_read()))
        assert manual_after["messages"] == []

        # 5. Commands that PreToolUse would deny/rewrite (e.g. `cargo test`, `cd /tmp`)
        #    must NEVER exit 2 or double-print JSON on PostToolUse.
        msg_policy = _post_message(state_dir, "hermes", agent_id, "after cargo finish")
        post_policy = _run_post_tool_use(
            clud_binary, opt_in_env, work, command="cargo test && cd /tmp"
        )
        assert post_policy.returncode == 0, post_policy.stderr
        parsed_policy = json.loads(post_policy.stdout)
        assert (
            f"[#{msg_policy['cursor']} from hermes] after cargo finish"
            in parsed_policy["hookSpecificOutput"]["additionalContext"]
        )


def test_parallel_hooks_and_manual_read_race_deliver_exactly_once(
    bridge, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path, monkeypatch
):
    work = tmp_path / "work"
    work.mkdir()
    with _isolated_board_env(bridge, clud_binary, mock_env, tmp_path, monkeypatch) as (
        state_dir,
        base_env,
    ):
        agent_id = "worker-race"
        monkeypatch.setenv("CLUD_BOARD_ID", agent_id)
        opt_in_env = {
            **base_env,
            "CLUD_BOARD_ID": agent_id,
            "CLUD_BOARD_HOOK_DELIVER": "1",
        }
        posted_cursors: list[int] = []
        for idx in range(5):
            posted = _post_message(state_dir, "clud", agent_id, f"directive-{idx}")
            posted_cursors.append(posted["cursor"])

        def invoke_hook() -> list[int]:
            res = _run_post_tool_use(clud_binary, opt_in_env, work)
            assert res.returncode == 0
            if not res.stdout.strip():
                return []
            ctx = json.loads(res.stdout)["hookSpecificOutput"]["additionalContext"]
            return [c for c in posted_cursors if f"[#{c} from clud]" in ctx]

        def invoke_manual() -> list[int]:
            page = json.loads(asyncio.run(bridge.board_read()))
            return [m["cursor"] for m in page["messages"]]

        with concurrent.futures.ThreadPoolExecutor(max_workers=7) as pool:
            futures = [pool.submit(invoke_hook) for _ in range(6)]
            futures.append(pool.submit(invoke_manual))
            seen: list[int] = []
            for fut in futures:
                seen.extend(fut.result())

        # Every direct message must be delivered exactly once across all racing paths.
        assert sorted(seen) == sorted(posted_cursors), f"race mismatch: {seen} vs {posted_cursors}"


def test_sender_allowlist_broadcasts_and_subagent_isolation(
    bridge, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path, monkeypatch
):
    work = tmp_path / "work"
    work.mkdir()
    with _isolated_board_env(bridge, clud_binary, mock_env, tmp_path, monkeypatch) as (
        state_dir,
        base_env,
    ):
        parent_id = "boss-agent"
        sub_raw_id = "abc12345ffff"
        sub_board_id = f"{parent_id}/explore-abc12345"
        monkeypatch.setenv("CLUD_BOARD_ID", parent_id)

        bc = _post_message(state_dir, "clud", "all", "broadcast notice")
        unlisted = _post_message(state_dir, "random-peer", parent_id, "unlisted sender note")
        auth_parent = _post_message(state_dir, "hermes", parent_id, "authorized parent steer")
        auth_sub = _post_message(state_dir, "hermes", sub_board_id, "authorized subagent steer")

        env = {
            **base_env,
            "CLUD_BOARD_ID": parent_id,
            "CLUD_BOARD_HOOK_DELIVER": "1",
            "CLUD_BOARD_HOOK_SENDERS": "clud,hermes",
        }

        # Untyped subagent (agent_id without agent_type) must NOT steal parent's mail.
        untyped = _run_post_tool_use(clud_binary, env, work, agent_id=sub_raw_id)
        assert untyped.returncode == 0
        assert untyped.stdout == ""

        # Typed subagent receives ONLY its own mail.
        sub_res = _run_post_tool_use(
            clud_binary, env, work, agent_id=sub_raw_id, agent_type="Explore"
        )
        assert sub_res.returncode == 0
        sub_ctx = json.loads(sub_res.stdout)["hookSpecificOutput"]["additionalContext"]
        assert f"[#{auth_sub['cursor']} from hermes] authorized subagent steer" in sub_ctx
        assert "authorized parent steer" not in sub_ctx

        # Parent receives ONLY its authorized direct mail (not broadcast, not unlisted).
        parent_res = _run_post_tool_use(clud_binary, env, work)
        assert parent_res.returncode == 0
        parent_ctx = json.loads(parent_res.stdout)["hookSpecificOutput"]["additionalContext"]
        assert f"[#{auth_parent['cursor']} from hermes] authorized parent steer" in parent_ctx
        assert "broadcast notice" not in parent_ctx
        assert "unlisted sender note" not in parent_ctx

        # Manual board_read for parent still sees broadcast + unlisted sender, and NOT auth_parent.
        manual = json.loads(asyncio.run(bridge.board_read()))
        manual_cursors = [m["cursor"] for m in manual["messages"]]
        assert bc["cursor"] in manual_cursors
        assert unlisted["cursor"] in manual_cursors
        assert auth_parent["cursor"] not in manual_cursors


def test_event_driven_wait_wakeup_and_session_wait_unread_hint(
    bridge, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path, monkeypatch
):
    work = tmp_path / "work"
    work.mkdir()
    with _isolated_board_env(bridge, clud_binary, mock_env, tmp_path, monkeypatch) as (
        state_dir,
        base_env,
    ):
        del base_env
        supervisor_id = "supervisor-event"
        monkeypatch.setenv("CLUD_BOARD_ID", supervisor_id)

        # 1. Event-driven board_read(wait_seconds=10) wakes immediately on post via Condvar.
        post_time: dict[str, float] = {}

        def delayed_post() -> None:
            time.sleep(0.15)
            post_time["at"] = time.monotonic()
            _post_message(state_dir, "hermes", supervisor_id, "instant wake")

        poster = threading.Thread(target=delayed_post, daemon=True)
        poster.start()
        page = json.loads(asyncio.run(bridge.board_read(wait_seconds=10)))
        wake_elapsed = time.monotonic() - post_time["at"]
        poster.join(timeout=scaled_float(5))
        assert [m["body"] for m in page["messages"]] == ["instant wake"]
        assert wake_elapsed < 0.5, f"expected prompt event-driven wakeup, took {wake_elapsed:.3f}s"

        # 2. Piggyback unread direct-mail hint on session_wait (absent when inbox empty).
        started = json.loads(
            asyncio.run(
                bridge.session_start(
                    prompt="say hello",
                    ctx=_FakeCtx(),
                    backend="codex",
                    cwd=str(work),
                )
            )
        )
        sid = started["session_id"]
        clean_wait = json.loads(asyncio.run(bridge.session_wait(sid, _FakeCtx(), wait_seconds=30)))
        assert "board_unread" not in clean_wait

        # Now resume the session while posting direct steering mail for the supervisor.
        unread_msg = _post_message(state_dir, "hermes", supervisor_id, "urgent pivot")
        turn2 = json.loads(
            asyncio.run(
                bridge.session_start(
                    prompt="second step",
                    ctx=_FakeCtx(),
                    backend="codex",
                    cwd=str(work),
                    resume_session_id=sid,
                )
            )
        )
        assert turn2.get("session_id") == sid, turn2
        hinted_wait = json.loads(
            asyncio.run(
                bridge.session_wait(
                    sid,
                    _FakeCtx(),
                    wait_seconds=30,
                    turn_id=turn2.get("turn_id", ""),
                )
            )
        )
        assert "board_unread" in hinted_wait
        assert hinted_wait["board_unread"]["count"] == 1
        assert hinted_wait["board_unread"]["senders"] == ["hermes"]
        assert hinted_wait["board_unread"]["latest_cursor"] == unread_msg["cursor"]
        # Peek must not consume the message: manual board_read still receives it.
        after_hint = json.loads(asyncio.run(bridge.board_read()))
        assert [m["cursor"] for m in after_hint["messages"]] == [unread_msg["cursor"]]
