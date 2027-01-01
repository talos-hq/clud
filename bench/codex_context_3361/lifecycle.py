#!/usr/bin/env python
"""End-to-end local lifecycle and fault-injection suite for talos-hq/clud#3361.

Drives the REAL compiled `clud --codex --harness claude` bridge against a
controlled local OpenAI Responses upstream (zero live provider calls) using:
  1. Real Claude Code (C3 sentinels on provider-compact vs fallback, C4 floor, C6 idle ticks).
  2. A deterministic protocol driver spawned by `clud` as `claude` to exercise
     B3 concurrency/scope isolation, B4 translation divergence, A5 mid-session
     model switching, and C5 lifecycle fault injection against the real bridge.

Uses `running_process` exclusively (never Python `subprocess`).
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import stat
import tempfile
import threading
import time
from dataclasses import dataclass, field
from enum import Enum
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

from running_process import RunningProcess

from bench.codex_context_3361.fixtures import FIXTURE_SCHEMA_VERSION
from bench.codex_context_3361.wire import (
    BridgeEventWire,
    ClaudeScenarioWire,
    CompactReply,
    ErrorBody,
    FileArguments,
    LifecycleReportWire,
    ProtocolDriverWire,
    ProtocolScenarioWire,
    ResponsesFrame,
    SwitchDriverWire,
    SwitchScenarioWire,
    UpstreamRecordWire,
)
from ci.ci_types import EnvDict, StrIntMap

SENTINEL_ORIGIN = "SENTINEL_ORIGIN_PRE_COMPACT_3361"
SENTINEL_PROVIDER_COMPACT = "SENTINEL_PROVIDER_COMPACT_OPAQUE_3361"
SENTINEL_CLAUDE_SUMMARY = "SENTINEL_CLAUDE_SUMMARY_TEXT_3361"
SENTINEL_POST_TURN_1 = "SENTINEL_POST_COMPACT_TURN_1_3361"
SENTINEL_POST_TURN_2 = "SENTINEL_POST_COMPACT_TURN_2_3361"


SENTINELS = (
    SENTINEL_ORIGIN,
    SENTINEL_PROVIDER_COMPACT,
    SENTINEL_CLAUDE_SUMMARY,
    SENTINEL_POST_TURN_1,
    SENTINEL_POST_TURN_2,
)


class UpstreamScript(Enum):
    """Which conversation the synthetic Responses upstream plays."""

    REAL_CLAUDE_C3 = "real_claude_c3"
    IDLE_TICKS_C6 = "idle_ticks_c6"
    PROTOCOL_DRIVER = "protocol_driver"


@dataclass(frozen=True)
class HttpPayload:
    status: int
    content_type: str
    body: bytes


@dataclass
class UpstreamRequestRecord:
    seq: int
    path: str
    model: str
    input_count: int
    input_kinds: StrIntMap
    body_bytes: int
    scope: int | None
    sentinels_present: list[str]
    has_compact_prompt_hint: bool

    def to_wire(self) -> UpstreamRecordWire:
        return {
            "seq": self.seq,
            "path": self.path,
            "model": self.model,
            "input_count": self.input_count,
            "input_kinds": self.input_kinds,
            "body_bytes": self.body_bytes,
            "scope": self.scope,
            "sentinels_present": self.sentinels_present,
            "has_compact_prompt_hint": self.has_compact_prompt_hint,
        }


@dataclass(frozen=True)
class ResponsesRequest:
    """The parts of a Responses body the study records; never its text."""

    model: str
    cache_key: str | None
    input_count: int
    input_kinds: StrIntMap
    body_bytes: int
    sentinels_present: list[str]
    has_compact_prompt_hint: bool


def parse_input_kind(item: object) -> str:
    raw = item.get("type", "other") if isinstance(item, dict) else "other"
    return raw if isinstance(raw, str) else "other"


def parse_responses_request(raw: bytes) -> ResponsesRequest:
    payload = json.loads(raw.decode("utf-8"))
    if not isinstance(payload, dict):
        raise ValueError("expected a JSON object")
    inp = payload.get("input") or []
    items = inp if isinstance(inp, list) else []
    kinds = StrIntMap()
    for kind in map(parse_input_kind, items):
        kinds[kind] = kinds.get(kind, 0) + 1
    blob = json.dumps(inp)
    key = payload.get("prompt_cache_key")
    return ResponsesRequest(
        model=str(payload.get("model", "")),
        cache_key=key if isinstance(key, str) and key else None,
        input_count=len(items),
        input_kinds=kinds,
        body_bytes=len(raw),
        sentinels_present=[s for s in SENTINELS if s in blob],
        has_compact_prompt_hint="CRITICAL:" in blob
        or "summarize" in blob.lower()
        or "compact" in blob.lower(),
    )


@dataclass
class ResponsesServerState:
    script: UpstreamScript
    fixture_file: str
    compact_status: int = 200
    lock: threading.Lock = field(default_factory=threading.Lock)
    scopes: StrIntMap = field(default_factory=StrIntMap, repr=False)
    seq: int = 0
    responses_turn: int = 0
    post_compact_turn: int = 0
    compact_calls: int = 0
    saw_compact_request: bool = False
    records: list[UpstreamRequestRecord] = field(default_factory=list)
    inject_context_exceeded_once: bool = False
    context_exceeded_fired: bool = False
    delay_first_main_s: float = 0.0

    def record_request(self, path: str, request: ResponsesRequest) -> UpstreamRequestRecord:
        self.seq += 1
        key = request.cache_key
        rec = UpstreamRequestRecord(
            seq=self.seq,
            path=path,
            model=request.model,
            input_count=request.input_count,
            input_kinds=request.input_kinds,
            body_bytes=request.body_bytes,
            scope=self.scopes.setdefault(key, len(self.scopes) + 1) if key else None,
            sentinels_present=request.sentinels_present,
            has_compact_prompt_hint=request.has_compact_prompt_hint,
        )
        self.records.append(rec)
        return rec


def _sse(payload: ResponsesFrame) -> bytes:
    return f"event: {payload['type']}\ndata: {json.dumps(payload)}\n\n".encode()


def _responses_sse_text(
    *,
    resp_id: str,
    text: str,
    input_tokens: int,
    cached_tokens: int,
    output_tokens: int = 300,
    include_reasoning: bool = True,
) -> bytes:
    frames = [_sse({"type": "response.created", "response": {"id": resp_id}})]
    out_idx = 0
    if include_reasoning:
        frames.append(
            _sse(
                {
                    "type": "response.output_item.done",
                    "output_index": out_idx,
                    "item": {
                        "id": f"rs_{resp_id}",
                        "type": "reasoning",
                        "summary": [{"type": "summary_text", "text": "synthetic reasoning"}],
                        "encrypted_content": f"enc_reason_{resp_id}_" + ("x" * 128),
                    },
                },
            )
        )
        out_idx += 1
    frames.append(
        _sse(
            {
                "type": "response.output_text.delta",
                "output_index": out_idx,
                "content_index": 0,
                "delta": text,
            },
        )
    )
    frames.append(
        _sse(
            {
                "type": "response.output_item.done",
                "output_index": out_idx,
                "item": {
                    "id": f"msg_{resp_id}",
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": text}],
                },
            },
        )
    )
    frames.append(
        _sse(
            {
                "type": "response.completed",
                "response": {
                    "id": resp_id,
                    "status": "completed",
                    "usage": {
                        "input_tokens": input_tokens,
                        "output_tokens": output_tokens,
                        "input_tokens_details": {"cached_tokens": cached_tokens},
                    },
                },
            },
        )
    )
    return b"".join(frames)


def _responses_sse_tool(
    *,
    resp_id: str,
    call_id: str,
    tool_name: str,
    arguments: FileArguments,
    input_tokens: int,
    cached_tokens: int,
    output_tokens: int = 350,
) -> bytes:
    arg_str = json.dumps(arguments)
    frames = [
        _sse({"type": "response.created", "response": {"id": resp_id}}),
        _sse(
            {
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "id": f"rs_{resp_id}",
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "calling tool"}],
                    "encrypted_content": f"enc_tool_{resp_id}_" + ("r" * 128),
                },
            },
        ),
        _sse(
            {
                "type": "response.output_item.added",
                "output_index": 1,
                "item": {
                    "id": f"fc_{resp_id}",
                    "type": "function_call",
                    "call_id": call_id,
                    "name": tool_name,
                    "arguments": "",
                },
            },
        ),
        _sse(
            {
                "type": "response.function_call_arguments.delta",
                "output_index": 1,
                "call_id": call_id,
                "delta": arg_str,
            },
        ),
        _sse(
            {
                "type": "response.output_item.done",
                "output_index": 1,
                "item": {
                    "id": f"fc_{resp_id}",
                    "type": "function_call",
                    "call_id": call_id,
                    "name": tool_name,
                    "arguments": arg_str,
                },
            },
        ),
        _sse(
            {
                "type": "response.completed",
                "response": {
                    "id": resp_id,
                    "status": "completed",
                    "usage": {
                        "input_tokens": input_tokens,
                        "output_tokens": output_tokens,
                        "input_tokens_details": {"cached_tokens": cached_tokens},
                    },
                },
            },
        ),
    ]
    return b"".join(frames)


def _handle_compact_post(
    state: ResponsesServerState, path: str, request: ResponsesRequest
) -> HttpPayload:
    with state.lock:
        state.compact_calls += 1
        state.saw_compact_request = True
        state.record_request(path, request)
        status = state.compact_status
    if status != 200:
        error: ErrorBody = {"error": {"type": "server_error", "message": "synthetic compact error"}}
        return HttpPayload(status, "application/json", json.dumps(error).encode())
    reply: CompactReply = {
        "output": [
            {
                "type": "compaction",
                "encrypted_content": f"opaque::{SENTINEL_PROVIDER_COMPACT}",
            }
        ]
    }
    return HttpPayload(200, "application/json", json.dumps(reply).encode())


def _handle_responses_post(
    state: ResponsesServerState, path: str, request: ResponsesRequest
) -> HttpPayload:
    with state.lock:
        rec = state.record_request(path, request)
        delay = state.delay_first_main_s if rec.seq == 1 else 0.0
        if (
            state.inject_context_exceeded_once
            and not state.context_exceeded_fired
            and rec.input_count >= 3
        ):
            state.context_exceeded_fired = True
            error: ErrorBody = {
                "error": {
                    "type": "invalid_request_error",
                    "code": "context_length_exceeded",
                    "message": "synthetic context length exceeded",
                }
            }
            return HttpPayload(400, "application/json", json.dumps(error).encode())
        turn = state.responses_turn
        state.responses_turn += 1
        saw_compact = state.saw_compact_request
        post_turn = state.post_compact_turn
        if saw_compact:
            state.post_compact_turn += 1
    if delay > 0:
        time.sleep(delay)
    body = _dispatch_responses_body(
        state.script, turn, post_turn, rec, saw_compact, state.fixture_file
    )
    return HttpPayload(200, "text/event-stream", body)


def _make_responses_handler(state: ResponsesServerState) -> type[BaseHTTPRequestHandler]:
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:
            return

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length) if length > 0 else b"{}"
            request = parse_responses_request(raw)
            if self.path.endswith("/compact"):
                res = _handle_compact_post(state, self.path, request)
            elif self.path.endswith("/responses"):
                res = _handle_responses_post(state, self.path, request)
            else:
                res = HttpPayload(404, "application/json", b'{"error":"not_found"}')
            self._send(res.status, res.content_type, res.body)

        def _send(self, status: int, ctype: str, body: bytes) -> None:
            self.send_response(status)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if body:
                self.wfile.write(body)

    return Handler


def _dispatch_responses_body(
    script: UpstreamScript,
    turn: int,
    post_turn: int,
    rec: UpstreamRequestRecord,
    saw_compact: bool,
    fixture_file: str,
) -> bytes:
    if script is UpstreamScript.REAL_CLAUDE_C3:
        # The fourth request follows the fixed trigger even if HTTP hooks fail.
        if not saw_compact and turn >= 3:
            saw_compact, post_turn = True, turn - 3
        if not saw_compact:
            usage_ramp = [
                (40_000, 30_000),
                (110_000, 95_000),
                (152_000, 130_000),
                (160_000, 136_000),
            ]
            if turn >= len(usage_ramp):
                return _responses_sse_text(
                    resp_id=f"resp_{rec.seq}",
                    text="DONE_NO_COMPACT_FALLBACK",
                    input_tokens=160_000,
                    cached_tokens=136_000,
                )
            inp, cached = usage_ramp[turn]
            return _responses_sse_tool(
                resp_id=f"resp_{rec.seq}",
                call_id=f"call_read_{rec.seq}",
                tool_name="Read",
                arguments={"file_path": fixture_file},
                input_tokens=inp,
                cached_tokens=cached,
            )
        # post_turn == 0: Claude's summarize inference right after PreCompact
        if post_turn == 0:
            return _responses_sse_text(
                resp_id=f"resp_{rec.seq}",
                text=f"<summary>{SENTINEL_CLAUDE_SUMMARY}</summary>",
                input_tokens=152_000,
                cached_tokens=0,
            )
        # post_turn == 1: first post-compact turn issues one Read tool call
        if post_turn == 1:
            return _responses_sse_tool(
                resp_id=f"resp_{rec.seq}",
                call_id=f"call_post_{rec.seq}",
                tool_name="Read",
                arguments={"file_path": fixture_file},
                input_tokens=24_000,
                cached_tokens=18_000,
            )
        # post_turn >= 2: complete cleanly
        return _responses_sse_text(
            resp_id=f"resp_{rec.seq}",
            text=f"DONE_{SENTINEL_POST_TURN_2}",
            input_tokens=28_000,
            cached_tokens=22_000,
        )

    if script is UpstreamScript.IDLE_TICKS_C6:
        # 8 no-op ticks with slowly growing input usage (below trigger) vs work burst.
        inp = 20_000 + turn * 2_000
        if turn < 5:
            return _responses_sse_tool(
                resp_id=f"resp_{rec.seq}",
                call_id=f"call_tick_{rec.seq}",
                tool_name="Read",
                arguments={"file_path": fixture_file},
                input_tokens=inp,
                cached_tokens=int(inp * 0.9),
            )
        return _responses_sse_text(
            resp_id=f"resp_{rec.seq}",
            text="IDLE_TICKS_COMPLETE",
            input_tokens=inp,
            cached_tokens=int(inp * 0.9),
        )

    # Default protocol-driver mode: deterministic replies per call.
    return _responses_sse_text(
        resp_id=f"resp_{rec.seq}",
        text=f"reply_seq_{rec.seq}_model_{rec.model}",
        input_tokens=30_000 + rec.seq * 10_000,
        cached_tokens=20_000,
    )


def parse_bridge_event(line: str) -> BridgeEventWire:
    event: BridgeEventWire = json.loads(line)
    return event


def _bridge_events(state_dir: Path) -> list[BridgeEventWire]:
    return [
        parse_bridge_event(line)
        for path in state_dir.rglob("bridge.jsonl")
        for line in path.read_text(encoding="utf-8", errors="replace").splitlines()
        if line.strip()
    ]


def parse_switch_results(raw: str) -> SwitchDriverWire:
    results: SwitchDriverWire = json.loads(raw)
    return results


def parse_protocol_results(raw: str) -> ProtocolDriverWire:
    results: ProtocolDriverWire = json.loads(raw)
    return results


def run_real_claude_bridge_c3(
    clud_bin: str, claude_bin: str, compact_status: int
) -> ClaudeScenarioWire:
    """Run REAL `clud --codex --harness claude` + REAL `claude` through auto-compact."""
    tmp = Path(tempfile.mkdtemp(prefix=f"clud3361-c3-{compact_status}-"))
    try:
        config_dir = tmp / "claude-config"
        config_dir.mkdir(parents=True)
        (config_dir / ".claude.json").write_text(
            json.dumps({"hasCompletedOnboarding": True}), encoding="utf-8"
        )
        state_dir = tmp / "clud-state"
        state_dir.mkdir(parents=True)
        fixture_file = tmp / "sentinel.txt"
        fixture_file.write_text(f"fixture payload with {SENTINEL_ORIGIN}\n", encoding="utf-8")

        state = ResponsesServerState(
            script=UpstreamScript.REAL_CLAUDE_C3,
            fixture_file=str(fixture_file),
            compact_status=compact_status,
        )
        server = ThreadingHTTPServer(("127.0.0.1", 0), _make_responses_handler(state))
        upstream_url = f"http://127.0.0.1:{server.server_address[1]}"
        threading.Thread(target=server.serve_forever, daemon=True).start()

        env = EnvDict(
            {
                "PATH": f"{Path(claude_bin).parent}:{os.environ.get('PATH', '')}",
                "HOME": str(tmp),
                "USER": os.environ.get("USER", "bench"),
                "TERM": "xterm-256color",
                "CLAUDE_CONFIG_DIR": str(config_dir),
                "CLUD_DAEMON_STATE_DIR": str(state_dir),
                "CLUD_INTEGRATION_TESTS": "1",
                "CLUD_TEST_CODEX_BRIDGE_UPSTREAM_URL": upstream_url,
                "OPENAI_API_KEY": "synthetic-local-test-key",
                "CLUD_ALLOW_METERED": "1",
                "CLUD_METERED_PROVIDER": "codex",
                "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1",
                "DISABLE_TELEMETRY": "1",
                "DISABLE_ERROR_REPORTING": "1",
            }
        )
        cmd = [
            clud_bin,
            "--codex",
            "--harness",
            "claude",
            "--subprocess",
            "-p",
            f"Read sentinel.txt ({SENTINEL_ORIGIN}) and continue.",
            "--",
            "--permission-mode",
            "bypassPermissions",
            "--setting-sources",
            "user",
            "--output-format",
            "json",
            "--no-session-persistence",
        ]
        proc = RunningProcess(cmd, cwd=tmp, env=env, timeout=120)
        raw_rc = proc.wait(timeout=120)
        rc = raw_rc if isinstance(raw_rc, int) else -1
        server.shutdown()
        server.server_close()

        return {
            "scenario": f"real_clud_bridge_c3_compact_http_{compact_status}",
            "exit_code": rc,
            "compact_calls": state.compact_calls,
            "responses_calls": state.responses_turn,
            "upstream_records": [r.to_wire() for r in state.records],
            "bridge_events": _bridge_events(state_dir),
        }
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def run_a5_switch_and_reactive(clud_bin: str) -> SwitchScenarioWire:
    """Prove A5 PreCompact model mismatch on Astra->Sol switch + reactive 400 recovery."""
    tmp = Path(tempfile.mkdtemp(prefix="clud3361-a5-"))
    try:
        state_dir = tmp / "state"
        state_dir.mkdir(parents=True)
        fake = tmp / "bin"
        fake.mkdir()
        out_json = tmp / "out.json"
        drv = fake / "claude"
        drv.write_text(_A5_DRIVER_SRC, encoding="utf-8")
        drv.chmod(drv.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

        st = ResponsesServerState(
            script=UpstreamScript.PROTOCOL_DRIVER,
            fixture_file=str(tmp / "f.txt"),
            inject_context_exceeded_once=True,
        )
        srv = ThreadingHTTPServer(("127.0.0.1", 0), _make_responses_handler(st))
        url = f"http://127.0.0.1:{srv.server_address[1]}"
        threading.Thread(target=srv.serve_forever, daemon=True).start()

        env = EnvDict(
            {
                "PATH": f"{fake}:{os.environ.get('PATH', '')}",
                "HOME": str(tmp),
                "USER": os.environ.get("USER", "bench"),
                "CLUD_DAEMON_STATE_DIR": str(state_dir),
                "CLUD_INTEGRATION_TESTS": "1",
                "CLUD_TEST_CODEX_BRIDGE_UPSTREAM_URL": url,
                "OPENAI_API_KEY": "synthetic-local-test-key",
                "CLUD_ALLOW_METERED": "1",
                "CLUD_METERED_PROVIDER": "codex",
                "CLUD3361_A5_OUT": str(out_json),
            }
        )
        cmd = [
            clud_bin,
            "--codex",
            "--harness",
            "claude",
            "--subprocess",
            "--allow-model",
            "codex-astra",
            "--allow-model",
            "codex-sol",
            "-p",
            "drv",
        ]
        p = RunningProcess(cmd, cwd=tmp, env=env, timeout=45)
        raw_rc = p.wait(timeout=45)
        rc = raw_rc if isinstance(raw_rc, int) else -1
        srv.shutdown()
        srv.server_close()
        driver_results: SwitchDriverWire = (
            parse_switch_results(out_json.read_text(encoding="utf-8")) if out_json.exists() else {}
        )
        return {
            "scenario": "a5_mid_session_switch_and_reactive_recovery",
            "exit_code": rc,
            "driver_results": driver_results,
            "upstream_records": [r.to_wire() for r in st.records],
        }
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def run_idle_ticks_c6(clud_bin: str, claude_bin: str) -> ClaudeScenarioWire:
    """Replay repeated low-growth no-op ticks through real clud + Claude (C6)."""
    tmp = Path(tempfile.mkdtemp(prefix="clud3361-c6-"))
    try:
        config_dir = tmp / "claude-config"
        config_dir.mkdir(parents=True)
        (config_dir / ".claude.json").write_text(
            json.dumps({"hasCompletedOnboarding": True}), encoding="utf-8"
        )
        state_dir = tmp / "clud-state"
        state_dir.mkdir(parents=True)
        ff = tmp / "tick.txt"
        ff.write_text("no-op tick status: idle\n", encoding="utf-8")

        st = ResponsesServerState(script=UpstreamScript.IDLE_TICKS_C6, fixture_file=str(ff))
        srv = ThreadingHTTPServer(("127.0.0.1", 0), _make_responses_handler(st))
        url = f"http://127.0.0.1:{srv.server_address[1]}"
        threading.Thread(target=srv.serve_forever, daemon=True).start()

        env = EnvDict(
            {
                "PATH": f"{Path(claude_bin).parent}:{os.environ.get('PATH', '')}",
                "HOME": str(tmp),
                "USER": os.environ.get("USER", "bench"),
                "TERM": "xterm-256color",
                "CLAUDE_CONFIG_DIR": str(config_dir),
                "CLUD_DAEMON_STATE_DIR": str(state_dir),
                "CLUD_INTEGRATION_TESTS": "1",
                "CLUD_TEST_CODEX_BRIDGE_UPSTREAM_URL": url,
                "OPENAI_API_KEY": "synthetic-local-test-key",
                "CLUD_ALLOW_METERED": "1",
                "CLUD_METERED_PROVIDER": "codex",
                "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1",
                "DISABLE_TELEMETRY": "1",
                "DISABLE_ERROR_REPORTING": "1",
            }
        )
        cmd = [
            clud_bin,
            "--codex",
            "--harness",
            "claude",
            "--subprocess",
            "-p",
            "Poll tick.txt until idle complete.",
            "--",
            "--permission-mode",
            "bypassPermissions",
            "--setting-sources",
            "user",
            "--output-format",
            "json",
            "--no-session-persistence",
        ]
        p = RunningProcess(cmd, cwd=tmp, env=env, timeout=60)
        raw_rc = p.wait(timeout=60)
        rc = raw_rc if isinstance(raw_rc, int) else -1
        srv.shutdown()
        srv.server_close()
        return {
            "scenario": "c6_idle_ticks_no_progress",
            "exit_code": rc,
            "compact_calls": st.compact_calls,
            "responses_calls": st.responses_turn,
            "upstream_records": [r.to_wire() for r in st.records],
        }
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def run_protocol_driver_suite(clud_bin: str, status: int = 200) -> ProtocolScenarioWire:
    """Spawn REAL `clud --codex --harness claude` with a synthetic `claude` driver script.

    Exercises A5 (model switching + PreCompact model mismatch), B3 (concurrency +
    side/agent isolation), B4 (translation divergence), C5 (fault injection:
    missing/late compact-finished, orphaned tool result, /clear, reactive 400).
    """
    tmp = Path(tempfile.mkdtemp(prefix="clud3361-proto-"))
    try:
        state_dir = tmp / "clud-state"
        state_dir.mkdir(parents=True)
        out_json = tmp / "driver-results.json"

        state = ResponsesServerState(
            script=UpstreamScript.PROTOCOL_DRIVER,
            fixture_file=str(tmp / "f.txt"),
            compact_status=status,
        )
        state.inject_context_exceeded_once = True
        server = ThreadingHTTPServer(("127.0.0.1", 0), _make_responses_handler(state))
        upstream_url = f"http://127.0.0.1:{server.server_address[1]}"
        threading.Thread(target=server.serve_forever, daemon=True).start()

        fake_bin_dir = tmp / "bin"
        fake_bin_dir.mkdir()
        driver_script = fake_bin_dir / "claude"
        driver_script.write_text(_PROTOCOL_DRIVER_SRC, encoding="utf-8")
        driver_script.chmod(
            driver_script.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH
        )

        env = EnvDict(
            {
                "PATH": f"{fake_bin_dir}:{os.environ.get('PATH', '')}",
                "HOME": str(tmp),
                "USER": os.environ.get("USER", "bench"),
                "TERM": "xterm-256color",
                "CLUD_DAEMON_STATE_DIR": str(state_dir),
                "CLUD_INTEGRATION_TESTS": "1",
                "CLUD_TEST_CODEX_BRIDGE_UPSTREAM_URL": upstream_url,
                "OPENAI_API_KEY": "synthetic-local-test-key",
                "CLUD_ALLOW_METERED": "1",
                "CLUD_METERED_PROVIDER": "codex",
                "CLUD3361_DRIVER_OUT": str(out_json),
            }
        )
        cmd = [
            clud_bin,
            "--codex",
            "--harness",
            "claude",
            "--subprocess",
            "-p",
            "driver",
        ]
        proc = RunningProcess(cmd, cwd=tmp, env=env, timeout=90)
        raw_rc = proc.wait(timeout=90)
        rc = raw_rc if isinstance(raw_rc, int) else -1
        server.shutdown()
        server.server_close()

        driver_data: ProtocolDriverWire = (
            parse_protocol_results(out_json.read_text(encoding="utf-8"))
            if out_json.exists()
            else {}
        )

        return {
            "scenario": "real_clud_bridge_protocol_driver",
            "exit_code": rc,
            "driver_results": driver_data,
            "upstream_records": [r.to_wire() for r in state.records],
            "bridge_events": _bridge_events(state_dir),
        }
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


_PROTOCOL_DRIVER_SRC = r"""#!/usr/bin/env python
import concurrent.futures
import json
import os
import sys
import urllib.error
import urllib.request
from pathlib import Path

