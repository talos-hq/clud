"""Unit tests for the bundled MCP bridge (`src/clud/mcp_server.py`).

The ``mcp`` SDK is a base dependency of clud (except on Windows arm64);
these tests skip when it is absent. No real clud binary or daemon is exercised —
tools that spawn clud run against a fake ``CLUD_BIN`` script. The async session
surface is covered by
``tests/test_mcp_bridge_sessions.py`` against a fake daemon API.

The ``bridge`` fixture lives in ``tests/conftest.py`` (shared with the session
tests).
"""

from __future__ import annotations

import asyncio
import json
import os
import sys
from pathlib import Path

import pytest

pytest.importorskip("mcp")

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "src" / "clud" / "mcp_server.py"


class _FakeCtx:
    """Duck-typed MCP context: logging is a no-op, never fatal."""

    async def info(self, message: str) -> None:
        del message


def _fake_clud(tmp_path: Path, stdout_text: str) -> str:
    """A stand-in `clud` that prints `stdout_text` and exits 0.

    Portable on purpose. The previous version wrote a `#!/bin/sh` script and
    chmod'd it: on Windows there is no shebang, `chmod` is a no-op, and
    `CreateProcess` refuses the file with `WinError 193: %1 is not a valid
    Win32 application`. Every test that actually executed the fake died there
    -- invisibly, because the Rust reaper harness (#1124) aborted the Windows
    lane before pytest ever ran.

    The work is done by a Python file so the payload needs no shell quoting;
    the launcher only has to be something each platform will exec.
    """
    impl = tmp_path / "fake_clud_impl.py"
    impl.write_text(
        f"import sys\nsys.stdout.write({stdout_text!r})\n", encoding="utf-8"
    )
    if os.name == "nt":
        # CreateProcess does run `.cmd` (via cmd.exe); it will not run a
        # extension-less script.
        launcher = tmp_path / "fake-clud.cmd"
        launcher.write_text(
            f'@echo off\r\n"{sys.executable}" "{impl}" %*\r\n', encoding="utf-8"
        )
    else:
        launcher = tmp_path / "fake-clud"
        launcher.write_text(
            f'#!/bin/sh\nexec "{sys.executable}" "{impl}" "$@"\n', encoding="utf-8"
        )
        launcher.chmod(0o755)
    return str(launcher)


def test_build_argv_assembles_backend_model_and_flags(bridge, monkeypatch) -> None:
    monkeypatch.delenv("CLUD_BIN", raising=False)
    assert bridge._build_argv("hi", "claude", "", "") == [
        "clud",
        "-p",
        "hi",
        "--claude",
    ]
    assert bridge._build_argv("hi", "codex", "", "") == [
        "clud",
        "-p",
        "hi",
        "--codex",
    ]
    assert bridge._build_argv("hi", "claude", "terra", "--safe") == [
        "clud",
        "-p",
        "hi",
        "--claude",
        "--model",
        "terra",
        "--safe",
    ]
    monkeypatch.setenv("CLUD_BIN", "/opt/clud")
    assert bridge._build_argv("hi", "claude", "", "")[0] == "/opt/clud"


def test_resolve_cwd_expands_and_absolutizes(bridge, monkeypatch, tmp_path: Path) -> None:
    monkeypatch.chdir(tmp_path)
    assert bridge._resolve_cwd("", "/fallback") == "/fallback"
    # `ntpath.expanduser` reads USERPROFILE and ignores HOME, so setting only
    # HOME expanded `~` to the real profile of whoever ran the suite.
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setenv("USERPROFILE", str(tmp_path))
    assert bridge._resolve_cwd("~/work", "") == str(tmp_path / "work")
    assert bridge._resolve_cwd("rel/dir", "") == str(tmp_path / "rel" / "dir")
    assert bridge._resolve_cwd(str(tmp_path), "") == str(tmp_path)


def test_managed_antigravity_uses_direct_flags_and_extracts_one_final_answer(bridge) -> None:
    assert bridge._build_argv("hi", "antigravity", "gemini", "--mode plan")[1:] == [
        "-p",
        "hi",
        "--antigravity",
        "--model",
        "gemini",
        "--mode",
        "plan",
    ]
    result = {"response": "hello", "status": "SUCCESS", "usage": {"total_tokens": 12}}
    events = [
        {"kind": "raw_jsonl", "data": {"line": json.dumps({"event": "result", "result": result})}},
        {"kind": "backend_result", "data": result},
    ]
    assert bridge._extract_text(tuple(map(bridge.SessionEvent.from_wire, events))) == "hello"


