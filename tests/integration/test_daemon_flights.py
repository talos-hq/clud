"""The flights CLI reads the running daemon's authenticated diagnostics."""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

import pytest

from tests import process
from tests.integration._daemon_helpers import managed_env


@pytest.mark.integration
def test_daemon_flights_prints_the_authenticated_snapshot(
    clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
) -> None:
    flights = [
        {
            "key": "test-key",
            "endpoint": "/repos/o/r/actions/runs/123/attempts/1/jobs?per_page=30&page=2",
            "age_ms": 725,
            "stage": {"kind": "fetch_upstream", "process": "wait"},
            "joiners": 3,
        }
    ]

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            if (
                self.path != "/debug/flights"
                or self.headers.get("Authorization") != "Bearer fixture-capability"
            ):
                self.send_error(403)
                return
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps(flights).encode())

    with HTTPServer(("127.0.0.1", 0), Handler) as server:
        server.timeout = 10
        discovery = tmp_path / "daemon.json"
        discovery.write_text(
            json.dumps(
                {
                    "pid": 1,
                    "port": 0,
                    "dashboard_port": server.server_port,
                    "api_token": "fixture-capability",
                }
            ),
            encoding="utf-8",
        )
        request = threading.Thread(target=server.handle_request)
        request.start()
        try:
            result = process.run(
                [str(clud_binary), "daemon", "flights"],
                env=managed_env(mock_env, tmp_path),
                capture_output=True,
                text=True,
                timeout=10,
            )
        finally:
            discovery.unlink()
            request.join()
    assert result.returncode == 0, result.stderr
    assert json.loads(result.stdout) == flights
