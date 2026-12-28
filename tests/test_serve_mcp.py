"""Unit tests for GatewayManager stderr tail capture and MCP CLI timeout bounds (#3554)."""

from __future__ import annotations

import asyncio
import json
import sys
from pathlib import Path
from typing import Any

import pytest

pytest.importorskip("mcp")
pytest.importorskip("anyio")

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT / "src") not in sys.path:
    sys.path.insert(0, str(ROOT / "src"))

from clud import mcp_server  # noqa: E402
from clud.backend_protocol import WirePayload  # noqa: E402
from clud.serve_mcp import _STDERR_TAIL_LIMIT, GatewayManager  # noqa: E402


class _FakeCtx:
    async def info(self, message: str) -> None:
        del message


def test_gateway_startup_failure_surfaces_bounded_redacted_stderr(tmp_path: Path) -> None:
    script = tmp_path / "fake_clud.py"
    script.write_text(
        "import os, sys\n"
        "tok = os.environ.get('CLUD_SERVE_CLIENT_TOKEN', '')\n"
        "sys.stderr.write('x' * 5000 + f'\\nfatal: bad token={tok}\\n')\n"
        "sys.stderr.flush()\n"
        "sys.exit(1)\n",
        encoding="utf-8",
    )

    async def _run() -> WirePayload:
        mgr = GatewayManager()
        # Invoke sys.executable directly with a tiny fake wrapper script via monkeypatch.
        real_exec = asyncio.create_subprocess_exec

        async def _redirect(_binary: str, *args: str, **kwargs: Any):
            return await real_exec(sys.executable, str(script), *args, **kwargs)

        orig = asyncio.create_subprocess_exec
        asyncio.create_subprocess_exec = _redirect  # type: ignore[assignment]
        try:
            return await mgr.start("fake-clud", "claude", False, 0)
        finally:
            asyncio.create_subprocess_exec = orig  # type: ignore[assignment]

    result = asyncio.run(_run())
    assert "error" in result
    tail = result.get("stderr_tail")
    assert isinstance(tail, str)
    assert "fatal: bad token=[redacted]" in tail
    assert len(tail.encode("utf-8")) <= _STDERR_TAIL_LIMIT


def test_mcp_communicate_bounded_kills_and_reaps_on_timeout(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    async def _run() -> mcp_server._ApiDiscoveryResult:
        monkeypatch.setattr(mcp_server, "_CLI_API_INFO_TIMEOUT", 0.2)
        real_exec = asyncio.create_subprocess_exec

        async def _slow_exec(_binary: str, *args: str, **kwargs: Any):
            return await real_exec(
                sys.executable,
                "-c",
                "import time; time.sleep(30)",
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE,
            )

        monkeypatch.setattr(asyncio, "create_subprocess_exec", _slow_exec)
        return await mcp_server._run_api_info_cli("clud")

    found = asyncio.run(_run())
    assert found.endpoint is None
    assert "timed out" in found.error


def test_mcp_dry_run_returns_error_json_on_timeout(monkeypatch: pytest.MonkeyPatch) -> None:
    async def _run() -> str:
        monkeypatch.setattr(mcp_server, "_CLI_DRY_RUN_TIMEOUT", 0.2)
        monkeypatch.setattr(mcp_server, "_clud_bin", lambda: sys.executable)
        real_exec = asyncio.create_subprocess_exec

        async def _slow_exec(*_args: object, **_kwargs: object):
            return await real_exec(
                sys.executable,
                "-c",
                "import time; time.sleep(30)",
                stdin=asyncio.subprocess.DEVNULL,
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE,
            )

        monkeypatch.setattr(asyncio, "create_subprocess_exec", _slow_exec)
        return await mcp_server.dry_run(prompt="hello", ctx=_FakeCtx())  # type: ignore[arg-type]

    payload = json.loads(asyncio.run(_run()))
    assert "timed out" in payload["error"]
