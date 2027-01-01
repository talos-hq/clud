"""Direct-R2 multipart, retry, redaction, and range-resume transfer tests."""

from __future__ import annotations

import argparse
import hashlib
import http.server
import io
import json
import re
import sys
import tarfile
import threading
import time
import urllib.error
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import pytest

from tests.json_types import JsonValue
from tests.test_forge_artifact_transfer import MOD


@dataclass(frozen=True)
class _DirectR2JsonRequest:
    key: str
    authorization: str | None
    payload: dict[str, JsonValue]


@dataclass(frozen=True)
class _DirectR2PartPut:
    part_num: int
    authorization: str | None
    body: bytes


@dataclass(frozen=True)
class _DirectR2RelayUpload:
    key: str
    authorization: str | None
    body: bytes


@dataclass(frozen=True)
class _DirectR2ServerHandle:
    server: _DirectR2MockServer
    state: _DirectR2MockState


@dataclass
class _DirectR2MockState:
    lock: threading.Lock
    base_url: str
    init_mode: str  # "direct_r2", "relay_chunked", or HTTP status string like "404"/"501"
    part_size: int
    init_requests: list[_DirectR2JsonRequest]
    part_puts: list[_DirectR2PartPut]
    complete_requests: list[_DirectR2JsonRequest]
    relay_uploads: list[_DirectR2RelayUpload]
    fail_part_once: set[int]


class _DirectR2MockServer(http.server.ThreadingHTTPServer):
    state: _DirectR2MockState


class _DirectR2MockHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format: str, *args: object) -> None:
        return

    def _state(self) -> _DirectR2MockState:
        assert isinstance(self.server, _DirectR2MockServer)
        return self.server.state

    def _send_json(self, status: int, body: dict[str, JsonValue]) -> None:
        raw = json.dumps(body).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def _handle_init(self, st: _DirectR2MockState, payload: dict[str, JsonValue]) -> None:
        key = self.path.removeprefix("/v1/direct-r2/init/")
        with st.lock:
            st.init_requests.append(
                _DirectR2JsonRequest(
                    key=key, authorization=self.headers.get("Authorization"), payload=payload
                )
            )
            mode = st.init_mode
        if mode.isdigit():
            self._send_json(int(mode), {"error": f"status {mode}"})
            return
        if mode == "relay_chunked":
            self._send_json(
                200,
                {"mode": "relay_chunked", "key": key, "reason": "waiter_attached"},
            )
            return
        size_bytes = int(str(payload["size_bytes"]))
        parts: list[JsonValue] = []
        offset = 0
        part_num = 1
        while offset < size_bytes:
            chunk_len = min(st.part_size, size_bytes - offset)
            parts.append(
                {
                    "part_number": part_num,
                    "offset": offset,
                    "size": chunk_len,
                    "url": f"{st.base_url}/r2-part/{part_num}?X-Amz-Signature=mock",
                }
            )
            offset += chunk_len
            part_num += 1
        self._send_json(
            200,
            {
                "mode": "direct_r2",
                "key": key,
                "upload_id": "up-direct-1",
                "r2_upload_id": "r2-mp-1",
                "part_size": st.part_size,
                "parts": parts,
                "expires_at": "2099-01-01T00:00:00Z",
            },
        )

    def _handle_complete(self, st: _DirectR2MockState, payload: dict[str, JsonValue]) -> None:
        key = self.path.removeprefix("/v1/direct-r2/complete/")
        with st.lock:
            st.complete_requests.append(
                _DirectR2JsonRequest(
                    key=key, authorization=self.headers.get("Authorization"), payload=payload
                )
            )
        self._send_json(
            200,
            {
                "key": key,
                "upload_id": payload["upload_id"],
                "state": "ready",
                "size_bytes": payload.get("size_bytes", 0),
                "sha256": payload.get("sha256", ""),
                "expires_at": "2099-01-01T00:00:00Z",
            },
        )

    def do_POST(self) -> None:
        st = self._state()
        length = int(self.headers.get("Content-Length", "0"))
        payload = json.loads(self.rfile.read(length).decode("utf-8"))
        if self.path.startswith("/v1/direct-r2/init/"):
            self._handle_init(st, payload)
            return
        if self.path.startswith("/v1/direct-r2/complete/"):
            self._handle_complete(st, payload)
            return
        self._send_json(404, {"error": "not found"})

    def do_PUT(self) -> None:
        st = self._state()
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length)
        if self.path.startswith("/r2-part/"):
            part_str = self.path.removeprefix("/r2-part/").split("?")[0]
            part_num = int(part_str)
            with st.lock:
                st.part_puts.append(
                    _DirectR2PartPut(
                        part_num=part_num,
                        authorization=self.headers.get("Authorization"),
                        body=body,
                    )
                )
                should_fail = part_num in st.fail_part_once
                if should_fail:
                    st.fail_part_once.remove(part_num)
            if should_fail:
                self._send_json(503, {"error": "transient r2 hiccup"})
                return
            etag = f'"{hashlib.md5(body).hexdigest()}"'
            self.send_response(200)
            self.send_header("ETag", etag)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if self.path.startswith("/v1/upload/"):
            key = self.path.removeprefix("/v1/upload/")
            with st.lock:
                st.relay_uploads.append(
                    _DirectR2RelayUpload(
                        key=key, authorization=self.headers.get("Authorization"), body=body
                    )
                )
            sha = hashlib.sha256(body).hexdigest()
            self._send_json(200, {"size_bytes": len(body), "sha256": sha})
            return
        self._send_json(404, {"error": "not found"})


