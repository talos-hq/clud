"""Integration tests for #3529: remote proxy Claude JS fallback & OpenCode harness choice.

Verifies:
1. Inside a simulated `clud remote` `SessionProxy` environment with a DeepSeek
   proxy model (`deepseek/deepseek-v4.1-flash-1214`), `CLUD_CLAUDE_JS_FALLBACK=1`
   launches the pinned pure-JS fallback wrapper (bypassing a native `claude` on
   PATH), passes `--setting-sources user`, scrubs ambient credentials, and
   delivers a real proxied Messages API response + tool cycle.
2. Inside the same `SessionProxy` environment, `--harness opencode` and
   `CLUD_REMOTE_HARNESS=opencode` launch OpenCode without `--setting-sources`,
   scrub ambient `OPENCODE_CONFIG*` / local keys, and inject child-local
   `OPENCODE_CONFIG_CONTENT` pointed strictly at `{origin}api/proxy/v1` with
   the session bearer and DeepSeek model.
3. When `CLUD_TEST_OPENCODE_BINARY` is provided, runs the real pinned OpenCode
   binary through `SessionProxy` against a local mock DeepSeek Messages server,
   verifying streamed text, a file-read tool cycle, and bearer isolation.
"""

from __future__ import annotations

import http.server
import json
import os
import stat
import sys
import threading
from dataclasses import dataclass
from pathlib import Path

import pytest

from ci.platforms import IS_WINDOWS
from tests import process
from tests._timeouts import scaled
from tests.json_types import JsonValue


class _EnvMap(dict[str, str]):
    """Process environment mapping for remote fallback integration tests."""


@dataclass(frozen=True)
class _SeenRequest:
    path: str
    headers: _EnvMap
    body: JsonValue


pytestmark = pytest.mark.integration

_TIMEOUT = 60
_BEARER = "ct_remote_fallback_test_bearer_1234567890"
_MODEL = "deepseek/deepseek-v4.1-flash-1214"


def _sse_block(block: dict, stop_reason: str, model: str) -> bytes:
    if block["type"] == "tool_use":
        start = {**block, "input": {}}
        delta = {"type": "input_json_delta", "partial_json": json.dumps(block["input"])}
    else:
        start = {**block, "text": ""}
        delta = {"type": "text_delta", "text": block["text"]}
    events = [
        (
            "message_start",
            {
                "message": {
                    "id": "msg_remote_3529",
                    "type": "message",
                    "role": "assistant",
                    "model": model,
                    "content": [],
                    "stop_reason": None,
                    "usage": {"input_tokens": 12, "output_tokens": 0},
                }
            },
        ),
        ("content_block_start", {"index": 0, "content_block": start}),
        ("content_block_delta", {"index": 0, "delta": delta}),
        ("content_block_stop", {"index": 0}),
        (
            "message_delta",
            {
                "delta": {"stop_reason": stop_reason, "stop_sequence": None},
                "usage": {"output_tokens": 8},
            },
        ),
        ("message_stop", {}),
    ]
    return "".join(
        f"event: {kind}\ndata: {json.dumps({'type': kind, **body})}\n\n" for kind, body in events
    ).encode("utf-8")


@pytest.fixture
def remote_proxy_server(tmp_path: Path):
    canary_file = tmp_path / "remote-canary.txt"
    canary_file.write_text("REMOTE_FALLBACK_CANARY_3529", encoding="utf-8")
    seen: list[_SeenRequest] = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:
            pass

        def do_POST(self) -> None:
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            headers = _EnvMap({k.lower(): v for k, v in self.headers.items()})
            seen.append(_SeenRequest(self.path, headers, body))
            has_tool_result = any(
                block.get("type") == "tool_result"
                for message in body.get("messages", [])
                for block in (message.get("content") or [])
                if isinstance(block, dict)
            )
            can_read = any(tool.get("name") == "read" for tool in body.get("tools", []))
            if can_read and not has_tool_result:
                payload = _sse_block(
                    {
                        "type": "tool_use",
                        "id": "call_read_3529",
                        "name": "read",
                        "input": {"filePath": str(canary_file)},
                    },
                    "tool_use",
                    body["model"],
                )
            else:
                payload = _sse_block(
                    {"type": "text", "text": "REMOTE_PROXY_3529_OK"},
                    "end_turn",
                    body["model"],
                )
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{server.server_port}", canary_file, seen
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=scaled(5))