if "--version" in sys.argv:
    print("2.1.355 (Claude Code)")
    sys.exit(0)

BASE = os.environ["ANTHROPIC_BASE_URL"].rstrip("/")
TOKEN = os.environ["ANTHROPIC_AUTH_TOKEN"]
OUT = Path(os.environ["CLUD3361_DRIVER_OUT"])


def call(method, path, body=None, extra_headers=None):
    headers = {"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"}
    if extra_headers:
        headers.update(extra_headers)
    data = json.dumps(body).encode("utf-8") if body is not None else b""
    req = urllib.request.Request(
        f"{BASE}{path}",
        data=data if method == "POST" else None,
        headers=headers,
        method=method,
    )
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            return resp.status, resp.read().decode("utf-8", errors="replace")
    except urllib.error.HTTPError as exc:
        return exc.code, exc.read().decode("utf-8", errors="replace")


results = {
    "child_env": {
        "CLAUDE_CODE_MAX_CONTEXT_TOKENS": os.environ.get("CLAUDE_CODE_MAX_CONTEXT_TOKENS"),
        "CLAUDE_CODE_AUTO_COMPACT_WINDOW": os.environ.get("CLAUDE_CODE_AUTO_COMPACT_WINDOW"),
        "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE": os.environ.get("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE"),
        "ANTHROPIC_DEFAULT_OPUS_MODEL": os.environ.get("ANTHROPIC_DEFAULT_OPUS_MODEL"),
        "ANTHROPIC_DEFAULT_SONNET_MODEL": os.environ.get("ANTHROPIC_DEFAULT_SONNET_MODEL"),
    }
}