def test_antigravity_mid_run_step_updates_stream_without_duplicating_final_result(bridge) -> None:
    chunk1 = json.dumps(
        {
            "event": "step_update",
            "step_update": {
                "step_type": "agent_response",
                "state": "ACTIVE",
                "text_delta": "Hello ",
            },
        }
    )
    chunk2 = json.dumps(
        {
            "event": "step_update",
            "step_update": {
                "step_type": "agent_response",
                "state": "DONE",
                "text_delta": "world!",
            },
        }
    )
    # Mid-run (no backend_result yet): deltas concatenate seamlessly.
    mid_run = [
        {"turn_id": "turn-1", "kind": "raw_jsonl", "data": {"line": chunk1}},
        {"turn_id": "turn-1", "kind": "raw_jsonl", "data": {"line": chunk2}},
    ]
    assert (
        bridge._extract_text(tuple(map(bridge.SessionEvent.from_wire, mid_run))) == "Hello world!"
    )

    # Once backend_result lands for the same turn, final response wins without duplicating deltas.
    finished = [
        *mid_run,
        {
            "turn_id": "turn-1",
            "kind": "backend_result",
            "data": {"response": "Hello world!", "status": "SUCCESS"},
        },
    ]
    assert (
        bridge._extract_text(tuple(map(bridge.SessionEvent.from_wire, finished))) == "Hello world!"
    )

    # Multi-turn: finished turn-1 uses backend_result, active turn-2 streams deltas.
    multi = [
        *finished,
        {
            "turn_id": "turn-2",
            "kind": "raw_jsonl",
            "data": {
                "line": json.dumps(
                    {
                        "event": "step_update",
                        "step_update": {
                            "step_type": "agent_response",
                            "state": "ACTIVE",
                            "text_delta": "Second turn",
                        },
                    }
                )
            },
        },
    ]
    assert (
        bridge._extract_text(tuple(map(bridge.SessionEvent.from_wire, multi)))
        == "Hello world!\nSecond turn"
    )


def test_extract_text_joins_result_and_assistant_text(bridge) -> None:
    events = [
        {"kind": "raw_jsonl", "data": {"line": json.dumps({"type": "result", "result": "done"})}},
        {
            "kind": "raw_jsonl",
            "data": {
                "line": json.dumps(
                    {
                        "type": "assistant",
                        "message": {
                            "content": [
                                {"type": "text", "text": "part1"},
                                {"type": "tool_use", "name": "Bash"},
                            ]
                        },
                    }
                )
            },
        },
        {"kind": "raw_jsonl", "data": {"line": "not json"}},
        {"kind": "other", "data": {"line": json.dumps({"type": "result", "result": "skipped"})}},
    ]
    assert bridge._extract_text(tuple(map(bridge.SessionEvent.from_wire, events))) == "done\npart1"


def test_event_page_keeps_structured_provider_failures_and_unknown_events(bridge) -> None:
    failure = {"code": "provider_error", "detail": {"retryable": False}}
    unknown = {"kind": "futureProviderEvent", "data": {"extra": 1}}
    page = bridge.EventPage.from_wire(
        {
            "events": [
                {
                    "kind": "backend_result",
                    "data": {"error": failure, "response": 17, "conversation_id": None},
                },
                unknown,
            ],
            "next_cursor": 3,
        }
    )
    result = page.events[0].result
    assert result.error == failure
    assert result.response is None
    assert result.has_conversation_id
    assert result.conversation_id is None
    assert page.events[1].wire == unknown


