"""Tests for the async session surface of the bundled MCP bridge.

These drive the bridge against an in-process stand-in for clud's
``/v1/sessions`` daemon API, so no real clud binary, daemon, or agent run is
needed. The fake exposes exactly the contract the bridge relies on: create +
submit a turn (202, immediately), a pollable session record, cursor-paged
events, and a kill.
"""

from __future__ import annotations

import asyncio
import json
import threading
import time
from dataclasses import dataclass
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest

from ci.ci_types import StrMap
from clud._json_node import parse_json_tree
from tests.json_types import JsonValue
from tests.test_mcp_server import _fake_clud, _FakeCtx


def _run(coro):
    """Run one bridge coroutine to completion."""
    return asyncio.run(coro)


def _seal_context() -> SimpleNamespace:
    return SimpleNamespace(session=SimpleNamespace(send_log_message=AsyncMock()))


@dataclass(frozen=True)
class _RecordedRequest:
    method: str
    path: str
    headers: StrMap
    body: JsonValue = None


class _DaemonState:
    """Mutable state shared with the fake daemon's request handler."""

    def __init__(self) -> None:
        self.seal_after_polls = 1
        self.polls = 0
        self.requests: list[_RecordedRequest] = []
        self.events: list[dict] = []
        self.created_at_ms = int(time.time() * 1000) - 5000
        #: None = the default (running until `seal_after_polls`), else one of
        #: "idle" / "failed" / "terminated".
        self.terminal_state: str | None = None
        #: Override the recorded turns list (e.g. [] for the submit window).
        self.turns: list[dict] | None = None
        #: Per-session seal override: session_id -> polls needed before it seals.
        self.seal_after_by_session: dict[str, int] = {}
        #: Per-session poll counters, used with `seal_after_by_session`.
        self.polls_by_session: dict[str, int] = {}
        self.base_url = ""
        self.backend = "claude"
        #: client_msg_id -> seq, mirroring the daemon's idempotency.
        self.injections: dict[str, int] = {}
        self.injection_history: list[dict] = []


def _make_handler(state: _DaemonState):  # noqa: C901
    class _Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, format, *args) -> None:
            """Silence per-request logging so pytest output stays clean."""

        def _send(self, code: int, payload) -> None:
            body = json.dumps(payload).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def _record(self, method: str, body=None) -> str:
            path = self.path
            state.requests.append(
                _RecordedRequest(
                    method,
                    path,
                    StrMap({k.lower(): v for k, v in self.headers.items()}),
                    body,
                )
            )
            return path

        def _record_payload(self, session_id: str) -> dict:
            state.polls += 1
            if session_id in state.seal_after_by_session:
                seen = state.polls_by_session.get(session_id, 0) + 1
                state.polls_by_session[session_id] = seen
                sealed = seen >= state.seal_after_by_session[session_id]
            else:
                sealed = state.polls >= state.seal_after_polls
            session_state = state.terminal_state or ("idle" if sealed else "running")
            active = None if (state.terminal_state or sealed) else "turn-1"
            if state.turns is not None:
                turns = list(state.turns)
            else:
                turns = [
                    {
                        "id": "turn-1",
                        "state": "completed" if sealed else "running",
                        "disposition": "exit_0" if sealed else None,
                        "generation": 1,
                        "completed_at_ms": state.created_at_ms + 1200 if sealed else None,
                    }
                ]
            return {
                "schema_version": 1,
                "id": session_id,
                "backend": state.backend,
                "cwd": "/tmp",
                "state": session_state,
                "generation": 1,
                "current_turn_id": active,
                "created_at_ms": state.created_at_ms,
                "updated_at_ms": int(time.time() * 1000),
                "last_error": None,
                "turns": turns,
                "injections": state.injection_history,
                "events": [],
                "next_event_cursor": len(state.events) + 1,
            }

        def do_GET(self) -> None:
            path = self._record("GET")
            route, _, query = path.partition("?")
            if route == "/v1/health":
                return self._send(200, {"status": "ok", "api_version": "v1"})
            if route == "/v1/models":
                return self._send(
                    200,
                    {
                        "codex": {
                            "default_model": "gpt-6.3-astra",
                            "default_effort": "medium",
                            "default_source": "published",
                            "families": {
                                "astra": "gpt-6.3-astra",
                                "sol": "gpt-6.2-sol",
                                "terra": "gpt-6.1-terra",
                                "luna": "gpt-6-luna",
                            },
                            "models": [
                                {
                                    "id": "gpt-6.3-astra",
                                    "cli_id": "codex-astra",
                                    "discovery_id": "clud-claude-codex-astra",
                                    "default": True,
                                    "default_effort": "medium",
                                    "source": "published",
                                }
                            ],
                        }
                    },
                )
            if route.startswith("/v1/sessions/") and route.endswith("/events"):
                after = 0
                limit = 128
                for pair in query.split("&"):
                    key, _, value = pair.partition("=")
                    if key == "after" and value:
                        after = int(value)
                    elif key == "limit" and value:
                        limit = int(value)
                page = [ev for ev in state.events if ev["cursor"] > after][:limit]
                next_cursor = page[-1]["cursor"] if page else after
                return self._send(
                    200,
                    {"events": page, "next_cursor": next_cursor, "retention_gap": False},
                )
            if route.startswith("/v1/sessions/"):
                session_id = route[len("/v1/sessions/") :]
                if session_id == "missing":
                    return self._send(404, {"code": "not_found", "message": "session not found"})
                return self._send(200, self._record_payload(session_id))
            if route == "/v1/sessions":
                return self._send(200, [])
            return self._send(404, {"code": "not_found", "message": "API route not found"})

        def _read_body(self):
            length = int(self.headers.get("Content-Length") or 0)
            raw = self.rfile.read(length) if length else b""
            if not raw:
                return None
            try:
                return json.loads(raw)
            except json.JSONDecodeError:
                return raw.decode("utf-8", "replace")

        def do_POST(self) -> None:
            body = self._read_body()
            path = self._record("POST", body)
            if path == "/v1/sessions":
                return self._send(
                    201,
                    {
                        "id": "sess-created-1",
                        "state": "starting",
                        "turns": [],
                        "created_at_ms": int(time.time() * 1000),
                    },
                )
            if path.startswith("/v1/sessions/") and path.endswith("/turns"):
                return self._send(
                    202,
                    {
                        "session_id": path[len("/v1/sessions/") : -len("/turns")],
                        "turn_id": "turn-1",
                        "generation": 1,
                        "status": "started",
                    },
                )
            if path.startswith("/v1/sessions/") and path.endswith("/inject"):
                return self._inject(path[len("/v1/sessions/") : -len("/inject")], body)
            return self._send(404, {"code": "not_found", "message": "API route not found"})

        def _inject(self, session_id: str, body) -> None:
            if session_id == "sealed":
                return self._send(
                    409, {"code": "session_sealed", "message": "session is terminated"}
                )
            if session_id == "dsh":
                return self._send(
                    422,
                    {
                        "code": "harness_not_supported",
                        "message": "harness 'deepseek' cannot take injected turns",
                    },
                )
            duplicate = body["client_msg_id"] in state.injections
            seen = state.injections.setdefault(body["client_msg_id"], len(state.injections) + 1)
            return self._send(
                202,
                {
                    "accepted": True,
                    "session_id": session_id,
                    "seq": seen,
                    "state": "queued",
                    "duplicate": duplicate,
                },
            )

        def do_DELETE(self) -> None:
            path = self._record("DELETE")
            if path == "/v1/sessions/missing":
                return self._send(404, {"code": "not_found", "message": "session not found"})
            return self._send(200, {"status": "terminated"})

    return _Handler