# 0. Capture registered lifecycle hooks from --settings
for i, arg in enumerate(sys.argv):
    if arg == "--settings" and i + 1 < len(sys.argv):
        val = sys.argv[i + 1]
        try:
            raw_settings = Path(val).read_text(encoding="utf-8") if Path(val).exists() else val
            settings_obj = json.loads(raw_settings)
            results["registered_hooks"] = sorted((settings_obj.get("hooks") or {}).keys())
        except Exception:
            results["registered_hooks"] = []

# 1. GET /v1/models
st, body = call("GET", "/v1/models")
results["models_status"] = st
results["models_advertised"] = json.loads(body).get("data", []) if st == 200 else []

# 2. A5: Mid-session model switching Astra -> Sol -> Astra -> unknown -> claude-*
sess_a5 = {"X-Claude-Code-Session-Id": "sess-a5-switch"}
tools = [{"name": "Read", "description": "Read file", "input_schema": {"type": "object"}}]
results["a5_turn1_astra"] = call("POST", "/v1/messages", {
    "model": "clud-claude-codex-astra",
    "messages": [{"role": "user", "content": "SENTINEL_ORIGIN_PRE_COMPACT_3361 turn 1 astra"}],
    "tools": tools,
    "stream": False,
}, sess_a5)[0]
results["a5_turn2_sol"] = call("POST", "/v1/messages", {
    "model": "clud-claude-codex-sol",
    "messages": [
        {"role": "user", "content": "SENTINEL_ORIGIN_PRE_COMPACT_3361 turn 1 astra"},
        {"role": "assistant", "content": "ok"},
        {"role": "user", "content": "turn 2 switched to sol"},
    ],
    "tools": tools,
    "stream": False,
}, sess_a5)[0]
# Now trigger PreCompact while active model is Sol — check what model /responses/compact receives!
results["a5_precompact_on_sol"] = call("POST", "/_clud/context/compact", {
    "hook_event_name": "PreCompact",
    "trigger": "auto",
    "session_id": "sess-a5-switch",
})[0]
# Also test unknown model refusal and claude-* substitution
results["a5_unknown_model_status"] = call("POST", "/v1/messages", {
    "model": "gpt-99-unknown",
    "messages": [{"role": "user", "content": "hi"}],
    "tools": tools,
    "stream": False,
}, sess_a5)[0]
results["a5_claude_sub_status"] = call("POST", "/v1/messages", {
    "model": "claude-opus-4-6",
    "messages": [{"role": "user", "content": "hi"}],
    "tools": tools,
    "stream": False,
}, sess_a5)[0]