def test_extract_text_collapses_the_result_echo(bridge) -> None:
    """A headless run repeats its answer in the trailing `result` line."""
    answer = "the final answer"
    events = [
        {
            "kind": "raw_jsonl",
            "data": {
                "line": json.dumps(
                    {
                        "type": "assistant",
                        "message": {"content": [{"type": "text", "text": answer}]},
                    }
                )
            },
        },
        {"kind": "raw_jsonl", "data": {"line": json.dumps({"type": "result", "result": answer})}},
    ]
    assert bridge._extract_text(tuple(map(bridge.SessionEvent.from_wire, events))) == answer
    # Prose genuinely repeated across turns (separated by other text) survives.
    events.append(
        {
            "kind": "raw_jsonl",
            "data": {
                "line": json.dumps(
                    {
                        "type": "assistant",
                        "message": {"content": [{"type": "text", "text": "middle"}]},
                    }
                )
            },
        }
    )
    events.append(
        {
            "kind": "raw_jsonl",
            "data": {"line": json.dumps({"type": "result", "result": answer})},
        }
    )
    parsed = tuple(map(bridge.SessionEvent.from_wire, events))
    assert bridge._extract_text(parsed) == f"{answer}\nmiddle\n{answer}"


def test_dry_run_returns_the_launch_plan_json(bridge, tmp_path: Path, monkeypatch) -> None:
    fake = _fake_clud(tmp_path, '{"model_provider":"claude","dry_run":true}\n')
    monkeypatch.setenv("CLUD_BIN", fake)
    result = asyncio.run(
        bridge.dry_run("hello", _FakeCtx(), backend="codex", model="terra")
    )
    plan = json.loads(result)
    assert plan["model_provider"] == "claude"
    assert plan["dry_run"] is True


def test_run_streams_output_and_appends_exit_code(
    bridge, tmp_path: Path, monkeypatch
) -> None:
    fake = _fake_clud(tmp_path, "hello-from-clud\n")
    monkeypatch.setenv("CLUD_BIN", fake)
    result = asyncio.run(bridge.run("hello", _FakeCtx()))
    assert "hello-from-clud" in result
    assert "[clud exited with code 0]" in result


def test_run_drains_output_past_the_log_cap(bridge, tmp_path: Path, monkeypatch) -> None:
    lines = "".join(f"{n:06d} " + "x" * 92 + "\n" for n in range(5000))
    fake = _fake_clud(tmp_path, lines)
    monkeypatch.setenv("CLUD_BIN", fake)
    result = asyncio.run(bridge.run("hello", _FakeCtx(), timeout=60))
    assert "004999 " in result
    assert "[clud exited with code 0]" in result


def test_run_keeps_a_character_split_across_reads(
    bridge, tmp_path: Path, monkeypatch
) -> None:
    fake = _fake_clud(tmp_path, "a" * 8191 + "\u00e9\n")
    monkeypatch.setenv("CLUD_BIN", fake)
    result = asyncio.run(bridge.run("hello", _FakeCtx()))
    assert "\u00e9" in result
    assert "\ufffd" not in result


def test_run_rejects_unknown_backend(
    bridge, tmp_path: Path, monkeypatch
) -> None:
    # Pin CLUD_BIN so the run reaches the backend validation instead of
    # failing earlier on a PATH miss (the exec runners have no `clud` on PATH).
    fake = _fake_clud(tmp_path, "hi\n")
    monkeypatch.setenv("CLUD_BIN", fake)
    result = asyncio.run(bridge.run("hello", _FakeCtx(), backend="gpt"))
    assert json.loads(result)["code"] == "invalid_backend"


def test_discover_api_reads_base_url_and_token(bridge, tmp_path: Path, monkeypatch) -> None:
    fake = _fake_clud(
        tmp_path,
        '{"base_url":"http://127.0.0.1:1","token":"tok"}\n',
    )
    monkeypatch.setenv("CLUD_BIN", fake)
    endpoint = asyncio.run(bridge._discover_api())
    assert endpoint.base_url == "http://127.0.0.1:1"
    assert endpoint.token == "tok"
    assert "token=<redacted>" in repr(endpoint)


def test_discover_api_rejects_a_non_string_token(bridge, tmp_path: Path, monkeypatch) -> None:
    fake = _fake_clud(tmp_path, '{"base_url":"http://127.0.0.1:1","token":17}\n')
    monkeypatch.setenv("CLUD_BIN", fake)
    with pytest.raises(RuntimeError, match="nonempty token"):
        asyncio.run(bridge._discover_api())


def test_serve_tools_are_discoverable(bridge) -> None:
    async def check() -> None:
        tools = {tool.name: tool for tool in await bridge.server.list_tools()}
        assert {"serve_start", "serve_status", "serve_stop"} <= tools.keys()
        assert "Hermes" in tools["serve_start"].description
        assert "backend" in tools["serve_start"].input_schema["properties"]

    asyncio.run(check())