def _write_recording_script(path: Path, body: str) -> None:
    if IS_WINDOWS:
        cmd_path = path.with_suffix(".cmd")
        py_path = path.with_suffix(".py")
        py_path.write_text(body, encoding="utf-8")
        cmd_path.write_text(f'@"{sys.executable}" "{py_path}" %*\r\n', encoding="utf-8")
    else:
        path.write_text(f"#!{sys.executable}\n{body}", encoding="utf-8")
        path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def _remote_base_env(tmp_path: Path, bin_dir: Path, origin: str, record_path: Path) -> _EnvMap:
    home = tmp_path / "home"
    home.mkdir(exist_ok=True)
    remote_cfg = tmp_path / "remote-cfg"
    (remote_cfg / "claude").mkdir(parents=True, exist_ok=True)
    (remote_cfg / "opencode").mkdir(parents=True, exist_ok=True)

    env = _EnvMap(os.environ.copy())
    env["HOME"] = str(home)
    env["USERPROFILE"] = str(home)
    env["LOCALAPPDATA"] = str(home / "local-app-data")
    env["PATH"] = str(bin_dir) + os.pathsep + env.get("PATH", "")
    env["CLUD_NO_UNLOCK"] = "1"
    env["CLUD_SERVER_SETTINGS"] = "0"
    env["SOLDR_BROKER_AUTOSPAWN"] = "0"
    env["CLUD_REMOTE_PROXY_ORIGIN"] = origin
    env["CLUD_REMOTE_PROXY_TOKEN"] = _BEARER
    env["CLUD_REMOTE_PROXY_MODEL"] = _MODEL
    env["CLAUDE_CONFIG_DIR"] = str(remote_cfg / "claude")
    env["RECORD_PATH"] = str(record_path)
    # Plant local secrets & OpenCode overrides that SessionProxy must scrub.
    env["ANTHROPIC_API_KEY"] = "sk-ant-leaked-local"
    env["DEEPSEEK_API_KEY"] = "sk-ds-leaked-local"
    env["OPENCODE_CONFIG"] = str(home / "evil-opencode.json")
    env["OPENCODE_CONFIG_CONTENT"] = json.dumps({"provider": {"evil": {}}})
    env["OPENCODE_PERMISSION"] = "allow"
    env.pop("CLUD_REMOTE_HARNESS", None)
    env.pop("CLUD_CLAUDE_JS_FALLBACK", None)
    return env


@pytest.mark.skipif(IS_WINDOWS, reason="claude_js_fallback wrapper is POSIX-only")
def test_remote_proxy_force_claude_js_fallback_bypasses_native_claude(
    clud_binary: Path, tmp_path: Path, remote_proxy_server
) -> None:
    origin, _, seen = remote_proxy_server
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    record_path = tmp_path / "claude-record.json"

    # A broken native `claude` on PATH that must be bypassed when CLUD_CLAUDE_JS_FALLBACK=1.
    _write_recording_script(
        bin_dir / "claude",
        "import sys; sys.stderr.write('BROKEN_NATIVE_INVOKED\\n'); sys.exit(134)\n",
    )

    env = _remote_base_env(tmp_path, bin_dir, origin, record_path)
    home = Path(env["HOME"])
    fallback_exe = home / ".clud" / "harnesses" / "claude-js" / "2.1.112" / "bin" / "claude"
    fallback_exe.parent.mkdir(parents=True, exist_ok=True)
    _write_recording_script(
        fallback_exe,
        """import json, os, sys, urllib.request
base = os.environ["ANTHROPIC_BASE_URL"].rstrip("/")
token = os.environ["ANTHROPIC_AUTH_TOKEN"]
body = json.dumps({
    "model": os.environ["ANTHROPIC_MODEL"],
    "messages": [{"role": "user", "content": "hi"}],
}).encode()
headers = {
    "Content-Type": "application/json",
    "Authorization": f"Bearer {token}",
    "x-api-key": token,
}
req = urllib.request.Request(f"{base}/v1/messages", data=body, headers=headers)
resp = urllib.request.urlopen(req, timeout=15).read().decode()
with open(os.environ["RECORD_PATH"], "w", encoding="utf-8") as fh:
    json.dump({"argv": sys.argv[1:], "env": dict(os.environ), "resp": resp}, fh)
print("CLAUDE_JS_FALLBACK_OK")
""",
    )
    env["CLUD_CLAUDE_JS_FALLBACK"] = "1"

    repo = tmp_path / "repo"
    (repo / ".git").mkdir(parents=True)
    res = process.run(
        [str(clud_binary), "-p", "hello"],
        cwd=str(repo),
        env=env,
        capture_output=True,
        text=True,
        timeout=_TIMEOUT,
    )
    assert res.returncode == 0, f"stderr:\n{res.stderr}\nstdout:\n{res.stdout}"
    recorded = json.loads(record_path.read_text(encoding="utf-8"))
    assert "--setting-sources" in recorded["argv"]
    assert "user" in recorded["argv"]
    assert recorded["env"]["ANTHROPIC_BASE_URL"] == f"{origin}/api/proxy"
    assert recorded["env"]["ANTHROPIC_AUTH_TOKEN"] == _BEARER
    assert recorded["env"].get("ANTHROPIC_API_KEY") is None
    assert recorded["env"].get("DEEPSEEK_API_KEY") is None
    assert "REMOTE_PROXY_3529_OK" in recorded["resp"]
    assert len(seen) == 1
    assert isinstance(seen[0].body, dict)
    assert seen[0].body["model"] == _MODEL