@pytest.fixture
def daemon():
    """A live in-process stand-in for the clud daemon API."""
    state = _DaemonState()
    server = ThreadingHTTPServer(("127.0.0.1", 0), _make_handler(state))
    thread = threading.Thread(
        target=server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True
    )
    thread.start()
    state.base_url = f"http://127.0.0.1:{server.server_address[1]}"
    try:
        yield state
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


@pytest.fixture
def wired(bridge, daemon, tmp_path, monkeypatch):
    """Point the bridge's `clud daemon api-info` at the fake daemon."""
    doc = json.dumps({"base_url": daemon.base_url, "token": "tok"})
    monkeypatch.setenv("CLUD_BIN", _fake_clud(tmp_path, doc + "\n"))
    monkeypatch.setattr(bridge, "_WAIT_TICK_SECONDS", 0.01)
    return daemon


def _result(raw: str) -> dict:
    return json.loads(raw)


def _event(cursor: int, turn_id: str, text: str) -> dict:
    line = json.dumps(
        {"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}}
    )
    return _jsonl_event(cursor, turn_id, line)


def _jsonl_event(cursor: int, turn_id: str, line: str) -> dict:
    return {
        "cursor": cursor,
        "at_ms": cursor,
        "turn_id": turn_id,
        "kind": "raw_jsonl",
        "data": {"line": line},
    }


# --------------------------------------------------------------------------- #
# session_start
# --------------------------------------------------------------------------- #


def test_session_start_returns_handle_immediately_without_waiting(bridge, wired, tmp_path):
    payload = _result(
        _run(bridge.session_start("hello", _seal_context(), cwd=str(tmp_path), wait_seconds=0))
    )
    assert payload["session_id"] == "sess-created-1"
    assert payload["turn_id"] == "turn-1"
    assert payload["done"] is False
    assert payload["state"] == "submitted"
    # The turn POST carries an idempotency key so a client retry cannot start a
    # second run.
    turn_posts = [r for r in wired.requests if r.path.endswith("/turns")]
    assert len(turn_posts) == 1
    assert turn_posts[0].headers.get("idempotency-key")


def test_session_start_declares_mcp_origin_at_creation(bridge, wired, tmp_path):
    _run(bridge.session_start("hello", _seal_context(), cwd=str(tmp_path), wait_seconds=0))
    creates = [r for r in wired.requests if r.method == "POST" and r.path == "/v1/sessions"]
    assert len(creates) == 1
    assert creates[0].body["origin"] == "mcp"


def test_session_start_with_wait_returns_the_sealed_answer(bridge, wired, tmp_path):
    wired.events = [_event(1, "turn-1", "the answer")]
    ctx = _seal_context()

    async def start():
        result = await bridge.session_start("hello", ctx, cwd=str(tmp_path), wait_seconds=30)
        assert not bridge._seal_watchers
        return _result(result)

    payload = _run(start())
    assert payload["done"] is True
    assert payload["text"] == "the answer"
    assert payload["turn"]["disposition"] == "exit_0"
    ctx.session.send_log_message.assert_not_awaited()


@pytest.mark.parametrize(
    ("turn_state", "disposition", "state", "exit_code", "first_line"),
    [
        ("completed", "exit_0", "idle", 0, "é" * 401),
        ("failed", "exit_-9", "failed", -9, "failed first line"),
        ("killed", "terminal_kill_pending", "failed", None, "interrupted first line"),
    ],
)
def test_session_start_announces_seal_once(
    bridge, monkeypatch, turn_state, disposition, state, exit_code, first_line
):
    endpoint = bridge.DaemonEndpoint(base_url="http://127.0.0.1:1", token="tok")
    sealed = bridge.SessionRecord.parse_wire(
        parse_json_tree(
            {
                "state": "running",  # A newer turn started before the watcher saw the seal.
                "turns": [
                    {
                        "id": "turn-1",
                        "state": turn_state,
                        "disposition": disposition,
                        "created_at_ms": 1000,
                        "completed_at_ms": 2250,
                    },
                    {"id": "turn-2", "state": "running"},
                ],
            }
        )
    )
    waiting = bridge.SessionRecord.parse_wire(
        parse_json_tree({"state": "running", "turns": [{"id": "turn-1", "state": "running"}]})
    )
    poller = AsyncMock(side_effect=[waiting, sealed])
    monkeypatch.setattr(bridge, "_session_record", poller)
    monkeypatch.setattr(
        bridge,
        "_collect_events",
        AsyncMock(
            return_value=SimpleNamespace(
                text=first_line + "\nsecond line", events=(), truncated=False
            )
        ),
    )
    monkeypatch.setattr(bridge, "_WAIT_TICK_SECONDS", 0)
    monkeypatch.setattr(
        bridge,
        "_resolve_and_start",
        AsyncMock(return_value=bridge.ResolvedStart(endpoint, "sess-1", "turn-1")),
    )
    ctx = _seal_context()

    async def start_and_wait_for_notification():
        payload = _result(await bridge.session_start("hello", ctx, wait_seconds=0))
        assert payload["done"] is False
        ctx.session.send_log_message.assert_not_awaited()
        (watcher,) = bridge._seal_watchers
        await watcher
        assert not bridge._seal_watchers

    _run(start_and_wait_for_notification())
    assert poller.await_count == 2
    poller.assert_awaited_with(endpoint, "sess-1")
    ctx.session.send_log_message.assert_awaited_once()
    notification = ctx.session.send_log_message.await_args.kwargs
    assert isinstance(notification["data"], str)
    assert notification | {"data": json.loads(notification["data"])} == {
        "level": "info",
        "logger": "clud.session",
        "data": {
            "kind": "clud.session.sealed",
            "schema": 1,
            "session_id": "sess-1",
            "turn_id": "turn-1",
            "state": state,
            "exit_code": exit_code,
            "summary": first_line[:400],
            "elapsed_ms": 1250,
        },
    }


def test_seal_watcher_swallows_send_failure(bridge, monkeypatch, caplog):
    endpoint = bridge.DaemonEndpoint(base_url="http://127.0.0.1:1", token="tok")
    sealed = bridge.SessionRecord.parse_wire(
        parse_json_tree({"state": "failed", "turns": [{"id": "turn-1", "state": "failed"}]})
    )
    monkeypatch.setattr(
        bridge, "_wait_for_turn", AsyncMock(return_value=bridge.TurnWaitResult(sealed, 0))
    )
    monkeypatch.setattr(
        bridge,
        "_collect_events",
        AsyncMock(return_value=SimpleNamespace(text="", events=(), truncated=False)),
    )
    session = _seal_context().session
    session.send_log_message.side_effect = BrokenPipeError("stdio closed")

    with caplog.at_level("DEBUG", logger=bridge.__name__):
        _run(bridge._announce_seal(session, endpoint, "sess-1", "turn-1"))

    session.send_log_message.assert_awaited_once()
    assert "Seal watcher stopped for sess-1/turn-1" in caplog.text


@pytest.mark.parametrize("error", [OSError("daemon closed"), asyncio.CancelledError()])
def test_seal_watcher_swallows_poll_failure(bridge, monkeypatch, caplog, error):
    endpoint = bridge.DaemonEndpoint(base_url="http://127.0.0.1:1", token="tok")
    monkeypatch.setattr(bridge, "_wait_for_turn", AsyncMock(side_effect=error))
    session = _seal_context().session

    with caplog.at_level("DEBUG", logger=bridge.__name__):
        _run(bridge._announce_seal(session, endpoint, "sess-1", "turn-1"))

    session.send_log_message.assert_not_awaited()
    assert "Seal watcher stopped for sess-1/turn-1" in caplog.text


def test_seal_watcher_stops_at_deadline(bridge, monkeypatch, caplog):
    endpoint = bridge.DaemonEndpoint(base_url="http://127.0.0.1:1", token="tok")
    monkeypatch.setattr(bridge, "_SEAL_WATCH_SECONDS", 0.01)
    session = _seal_context().session

    async def check_deadline():
        async def stalled_poll(*args):
            await asyncio.Event().wait()

        poller = AsyncMock(side_effect=stalled_poll)
        monkeypatch.setattr(bridge, "_wait_for_turn", poller)
        await asyncio.wait_for(bridge._announce_seal(session, endpoint, "sess-1", "turn-1"), 1)
        poller.assert_awaited_once_with(endpoint, "sess-1", "turn-1", 0.01)

    with caplog.at_level("DEBUG", logger=bridge.__name__):
        _run(check_deadline())

    session.send_log_message.assert_not_awaited()
    assert "Seal watcher stopped for sess-1/turn-1" not in caplog.text


def test_session_start_rejects_unknown_backend_and_empty_prompt(bridge, wired):
    bad_backend = _result(_run(bridge.session_start("hi", _FakeCtx(), backend="gpt")))
    assert "unknown backend" in bad_backend["error"]
    empty = _result(_run(bridge.session_start("   ", _FakeCtx())))
    assert "must not be empty" in empty["error"]


def test_session_start_rejects_a_missing_cwd(bridge, wired):
    payload = _result(_run(bridge.session_start("hi", _FakeCtx(), cwd="/nope/nope")))
    assert "is not a directory" in payload["error"]


def test_session_start_resumes_an_existing_session_without_creating_one(bridge, wired, tmp_path):
    payload = _result(
        _run(
            bridge.session_start(
                "more", _seal_context(), cwd=str(tmp_path), resume_session_id="sess-old"
            )
        )
    )
    assert payload["session_id"] == "sess-old"
    assert not [r for r in wired.requests if r.method == "POST" and r.path == "/v1/sessions"]


# --------------------------------------------------------------------------- #
# session_status / session_wait
# --------------------------------------------------------------------------- #


def test_session_wait_times_out_cleanly_instead_of_erroring(bridge, wired):
    wired.seal_after_polls = 10_000  # never seals inside the budget
    payload = _result(_run(bridge.session_wait("sess-x", _FakeCtx(), wait_seconds=0.05)))
    assert payload["done"] is False
    assert payload["session_id"] == "sess-x"
    assert "STILL RUNNING" in payload["note"]
    assert "error" not in payload


def test_session_wait_returns_as_soon_as_the_turn_seals(bridge, wired):
    wired.seal_after_polls = 2
    started = time.monotonic()
    payload = _result(_run(bridge.session_wait("sess-x", _FakeCtx(), wait_seconds=30)))
    elapsed = time.monotonic() - started
    assert payload["done"] is True
    assert elapsed < 5, "a wait must return on completion, not burn its budget"
    assert payload["waited_s"] < 5


# --------------------------------------------------------------------------- #
# session_wait_any (fan-out)
# --------------------------------------------------------------------------- #


def test_session_wait_any_returns_on_the_first_completion(bridge, wired):
    # sess-slow never seals inside the budget; sess-fast seals on its 2nd poll.
    wired.seal_after_polls = 10_000
    wired.seal_after_by_session = {"sess-fast": 2}
    started = time.monotonic()
    payload = _result(
        _run(bridge.session_wait_any(["sess-slow", "sess-fast"], _FakeCtx(), wait_seconds=30))
    )
    elapsed = time.monotonic() - started
    assert payload["done"] is True
    assert payload["session_id"] == "sess-fast"
    # The whole point: a turn must buy a completion, not a timeout.
    assert elapsed < 5, "a fan-out wait must return on the first completion"
    assert payload["waited_s"] < 5
    # The rest of the fan-out is reported without expanding it.
    assert [row["session_id"] for row in payload["still_running"]] == ["sess-slow"]
    assert payload["still_running"][0]["state"] == "running"


def test_session_wait_any_expands_only_the_session_that_woke_it(bridge, wired):
    wired.events = [_event(1, "turn-1", "the answer")]
    wired.seal_after_by_session = {"sess-a": 1, "sess-b": 1}
    payload = _result(
        _run(bridge.session_wait_any(["sess-a", "sess-b"], _FakeCtx(), wait_seconds=30))
    )
    assert payload["done"] is True
    expanded = [row for row in payload["sealed"] if row.get("expanded")]
    collapsed = [row for row in payload["sealed"] if not row.get("expanded")]
    assert len(expanded) == 1
    assert expanded[0]["text"] == "the answer"
    # A second completion in the same tick is named, not expanded: the wake
    # payload stays flat however wide the fan-out is.
    assert [row["session_id"] for row in collapsed] == ["sess-b"]
    assert "session_result" in collapsed[0]["note"]


def test_session_wait_any_times_out_cleanly_without_poll_advice(bridge, wired):
    wired.seal_after_polls = 10_000
    payload = _result(
        _run(bridge.session_wait_any(["sess-x", "sess-y"], _FakeCtx(), wait_seconds=0))
    )
    assert payload["done"] is False
    assert "error" not in payload
    assert "NO CHILD FINISHED" in payload["note"]
    # The re-arm must be another wait, never a status poll.
    assert "session_status" in payload["note"]
    assert payload["next_wait_seconds"] == bridge._DEFAULT_WAIT_SECONDS
    assert {row["session_id"] for row in payload["still_running"]} == {"sess-x", "sess-y"}


def test_session_wait_any_shares_the_session_wait_budget(bridge):
    import inspect

    default = inspect.signature(bridge.session_wait_any).parameters["wait_seconds"].default
    assert default == bridge._DEFAULT_WAIT_SECONDS


def test_session_wait_any_reports_a_vanished_child_instead_of_failing(bridge, wired):
    wired.seal_after_polls = 10_000
    payload = _result(
        _run(bridge.session_wait_any(["missing", "sess-y"], _FakeCtx(), wait_seconds=0))
    )
    assert payload["done"] is False
    assert [row["session_id"] for row in payload["unreadable"]] == ["missing"]
    assert [row["session_id"] for row in payload["still_running"]] == ["sess-y"]


def test_session_wait_any_rejects_an_empty_or_oversized_fan_out(bridge, wired):
    empty = _result(_run(bridge.session_wait_any([], _FakeCtx())))
    assert empty["ok"] is False
    assert "session_ids is required" in empty["message"]
    too_many = [f"sess-{i}" for i in range(17)]
    oversized = _result(_run(bridge.session_wait_any(too_many, _FakeCtx())))
    assert oversized["ok"] is False
    assert "at most 16" in oversized["message"]


def test_session_wait_any_validates_every_id_before_touching_the_daemon(bridge, wired):
    payload = _result(_run(bridge.session_wait_any(["sess-ok", "not a session"], _FakeCtx())))
    assert payload["ok"] is False
    assert payload["code"] == "invalid_session_id"
    assert not wired.requests, "validation must not reach the daemon"


def test_an_unrecorded_turn_is_not_reported_done_while_the_session_lives(bridge, wired):
    # A session that is idle with no turn record yet (the submit window) must
    # not be mistaken for a finished run.
    wired.turns = []
    wired.seal_after_polls = 1
    payload = _result(_run(bridge.session_status("sess-x", _FakeCtx())))
    assert payload["state"] == "idle"
    assert payload["done"] is False


def test_session_wait_default_budget_stays_below_hermes_client_ceiling(bridge):
    """#3279: default 300 s wait leaves headroom below Hermes's 420 s ceiling."""
    import inspect

    default = inspect.signature(bridge.session_wait).parameters["wait_seconds"].default
    assert default == bridge._DEFAULT_WAIT_SECONDS == 300
    assert default <= 360
    assert default < 420 < bridge._CLIENT_TOOL_DEADLINE_S


def test_a_timed_out_wait_says_re_arm_instead_of_poll(bridge, wired):
    wired.seal_after_polls = 10_000  # never seals inside the budget
    payload = _result(_run(bridge.session_wait("sess-x", _FakeCtx(), wait_seconds=0.05)))
    assert payload["done"] is False
    assert payload["next_wait_seconds"] == bridge._DEFAULT_WAIT_SECONDS
    assert "Re-arm with" in payload["note"]
    assert "session_status/session_result" in payload["note"]
    assert "do not relaunch" in payload["note"]


def test_an_unwaited_result_probe_does_not_hand_out_a_wait_budget(bridge, wired):
    """Only a wait that ran out re-arms; an instant probe must not look like one."""
    wired.seal_after_polls = 10_000
    payload = _result(_run(bridge.session_result("sess-x", _FakeCtx())))
    assert payload["done"] is False
    assert "next_wait_seconds" not in payload
    assert "STILL RUNNING" in payload["note"]


def test_a_dead_session_seals_an_unrecorded_turn(bridge, wired):
    wired.turns = []
    wired.terminal_state = "terminated"
    payload = _result(_run(bridge.session_status("sess-x", _FakeCtx())))
    assert payload["state"] == "terminated"
    assert payload["done"] is True


@pytest.mark.parametrize("tool", ["session_status", "session_result"])
def test_session_probe_exposes_pending_and_replaced_directives(bridge, wired, tool):
    expected = [
        {"seq": 1, "from": "sender-a", "state": "superseded", "superseded_by_seq": 3},
        {"seq": 2, "from": "sender-b", "state": "queued", "superseded_by_seq": None},
    ]
    wired.injection_history = [
        *[dict(entry, message="private prompt") for entry in expected],
        {"seq": 3, "kind": "directive", "state": "delivered"},
        {"seq": 4, "kind": "note", "state": "queued"},
    ]
    payload = _result(_run(getattr(bridge, tool)("sess-x", _FakeCtx())))
    assert payload["directives"] == expected


def test_session_status_reports_a_missing_session(bridge, wired):
    payload = _result(_run(bridge.session_status("missing", _FakeCtx())))
    assert "session lookup failed (404)" in payload["error"]
    assert payload["session_id"] == "missing"


# --------------------------------------------------------------------------- #
# session_result
# --------------------------------------------------------------------------- #


def test_session_result_pages_events_with_a_cursor(bridge, wired):
    wired.events = [_event(i + 1, "turn-1", f"line-{i}") for i in range(150)]
    payload = _result(_run(bridge.session_result("sess-x", _FakeCtx(), turn_id="turn-1")))
    assert payload["done"] is True
    assert payload["next_cursor"] == 150
    assert "line-0" in payload["text"]
    assert "line-149" in payload["text"]

    # Continuing from the cursor reads nothing new (no double-counting).
    again = _result(
        _run(
            bridge.session_result(
                "sess-x", _FakeCtx(), turn_id="turn-1", after=payload["next_cursor"]
            )
        )
    )
    assert again["text"] == ""
    assert again["next_cursor"] == 150


@pytest.mark.parametrize("tool", ["session_result", "session_wait", "session_wait_any"])
def test_session_tools_assemble_codex_messages(bridge, wired, tool):
    lines = [
        '{"type":"item.updated","item":{"id":"item_1","type":"agent_message","text":"Draft"}}',
        '{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"Progress"}}',
        '{"type":"item.completed","item":{"id":"item_2","type":"reasoning","text":"Private"}}',
        '{"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"Filed."}}',
        '{"type":"turn.completed"}',
    ]
    wired.events = [_jsonl_event(cursor, "turn-1", line) for cursor, line in enumerate(lines, 1)]
    session = ["sess-x"] if tool == "session_wait_any" else "sess-x"
    payload = _result(_run(getattr(bridge, tool)(session, _FakeCtx())))
    assert payload["done"] is True
    result = payload["sealed"][0] if tool == "session_wait_any" else payload
    assert result["text"] == "Progress\nFiled."
    assert result["elapsed_s"] == 1.2


def test_session_elapsed_freezes_at_requested_turn_completion(bridge, wired):
    wired.seal_after_polls = 10_000
    wired.turns = [
        {
            "id": "turn-0",
            "state": "completed",
            "completed_at_ms": wired.created_at_ms + 1200,
        },
        {"id": "turn-1", "state": "running", "completed_at_ms": None},
    ]
    finished = _result(_run(bridge.session_result("sess-x", _FakeCtx(), turn_id="turn-0")))
    running = _result(_run(bridge.session_result("sess-x", _FakeCtx())))
    assert finished["elapsed_s"] == 1.2
    assert running["elapsed_s"] >= 5.0


def test_session_result_filters_by_turn(bridge, wired):
    wired.events = [_event(1, "turn-9", "other"), _event(2, "turn-1", "mine")]
    payload = _result(_run(bridge.session_result("sess-x", _FakeCtx(), turn_id="turn-1")))
    assert payload["text"] == "mine"


def test_session_result_can_include_the_raw_events(bridge, wired):
    wired.events = [_event(1, "turn-1", "mine")]
    payload = _result(_run(bridge.session_result("sess-x", _FakeCtx(), include_events=True)))
    assert payload["events"][0]["kind"] == "raw_jsonl"
    assert payload["retention_gap"] is False


# --------------------------------------------------------------------------- #
# session_kill
# --------------------------------------------------------------------------- #


def test_session_kill_reports_termination(bridge, wired):
    payload = _result(_run(bridge.session_kill("sess-x", _FakeCtx())))
    assert payload == {"ok": True, "session_id": "sess-x", "status": "terminated"}
    assert [r for r in wired.requests if r.method == "DELETE"]


def test_session_kill_surfaces_a_failure_with_the_handle(bridge, wired):
    payload = _result(_run(bridge.session_kill("missing", _FakeCtx())))
    assert "kill failed (404)" in payload["error"]
    assert payload["session_id"] == "missing"


# --------------------------------------------------------------------------- #
# session_inject
# --------------------------------------------------------------------------- #


def _inject_posts(daemon) -> list:
    return [r for r in daemon.requests if r.method == "POST" and r.path.endswith("/inject")]


def test_session_inject_queues_a_user_turn_and_returns_the_contract(bridge, wired):
    payload = _result(
        _run(
            bridge.session_inject(
                "sess-x", "use the v2 API", _FakeCtx(), client_msg_id="m-1", ticket="T-3"
            )
        )
    )
    assert payload["accepted"] is True
    assert payload["state"] == "queued"
    assert payload["seq"] == 1
    req = _inject_posts(wired)[0]
    assert req.path == "/v1/sessions/sess-x/inject"
    assert req.headers["authorization"] == "Bearer tok"
    body = req.body
    assert body["message"] == "use the v2 API"
    assert body["client_msg_id"] == "m-1"
    assert body["interrupt"] is False
    assert body["ticket"] == "T-3"


def test_session_inject_defaults_a_stable_client_msg_id_so_retries_dedupe(bridge, wired):
    first = _result(_run(bridge.session_inject("sess-x", "same", _FakeCtx())))
    again = _result(_run(bridge.session_inject("sess-x", "same", _FakeCtx())))
    ids = {r.body["client_msg_id"] for r in _inject_posts(wired)}
    assert len(ids) == 1
    assert first["seq"] == again["seq"]
    assert again["duplicate"] is True


def test_session_inject_defaults_kind_to_directive(bridge, wired):
    _run(bridge.session_inject("sess-x", "use v2", _FakeCtx()))
    assert _inject_posts(wired)[0].body["kind"] == "directive"


def test_session_inject_passes_note_kind_through(bridge, wired):
    _run(bridge.session_inject("sess-x", "fyi", _FakeCtx(), kind="note"))
    assert _inject_posts(wired)[0].body["kind"] == "note"


def test_session_inject_rejects_an_unknown_kind_without_calling_the_daemon(bridge, wired):
    payload = _result(_run(bridge.session_inject("sess-x", "hi", _FakeCtx(), kind="order")))
    assert payload["accepted"] is False
    assert "kind" in payload["error"]
    assert not _inject_posts(wired)


def test_session_inject_instructions_mention_the_tool(bridge):
    assert "session_inject" in bridge.server.instructions


def test_session_inject_passes_interrupt_through(bridge, wired):
    _run(bridge.session_inject("sess-x", "stop and do Y", _FakeCtx(), interrupt=True))
    assert _inject_posts(wired)[0].body["interrupt"] is True


def test_session_inject_reports_a_sealed_session(bridge, wired):
    payload = _result(_run(bridge.session_inject("sealed", "late", _FakeCtx())))
    assert payload["accepted"] is False
    assert payload["code"] == "session_sealed"
    assert payload["session_id"] == "sealed"


def test_session_inject_names_an_unsupported_harness(bridge, wired):
    payload = _result(_run(bridge.session_inject("dsh", "hi", _FakeCtx())))
    assert payload["accepted"] is False
    assert payload["code"] == "harness_not_supported"
    assert "deepseek" in payload["error"]


def test_session_inject_rejects_an_empty_message_without_calling_the_daemon(bridge, wired):
    payload = _result(_run(bridge.session_inject("sess-x", "  ", _FakeCtx())))
    assert payload["accepted"] is False
    assert not _inject_posts(wired)


# --------------------------------------------------------------------------- #
# back-compat
# --------------------------------------------------------------------------- #


def test_run_json_keeps_its_blocking_shape(bridge, wired, tmp_path):
    wired.events = [_event(1, "turn-1", "legacy answer")]
    payload = _result(_run(bridge.run_json("hello", _FakeCtx(), cwd=str(tmp_path), timeout=10)))
    assert payload["session_id"] == "sess-created-1"
    assert payload["turn_id"] == "turn-1"
    assert payload["text"] == "legacy answer"
    assert payload["state"] == "idle"
    assert payload["events"]


def test_run_json_surfaces_antigravity_conversation_id_and_usage(bridge, wired, tmp_path):
    wired.backend = "antigravity"
    wired.events = [
        {
            "cursor": 1,
            "at_ms": 1,
            "turn_id": "turn-1",
            "kind": "backend_result",
            "data": {
                "conversation_id": "google-conv-42",
                "response": "antigravity answer",
                "status": "SUCCESS",
                "usage": {"total_tokens": 42},
            },
        }
    ]
    payload = _result(
        _run(
            bridge.run_json(
                "hello", _FakeCtx(), backend="antigravity", cwd=str(tmp_path), timeout=10
            )
        )
    )
    assert payload["text"] == "antigravity answer"
    assert payload["conversation_id"] == "google-conv-42"
    assert payload["usage"] == {"total_tokens": 42}


def test_run_json_reports_the_handle_when_the_turn_never_finishes(bridge, wired, tmp_path):
    wired.seal_after_polls = 10_000
    raw = _run(bridge.run_json("hello", _FakeCtx(), cwd=str(tmp_path), timeout=1))
    assert raw.startswith("error: turn did not finish")
    assert "session_id=sess-created-1" in raw


def test_older_bridge_drives_newer_daemon_sessions_across_version_skew(
    bridge, daemon, tmp_path, monkeypatch
):
    """#2981 end-to-end: stale-venv CLUD_BIN refuses newer daemon, bridge still drives /v1."""
    from urllib.parse import urlsplit

    from tests.test_mcp_server import _failing_clud

    port = urlsplit(daemon.base_url).port
    state_dir = tmp_path / "daemon-state"
    state_dir.mkdir()
    (state_dir / "daemon.json").write_text(
        json.dumps(
            {
                "pid": 982158,
                "port": 1,
                "dashboard_port": port,
                "api_token": "newer-daemon-tok",
                "version": "2.8.71",
            }
        ),
        encoding="utf-8",
    )
    stale_clud = _failing_clud(
        tmp_path,
        "[clud] daemon unavailable: daemon pid 982158 runs version 2.8.71, "
        "newer than this clud 2.8.65; start a new session with the newer clud "
        "(do not restart the daemon from this one, which would downgrade it)\n",
    )
    monkeypatch.setenv("CLUD_BIN", stale_clud)
    monkeypatch.setenv("CLUD_DAEMON_STATE_DIR", str(state_dir))

    daemon.events = [_event(1, "turn-1", "completed across version skew")]
    started = _result(
        _run(bridge.session_start("hello", _FakeCtx(), cwd=str(tmp_path), wait_seconds=0))
    )
    assert started["ok"] is True
    assert started["session_id"] == "sess-created-1"

    waited = _result(_run(bridge.session_wait(started["session_id"], _FakeCtx(), wait_seconds=5)))
    assert waited["ok"] is True
    assert waited["done"] is True
    assert waited["text"] == "completed across version skew"
    # Verify Bearer token from daemon.json was sent on every /v1 request.
    health_reqs = [req for req in daemon.requests if req.path == "/v1/health"]
    assert health_reqs, "bridge must verify /v1/health before trusting daemon.json"
    assert health_reqs[0].headers["authorization"] == "Bearer newer-daemon-tok"


def test_collect_events_filters_turn_id_before_cap_and_reports_truncated(
    bridge, monkeypatch
) -> None:
    """#3279: turn 2 output survives even when turn 1 emitted > 2048 events."""
    from urllib.parse import urlsplit

    pages: list[list[dict]] = []
    # 17 pages * 128 = 2176 events for turn-1, then 2 events for turn-2.
    total_t1 = 2176
    seq = 1
    while seq <= total_t1:
        chunk = []
        for _ in range(128):
            chunk.append(_event(seq, "turn-1", "t1"))
            seq += 1
        pages.append(chunk)
    pages.append([_event(seq, "turn-2", "turn-two-answer")])

    async def fake_api(endpoint, method, path, body=None, headers=None):
        query = urlsplit(path).query
        after = int(dict(part.split("=", 1) for part in query.split("&"))["after"])
        page_idx = after // 128
        if page_idx >= len(pages):
            return bridge.ApiResponse(
                200, parse_json_tree({"events": [], "next_cursor": after, "retention_gap": False})
            )
        evs = pages[page_idx]
        return bridge.ApiResponse(
            200,
            parse_json_tree(
                {"events": evs, "next_cursor": after + len(evs), "retention_gap": False}
            ),
        )

    monkeypatch.setattr(bridge, "_api", fake_api)
    endpoint = bridge.DaemonEndpoint(base_url="http://127.0.0.1:1", token="tok")
    collected = _run(bridge._collect_events(endpoint, "sess-1", after=0, turn_id="turn-2"))
    assert collected.text == "turn-two-answer"
    assert collected.truncated is False

    # A single turn exceeding the 2048-event cap reports truncated=True and
    # exposes `"truncated": True` on session_result.
    collected_t1 = _run(bridge._collect_events(endpoint, "sess-1", after=0, turn_id="turn-1"))
    assert len(collected_t1.events) == bridge._RESULT_EVENT_CAP
    assert collected_t1.truncated is True

    async def fake_discover():
        return endpoint

    async def fake_api_with_session(ep, method, path, body=None, headers=None):
        if path == "/v1/sessions/sess-1":
            return bridge.ApiResponse(
                200,
                parse_json_tree(
                    {
                        "id": "sess-1",
                        "backend": "codex",
                        "state": "idle",
                        "current_turn_id": "turn-1",
                        "turns": [{"id": "turn-1", "state": "completed"}],
                    }
                ),
            )
        return await fake_api(ep, method, path, body, headers)

    monkeypatch.setattr(bridge, "_discover_api", fake_discover)
    monkeypatch.setattr(bridge, "_api", fake_api_with_session)
    res = _result(_run(bridge.session_result("sess-1", _FakeCtx(), turn_id="turn-1")))
    assert res["ok"] is True
    assert res["truncated"] is True


def test_session_tools_catch_transport_errors(bridge, monkeypatch, tmp_path) -> None:
    """#3279: transport glitches return structured JSON errors instead of raising."""
    endpoint = bridge.DaemonEndpoint(base_url="http://127.0.0.1:1", token="tok")

    async def fake_discover():
        return endpoint

    async def boom(*args, **kwargs):
        raise OSError("connection reset by peer")

    monkeypatch.setattr(bridge, "_discover_api", fake_discover)
    monkeypatch.setattr(bridge, "_api", boom)

    killed = _result(_run(bridge.session_kill("sess-1", _FakeCtx())))
    assert killed["ok"] is False
    assert "transport error" in killed["message"]

    injected = _result(_run(bridge.session_inject("sess-1", "steer", _FakeCtx())))
    assert injected["ok"] is False
    assert "transport error" in injected["message"]

    started = _result(
        _run(bridge.session_start("hello", _FakeCtx(), backend="codex", cwd=str(tmp_path)))
    )
    assert started["ok"] is False
    assert "transport error" in started["message"]

    ran = _result(_run(bridge.run_json("hello", _FakeCtx(), backend="codex", cwd=str(tmp_path))))
    assert ran["ok"] is False
    assert "transport error" in ran["message"]


def test_list_models_returns_server_updated_codex_6_3_from_daemon(bridge, wired):
    payload = _result(_run(bridge.list_models(backend="codex")))
    assert payload["ok"] is True
    assert payload["codex"]["default_model"] == "gpt-6.3-astra"
    assert payload["codex"]["default_effort"] == "medium"
    assert payload["codex"]["families"]["astra"] == "gpt-6.3-astra"
    assert any(m["id"] == "gpt-6.3-astra" and m["default"] for m in payload["codex"]["models"])

    bad = _result(_run(bridge.list_models(backend="bogus")))
    assert bad["ok"] is False
    assert bad["code"] == "invalid_argument"


def test_list_models_falls_back_to_server_settings_and_manifest_caches(
    bridge, tmp_path, monkeypatch
):
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setenv("USERPROFILE", str(tmp_path))
    monkeypatch.setattr(
        bridge, "_discover_api", lambda: (_ for _ in ()).throw(RuntimeError("offline"))
    )
    manifest_dir = tmp_path / ".clud" / "cache" / "models"
    manifest_dir.mkdir(parents=True)
    settings_dir = tmp_path / ".clud" / "cache" / "server-settings"
    settings_dir.mkdir(parents=True)

    # 1. Stale pre-release manifest does not downgrade built-in Astra 6.3, and
    # non-default Sol keeps its catalog default effort ("low").
    (manifest_dir / "manifest.json").write_text(
        json.dumps(
            {
                "checked_at": "2026-10-27T02:35:59Z",
                "families": {"sol": "gpt-6.1-sol", "luna": "gpt-6-luna"},
                "defaults": {"codex": {"model": "gpt-6.1-sol", "effort": "low"}},
            }
        ),
        encoding="utf-8",
    )
    stale_payload = _result(_run(bridge.list_models(backend="codex")))
    assert stale_payload["ok"] is True
    assert stale_payload["codex"]["default_model"] == "gpt-6.3-astra"
    assert stale_payload["codex"]["default_effort"] == "medium"
    assert stale_payload["codex"]["default_source"] == "built_in"
    sol_row = next(m for m in stale_payload["codex"]["models"] if m["cli_id"] == "codex-sol")
    assert sol_row["default_effort"] == "low"

    # 2. Fresh manifest applies when no server-settings cache overrides it.
    (manifest_dir / "manifest.json").write_text(
        json.dumps(
            {
                "checked_at": "2026-12-16T00:00:00Z",
                "families": {
                    "astra": "gpt-6.4-astra",
                    "sol": "gpt-6.2-sol",
                    "terra": "gpt-6.1-terra",
                    "luna": "gpt-6-luna",
                },
                "defaults": {"codex": {"model": "gpt-6.4-astra", "effort": "low"}},
            }
        ),
        encoding="utf-8",
    )
    payload = _result(_run(bridge.list_models(backend="codex")))
    assert payload["ok"] is True
    assert payload["codex"]["default_model"] == "gpt-6.4-astra"
    assert payload["codex"]["default_effort"] == "low"
    assert payload["codex"]["default_source"] == "published_cache"

    # 3. Cached server-settings.json takes precedence over manifest.json.
    (settings_dir / "server-settings.json").write_text(
        json.dumps(
            {
                "schema_version": 1,
                "sections": {
                    "codex": {
                        "default_model": "gpt-6.5-astra",
                        "default_effort": "high",
                        "families": {"astra": "gpt-6.5-astra"},
                    }
                },
            }
        ),
        encoding="utf-8",
    )
    served_payload = _result(_run(bridge.list_models(backend="codex")))
    assert served_payload["ok"] is True
    assert served_payload["codex"]["default_model"] == "gpt-6.5-astra"
    assert served_payload["codex"]["default_effort"] == "high"
    assert served_payload["codex"]["default_source"] == "server_settings_cache"

    # 4. Corrupt / non-object JSON in either cache falls back cleanly without crashing.
    (manifest_dir / "manifest.json").write_text("[]", encoding="utf-8")
    (settings_dir / "server-settings.json").write_text(
        json.dumps({"sections": None}), encoding="utf-8"
    )
    corrupt_payload = _result(_run(bridge.list_models(backend="codex")))
    assert corrupt_payload["ok"] is True
    assert corrupt_payload["codex"]["default_model"] == "gpt-6.3-astra"
    assert corrupt_payload["codex"]["default_effort"] == "medium"
    assert corrupt_payload["codex"]["default_source"] == "built_in"