def _spawn_gateway_fixture_as_python(monkeypatch, tmp_path) -> None:
    # A long-lived Windows .cmd wrapper would hide the Python child's lifetime.
    original = asyncio.create_subprocess_exec

    async def spawn(*args, **kwargs):
        return await original(
            sys.executable, str(tmp_path / "fake_clud_impl.py"), *args[1:], **kwargs
        )

    monkeypatch.setattr(asyncio, "create_subprocess_exec", spawn)


def test_serve_lifecycle_returns_only_client_credentials(bridge, monkeypatch, tmp_path) -> None:
    fake = _fake_clud(tmp_path, "")
    impl = tmp_path / "fake_clud_impl.py"
    impl.write_text(
        "import os, signal, sys, time\n"
        "signal.signal(signal.SIGINT, lambda *_: sys.exit(0))\n"
        "assert sys.argv[1:] == ['serve', '--codex', '--port', '0', '--openrouter']\n"
        "assert len(os.environ['CLUD_SERVE_CLIENT_TOKEN']) >= 32\n"
        "print('clud serve listening at http://127.0.0.1:12345', flush=True)\n"
        "while True: time.sleep(1)\n",
        encoding="utf-8",
    )
    monkeypatch.setenv("CLUD_BIN", fake)
    _spawn_gateway_fixture_as_python(monkeypatch, tmp_path)
    monkeypatch.setenv("OPENAI_API_KEY", "upstream-secret-canary")
    monkeypatch.setenv("CLUD_SERVE_CLIENT_TOKEN", "ambient-client-token-must-not-be-reused")

    async def check() -> None:
        async with bridge._gateway_lifespan(bridge.server):
            assert json.loads(await bridge.serve_status()) == {"ok": True, "running": False}
            started = json.loads(await bridge.serve_start(openrouter=True))
            assert started["running"]
            assert started["protocol"] == "anthropic_messages"
            assert started["messages_url"] == "http://127.0.0.1:12345/v1/messages"
            assert len(started["client_token"]) >= 32
            assert "upstream-secret-canary" not in json.dumps(started)
            assert started["client_token"] != os.environ["CLUD_SERVE_CLIENT_TOKEN"]
            assert json.loads(await bridge.serve_status()) == started
            assert json.loads(await bridge.serve_start(openrouter=True)) == started
            assert "error" in json.loads(await bridge.serve_start(backend="claude"))
            child = bridge._gateway._process
        assert child.returncode is not None
        assert json.loads(await bridge.serve_status()) == {"ok": True, "running": False}
        assert json.loads(await bridge.serve_stop()) == {"ok": True, "running": False}

    asyncio.run(check())


def test_serve_start_failures_do_not_echo_provider_output(bridge, monkeypatch, tmp_path) -> None:
    monkeypatch.setenv("CLUD_BIN", _fake_clud(tmp_path, "provider-secret-canary"))

    async def check() -> None:
        result = await bridge.serve_start()
        assert "error" in json.loads(result)
        assert "provider-secret-canary" not in result
        assert json.loads(await bridge.serve_status()) == {"ok": True, "running": False}
        assert "error" in json.loads(await bridge.serve_start(backend="unknown"))
        assert "error" in json.loads(await bridge.serve_start(port=-1))

    asyncio.run(check())