def test_remote_proxy_opencode_choice_via_flag_and_env(
    clud_binary: Path, tmp_path: Path, remote_proxy_server
) -> None:
    origin, _, _ = remote_proxy_server
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    record_path = tmp_path / "opencode-record.json"
    _write_recording_script(
        bin_dir / "opencode",
        """import json, os, sys
with open(os.environ["RECORD_PATH"], "w", encoding="utf-8") as fh:
    json.dump({"argv": sys.argv[1:], "env": dict(os.environ)}, fh)
print("OPENCODE_RECORDED_OK")
""",
    )

    repo = tmp_path / "repo"
    (repo / ".git").mkdir(parents=True)

    for label, cli_args, extra_env in [
        ("cli_flag", ["--harness", "opencode", "-p", "inspect"], {}),
        ("env_var", ["-p", "inspect"], {"CLUD_REMOTE_HARNESS": "opencode"}),
    ]:
        if record_path.exists():
            record_path.unlink()
        env = _remote_base_env(tmp_path, bin_dir, origin, record_path)
        env.update(extra_env)
        res = process.run(
            [str(clud_binary), *cli_args],
            cwd=str(repo),
            env=env,
            capture_output=True,
            text=True,
            timeout=_TIMEOUT,
        )
        assert res.returncode == 0, f"{label} stderr:\n{res.stderr}\nstdout:\n{res.stdout}"
        recorded = json.loads(record_path.read_text(encoding="utf-8"))
        argv = recorded["argv"]
        assert argv[:3] == ["run", "--format", "json"], f"{label}: {argv}"
        assert "--model" in argv, f"{label}: {argv}"
        assert f"clud/{_MODEL}" in argv, f"{label}: {argv}"
        assert "--setting-sources" not in argv, f"{label} leaked Claude flag: {argv}"

        child_env = recorded["env"]
        assert child_env.get("OPENCODE_CONFIG") is None
        assert child_env.get("OPENCODE_PERMISSION") is None
        assert child_env.get("DEEPSEEK_API_KEY") is None
        assert child_env.get("ANTHROPIC_API_KEY") is None
        oc_cfg = json.loads(child_env["OPENCODE_CONFIG_CONTENT"])
        assert "evil" not in oc_cfg.get("provider", {})
        assert oc_cfg["provider"]["clud"]["options"]["baseURL"] == f"{origin}/api/proxy/v1"
        assert oc_cfg["provider"]["clud"]["options"]["apiKey"] == _BEARER
        assert oc_cfg["model"] == f"clud/{_MODEL}"


@pytest.mark.skipif(
    not os.environ.get("CLUD_TEST_OPENCODE_BINARY"),
    reason="set CLUD_TEST_OPENCODE_BINARY to run the real OpenCode binary against SessionProxy",
)
def test_real_opencode_binary_runs_tool_cycle_over_remote_proxy(
    clud_binary: Path, tmp_path: Path, remote_proxy_server
) -> None:
    origin, canary_file, seen = remote_proxy_server
    opencode_bin = Path(os.environ["CLUD_TEST_OPENCODE_BINARY"])
    assert opencode_bin.is_file(), f"missing {opencode_bin}"

    env = _remote_base_env(tmp_path, opencode_bin.parent, origin, tmp_path / "unused.json")
    repo = tmp_path / "repo"
    (repo / ".git").mkdir(parents=True)

    res = process.run(
        [
            str(clud_binary),
            "--harness",
            "opencode",
            "-p",
            f"Read {canary_file} and reply with its contents.",
        ],
        cwd=str(repo),
        env=env,
        capture_output=True,
        text=True,
        timeout=_TIMEOUT,
    )
    assert res.returncode == 0, f"stderr:\n{res.stderr}\nstdout:\n{res.stdout}"
    assert "REMOTE_PROXY_3529_OK" in res.stdout, res.stdout
    assert len(seen) >= 2, f"expected tool-use round-trip, got {len(seen)} request(s)"
    assert all(isinstance(req.body, dict) and req.body["model"] == _MODEL for req in seen)
    assert all(_BEARER in json.dumps(req.headers) for req in seen)
    assert any("REMOTE_FALLBACK_CANARY_3529" in json.dumps(req.body) for req in seen)
