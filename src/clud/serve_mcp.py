# pyright: strict
"""MCP-owned lifecycle for one local, authenticated model gateway."""

from __future__ import annotations

import asyncio
import os
import secrets
import signal
from dataclasses import dataclass, field
from urllib.parse import urlsplit

import anyio

from clud._mcp_wire import (
    ErrorWire,
    GatewayConnectionWire,
    GatewayFailureWire,
    GatewayIdleWire,
    GatewayWire,
)
from clud.backend_protocol import Backend

_STARTUP_TIMEOUT = 30
_STOP_TIMEOUT = 10
_STDERR_TAIL_LIMIT = 4096


@dataclass(frozen=True)
class GatewaySelection:
    backend: Backend
    openrouter: bool
    port: int


@dataclass(frozen=True)
class GatewayConnection:
    selection: GatewaySelection
    base_url: str
    token: str = field(repr=False)

    def to_wire(self) -> GatewayConnectionWire:
        return {
            "running": True,
            "base_url": self.base_url,
            "protocol": "anthropic_messages",
            "models_url": f"{self.base_url}/v1/models",
            "messages_url": f"{self.base_url}/v1/messages",
            "auth_header": "x-api-key",
            "client_token": self.token,
            "backend": self.selection.backend.to_wire(),
            "openrouter": self.selection.openrouter,
            "lifetime": "MCP server connection; stopped on disconnect",
        }


# stringly: edge
def _parse_gateway_url(banner: str) -> str:
    prefix = "clud serve listening at "
    if not banner.startswith(prefix):
        raise ValueError("missing startup banner")
    url = banner.removeprefix(prefix)
    address = urlsplit(url)
    if (
        address.scheme != "http"
        or address.hostname != "127.0.0.1"
        or address.username is not None
        or address.password is not None
        or not address.port
        or address.path not in ("", "/")
        or address.query
        or address.fragment
    ):
        raise ValueError("invalid gateway endpoint")
    return url


def parse_gateway_backend(text: str) -> Backend:
    try:
        backend = Backend.from_wire(text)
    except ValueError:
        backend = None
    if backend not in (Backend.CLAUDE, Backend.CODEX):
        raise ValueError("backend must be claude or codex")
    return backend


class GatewayManager:
    """Keep a gateway reachable by handle and reap it on MCP shutdown."""

    def __init__(self) -> None:
        self._lock = asyncio.Lock()
        self._process: asyncio.subprocess.Process | None = None
        self._connection: GatewayConnection | None = None
        self._drains: list[asyncio.Task[None]] = []
        self._stderr_tail: bytearray = bytearray()

    def _running(self) -> bool:
        return self._process is not None and self._process.returncode is None

    def status(self) -> GatewayIdleWire | GatewayConnectionWire:
        if not self._running():
            return {"running": False}
        if self._connection is None:
            return {"running": False, "starting": True}
        return self._connection.to_wire()

    async def start(
        self, binary: str, backend: Backend, openrouter: bool, port: int
    ) -> GatewayWire:
        if not 0 <= port <= 65535:
            return ErrorWire(error="port must be between 0 and 65535")
        async with self._lock:
            selection = GatewaySelection(backend, openrouter, port)
            if self._running() and self._connection is not None:
                if selection != self._connection.selection:
                    return ErrorWire(
                        error="stop the existing gateway before changing its configuration"
                    )
                return self.status()
            await self._stop()
            token = secrets.token_urlsafe(32)
            env = {**os.environ, "CLUD_SERVE_CLIENT_TOKEN": token}
            argv = [binary, "serve", f"--{selection.backend.to_wire()}", "--port", str(port)]
            if openrouter:
                argv.append("--openrouter")
            try:
                self._process = await asyncio.create_subprocess_exec(
                    *argv,
                    env=env,
                    stdin=asyncio.subprocess.DEVNULL,
                    stdout=asyncio.subprocess.PIPE,
                    stderr=asyncio.subprocess.PIPE,
                )
                stdout = self._process.stdout
                stderr = self._process.stderr
                if stdout is None or stderr is None:
                    raise ValueError("gateway subprocess missing stdout/stderr pipes")
                self._stderr_tail = bytearray()
                self._drains = [
                    asyncio.create_task(self._capture_stderr_tail(stderr, self._stderr_tail))
                ]
                line = await asyncio.wait_for(stdout.readline(), timeout=_STARTUP_TIMEOUT)
                url = _parse_gateway_url(line.decode("utf-8", "replace").strip())
                self._connection = GatewayConnection(selection, url, token)
                self._drains.append(asyncio.create_task(self._discard(stdout)))
                return self.status()
            except asyncio.CancelledError:
                with anyio.CancelScope(shield=True):
                    await self._stop()
                raise
            except (OSError, ValueError, asyncio.TimeoutError):
                await self._stop()
                return self._startup_failure_payload(token)

    def _startup_failure_payload(self, token: str) -> GatewayFailureWire:
        stderr_excerpt = self._format_stderr_tail(token)
        payload: GatewayFailureWire = {
            "error": "gateway startup failed or timed out",
            "remedy": (
                "Check the port and upstream credentials: clud auth login codex "
                "--acknowledge-experimental or OPENAI_API_KEY for Codex; "
                "ANTHROPIC_API_KEY for Claude; "
                "clud auth login openrouter for OpenRouter"
            ),
        }
        if stderr_excerpt:
            payload["stderr_tail"] = stderr_excerpt
        return payload

    @staticmethod
    async def _capture_stderr_tail(stream: asyncio.StreamReader, tail: bytearray) -> None:
        """Drain stderr continuously while retaining a bounded tail for startup diagnostics."""
        while chunk := await stream.read(4096):
            tail.extend(chunk)
            overflow = len(tail) - _STDERR_TAIL_LIMIT
            if overflow > 0:
                del tail[:overflow]

    def _format_stderr_tail(self, token: str) -> str:
        raw = bytes(self._stderr_tail).decode("utf-8", "replace").strip()
        if not raw:
            return ""
        if token:
            raw = raw.replace(token, "[redacted]")
        return raw

    @staticmethod
    async def _discard(stream: asyncio.StreamReader) -> None:
        # Drain stdout after reading the startup banner so the child never blocks on a full pipe.
        while await stream.read(8192):
            pass

    async def stop(self) -> GatewayIdleWire:
        async with self._lock:
            with anyio.CancelScope(shield=True):
                await self._stop()
            return {"running": False}

    async def _stop(self) -> None:
        process = self._process
        try:
            if process is not None and process.returncode is None:
                from clud.platforms import IS_WINDOWS

                try:
                    if IS_WINDOWS:
                        process.terminate()
                    else:
                        process.send_signal(signal.SIGINT)
                except ProcessLookupError:
                    pass
                try:
                    await asyncio.wait_for(process.wait(), timeout=_STOP_TIMEOUT)
                except asyncio.TimeoutError:
                    try:
                        process.kill()
                    except ProcessLookupError:
                        pass
                    await asyncio.wait_for(process.wait(), timeout=5)
        finally:
            for task in self._drains:
                task.cancel()
            await asyncio.gather(*self._drains, return_exceptions=True)
            self._drains = []
            self._process = None
            self._connection = None
