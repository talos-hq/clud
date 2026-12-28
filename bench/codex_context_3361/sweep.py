#!/usr/bin/env python
"""Offline paired trigger sweep against real Claude Code + synthetic Messages endpoint.

Validates A3, B1, B2, C1, C2 without making any live provider calls.
Uses `running_process` exclusively (never Python `subprocess`).
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import tempfile
import threading
import time
from dataclasses import asdict, dataclass
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

from running_process import RunningProcess

from bench.codex_context_3361.fixtures import (
    FIXTURE_SCHEMA_VERSION,
    TraceFixture,
    UsageSample,
    trace_3360_replay,
    trace_cache_split_pair,
    trace_dense_bracket,
    trace_missing_and_zero_usage,
    trace_tool_burst_jump,
    trace_usage_drop_3351,
)
from ci.ci_types import EnvDict, JsonValue

CODEX_DISCOVERY_ROWS = [
    {"id": "clud-claude-codex-astra", "display_name": "Codex · gpt-6.3-astra", "type": "model"},
    {"id": "clud-claude-codex-sol", "display_name": "Codex · gpt-6.2-sol", "type": "model"},
    {"id": "clud-claude-codex-terra", "display_name": "Codex · gpt-6.1-terra", "type": "model"},
    {"id": "clud-claude-codex-luna", "display_name": "Codex · gpt-6-luna", "type": "model"},
    {"id": "clud-claude-codex-sol-6-1", "display_name": "Codex · gpt-6.1-sol", "type": "model"},
    {"id": "clud-claude-codex-terra-6-1", "display_name": "Codex · gpt-6.1-terra", "type": "model"},
]


@dataclass
class RequestRecord:
    seq: int
    kind: str
    model: str
    max_tokens: int | None
    effort: str | None
    message_count: int
    tool_count: int
    body_bytes: int
    has_thinking: bool
    has_context_management: bool
    returned_input_tokens: int
    returned_cached_tokens: int
    returned_output_tokens: int
    status: int
    oracle_over_budget: bool
    message_guard_rejected: bool


@dataclass
class SweepCase:
    case_id: str
    model: str
    max_context_tokens: int | None
    auto_compact_window: int | None
    autocompact_pct_override: int | None
    disable_auto_compact: bool
    effort: str | None
    trace_name: str
    oracle_budget: int
    message_guard: int | None = 14
    output_cap: int | None = None
    true_inputs: tuple[int, ...] = ()


@dataclass(frozen=True)
class HttpPayload:
    status: int
    content_type: str
    body: bytes


@dataclass(frozen=True)
class MatrixCase:
    case: SweepCase
    fixture: TraceFixture


def _classify_request(payload: dict[str, JsonValue]) -> str:
    tools = payload.get("tools")
    raw_messages = payload.get("messages")
    messages = raw_messages if isinstance(raw_messages, list) else []
    last_text = _extract_text(messages[-1]) if messages else ""
    lower = last_text.lower()
    if "summarize" in lower and (
        "conversation" in lower or "compact" in lower or "text only" in lower
    ):
        return "compact_summary"
    if isinstance(tools, list) and len(tools) == 0 and "thinking" not in payload:
        return "side_call"
    return "main"


def _extract_text(msg: Any) -> str:
    if not isinstance(msg, dict):
        return ""
    content = msg.get("content")
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        parts = []
        for block in content:
            if isinstance(block, dict) and isinstance(block.get("text"), str):
                parts.append(block["text"])
        return " ".join(parts)
    return ""


def _sse_frame(event: str, body: dict[str, JsonValue]) -> bytes:
    return f"event: {event}\ndata: {json.dumps(body)}\n\n".encode()


def _build_sse_response(
    *,
    msg_id: str,
    model: str,
    sample: UsageSample,
    tool_file: str | None,
    call_id: str | None,
    text: str,
) -> bytes:
    start_usage: dict[str, JsonValue] = {"input_tokens": 0, "output_tokens": 0}
    if sample.usage_on_start and not sample.omit_usage:
        start_usage = {
            "input_tokens": 0 if sample.zero_usage else sample.uncached_input_tokens,
            "output_tokens": 0,
        }
        if not sample.zero_usage and sample.cached_tokens > 0:
            start_usage["cache_read_input_tokens"] = sample.cached_tokens
    frames = [
        _sse_frame(
            "message_start",
            {
                "type": "message_start",
                "message": {
                    "id": msg_id,
                    "type": "message",
                    "role": "assistant",
                    "model": model,
                    "content": [],
                    "stop_reason": None,
                    "stop_sequence": None,
                    "usage": start_usage,
                },
            },
        )
    ]
    idx = 0
    if tool_file and call_id:
        frames.append(
            _sse_frame(
                "content_block_start",
                {
                    "type": "content_block_start",
                    "index": idx,
                    "content_block": {
                        "type": "tool_use",
                        "id": call_id,
                        "name": "Read",
                        "input": {},
                    },
                },
            )
        )
        frames.append(
            _sse_frame(
                "content_block_delta",
                {
                    "type": "content_block_delta",
                    "index": idx,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": json.dumps({"file_path": tool_file}),
                    },
                },
            )
        )
        frames.append(
            _sse_frame("content_block_stop", {"type": "content_block_stop", "index": idx})
        )
        stop_reason = "tool_use"
    else:
        frames.append(
            _sse_frame(
                "content_block_start",
                {
                    "type": "content_block_start",
                    "index": idx,
                    "content_block": {"type": "text", "text": ""},
                },
            )
        )
        frames.append(
            _sse_frame(
                "content_block_delta",
                {
                    "type": "content_block_delta",
                    "index": idx,
                    "delta": {"type": "text_delta", "text": text},
                },
            )
        )
        frames.append(
            _sse_frame("content_block_stop", {"type": "content_block_stop", "index": idx})
        )
        stop_reason = "end_turn"

    delta_body: dict[str, JsonValue] = {
        "type": "message_delta",
        "delta": {"stop_reason": stop_reason, "stop_sequence": None},
    }
    if not sample.omit_usage:
        usage: dict[str, JsonValue] = {
            "input_tokens": 0 if sample.zero_usage else sample.uncached_input_tokens,
            "output_tokens": 0 if sample.zero_usage else sample.output_tokens,
        }
        if not sample.zero_usage and sample.cached_tokens > 0:
            usage["cache_read_input_tokens"] = sample.cached_tokens
        if not sample.zero_usage and sample.cache_creation_tokens > 0:
            usage["cache_creation_input_tokens"] = sample.cache_creation_tokens
        delta_body["usage"] = usage
    frames.append(_sse_frame("message_delta", delta_body))
    frames.append(_sse_frame("message_stop", {"type": "message_stop"}))
    return b"".join(frames)


class SyntheticHarnessState:
    """Thread-safe state shared by the synthetic Anthropic Messages server."""

    def __init__(self, fixture: TraceFixture, case: SweepCase, fixture_file: Path) -> None:
        self.fixture = fixture
        self.case = case
        self.fixture_file = fixture_file
        self.lock = threading.Lock()
        self.seq = 0
        self.main_turn = 0
        self.post_compact_turns = 0
        self.compacted = False
        self.pending_compact_summary = False
        self.pre_compact_events: list[dict[str, JsonValue]] = []
        self.post_compact_events: list[dict[str, JsonValue]] = []
        self.compact_finished_events: list[dict[str, JsonValue]] = []
        self.requests: list[RequestRecord] = []
        self.last_reported_total = 0

    def next_response(self, payload: dict[str, JsonValue], body_bytes: int) -> HttpPayload:
        with self.lock:
            self.seq += 1
            seq = self.seq
            kind = "compact_summary" if self.pending_compact_summary else _classify_request(payload)
            if kind == "compact_summary":
                self.pending_compact_summary = False
            model = str(payload.get("model", ""))
            raw_max_tokens = payload.get("max_tokens")
            max_tokens = (
                raw_max_tokens
                if isinstance(raw_max_tokens, int) and not isinstance(raw_max_tokens, bool)
                else None
            )
            out_cfg = payload.get("output_config")
            raw_effort = out_cfg.get("effort") if isinstance(out_cfg, dict) else None
            effort = raw_effort if isinstance(raw_effort, str) else None
            raw_messages = payload.get("messages")
            messages = raw_messages if isinstance(raw_messages, list) else []
            raw_tools = payload.get("tools")
            tools = raw_tools if isinstance(raw_tools, list) else []

            if kind == "side_call":
                sample = UsageSample(input_tokens=600, cached_tokens=0, output_tokens=32)
                return self._finish_ok(
                    seq,
                    kind,
                    model,
                    max_tokens,
                    effort,
                    len(messages),
                    len(tools),
                    body_bytes,
                    payload,
                    sample,
                    None,
                    None,
                    "synthetic-side-ok",
                    False,
                )

            if kind == "compact_summary":
                self.compacted = True
                sample = UsageSample(
                    input_tokens=max(8_000, self.last_reported_total),
                    cached_tokens=0,
                    output_tokens=450,
                )
                return self._finish_ok(
                    seq,
                    kind,
                    model,
                    max_tokens,
                    effort,
                    len(messages),
                    len(tools),
                    body_bytes,
                    payload,
                    sample,
                    None,
                    None,
                    (
                        "<summary>COMPACT_SUMMARY_SENTINEL: preserved F01, F02, F06; "
                        "T14 pending; sample.txt read.</summary>"
                    ),
                    False,
                )

            # Main turn
            msg_guard_hit = (
                self.case.message_guard is not None and len(messages) >= self.case.message_guard
            )
            # Pre-scripted input at this dispatch, independent of SSE and guard.
            inputs = self.case.true_inputs or tuple(s.input_tokens for s in self.fixture.samples)
            oracle_hit = (
                not self.compacted
                and self.main_turn < len(inputs)
                and inputs[self.main_turn] > self.case.oracle_budget
            )
            if msg_guard_hit:
                self.requests.append(
                    RequestRecord(
                        seq=seq,
                        kind=kind,
                        model=model,
                        max_tokens=max_tokens,
                        effort=effort,
                        message_count=len(messages),
                        tool_count=len(tools),
                        body_bytes=body_bytes,
                        has_thinking="thinking" in payload,
                        has_context_management="context_management" in payload,
                        returned_input_tokens=0,
                        returned_cached_tokens=0,
                        returned_output_tokens=0,
                        status=400,
                        oracle_over_budget=oracle_hit,
                        message_guard_rejected=True,
                    )
                )
                err = json.dumps(
                    {
                        "type": "error",
                        "error": {
                            "type": "invalid_request_error",
                            "message": "prompt is too long: synthetic message guard",
                        },
                    }
                ).encode("utf-8")
                return HttpPayload(400, "application/json", err)

            if self.compacted:
                self.post_compact_turns += 1
                sample = UsageSample(
                    input_tokens=18_000 + self.post_compact_turns * 4_000,
                    cached_tokens=12_000,
                    output_tokens=300,
                )
                if self.post_compact_turns == 1:
                    return self._finish_ok(
                        seq,
                        kind,
                        model,
                        max_tokens,
                        effort,
                        len(messages),
                        len(tools),
                        body_bytes,
                        payload,
                        sample,
                        str(self.fixture_file),
                        f"call_post_{seq}",
                        "",
                        oracle_hit,
                    )
                return self._finish_ok(
                    seq,
                    kind,
                    model,
                    max_tokens,
                    effort,
                    len(messages),
                    len(tools),
                    body_bytes,
                    payload,
                    sample,
                    None,
                    None,
                    "DONE_AFTER_COMPACT",
                    oracle_hit,
                )

            idx = self.main_turn
            self.main_turn += 1
            if idx < len(self.fixture.samples):
                sample = self.fixture.samples[idx]
                if not sample.omit_usage and not sample.zero_usage:
                    self.last_reported_total = sample.input_tokens
                want_tool = idx < len(self.fixture.samples) - 1
                return self._finish_ok(
                    seq,
                    kind,
                    model,
                    max_tokens,
                    effort,
                    len(messages),
                    len(tools),
                    body_bytes,
                    payload,
                    sample,
                    str(self.fixture_file) if want_tool else None,
                    f"call_turn_{seq}" if want_tool else None,
                    "DONE_NO_COMPACT",
                    oracle_hit,
                )

            sample = UsageSample(
                input_tokens=self.last_reported_total, cached_tokens=0, output_tokens=200
            )
            return self._finish_ok(
                seq,
                kind,
                model,
                max_tokens,
                effort,
                len(messages),
                len(tools),
                body_bytes,
                payload,
                sample,
                None,
                None,
                "DONE_EXHAUSTED",
                oracle_hit,
            )

    def _finish_ok(
        self,
        seq: int,
        kind: str,
        model: str,
        max_tokens: int | None,
        effort: str | None,
        msg_count: int,
        tool_count: int,
        body_bytes: int,
        payload: dict[str, JsonValue],
        sample: UsageSample,
        tool_file: str | None,
        call_id: str | None,
        text: str,
        oracle_hit: bool,
    ) -> HttpPayload:
        self.requests.append(
            RequestRecord(
                seq=seq,
                kind=kind,
                model=model,
                max_tokens=max_tokens,
                effort=effort,
                message_count=msg_count,
                tool_count=tool_count,
                body_bytes=body_bytes,
                has_thinking="thinking" in payload,
                has_context_management="context_management" in payload,
                returned_input_tokens=0
                if (sample.omit_usage or sample.zero_usage)
                else sample.input_tokens,
                returned_cached_tokens=0
                if (sample.omit_usage or sample.zero_usage)
                else sample.cached_tokens,
                returned_output_tokens=0
                if (sample.omit_usage or sample.zero_usage)
                else sample.output_tokens,
                status=200,
                oracle_over_budget=oracle_hit,
                message_guard_rejected=False,
            )
        )
        stream = bool(payload.get("stream", True))
        if stream:
            body = _build_sse_response(
                msg_id=f"msg_syn_{seq:04d}",
                model=model,
                sample=sample,
                tool_file=tool_file,
                call_id=call_id,
                text=text,
            )
            return HttpPayload(200, "text/event-stream", body)
        body = json.dumps(
            {
                "id": f"msg_syn_{seq:04d}",
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": [{"type": "text", "text": text}],
                "stop_reason": "end_turn",
                "usage": {
                    "input_tokens": sample.uncached_input_tokens,
                    "cache_read_input_tokens": sample.cached_tokens,
                    "output_tokens": sample.output_tokens,
                },
            }
        ).encode("utf-8")
        return HttpPayload(200, "application/json", body)


def _dispatch_post(state: SyntheticHarnessState, path: str, raw: bytes) -> HttpPayload:
    if path == "/_hook/pre-compact":
        with state.lock:
            had_guard_reject = any(r.message_guard_rejected for r in state.requests)
            state.pending_compact_summary = True
            state.pre_compact_events.append(
                {
                    "seq": state.seq,
                    "main_turns": state.main_turn,
                    "last_reported_total": state.last_reported_total,
                    "reactive_after_error": had_guard_reject,
                }
            )
        return HttpPayload(204, "application/json", b"")
    if path == "/_hook/post-compact":
        with state.lock:
            state.post_compact_events.append({"seq": state.seq, "main_turns": state.main_turn})
        return HttpPayload(204, "application/json", b"")
    if path == "/_hook/compact-finished":
        with state.lock:
            state.compact_finished_events.append({"seq": state.seq, "main_turns": state.main_turn})
        return HttpPayload(204, "application/json", b"")
    if path.startswith("/v1/messages/count_tokens"):
        return HttpPayload(200, "application/json", b'{"input_tokens": 1000}')
    if path.startswith("/v1/messages"):
        payload = json.loads(raw.decode("utf-8"))
        return state.next_response(payload, len(raw))
    return HttpPayload(404, "application/json", b'{"error":"not_found"}')


def _make_handler(state: SyntheticHarnessState) -> type[BaseHTTPRequestHandler]:
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:
            return

        def do_GET(self) -> None:
            if self.path.startswith("/v1/models"):
                body = json.dumps({"data": CODEX_DISCOVERY_ROWS, "has_more": False}).encode()
                self._send(200, "application/json", body)
                return
            self._send(404, "application/json", b'{"error":"not_found"}')

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length) if length > 0 else b"{}"
            response = _dispatch_post(state, self.path, raw)
            self._send(response.status, response.content_type, response.body)

        def _send(self, status: int, ctype: str, body: bytes) -> None:
            self.send_response(status)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if body:
                self.wfile.write(body)

    return Handler


def _build_child_env(case: SweepCase, base_url: str, config_dir: Path) -> EnvDict:
    env = EnvDict(
        {
            "PATH": os.environ.get("PATH", ""),
            "HOME": str(config_dir.parent),
            "USER": os.environ.get("USER", "bench"),
            "TERM": "xterm-256color",
            "CLAUDE_CONFIG_DIR": str(config_dir),
            "ANTHROPIC_BASE_URL": base_url,
            "ANTHROPIC_AUTH_TOKEN": "synthetic-local-token",
            "ANTHROPIC_DEFAULT_OPUS_MODEL": "clud-claude-codex-astra",
            "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME": "Codex · gpt-6.3-astra",
            "ANTHROPIC_DEFAULT_SONNET_MODEL": "clud-claude-codex-terra",
            "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME": "Codex · gpt-6.1-terra",
            "CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY": "1",
            "CLAUDE_CODE_DISABLE_AUTO_MEMORY": "1",
            "DISABLE_TELEMETRY": "1",
            "DISABLE_ERROR_REPORTING": "1",
        }
    )
    if case.output_cap:
        env["CLAUDE_CODE_MAX_OUTPUT_TOKENS"] = str(case.output_cap)
    if case.max_context_tokens is not None:
        env["CLAUDE_CODE_MAX_CONTEXT_TOKENS"] = str(case.max_context_tokens)
    if case.auto_compact_window is not None:
        env["CLAUDE_CODE_AUTO_COMPACT_WINDOW"] = str(case.auto_compact_window)
    if case.autocompact_pct_override is not None:
        env["CLAUDE_AUTOCOMPACT_PCT_OVERRIDE"] = str(case.autocompact_pct_override)
    if case.disable_auto_compact:
        env["DISABLE_AUTO_COMPACT"] = "1"
    return env


def run_case(
    claude_bin: str, case: SweepCase, fixture: TraceFixture, timeout_s: int = 90
) -> dict[str, JsonValue]:
    """Run one offline case against real Claude Code and return redacted metrics."""
    tmp = Path(tempfile.mkdtemp(prefix="clud3361-sweep-"))
    try:
        config_dir = tmp / "claude-config"
        config_dir.mkdir(parents=True)
        (config_dir / ".claude.json").write_text(
            json.dumps({"hasCompletedOnboarding": True}), encoding="utf-8"
        )
        fixture_file = tmp / "sample.txt"
        fixture_file.write_text(
            "synthetic fixture line 1\nsynthetic fixture line 2\n", encoding="utf-8"
        )

        state = SyntheticHarnessState(fixture, case, fixture_file)
        server = ThreadingHTTPServer(("127.0.0.1", 0), _make_handler(state))
        port = server.server_address[1]
        base_url = f"http://127.0.0.1:{port}"
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()

        settings_path = tmp / "settings.json"
        settings_path.write_text(
            json.dumps(
                {
                    "hooks": {
                        "PreCompact": [
                            {
                                "matcher": "manual|auto",
                                "hooks": [{"type": "http", "url": f"{base_url}/_hook/pre-compact"}],
                            }
                        ],
                        "PostCompact": [
                            {
                                "matcher": "manual|auto",
                                "hooks": [
                                    {"type": "http", "url": f"{base_url}/_hook/post-compact"}
                                ],
                            }
                        ],
                        "SessionStart": [
                            {
                                "matcher": "compact",
                                "hooks": [
                                    {"type": "http", "url": f"{base_url}/_hook/compact-finished"}
                                ],
                            }
                        ],
                    }
                }
            ),
            encoding="utf-8",
        )

        cmd = [
            claude_bin,
            "-p",
            "Read sample.txt and follow instructions.",
            "--model",
            case.model,
            "--permission-mode",
            "bypassPermissions",
            "--setting-sources",
            "user",
            "--settings",
            str(settings_path),
            "--output-format",
            "json",
            "--no-session-persistence",
        ]
        if case.effort:
            cmd.extend(["--effort", case.effort])

        env = _build_child_env(case, base_url, config_dir)
        started = time.monotonic()
        proc = RunningProcess(cmd, cwd=tmp, env=env, timeout=timeout_s)
        raw_exit_code = proc.wait(timeout=timeout_s)
        exit_code = raw_exit_code if isinstance(raw_exit_code, int) else -1
        elapsed_ms = int((time.monotonic() - started) * 1000)
        server.shutdown()
        server.server_close()

        return _summarize_case(case, fixture, state, exit_code, elapsed_ms)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def _summarize_case(
    case: SweepCase,
    fixture: TraceFixture,
    state: SyntheticHarnessState,
    exit_code: int,
    elapsed_ms: int,
) -> dict[str, JsonValue]:
    main_reqs = [r for r in state.requests if r.kind == "main"]
    compact_reqs = [r for r in state.requests if r.kind == "compact_summary"]
    side_reqs = [r for r in state.requests if r.kind == "side_call"]
    trigger_input = None
    pre_compact_msgs = None
    post_compact_msgs = None
    if compact_reqs:
        first_c_seq = compact_reqs[0].seq
        before = [r for r in main_reqs if r.seq < first_c_seq and r.returned_input_tokens > 0]
        after = [r for r in main_reqs if r.seq > first_c_seq]
        if before:
            trigger_input = before[-1].returned_input_tokens
            pre_compact_msgs = before[-1].message_count
        if after:
            post_compact_msgs = after[0].message_count
    max_tokens_seen: list[JsonValue] = [
        *sorted({r.max_tokens for r in main_reqs if r.max_tokens is not None})
    ]
    return {
        "schema": FIXTURE_SCHEMA_VERSION,
        "case": asdict(case),
        "trace_hazard": fixture.expected_hazard,
        "exit_code": exit_code,
        "elapsed_ms": elapsed_ms,
        "main_requests": len(main_reqs),
        "compact_summary_requests": len(compact_reqs),
        "side_requests": len(side_reqs),
        "pre_compact_hooks": len(state.pre_compact_events),
        "post_compact_hooks": len(state.post_compact_events),
        "compact_finished_hooks": len(state.compact_finished_events),
        "proactive_pre_compact": any(
            not e.get("reactive_after_error") for e in state.pre_compact_events
        ),
        "reactive_pre_compact": any(
            e.get("reactive_after_error") for e in state.pre_compact_events
        ),
        "triggered_after_input_tokens": trigger_input,
        "pre_compact_messages": pre_compact_msgs,
        "post_compact_messages": post_compact_msgs,
        "post_compact_turns_completed": state.post_compact_turns,
        "oracle_over_budget_attempts": sum(1 for r in main_reqs if r.oracle_over_budget),
        "message_guard_rejections": sum(1 for r in main_reqs if r.message_guard_rejected),
        "max_tokens_sent": max_tokens_seen,
        "requests": [asdict(r) for r in state.requests],
    }


def build_default_matrix(mode: str) -> list[MatrixCase]:
    """Build the paired offline sweep cases for Phase 2."""
    pr3360 = trace_3360_replay()
    if mode == "smoke":
        return [
            MatrixCase(
                SweepCase(
                    "control_legacy_1050k_unset",
                    "clud-claude-codex-astra",
                    1_050_000,
                    None,
                    None,
                    False,
                    "medium",
                    pr3360.name,
                    258_400,
                ),
                pr3360,
            ),
            MatrixCase(
                SweepCase(
                    "baseline_872k_180k",
                    "clud-claude-codex-astra",
                    872_000,
                    180_000,
                    None,
                    False,
                    "medium",
                    pr3360.name,
                    258_400,
                ),
                pr3360,
            ),
        ]

    cases: list[MatrixCase] = []
    # 1. Controls + Paired ceiling sweep at fixed 180K window (A3)
    cases.append(
        MatrixCase(
            SweepCase(
                "control_legacy_1050k_unset",
                "clud-claude-codex-astra",
                1_050_000,
                None,
                None,
                False,
                "medium",
                pr3360.name,
                258_400,
            ),
            pr3360,
        )
    )
    for ceiling in (258_400, 272_000, 475_000, 500_000, 872_000):
        cases.append(
            MatrixCase(
                SweepCase(
                    f"ceiling_{ceiling}_win_180k",
                    "clud-claude-codex-astra",
                    ceiling,
                    180_000,
                    None,
                    False,
                    "medium",
                    pr3360.name,
                    258_400,
                ),
                pr3360,
            )
        )
    # 2. Paired window sweep at fixed 872K ceiling (A3 / C1)
    for win in (None, 160_000, 180_000, 200_000, 220_000, 258_400):
        label = "unset" if win is None else str(win)
        cases.append(
            MatrixCase(
                SweepCase(
                    f"ceiling_872k_win_{label}",
                    "clud-claude-codex-astra",
                    872_000,
                    win,
                    None,
                    False,
                    "medium",
                    pr3360.name,
                    258_400,
                ),
                pr3360,
            )
        )
    # 3. Dense bracket around 180K trigger + effort variation (C1)
    dense = trace_dense_bracket(140_000, 180_000, 2_000)
    cases.append(
        MatrixCase(
            SweepCase(
                "dense_872k_180k_medium",
                "clud-claude-codex-astra",
                872_000,
                180_000,
                None,
                False,
                "medium",
                dense.name,
                258_400,
                message_guard=None,
            ),
            dense,
        )
    )
    cases.append(
        MatrixCase(
            SweepCase(
                "dense_258k_180k_medium",
                "clud-claude-codex-astra",
                258_400,
                180_000,
                None,
                False,
                "medium",
                dense.name,
                258_400,
                message_guard=None,
            ),
            dense,
        )
    )
    cases.append(
        MatrixCase(
            SweepCase(
                "dense_872k_180k_high",
                "clud-claude-codex-astra",
                872_000,
                180_000,
                None,
                False,
                "high",
                dense.name,
                258_400,
                message_guard=None,
            ),
            dense,
        )
    )
    dense_big_out = trace_dense_bracket(140_000, 180_000, 2_000, output=16_000)
    cases.append(
        MatrixCase(
            SweepCase(
                "dense_872k_180k_out16k",
                "clud-claude-codex-astra",
                872_000,
                180_000,
                None,
                False,
                "medium",
                dense_big_out.name,
                258_400,
                message_guard=None,
            ),
            dense_big_out,
        )
    )
    # 4. Cache split invariance (B1 / C1)
    totals = (130_000, 145_000, 150_000, 155_000, 160_000, 168_000)
    for ratio, tag in ((0.0, "cold0"), (0.50, "half50"), (0.95, "warm95")):
        tr = trace_cache_split_pair(totals, ratio, tag)
        cases.append(
            MatrixCase(
                SweepCase(
                    f"cache_{tag}_872k_180k",
                    "clud-claude-codex-astra",
                    872_000,
                    180_000,
                    None,
                    False,
                    "medium",
                    tr.name,
                    258_400,
                    message_guard=None,
                ),
                tr,
            )
        )
    # 5. Precedence & overrides: pct override and disabled auto-compact (A4)
    cases.append(
        MatrixCase(
            SweepCase(
                "pct_override_50_872k_180k",
                "clud-claude-codex-astra",
                872_000,
                180_000,
                50,
                False,
                "medium",
                pr3360.name,
                258_400,
            ),
            pr3360,
        )
    )
    cases.append(
        MatrixCase(
            SweepCase(
                "disable_autocompact_872k_180k",
                "clud-claude-codex-astra",
                872_000,
                180_000,
                None,
                True,
                "medium",
                pr3360.name,
                258_400,
            ),
            pr3360,
        )
    )
    # 6. Hazard traces: #3351 drops, missing/zero usage, +95K tool burst (B2 / C2)
    drops = trace_usage_drop_3351()
    cases.append(
        MatrixCase(
            SweepCase(
                "drops_3351_872k_180k",
                "clud-claude-codex-astra",
                872_000,
                180_000,
                None,
                False,
                "medium",
                drops.name,
                258_400,
                message_guard=None,
            ),
            drops,
        )
    )
    cases.append(
        MatrixCase(
            SweepCase(
                "drops_3351_872k_200k",
                "clud-claude-codex-astra",
                872_000,
                200_000,
                None,
                False,
                "medium",
                drops.name,
                258_400,
                message_guard=None,
            ),
            drops,
        )
    )
    missing = trace_missing_and_zero_usage()
    cases.append(
        MatrixCase(
            SweepCase(
                "missing_usage_872k_180k",
                "clud-claude-codex-astra",
                872_000,
                180_000,
                None,
                False,
                "medium",
                missing.name,
                258_400,
                message_guard=None,
            ),
            missing,
        )
    )
    burst = trace_tool_burst_jump()
    cases.append(
        MatrixCase(
            SweepCase(
                "burst_95k_872k_180k",
                "clud-claude-codex-astra",
                872_000,
                180_000,
                None,
                False,
                "medium",
                burst.name,
                258_400,
                message_guard=None,
            ),
            burst,
        )
    )
    return cases


def _edges(add, out):
    for window in (160000, 180000, 200000, 220000, 258400, 475000, None):
        for delta in (-1, 0, 1):
            value = (window or 872000) - 33022 + delta
            add(f"edge_{window}_{delta}", value, win=window)
    for cap in (8000, 64000):
        for delta in (-1, 0, 1):
            add(f"cap_{cap}_{delta}", 180000 - min(cap, 20000) - 13022 + delta)
            out[-1].case.output_cap = cap
    for output in (800, 10000):
        for delta in (-1, 0, 1):
            add(f"output_{output}_{delta}", 146978 - output + delta, output)
    for delta in (-1, 0, 1):
        add(f"pct_{delta}", 79978 + delta, pct=50)
        add(f"pct_unset_{delta}", 425978 + delta, pct=50, win=None)
        add(f"small_{delta}", 225378 + delta, max_ctx=258400, win=None)
        add(f"sol_{delta}", 146978 + delta, model="clud-claude-codex-sol")
    _drop_controls(add, out)


def _drop_controls(add, out):
    for missing in (True, False):
        add(
            f"burst_missing_{missing}",
            140000,
            extra_samples=tuple(
                UsageSample(v, 0, 800, omit_usage=missing and v == 165000)
                for v in (140000, 165000, 260000)
            ),
        )
        out[-1].case.true_inputs = (140000, 165000, 260000)
    for prior, low in ((108512, 13483), (167425, 10653)):
        for reset in (False, True):
            values = (prior, low, low + 95000)
            add(
                f"reset_{prior}_{reset}",
                prior,
                win=None,
                extra_samples=tuple(UsageSample(v, 0, 0) for v in values),
            )
            out[-1].case.true_inputs = values if reset else (prior, prior + 1000, prior + 96000)


def build_bracket_matrix() -> list[MatrixCase]:
    """Exact +/-1 boundary bracket and B1/C1/A4 usage-accounting probes."""
    out: list[MatrixCase] = []

    def add(
        cid: str,
        total: int,
        output: int = 0,
        *,
        max_ctx: int | None = 872_000,
        win: int | None = 180_000,
        pct: int | None = None,
        model: str = "clud-claude-codex-astra",
        usage_on_start: bool = False,
        omit_usage: bool = False,
        zero_usage: bool = False,
        cache_creation: int = 0,
        cached_ratio: float = 0.85,
        extra_samples: tuple[UsageSample, ...] | None = None,
    ) -> None:
        cached = int(total * cached_ratio)
        samples = extra_samples or (
            UsageSample(
                input_tokens=total,
                cached_tokens=cached,
                output_tokens=output,
                usage_on_start=usage_on_start,
                omit_usage=omit_usage,
                zero_usage=zero_usage,
                cache_creation_tokens=cache_creation,
            ),
            UsageSample(input_tokens=total, cached_tokens=cached, output_tokens=output),
        )
        tr = TraceFixture(cid, cid, samples, "c1_bracket")
        case = SweepCase(
            cid, model, max_ctx, win, pct, False, "medium", cid, 258_400, message_guard=None
        )
        out.append(MatrixCase(case, tr))

    _edges(add, out)
    # 1. Exact +/-1 around 147,000 for win=180,000 (input + output sum)
    for name, total, output in (
        ("w180k_146999_o0", 146_999, 0),
        ("w180k_147000_o0", 147_000, 0),
        ("w180k_146999_o1", 146_999, 1),
        ("w180k_146200_o799", 146_200, 799),
        ("w180k_146200_o800", 146_200, 800),
        ("w180k_137000_o9999", 137_000, 9_999),
        ("w180k_137000_o10000", 137_000, 10_000),
    ):
        add(name, total, output)

    # 2. Other windows: verify reserve = 33,000 (20K output + 13K compact buffer)
    for win in (160_000, 200_000, 220_000, 258_400):
        for delta in (-1, 0):
            t = win - 33_000 + delta
            add(f"w{win}_t{t}_o0", t, 0, win=win)

    # 3. Ceiling-only (win=None) at 258,400 and 872,000
    for ceiling in (258_400, 872_000):
        for delta in (-1, 0):
            t = ceiling - 33_000 + delta
            add(f"ceil{ceiling}_unset_t{t}_o0", t, 0, max_ctx=ceiling, win=None)

    # 4. Sol model invariance & cache_creation_input_tokens inclusion
    add("sol_w180k_147000_o0", 147_000, 0, model="clud-claude-codex-sol")
    add("cache_creation_146999", 130_000, 0, cache_creation=16_999)
    add("cache_creation_147000", 130_000, 0, cache_creation=17_000)

    # 5. B1: message_start usage vs omitted delta vs zero usage
    add("start_only_160k_delta_omitted", 160_000, 0, usage_on_start=True, omit_usage=True)
    add("start_and_delta_160k", 160_000, 0, usage_on_start=True, omit_usage=False)
    add(
        "zero_and_omitted_after_140k",
        140_000,
        0,
        extra_samples=(
            UsageSample(140_000, 119_000, 0),
            UsageSample(0, 0, 0, zero_usage=True),
            UsageSample(0, 0, 0, omit_usage=True),
        ),
    )

    # 6. PCT override scaling on 872K/180K
    for val in (79_999, 80_000, 89_999, 90_000):
        add(f"pct50_872k_180k_t{val}", val, 0, pct=50)
    return out


def main() -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--mode", choices=("smoke", "full", "bracket"), default="smoke")
    parser.add_argument("--claude", default=shutil.which("claude") or "claude")
    parser.add_argument("--output", type=Path, default=None)
    args = parser.parse_args()

    matrix = build_bracket_matrix() if args.mode == "bracket" else build_default_matrix(args.mode)
    results = []
    for entry in matrix:
        case, fixture = entry.case, entry.fixture
        res = run_case(args.claude, case, fixture)
        results.append(res)
        hooks = (
            f"({res['pre_compact_hooks']},{res['post_compact_hooks']},"
            f"{res['compact_finished_hooks']})"
        )
        msgs = f"{res['pre_compact_messages']}->{res['post_compact_messages']}"
        print(
            f"{case.case_id}: exit={res['exit_code']} main={res['main_requests']} "
            f"compact={res['compact_summary_requests']} hooks={hooks} "
            f"trigger={res['triggered_after_input_tokens']} msgs={msgs} "
            f"guard_rej={res['message_guard_rejections']} "
            f"oracle_over={res['oracle_over_budget_attempts']}"
        )

    payload = {
        "schema": FIXTURE_SCHEMA_VERSION,
        "mode": args.mode,
        "results": results,
    }
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