# 3. C5: Late compact-finished arriving AFTER a real user turn!
sess_late = {"X-Claude-Code-Session-Id": "sess-c5-late"}
call("POST", "/v1/messages", {
    "model": "clud-claude-codex-astra",
    "messages": [{"role": "user", "content": "SENTINEL_ORIGIN_PRE_COMPACT_3361 initial"}],
    "tools": tools,
    "stream": False,
}, sess_late)
call("POST", "/_clud/context/compact", {
    "hook_event_name": "PreCompact",
    "trigger": "auto",
    "session_id": "sess-c5-late",
})
# Real user turn runs BEFORE compact-finished arrives
call("POST", "/v1/messages", {
    "model": "clud-claude-codex-astra",
    "messages": [{
        "role": "user",
        "content": "SENTINEL_POST_COMPACT_TURN_1_3361 real work",
    }],
    "tools": tools,
    "stream": False,
}, sess_late)
# Verify PostCompact is rejected with 400 by current bridge
results["c5_postcompact_hook_status"] = call("POST", "/_clud/context/compact-finished", {
    "hook_event_name": "PostCompact",
    "trigger": "auto",
    "session_id": "sess-c5-late",
})[0]
# Now send late SessionStart(compact) — does it truncate SENTINEL_POST_COMPACT_TURN_1?
results["c5_late_finish_status"] = call("POST", "/_clud/context/compact-finished", {
    "hook_event_name": "SessionStart",
    "source": "compact",
    "session_id": "sess-c5-late",
})[0]
# Follow-up turn to inspect whether SENTINEL_POST_COMPACT_TURN_1 survived in canonical history
call("POST", "/v1/messages", {
    "model": "clud-claude-codex-astra",
    "messages": [{"role": "user", "content": "SENTINEL_POST_COMPACT_TURN_2_3361 check survival"}],
    "tools": tools,
    "stream": False,
}, sess_late)