@pytest.mark.parametrize("cancel_start", [False, True])
def test_serve_start_timeout_or_cancellation_reaps_child(
    bridge, monkeypatch, tmp_path, cancel_start
) -> None:
    import clud.serve_mcp as lifecycle

    fake = _fake_clud(tmp_path, "")
    (tmp_path / "fake_clud_impl.py").write_text(
        "import signal, time\n"
        "signal.signal(signal.SIGINT, signal.SIG_IGN)\n"
        "while True: time.sleep(1)\n",
        encoding="utf-8",
    )
    monkeypatch.setenv("CLUD_BIN", fake)
    monkeypatch.setattr(lifecycle, "_STARTUP_TIMEOUT", 0.5)
    monkeypatch.setattr(lifecycle, "_STOP_TIMEOUT", 0.2)
    _spawn_gateway_fixture_as_python(monkeypatch, tmp_path)
    original = asyncio.create_subprocess_exec

    async def check() -> None:
        spawned = asyncio.Event()
        children = []

        async def spawn(*args, **kwargs):
            child = await original(*args, **kwargs)
            children.append(child)
            spawned.set()
            return child

        monkeypatch.setattr(asyncio, "create_subprocess_exec", spawn)
        start = asyncio.create_task(bridge.serve_start())
        await asyncio.wait_for(spawned.wait(), timeout=5)
        if cancel_start:
            start.cancel()
            with pytest.raises(asyncio.CancelledError):
                await start
        else:
            assert "error" in json.loads(await start)
        assert children[0].returncode is not None
        assert json.loads(await bridge.serve_status()) == {"ok": True, "running": False}

    asyncio.run(check())


def _failing_clud(tmp_path: Path, stderr_text: str, name: str = "old-clud") -> str:
    """A stand-in `clud` that writes `stderr_text` to stderr and exits 1."""
    impl = tmp_path / f"{name}_impl.py"
    impl.write_text(
        f"import sys\nsys.stderr.write({stderr_text!r})\nsys.exit(1)\n", encoding="utf-8"
    )
    if os.name == "nt":
        launcher = tmp_path / f"{name}.cmd"
        launcher.write_text(
            f'@echo off\r\n"{sys.executable}" "{impl}" %*\r\n', encoding="utf-8"
        )
    else:
        launcher = tmp_path / name
        launcher.write_text(
            f'#!/bin/sh\nexec "{sys.executable}" "{impl}" "$@"\n', encoding="utf-8"
        )
        launcher.chmod(0o755)
    return str(launcher)


def _health_server(
    expected_token: str,
    health_payload: dict | None = None,
    status_code: int = 200,
):
    """In-process loopback HTTP server exposing `/v1/health` with bearer auth."""
    import threading
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    payload = (
        {"status": "ok", "api_version": "v1"} if health_payload is None else health_payload
    )

    class _Handler(BaseHTTPRequestHandler):
        def log_message(self, format, *args) -> None:
            pass

        def do_GET(self) -> None:
            if self.headers.get("Authorization") != f"Bearer {expected_token}":
                body = b'{"code":"unauthorized"}'
                self.send_response(401)
            elif self.path == "/v1/health":
                body = json.dumps(payload).encode()
                self.send_response(status_code)
            else:
                body = b'{"code":"not_found"}'
                self.send_response(404)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    server = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, thread


def test_discover_api_survives_newer_daemon_version_skew_via_v1_health(
    bridge, tmp_path: Path, monkeypatch
) -> None:
    """#2981: older bridge venv talks to a live newer daemon via daemon.json + /v1/health."""
    server, thread = _health_server("live-daemon-token")
    try:
        port = server.server_address[1]
        state_dir = tmp_path / "state"
        state_dir.mkdir()
        (state_dir / "daemon.json").write_text(
            json.dumps(
                {
                    "pid": os.getpid(),
                    "port": 1,
                    "dashboard_port": port,
                    "api_token": "live-daemon-token",
                    "version": "2.8.71",
                }
            ),
            encoding="utf-8",
        )
        old_clud = _failing_clud(
            tmp_path,
            "[clud] daemon unavailable: daemon pid 982158 runs version 2.8.71, "
            "newer than this clud 2.8.65; start a new session with the newer clud\n",
        )
        monkeypatch.setenv("CLUD_BIN", old_clud)
        monkeypatch.setenv("CLUD_DAEMON_STATE_DIR", str(state_dir))
        endpoint = asyncio.run(bridge._discover_api())
        assert endpoint.base_url == f"http://127.0.0.1:{port}"
        assert endpoint.token == "live-daemon-token"
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