def _start_direct_r2_server(
    *, init_mode: str = "direct_r2", part_size: int = 4096
) -> _DirectR2ServerHandle:
    state = _DirectR2MockState(
        lock=threading.Lock(),
        base_url="",
        init_mode=init_mode,
        part_size=part_size,
        init_requests=[],
        part_puts=[],
        complete_requests=[],
        relay_uploads=[],
        fail_part_once=set(),
    )
    srv = _DirectR2MockServer(("127.0.0.1", 0), _DirectR2MockHandler)
    state.base_url = f"http://127.0.0.1:{srv.server_address[1]}"
    srv.state = state
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return _DirectR2ServerHandle(server=srv, state=state)


def test_python_direct_r2_multipart_upload_no_auth_on_presigned_and_telemetry(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    handle = _start_direct_r2_server(init_mode="direct_r2", part_size=4096)
    srv, state = handle.server, handle.state
    state.fail_part_once.add(2)  # Force retry + backoff on part 2
    try:
        monkeypatch.setattr(MOD, "DIRECT_R2_MIN_BYTES", 1024)
        monkeypatch.setattr(MOD, "DIRECT_R2_INITIAL_BACKOFF_SECS", 0.01)

        dist = tmp_path / "dist"
        dist.mkdir()
        (dist / "large.bin").write_bytes(b"direct-r2-multipart-payload!" * 600)

        key = "soldr/90/1/hosted-bundle.tar"
        ho_args = argparse.Namespace(
            key=key,
            paths=[str(dist / "large.bin")],
            base_dir=str(dist),
            daemon_url=None,
            cache_url=state.base_url,
            token="upload-secret",
            ttl_secs=7200,
            force_python=True,
        )
        assert MOD.cmd_handoff(ho_args) == 0

        # Zero bytes went through Render relay PUT /v1/upload
        assert state.relay_uploads == []
        assert len(state.init_requests) == 1
        init_req = state.init_requests[0]
        init_key, init_auth, init_payload = init_req.key, init_req.authorization, init_req.payload
        assert init_key == key
        assert init_auth == "Bearer upload-secret"
        assert init_payload["content_type"] == "application/octet-stream"
        assert init_payload["ttl_secs"] == 7200

        # Presigned PUTs MUST carry ZERO Authorization header; part 2 retried once
        assert len(state.part_puts) >= 4
        part_bodies: dict[int, bytes] = {}
        for part in state.part_puts:
            assert part.authorization is None, (
                f"presigned PUT leaked auth header: {part.authorization!r}"
            )
            part_bodies[part.part_num] = part.body

        reassembled = b"".join(part_bodies[n] for n in sorted(part_bodies))
        assert len(reassembled) == init_payload["size_bytes"]
        assert hashlib.sha256(reassembled).hexdigest() == init_payload["sha256"]

        # Complete request carries upload_id, r2_upload_id, sorted parts with ETags, sha256
        assert len(state.complete_requests) == 1
        comp_req = state.complete_requests[0]
        comp_key, comp_auth, comp_payload = comp_req.key, comp_req.authorization, comp_req.payload
        assert comp_key == key
        assert comp_auth == "Bearer upload-secret"
        assert comp_payload["upload_id"] == "up-direct-1"
        assert comp_payload["r2_upload_id"] == "r2-mp-1"
        assert comp_payload["sha256"] == init_payload["sha256"]
        expected_parts = [
            {
                "part_number": n,
                "etag": f'"{hashlib.md5(part_bodies[n]).hexdigest()}"',
            }
            for n in sorted(part_bodies)
        ]
        assert comp_payload["parts"] == expected_parts

        out = capsys.readouterr().out.strip()
        assert re.fullmatch(
            rf"\[forge-artifact\] action=handoff mode=direct-r2 "
            rf"key={re.escape(key)} handoff_ms=\d+ bytes={len(reassembled)} "
            rf"sha256_ok=true",
            out,
        ), f"unexpected direct-r2 telemetry: {out!r}"
    finally:
        srv.shutdown()
        srv.server_close()


def test_python_direct_r2_fallbacks_relay_chunked_and_http_unsupported(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    handle = _start_direct_r2_server(init_mode="relay_chunked", part_size=4096)
    srv, state = handle.server, handle.state
    try:
        monkeypatch.setattr(MOD, "DIRECT_R2_MIN_BYTES", 1024)
        tar_path = tmp_path / "payload.tar"
        payload = b"fallback-payload" * 200
        tar_path.write_bytes(payload)

        for idx, init_mode in enumerate(("relay_chunked", "404", "405", "501")):
            state.init_mode = init_mode
            key = f"soldr/90/{idx}/fb.tar"
            res = MOD.upload_direct_streaming(
                state.base_url, "up-tok", key, tar_path, ttl_secs=3600
            )
            assert res.mode is MOD.TransferMode.DIRECT
            assert res.size_bytes == len(payload)
            assert state.relay_uploads[-1] == _DirectR2RelayUpload(
                key=key, authorization="Bearer up-tok", body=payload
            )
            assert state.part_puts == []
            assert state.complete_requests == []

        # Below DIRECT_R2_MIN_BYTES skips /v1/direct-r2/init completely
        init_count_before = len(state.init_requests)
        monkeypatch.setattr(MOD, "DIRECT_R2_MIN_BYTES", len(payload) + 1)
        res_small = MOD.upload_direct_streaming(
            state.base_url, "up-tok", "soldr/90/small.tar", tar_path, ttl_secs=3600
        )
        assert res_small.mode is MOD.TransferMode.DIRECT
        assert len(state.init_requests) == init_count_before

        # End-to-end cmd_handoff with relay_chunked emits mode=direct
        monkeypatch.setattr(MOD, "DIRECT_R2_MIN_BYTES", 1024)
        state.init_mode = "relay_chunked"
        ho = argparse.Namespace(
            key="soldr/90/relay/ho.tar",
            paths=[str(tar_path)],
            base_dir=str(tmp_path),
            daemon_url=None,
            cache_url=state.base_url,
            token="up-tok",
            ttl_secs=3600,
            force_python=True,
        )
        assert MOD.cmd_handoff(ho) == 0
        out = capsys.readouterr().out.strip()
        assert "action=handoff mode=direct key=soldr/90/relay/ho.tar" in out
    finally:
        srv.shutdown()
        srv.server_close()


@dataclass
class _PlainGetMockState:
    statuses: list[int]
    payload: bytes
    attempts: int = 0


class _PlainGetMockServer(http.server.ThreadingHTTPServer):
    state: _PlainGetMockState


class _PlainGetMockHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format: str, *args: object) -> None:
        return

    def do_GET(self) -> None:
        assert isinstance(self.server, _PlainGetMockServer)
        st = self.server.state
        idx = st.attempts
        st.attempts += 1
        status = st.statuses[idx] if idx < len(st.statuses) else 200
        if status == 200:
            self.send_response(200)
            self.send_header("Content-Length", str(len(st.payload)))
            self.end_headers()
            self.wfile.write(st.payload)
            return
        body = f"r2 error {status}".encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def test_download_plain_retries_transient_500_and_fails_fast_on_403(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    payload = b"presigned-r2-download-payload!" * 200
    expected_sha = hashlib.sha256(payload).hexdigest()
    state = _PlainGetMockState(statuses=[500, 500, 200], payload=payload)
    srv = _PlainGetMockServer(("127.0.0.1", 0), _PlainGetMockHandler)
    srv.state = state
    base_url = f"http://127.0.0.1:{srv.server_address[1]}"
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        dest_ok = tmp_path / "ok.tar"
        res = MOD._download_plain(
            f"{base_url}/r2/artifact.tar?X-Amz-Signature=secret-sig",
            dest_ok,
            max_attempts=5,
            initial_backoff_s=0.01,
        )
        assert state.attempts == 3
        assert res.mode is MOD.TransferMode.REDIRECT_R2
        assert res.size_bytes == len(payload)
        assert res.sha256 == expected_sha
        assert dest_ok.read_bytes() == payload
        err_out = capsys.readouterr().err
        assert "HTTP 500" in err_out
        assert "secret-sig" not in err_out

        # Non-retryable 403 fails fast in 1 attempt without retrying
        state.statuses = [403, 200]
        state.attempts = 0
        dest_403 = tmp_path / "forbidden.tar"
        with pytest.raises(urllib.error.HTTPError) as exc_info:
            MOD._download_plain(
                f"{base_url}/r2/expired.tar?X-Amz-Signature=expired-sig",
                dest_403,
                max_attempts=5,
                initial_backoff_s=0.01,
            )
        assert exc_info.value.code == 403
        assert state.attempts == 1
    finally:
        srv.shutdown()
        srv.server_close()


def test_acquire_lease_polls_409_direct_r2_until_ready(monkeypatch: pytest.MonkeyPatch) -> None:
    """HTTP 409 'uploading directly to R2' must poll past wait_secs until ready."""
    calls: list[int] = []
    responses = [
        MOD.HttpResponse(
            status=409,
            body_text=(
                '{"error":"k is uploading directly to R2; retry once ready","code":"conflict"}'
            ),
        ),
        MOD.HttpResponse(
            status=409,
            body_text=(
                '{"error":"k is uploading directly to R2; retry once ready","code":"conflict"}'
            ),
        ),
        MOD.HttpResponse(
            status=200,
            body_text='{"mode":"r2_direct","url":"https://r2.example/k","sha256":"abc"}',
        ),
    ]

    def fake_req(
        method: str,
        url: str,
        token: str | None = None,
        payload_json: str | None = None,
        timeout: float = 30.0,
    ) -> Any:
        del method, url, token, payload_json, timeout
        idx = len(calls)
        calls.append(idx)
        return responses[min(idx, len(responses) - 1)]

    monkeypatch.setattr(MOD, "_http_json_request", fake_req)
    lease = MOD._acquire_lease(
        "https://artifacts.example",
        "clud/1/bundle.tar",
        "tok",
        wait_secs=0,
        direct_r2_min_wait_secs=5.0,
        poll_interval_secs=0.01,
    )
    assert lease.mode is MOD.LeaseMode.R2_DIRECT
    assert lease.url == "https://r2.example/k"
    assert len(calls) == 3

    # Unrelated HTTP 409 conflicts fail fast in 1 attempt
    calls.clear()
    responses[:] = [
        MOD.HttpResponse(status=409, body_text='{"error":"digest mismatch","code":"conflict"}')
    ]
    with pytest.raises(RuntimeError, match="lease failed HTTP 409"):
        MOD._acquire_lease(
            "https://artifacts.example",
            "clud/1/bundle.tar",
            "tok",
            wait_secs=0,
            direct_r2_min_wait_secs=5.0,
            poll_interval_secs=0.01,
        )
    assert len(calls) == 1


def test_setup_exec_rerun_attempt_walk_skips_30s_wait_on_attempt_gt_1() -> None:
    """#3401: rerun attempts (GITHUB_RUN_ATTEMPT > 1) must probe with wait=0."""
    setup_exec = (
        Path(__file__).resolve().parent.parent / ".github" / "actions" / "setup-exec" / "action.yml"
    ).read_text(encoding="utf-8")
    fetch_section = setup_exec.split("- name: Download bundle from Forge artifact cache\n", 1)[
        1
    ].split("- name: Unpack bundle\n", 1)[0]
    assert '[ "$GITHUB_RUN_ATTEMPT" = "1" ]' in fetch_section
    assert '[ "$attempt" = "$GITHUB_RUN_ATTEMPT" ] || wait=0' not in fetch_section


def test_fetch_rerun_attempt_404_falls_back_cleanly_without_traceback(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """#3401: attempt-2 404 exits cleanly without traceback or 30 s wait, attempt-1 hits."""
    tar_buf = io.BytesIO()
    with tarfile.open(fileobj=tar_buf, mode="w") as tf:
        payload = b"bundle-from-attempt-1"
        info = tarfile.TarInfo(name="bundle.txt")
        info.size = len(payload)
        tf.addfile(info, io.BytesIO(payload))
    tar_bytes = tar_buf.getvalue()
    tar_sha = hashlib.sha256(tar_bytes).hexdigest()

    seen_keys: list[str] = []

    class AttemptHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:
            del format, args

        def do_POST(self) -> None:
            if self.path.startswith("/v1/lease/"):
                key = self.path.removeprefix("/v1/lease/")
                seen_keys.append(key)
                if "/2/" in key:
                    body = json.dumps({"error": key, "code": "not_found"}).encode("utf-8")
                    self.send_response(404)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                if "/1/" in key:
                    assert isinstance(self.server, http.server.HTTPServer)
                    base = f"http://127.0.0.1:{self.server.server_port}"
                    body = json.dumps(
                        {"mode": "redirect_r2", "url": f"{base}/blob", "sha256": tar_sha}
                    ).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
            self.send_response(404)
            self.end_headers()

        def do_GET(self) -> None:
            if self.path == "/blob":
                self.send_response(200)
                self.send_header("Content-Length", str(len(tar_bytes)))
                self.end_headers()
                self.wfile.write(tar_bytes)
                return
            self.send_response(404)
            self.end_headers()

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), AttemptHandler)
    thread = threading.Thread(target=srv.serve_forever, daemon=True)
    thread.start()
    monkeypatch.setattr(MOD.shutil, "which", lambda _name: None)
    try:
        base_url = f"http://127.0.0.1:{srv.server_port}"
        out_dir = tmp_path / "bundle-archive"

        t0 = time.monotonic()
        rc_attempt2 = MOD.main(
            [
                "fetch",
                "--cache-url",
                base_url,
                "--daemon-url",
                "",
                "--token",
                "tok",
                "--key",
                "clud/49939901522/2/bundle-x86_64-unknown-linux-gnu.tar",
                "--out",
                str(out_dir),
                "--wait-secs",
                "0",
                "--extract",
                "--force-python",
            ]
        )
        elapsed = time.monotonic() - t0
        captured = capsys.readouterr()
        assert rc_attempt2 != 0
        assert elapsed < 5.0
        assert "status=not_found" in captured.err
        assert "Traceback" not in captured.err

        rc_attempt1 = MOD.main(
            [
                "fetch",
                "--cache-url",
                base_url,
                "--daemon-url",
                "",
                "--token",
                "tok",
                "--key",
                "clud/49939901522/1/bundle-x86_64-unknown-linux-gnu.tar",
                "--out",
                str(out_dir),
                "--wait-secs",
                "0",
                "--extract",
                "--force-python",
            ]
        )
        assert rc_attempt1 == 0
        assert (out_dir / "bundle.txt").read_bytes() == b"bundle-from-attempt-1"
        assert seen_keys == [
            "clud/49939901522/2/bundle-x86_64-unknown-linux-gnu.tar",
            "clud/49939901522/1/bundle-x86_64-unknown-linux-gnu.tar",
        ]
    finally:
        srv.shutdown()
        srv.server_close()


def test_redact_helpers_strip_fo1_tokens_and_token_flags() -> None:
    """#3628: _redact_cmd and _redact_secrets must never allow bearer tokens to leak."""
    secret = "fo1.eyJydW4iOjEyM30.super_secret_sig_987654"
    cmd = [
        "/usr/local/bin/forge-artifact",
        "fetch",
        "--key",
        "clud/1/1/b.tar",
        "--token",
        secret,
        f"--token={secret}",
        "--cache-url",
        "https://artifacts.forge-ci.com",
    ]
    redacted_cmd = MOD._redact_cmd(cmd)
    assert all(secret not in arg for arg in redacted_cmd)
    assert redacted_cmd[4:6] == ["--token", "[REDACTED]"]
    assert redacted_cmd[6] == "--token=[REDACTED]"
    assert "--key" in redacted_cmd
    assert "clud/1/1/b.tar" in redacted_cmd

    raw_msg = (
        f"TimeoutError: Process timed out: forge-artifact fetch --token {secret} "
        f"Authorization: Bearer {secret} url=https://r2.example/x?X-Amz-Signature=deadbeef123"
    )
    redacted_msg = MOD._redact_secrets(raw_msg)
    assert secret not in redacted_msg
    assert "fo1." not in redacted_msg
    assert "deadbeef123" not in redacted_msg
    assert "[REDACTED]" in redacted_msg


def test_native_argv_omits_token_passes_env_and_redacts_live_timeout_error(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """#3628: native argv must omit --token, pass via env, stream stderr live, and redact."""
    fo1_secret = "fo1.live-timeout-secret-token-xyz987"
    monkeypatch.setattr(MOD, "_native_subcommand_supports_flag", lambda _n, _s, _f: False)

    ho_args = argparse.Namespace(
        key="clud/1/1/a.tar",
        base_dir=None,
        paths=["a.bin"],
        daemon_url="http://127.0.0.1:7891",
        cache_url="https://artifacts.forge-ci.com",
        token=fo1_secret,
        ttl_secs=3600,
        force_python=False,
    )
    ho_cmd = MOD._build_native_handoff_cmd("/usr/local/bin/forge-artifact", ho_args)
    assert "--token" not in ho_cmd
    assert all(fo1_secret not in arg for arg in ho_cmd)
    assert "--fallback-direct" in ho_cmd

    fe_args = argparse.Namespace(
        key="clud/1/1/a.tar",
        out=str(tmp_path / "out"),
        extract=True,
        daemon_url=None,
        cache_url="https://artifacts.forge-ci.com",
        token=fo1_secret,
        wait_secs=30,
        force_python=False,
    )
    fe_cmd = MOD._build_native_fetch_cmd("/usr/local/bin/forge-artifact", fe_args)
    assert "--token" not in fe_cmd
    assert all(fo1_secret not in arg for arg in fe_cmd)

    # Real subprocess that emits stderr containing the secret and stalls past timeout.
    stall_script = tmp_path / "stall_child.py"
    stall_script.write_text(
        "import os, sys, time\n"
        "tok = os.environ.get('FORGE_ARTIFACT_DOWNLOAD_TOKEN', '')\n"
        "sys.stderr.write(f'phase=dial peer=10.0.0.2 token={tok}\\n')\n"
        "sys.stderr.flush()\n"
        "time.sleep(5)\n",
        encoding="utf-8",
    )
    with pytest.raises(MOD.TimeoutExpired) as exc_info:
        MOD._run_native_cmd(
            [sys.executable, str(stall_script)],
            extra_env={"FORGE_ARTIFACT_DOWNLOAD_TOKEN": fo1_secret},
            timeout_secs=0.35,
        )

    err_captured = capsys.readouterr().err
    exc_text = str(exc_info.value)
    exc_stderr = str(exc_info.value.stderr or "")
    for haystack in (err_captured, exc_text, exc_stderr):
        assert fo1_secret not in haystack
        assert "fo1." not in haystack
    assert "phase=dial peer=10.0.0.2" in err_captured
    assert "phase=dial peer=10.0.0.2" in exc_stderr


def test_native_fetch_retries_timeout_and_surfaces_stderr_diagnostics(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """#3628: _run_native_fetch retries TimeoutExpired and surfaces redacted diagnostics."""
    fo1_secret = "fo1.retry-fetch-secret-4242"
    fe_args = argparse.Namespace(
        key="clud/77/1/bundle.tar",
        out=str(tmp_path / "out"),
        extract=True,
        daemon_url=None,
        cache_url="https://artifacts.forge-ci.com",
        token=fo1_secret,
        wait_secs=30,
        force_python=False,
    )

    assert 60.0 <= MOD.NATIVE_FETCH_TIMEOUT_SECS <= 300.0
    assert MOD.NATIVE_FETCH_MAX_ATTEMPTS >= 2

    # Case 1: Attempt 1 times out, attempt 2 succeeds.
    seen_envs: list[dict[str, str] | None] = []
    seen_cmds: list[list[str]] = []

    def flaky_run(
        cmd: list[str],
        *,
        extra_env: dict[str, str] | None = None,
        timeout_secs: float = 240.0,
    ) -> object:
        del timeout_secs
        seen_cmds.append(cmd)
        seen_envs.append(extra_env)
        if len(seen_cmds) == 1:
            raise MOD.TimeoutExpired(
                cmd=cmd,
                timeout=240.0,
                stderr=f"stalled on r2 stream with token {fo1_secret}",
            )
        payload = json.dumps({"mode": "r2_direct", "size_bytes": 4096})
        return MOD.NativeRunResult(returncode=0, stdout=payload, elapsed_ms=88)

    monkeypatch.setattr(MOD, "_run_native_cmd", flaky_run)
    rc = MOD._run_native_fetch(
        "/usr/local/bin/forge-artifact",
        fe_args,
        supports_daemon_url=False,
        timeout_secs=240.0,
        max_attempts=2,
        retry_backoff_secs=0.0,
    )
    assert rc == 0
    assert len(seen_cmds) == 2
    assert all("--token" not in c for c in seen_cmds)
    assert seen_envs[0] is not None
    assert seen_envs[0]["FORGE_ARTIFACT_DOWNLOAD_TOKEN"] == fo1_secret
    captured = capsys.readouterr()
    assert "action=fetch status=timeout" in captured.err
    assert "stalled on r2 stream" in captured.err
    assert fo1_secret not in captured.err
    assert "action=fetch mode=redirect-r2" in captured.out

    # Case 2: All attempts time out -> raises RuntimeError with redacted diagnostics.
    always_calls = 0

    def always_timeout(
        cmd: list[str],
        *,
        extra_env: dict[str, str] | None = None,
        timeout_secs: float = 240.0,
    ) -> object:
        nonlocal always_calls
        del extra_env, timeout_secs
        always_calls += 1
        raise MOD.TimeoutExpired(
            cmd=cmd,
            timeout=240.0,
            stderr=f"peer 10.0.0.9 stalled after 12MiB tok={fo1_secret}",
        )

    monkeypatch.setattr(MOD, "_run_native_cmd", always_timeout)
    with pytest.raises(RuntimeError) as exc_info:
        MOD._run_native_fetch(
            "/usr/local/bin/forge-artifact",
            fe_args,
            supports_daemon_url=False,
            timeout_secs=240.0,
            max_attempts=2,
            retry_backoff_secs=0.0,
        )
    assert always_calls == 2
    msg = str(exc_info.value)
    assert "peer 10.0.0.9 stalled after 12MiB" in msg
    assert fo1_secret not in msg
    assert "fo1." not in msg
    err_after = capsys.readouterr().err
    assert fo1_secret not in err_after
    assert "fo1." not in err_after

    # Case 3: cmd_fetch translates exhausted native fetch timeout to EXIT_TIMEOUT (124)
    # without leaking the token or printing a raw Python traceback.
    monkeypatch.setattr(MOD.shutil, "which", lambda _name: "/usr/local/bin/forge-artifact")
    monkeypatch.setattr(MOD, "NATIVE_FETCH_RETRY_BACKOFF_SECS", 0.0)
    rc_timeout = MOD.cmd_fetch(fe_args)
    assert rc_timeout == MOD.EXIT_TIMEOUT
    timeout_err = capsys.readouterr().err
    assert "status=timeout" in timeout_err
    assert "Traceback" not in timeout_err
    assert fo1_secret not in timeout_err
    assert "fo1." not in timeout_err

    # Case 4: Native 404 returns EXIT_NOT_FOUND (44) so setup-exec skips transient retry.
    def fake_404(
        cmd: list[str],
        *,
        extra_env: dict[str, str] | None = None,
        timeout_secs: float = 240.0,
    ) -> object:
        del cmd, extra_env, timeout_secs
        return MOD.NativeRunResult(
            returncode=1,
            stdout="",
            elapsed_ms=20,
            stderr="lease failed: HTTP 404 not_found",
        )

    monkeypatch.setattr(MOD, "_run_native_cmd", fake_404)
    assert MOD.cmd_fetch(fe_args) == MOD.EXIT_NOT_FOUND


@dataclass(frozen=True)
class _RangeResumeRequest:
    range_header: str | None
    authorization: str | None


@dataclass
class _RangeResumeState:
    payload: bytes
    split_at: int
    stall_secs: float
    honors_range: bool
    requests: list[_RangeResumeRequest]
    stalled_once: bool = False


class _RangeResumeServer(http.server.ThreadingHTTPServer):
    state: _RangeResumeState


class _RangeResumeHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format: str, *args: object) -> None:
        del format, args

    def do_GET(self) -> None:
        assert isinstance(self.server, _RangeResumeServer)
        st = self.server.state
        range_hdr = self.headers.get("Range")
        auth_hdr = self.headers.get("Authorization")
        st.requests.append(_RangeResumeRequest(range_header=range_hdr, authorization=auth_hdr))

        if not st.stalled_once:
            st.stalled_once = True
            self.send_response(200)
            self.send_header("Content-Length", str(len(st.payload)))
            self.end_headers()
            self.wfile.write(st.payload[: st.split_at])
            self.wfile.flush()
            time.sleep(st.stall_secs)
            return

        if range_hdr and range_hdr.startswith("bytes=") and st.honors_range:
            start = int(range_hdr.removeprefix("bytes=").split("-", 1)[0])
            tail = st.payload[start:]
            end = len(st.payload) - 1
            self.send_response(206)
            self.send_header("Content-Range", f"bytes {start}-{end}/{len(st.payload)}")
            self.send_header("Content-Length", str(len(tail)))
            self.end_headers()
            self.wfile.write(tail)
            self.wfile.flush()
            return

        self.send_response(200)
        self.send_header("Content-Length", str(len(st.payload)))
        self.end_headers()
        self.wfile.write(st.payload)
        self.wfile.flush()


def test_python_fallback_read_timeout_and_http_range_resume(tmp_path: Path) -> None:
    """#3628: Python fallback uses 30-60s read timeout and resumes via HTTP Range."""
    assert 30.0 <= MOD.HTTP_READ_TIMEOUT_SECS <= 60.0

    payload = b"range-resume-integrity-check-0123456789abcdef\n" * 4000
    expected_sha = hashlib.sha256(payload).hexdigest()
    split_at = len(payload) // 2

    # Case 1: 206 Partial Content resume on _download_plain after mid-stream read timeout.
    state_206 = _RangeResumeState(
        payload=payload,
        split_at=split_at,
        stall_secs=1.2,
        honors_range=True,
        requests=[],
    )
    srv_206 = _RangeResumeServer(("127.0.0.1", 0), _RangeResumeHandler)
    srv_206.state = state_206
    threading.Thread(target=srv_206.serve_forever, daemon=True).start()
    try:
        dest = tmp_path / "resumed-206.tar"
        res = MOD._download_plain(
            f"http://127.0.0.1:{srv_206.server_port}/r2/blob?X-Amz-Signature=sig1",
            dest,
            max_attempts=4,
            initial_backoff_s=0.01,
            timeout_s=0.25,
        )
        assert dest.read_bytes() == payload
        assert res.size_bytes == len(payload)
        assert res.sha256 == expected_sha
        assert state_206.requests == [
            _RangeResumeRequest(range_header=None, authorization=None),
            _RangeResumeRequest(range_header=f"bytes={split_at}-", authorization=None),
        ]
    finally:
        srv_206.shutdown()
        srv_206.server_close()

    # Case 2: Server ignores Range and replies 200 OK -> clean restart (no doubled bytes).
    state_200 = _RangeResumeState(
        payload=payload,
        split_at=split_at,
        stall_secs=1.2,
        honors_range=False,
        requests=[],
    )
    srv_200 = _RangeResumeServer(("127.0.0.1", 0), _RangeResumeHandler)
    srv_200.state = state_200
    threading.Thread(target=srv_200.serve_forever, daemon=True).start()
    try:
        dest2 = tmp_path / "reset-200.tar"
        res2 = MOD._download_plain(
            f"http://127.0.0.1:{srv_200.server_port}/r2/blob",
            dest2,
            max_attempts=4,
            initial_backoff_s=0.01,
            timeout_s=0.25,
        )
        assert dest2.read_bytes() == payload
        assert res2.size_bytes == len(payload)
        assert res2.sha256 == expected_sha
        assert state_200.requests[1].range_header == f"bytes={split_at}-"
    finally:
        srv_200.shutdown()
        srv_200.server_close()

    # Case 3: _stream_download also handles 200 OK clean reset after mid-stream timeout.
    state_stream = _RangeResumeState(
        payload=payload,
        split_at=split_at,
        stall_secs=1.2,
        honors_range=False,
        requests=[],
    )
    srv_stream = _RangeResumeServer(("127.0.0.1", 0), _RangeResumeHandler)
    srv_stream.state = state_stream
    threading.Thread(target=srv_stream.serve_forever, daemon=True).start()
    try:
        dest3 = tmp_path / "stream-reset-200.tar"
        res3 = MOD._stream_download(
            f"http://127.0.0.1:{srv_stream.server_port}/v1/stream/k",
            dest3,
            token="fo1.stream-tok",
            max_retries=3,
            timeout_s=0.25,
        )
        assert dest3.read_bytes() == payload
        assert res3.size_bytes == len(payload)
        assert res3.sha256 == expected_sha
        assert state_stream.requests[1].range_header == f"bytes={split_at}-"
    finally:
        srv_stream.shutdown()
        srv_stream.server_close()


def test_setup_exec_retries_transient_forge_fetch_and_reports_timeout_clearly() -> None:
    """#3628: setup-exec retries transient fetch failures and reports Forge timeouts clearly."""
    setup_exec = (
        Path(__file__).resolve().parent.parent / ".github" / "actions" / "setup-exec" / "action.yml"
    ).read_text(encoding="utf-8")
    fetch_section = setup_exec.split("- name: Download bundle from Forge artifact cache\n", 1)[
        1
    ].split("- name: Unpack bundle\n", 1)[0]
    assert "for try in 1 2" in fetch_section
    assert "124" in fetch_section
    assert "Artifact not found" in fetch_section