# 4. B3: Concurrent main + side_call + subagent isolation
sess_b3_main = {"X-Claude-Code-Session-Id": "sess-b3-iso"}
sess_b3_agent = {"X-Claude-Code-Session-Id": "sess-b3-iso", "x-claude-code-agent-id": "agent-sub-1"}
with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
    f_main = pool.submit(call, "POST", "/v1/messages", {
        "model": "clud-claude-codex-astra",
        "messages": [{"role": "user", "content": "B3_MAIN_TURN"}],
        "tools": tools,
        "stream": False,
    }, sess_b3_main)
    f_side = pool.submit(call, "POST", "/v1/messages", {
        "model": "claude-haiku-4-5",
        "system": "Generate short title",
        "messages": [{"role": "user", "content": "B3_SIDE_TITLE"}],
        "tools": [],
        "stream": False,
    }, sess_b3_main)
    f_agent = pool.submit(call, "POST", "/v1/messages", {
        "model": "clud-claude-codex-terra",
        "messages": [{"role": "user", "content": "B3_SUBAGENT_TURN"}],
        "tools": tools,
        "stream": False,
    }, sess_b3_agent)
    results["b3_statuses"] = {
        "main": f_main.result()[0],
        "side": f_side.result()[0],
        "agent": f_agent.result()[0],
    }