def test_discover_api_rejects_incompatible_future_api_version(
    bridge, tmp_path: Path, monkeypatch
) -> None:
    """#2981: bridge must fail fast with upgrade instructions if daemon drops /v1."""
    server, thread = _health_server(
        "tok", health_payload={"status": "ok", "api_version": "v2"}
    )
    try:
        port = server.server_address[1]
        state_dir = tmp_path / "state"
        state_dir.mkdir()
        (state_dir / "daemon.json").write_text(
            json.dumps(
                {
                    "pid": os.getpid(),
                    "port": 1,
                    "dashboard_port": port,
                    "api_token": "tok",
                    "version": "3.0.0",
                }
            ),
            encoding="utf-8",
        )
        old_clud = _failing_clud(
            tmp_path,
            "[clud] daemon unavailable: daemon pid 42 runs version 3.0.0, "
            "newer than this clud 2.8.65\n",
        )
        monkeypatch.setenv("CLUD_BIN", old_clud)
        monkeypatch.setenv("CLUD_DAEMON_STATE_DIR", str(state_dir))
        with pytest.raises(RuntimeError, match="incompatible with this MCP bridge") as exc_info:
            asyncio.run(bridge._discover_api())
        assert "uv tool upgrade clud" in str(exc_info.value)
        payload = bridge.v.daemon_unavailable(exc_info.value).payload()
        assert "uv tool upgrade clud" in payload["fix"]
        assert "clud doctor" in payload["fix"]
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


def test_discover_api_rejects_stale_or_unauthorized_daemon_json(
    bridge, tmp_path: Path, monkeypatch
) -> None:
    """A stale daemon.json with a wrong token (401) must never be accepted."""
    server, thread = _health_server("different-token")
    try:
        port = server.server_address[1]
        state_dir = tmp_path / "state"
        state_dir.mkdir()
        (state_dir / "daemon.json").write_text(
            json.dumps(
                {
                    "pid": os.getpid(),
                    "port": 1,
                    "dashboard_port": port,
                    "api_token": "stale-token",
                    "version": "2.8.71",
                }
            ),
            encoding="utf-8",
        )
        old_clud = _failing_clud(
            tmp_path,
            "[clud] daemon unavailable: daemon pid 42 runs version 2.8.71, "
            "newer than this clud 2.8.65\n",
        )
        monkeypatch.setenv("CLUD_BIN", old_clud)
        monkeypatch.setenv("CLUD_DAEMON_STATE_DIR", str(state_dir))
        with pytest.raises(RuntimeError, match="newer than this clud"):
            asyncio.run(bridge._discover_api())
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


def test_discover_api_finds_installed_clud_when_path_lacks_it(
    bridge, tmp_path: Path, monkeypatch
) -> None:
    """When CLUD_BIN is unset and PATH has no clud, fall back to installed versions."""
    home = tmp_path / "home"
    state_dir = home / ".clud" / "state"
    exe_name = "clud.exe" if os.name == "nt" else "clud"
    version_image_dir = state_dir / "versions" / "v2.8.77-abcdef0123456789" / "image"
    version_image_dir.mkdir(parents=True)
    # Write a fake executable in the versioned image dir (POSIX) or mock via Path.
    if os.name == "nt":
        # Windows CreateProcess will not execute a text script named clud.exe;
        # verify version-ordered candidate ranking instead.
        (version_image_dir / exe_name).write_bytes(b"")
        older_dir = state_dir / "versions" / "v2.8.65-0000000000000000" / "image"
        older_dir.mkdir(parents=True)
        (older_dir / exe_name).write_bytes(b"")
        monkeypatch.setenv("HOME", str(home))
        monkeypatch.setenv("USERPROFILE", str(home))
        monkeypatch.setenv("CLUD_DAEMON_STATE_DIR", str(state_dir))
        candidates = bridge._candidate_clud_bins("clud")
        assert candidates[0].endswith(str(Path("v2.8.77-abcdef0123456789") / "image" / exe_name))
        return

    impl = tmp_path / "newest_impl.py"
    impl.write_text(
        'import sys\nsys.stdout.write(\'{"base_url":"http://127.0.0.1:4321","token":"newest-tok"}\\n\')\n',
        encoding="utf-8",
    )
    newest_bin = version_image_dir / exe_name
    newest_bin.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{impl}" "$@"\n', encoding="utf-8")
    newest_bin.chmod(0o755)
    monkeypatch.delenv("CLUD_BIN", raising=False)
    monkeypatch.setenv("PATH", str(tmp_path / "empty-path"))
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("CLUD_DAEMON_STATE_DIR", str(state_dir))
    endpoint = asyncio.run(bridge._discover_api())
    assert endpoint.base_url == "http://127.0.0.1:4321"
    assert endpoint.token == "newest-tok"


