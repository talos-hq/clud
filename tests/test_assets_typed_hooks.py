"""Parsing edges of the bundled hook tools `hooks/telemetry.py` and `uv_run_hook_guard.py`."""

from __future__ import annotations

import importlib.util
import json
import sys
from pathlib import Path

import pytest

HOOKS = Path(__file__).resolve().parents[1] / "crates/clud-bin/assets/tools/hooks"


def _load(name: str):
    spec = importlib.util.spec_from_file_location(f"clud_test_hook_{name}", HOOKS / f"{name}.py")
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


telemetry = _load("telemetry")
guard = _load("uv_run_hook_guard")


@pytest.mark.parametrize(
    ("payload", "cmd"),
    [
        ({"tool_name": "Bash", "tool_input": {"command": "ls"}}, "Bash: ls"),
        ({"tool_name": "Edit", "tool_input": {"file_path": "/a"}}, "Edit: /a"),
        ({"tool_name": "Grep", "tool_input": {"pattern": "x"}}, "Grep: x"),
        ({"tool_name": "Read", "tool_input": {}}, "Read: "),
        ({"tool_name": "Other", "tool_input": {"b": "é"}}, 'Other: {"b": "é"}'),
        ({"tool_name": "Other", "tool_input": "text"}, "Other: {}"),
        ({}, "?: {}"),
    ],
)
def test_telemetry_summarizes_the_call(payload, cmd) -> None:
    assert telemetry.parse_payload(json.dumps(payload)) == telemetry.HookPayload(cmd, None)


def test_telemetry_caps_unknown_tool_input_and_ignores_non_objects() -> None:
    raw = json.dumps({"tool_name": "Other", "tool_input": {"b": "x" * 500}, "cwd": "/w"})
    parsed = telemetry.parse_payload(raw)
    assert len(parsed.cmd) == telemetry.CMD_MAX_LEN
    assert parsed.cmd.endswith("...")
    assert parsed.cwd == "/w"
    assert telemetry.parse_payload("[1]") is None


@pytest.mark.parametrize("stdin", ["", "not json", "[1]", '{"tool_name": "Bash"}'])
def test_telemetry_never_fails_the_tool_call(monkeypatch, stdin) -> None:
    def refuse(*_args, **_kwargs):
        raise OSError("dead daemon")

    monkeypatch.setenv("CLUD_DAEMON_HTTP_SERVER", "http://127.0.0.1:9")
    monkeypatch.setattr(telemetry, "_read_stdin_bounded", lambda: stdin)
    monkeypatch.setattr(telemetry.urllib.request, "urlopen", refuse)
    assert telemetry.main() == 0


def test_hook_config_keeps_scanned_commands_and_skips_malformed_entries() -> None:
    config = {
        "hooks": {
            "PreToolUse": [
                {"matcher": "Bash", "hooks": [{"command": "uv run a"}, {"command": " "}, 3]},
                "junk",
            ],
            "Stop": [{"hooks": [{"command": "uv run b"}, {"command": 1}]}],
            "SessionStart": [{"hooks": [{"command": "uv run c"}]}],
        }
    }
    assert guard.parse_hook_config(json.dumps(config)) == [
        guard.HookEntry(guard.HookEvent.PRE_TOOL_USE, "Bash", "uv run a"),
        guard.HookEntry(guard.HookEvent.STOP, "", "uv run b"),
    ]
    assert guard.parse_hook_config("[]") == []
    assert guard.parse_hook_config('{"hooks": []}') == []