# 5. C5: /clear wipes main + subagent descendants
results["c5_clear_status"] = call("POST", "/_clud/context/clear", {
    "hook_event_name": "SessionStart",
    "source": "clear",
    "session_id": "sess-b3-iso",
})[0]
call("POST", "/v1/messages", {
    "model": "clud-claude-codex-astra",
    "messages": [{"role": "user", "content": "B3_MAIN_AFTER_CLEAR"}],
    "tools": tools,
    "stream": False,
}, sess_b3_main)
call("POST", "/v1/messages", {
    "model": "clud-claude-codex-terra",
    "messages": [{"role": "user", "content": "B3_AGENT_AFTER_CLEAR"}],
    "tools": tools,
    "stream": False,
}, sess_b3_agent)

# Race two manual hook deliveries, then inspect two requests without a finish.
hook = {"hook_event_name": "PreCompact", "trigger": "manual", "session_id": "sess-b3-iso"}
with concurrent.futures.ThreadPoolExecutor(max_workers=2) as workers:
    calls = [workers.submit(call, "POST", "/_clud/context/compact", hook) for _ in range(2)]
    results["manual_race"] = sorted(job.result()[0] for job in calls)
for n in (1, 2):
    call("POST", "/v1/messages", {
        "model": "clud-claude-codex-astra",
        "messages": [{"role": "user", "content": f"SENTINEL_POST_COMPACT_TURN_{n}_3361"}],
        "tools": tools, "stream": False,
    }, sess_b3_main)