def test_discover_api_explicit_non_skew_failure_does_not_leak_to_ambient_daemon(
    bridge, tmp_path: Path, monkeypatch
) -> None:
    """Explicit CLUD_BIN failing without version skew must not read ambient ~/.clud/state."""
    server, thread = _health_server("ambient-tok")
    try:
        port = server.server_address[1]
        home = tmp_path / "home"
        state_dir = home / ".clud" / "state"
        state_dir.mkdir(parents=True)
        (state_dir / "daemon.json").write_text(
            json.dumps(
                {
                    "pid": os.getpid(),
                    "port": 1,
                    "dashboard_port": port,
                    "api_token": "ambient-tok",
                    "version": "2.8.71",
                }
            ),
            encoding="utf-8",
        )
        broken_clud = _failing_clud(tmp_path, "generic daemon failure\n", name="broken-clud")
        monkeypatch.setenv("CLUD_BIN", broken_clud)
        monkeypatch.delenv("CLUD_DAEMON_STATE_DIR", raising=False)
        monkeypatch.setenv("HOME", str(home))
        monkeypatch.setenv("USERPROFILE", str(home))
        with pytest.raises(RuntimeError, match="generic daemon failure"):
            asyncio.run(bridge._discover_api())
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


def test_discover_api_retries_with_harness_default_on_antigravity_subcommand_error(
    bridge, tmp_path: Path, monkeypatch
) -> None:
    """Legacy clud rejecting `daemon api-info` recovers via `--harness default`."""
    impl = tmp_path / "agy_old_clud_impl.py"
    impl.write_text(
        "import json, sys\n"
        "args = sys.argv[1:]\n"
        "if args == ['--harness', 'default', 'daemon', 'api-info', '--json']:\n"
        "    print(json.dumps({'base_url': 'http://127.0.0.1:4444', 'token': 'agy-recovered'}))\n"
        "    sys.exit(0)\n"
        "sys.stderr.write('Antigravity cannot be combined with a clud subcommand\\n')\n"
        "sys.exit(2)\n",
        encoding="utf-8",
    )
    if os.name == "nt":
        launcher = tmp_path / "agy-old-clud.cmd"
        launcher.write_text(
            f'@echo off\r\n"{sys.executable}" "{impl}" %*\r\n', encoding="utf-8"
        )
    else:
        launcher = tmp_path / "agy-old-clud"
        launcher.write_text(
            f'#!/bin/sh\nexec "{sys.executable}" "{impl}" "$@"\n', encoding="utf-8"
        )
        launcher.chmod(0o755)

    monkeypatch.setenv("CLUD_BIN", str(launcher))
    monkeypatch.delenv("CLUD_DAEMON_STATE_DIR", raising=False)
    endpoint = asyncio.run(bridge._discover_api())
    assert endpoint.base_url == "http://127.0.0.1:4444"
    assert endpoint.token == "agy-recovered"


def test_discover_api_falls_back_to_v1_health_when_antigravity_retry_still_fails(
    bridge, tmp_path: Path, monkeypatch
) -> None:
    """When Antigravity subcommand refusal persists, fall back to live daemon.json."""
    server, thread = _health_server("live-agy-token")
    try:
        port = server.server_address[1]
        home = tmp_path / "home"
        state_dir = home / ".clud" / "state"
        state_dir.mkdir(parents=True)
        (state_dir / "daemon.json").write_text(
            json.dumps(
                {
                    "pid": os.getpid(),
                    "port": 1,
                    "dashboard_port": port,
                    "api_token": "live-agy-token",
                    "version": "2.8.77",
                }
            ),
            encoding="utf-8",
        )
        old_clud = _failing_clud(
            tmp_path,
            "Antigravity cannot be combined with a clud subcommand\n",
            name="agy-stuck-clud",
        )
        monkeypatch.setenv("CLUD_BIN", old_clud)
        monkeypatch.delenv("CLUD_DAEMON_STATE_DIR", raising=False)
        monkeypatch.setenv("HOME", str(home))
        monkeypatch.setenv("USERPROFILE", str(home))
        endpoint = asyncio.run(bridge._discover_api())
        assert endpoint.base_url == f"http://127.0.0.1:{port}"
        assert endpoint.token == "live-agy-token"
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