OUT.write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")
"""

_A5_DRIVER_SRC = r"""#!/usr/bin/env python
import json
import os
import sys
import urllib.error
import urllib.request
from pathlib import Path

if "--version" in sys.argv:
    print("2.1.355 (Claude Code)")
    sys.exit(0)

BASE = os.environ["ANTHROPIC_BASE_URL"].rstrip("/")
TOKEN = os.environ["ANTHROPIC_AUTH_TOKEN"]
OUT = Path(os.environ["CLUD3361_A5_OUT"])


def call(method, path, body=None, hdr=None):
    headers = {"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"}
    if hdr:
        headers.update(hdr)
    data = json.dumps(body).encode("utf-8") if body is not None else b""
    req = urllib.request.Request(
        f"{BASE}{path}",
        data=data if method == "POST" else None,
        headers=headers,
        method=method,
    )
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            return resp.status, resp.read().decode("utf-8", errors="replace")
    except urllib.error.HTTPError as exc:
        return exc.code, exc.read().decode("utf-8", errors="replace")


tools = [{"name": "Read", "description": "Read", "input_schema": {"type": "object"}}]
hdr = {"X-Claude-Code-Session-Id": "sess-a5-switch-real"}
r1 = call(
    "POST",
    "/v1/messages",
    {
        "model": "clud-claude-codex-astra",
        "messages": [{"role": "user", "content": "turn1 astra"}],
        "tools": tools,
        "stream": False,
    },
    hdr,
)[0]
r2 = call(
    "POST",
    "/v1/messages",
    {
        "model": "clud-claude-codex-sol",
        "messages": [
            {"role": "user", "content": "turn1 astra"},
            {"role": "assistant", "content": "ok"},
            {"role": "user", "content": "turn2 sol"},
        ],
        "tools": tools,
        "stream": False,
    },
    hdr,
)[0]
rc = call(
    "POST",
    "/_clud/context/compact",
    {
        "hook_event_name": "PreCompact",
        "trigger": "auto",
        "session_id": "sess-a5-switch-real",
    },
)[0]
OUT.write_text(
    json.dumps(
        {"r1_astra": r1, "r2_sol_after_reactive_400": r2, "precompact_on_sol": rc},
        indent=2,
    )
    + "\n",
    encoding="utf-8",
)
"""


def main() -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--clud", default=str(Path("target/debug/clud").resolve()))
    parser.add_argument("--claude", default=shutil.which("claude") or "claude")
    parser.add_argument("--output", type=Path, default=None)
    args = parser.parse_args()

    out: LifecycleReportWire = {
        "schema": FIXTURE_SCHEMA_VERSION,
        "c3_provider_compact_200": run_real_claude_bridge_c3(
            args.clud, args.claude, compact_status=200
        ),
        "c3_provider_compact_503_fallback": run_real_claude_bridge_c3(
            args.clud, args.claude, compact_status=503
        ),
        "protocol_driver": run_protocol_driver_suite(args.clud),
        "protocol_503": run_protocol_driver_suite(args.clud, 503),
        "a5_switch_and_reactive": run_a5_switch_and_reactive(args.clud),
        "c6_idle_ticks": run_idle_ticks_c6(args.clud, args.claude),
    }
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(out, indent=2) + "\n", encoding="utf-8")
    print(
        f"c3_200: rc={out['c3_provider_compact_200']['exit_code']} "
        f"compact_calls={out['c3_provider_compact_200']['compact_calls']} "
        f"responses={out['c3_provider_compact_200']['responses_calls']}"
    )
    print(
        f"c3_503: rc={out['c3_provider_compact_503_fallback']['exit_code']} "
        f"compact_calls={out['c3_provider_compact_503_fallback']['compact_calls']} "
        f"responses={out['c3_provider_compact_503_fallback']['responses_calls']}"
    )
    print(f"proto: rc={out['protocol_driver']['exit_code']}")
    print(f"a5: rc={out['a5_switch_and_reactive']['exit_code']}")
    c6 = out["c6_idle_ticks"]
    print(f"c6: rc={c6['exit_code']} responses={c6['responses_calls']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
