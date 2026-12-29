#!/usr/bin/env python
# pyright: strict, reportMissingTypeStubs=none
"""Cross-platform Forge CI streaming artifact transfer helper.

Uses Python stdlib + `running-process` (already present in clud's CI venv) so it
runs identically on:
- Self-hosted Linux x86_64 Dell runners (streams packed `.tar` to local
  `forge-artifact daemon` via `PUT /v1/handoff/{key}` in <1s, or falls back to
  Direct-to-R2 / direct streaming upload to `artifacts.forge-ci.com`)
- GitHub-hosted Linux, macOS, and Windows target runners (exchanges GitHub OIDC
  for a run-scoped `fo1.*` bearer token, acquires a lease on
  `artifacts.forge-ci.com`, direct-downloads from presigned Cloudflare R2 URL
  or joins the live cut-through stalled HTTP stream, verifies SHA-256, and
  extracts).
"""

from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import http.client
import json
import math
import os
import re
import shutil
import ssl
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Iterable, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Any, NoReturn, Protocol, TypeAlias, cast

from running_process import EOS, PIPE, STDOUT, RunningProcess, TimeoutExpired

JsonValue: TypeAlias = None | bool | int | float | str | list["JsonValue"] | dict[str, "JsonValue"]

CHUNK_SIZE = 64 * 1024
VALID_PRIORITIES = ("high", "normal", "low")
DEFAULT_PRIORITY = "normal"
VALID_COMPRESS_MODES = ("auto", "zstd", "none")
DEFAULT_COMPRESS = "auto"
LOCAL_LAN_PROBE_TIMEOUT_SECS = 2.0
LOCAL_LAN_STREAM_TIMEOUT_SECS = 120.0
OIDC_TIMEOUT_SECS = 10.0
HTTP_READ_TIMEOUT_SECS = 45.0
NATIVE_HANDOFF_TIMEOUT_SECS = 600.0
NATIVE_FETCH_TIMEOUT_SECS = 240.0
NATIVE_FETCH_MAX_ATTEMPTS = 2
NATIVE_FETCH_RETRY_BACKOFF_SECS = 2.0
EXIT_NOT_FOUND = 44
EXIT_TIMEOUT = 124
DIRECT_R2_MIN_BYTES = 8 * 1024 * 1024
DIRECT_R2_MAX_WORKERS = 3
DIRECT_R2_MAX_PART_RETRIES = 3
DIRECT_R2_INITIAL_BACKOFF_SECS = 0.25
DIRECT_R2_MAX_BACKOFF_SECS = 30.0

_FO1_TOKEN_RE = re.compile(r"\bfo1\.[A-Za-z0-9._~+/=-]+")
_BEARER_TOKEN_RE = re.compile(r"(?i)(Bearer\s+)([^\s\"',;]+)")
_TOKEN_EQ_FLAG_RE = re.compile(r"(--token=)([^\s\"']+)")
_TOKEN_SP_FLAG_RE = re.compile(r"(--token\s+)([^\s\"']+)")
_AMZ_SIG_RE = re.compile(r"(X-Amz-(?:Signature|Credential|Security-Token)=)([^&\s\"']+)")
_CONTENT_RANGE_RE = re.compile(r"^bytes\s+(\d+)-(\d+)/(\d+|\*)$", re.IGNORECASE)
_NATIVE_NOT_FOUND_RE = re.compile(r"not_found|\b(?:http|status)\s+404\b", re.IGNORECASE)


class _ByteHasher(Protocol):
    def update(self, data: bytes, /) -> None: ...
    def hexdigest(self) -> str: ...


class _HeaderMapping(Protocol):
    def get(self, name: str, failobj: Any = None) -> Any: ...


@dataclass(frozen=True)
class _ContentRange:
    start: int | None
    total: int | None


@dataclass(frozen=True)
class _ResumableTarget:
    append: bool
    resp_len: int | None


@dataclass
class _ResumableState:
    offset: int
    hasher: _ByteHasher
    expected_total: int | None = None


def _env_get(name: str, default: str | None = None) -> str | None:
    return os.environ.get(name, default)


def _redact_secrets(text: str, *, extra_secrets: Iterable[str] = ()) -> str:
    """Redact bearer tokens, ``--token`` flags, and presigned query secrets."""
    out = _TOKEN_EQ_FLAG_RE.sub(r"\1[REDACTED]", text)
    out = _TOKEN_SP_FLAG_RE.sub(r"\1[REDACTED]", out)
    out = _BEARER_TOKEN_RE.sub(r"\1[REDACTED]", out)
    out = _FO1_TOKEN_RE.sub("[REDACTED]", out)
    out = _AMZ_SIG_RE.sub(r"\1[REDACTED]", out)
    for secret in extra_secrets:
        if len(secret) >= 6:
            out = out.replace(secret, "[REDACTED]")
    return out


def _redact_cmd(argv: Sequence[str], *, extra_secrets: Iterable[str] = ()) -> list[str]:
    """Return a copy of ``argv`` with ``--token`` values and bearer tokens redacted."""
    redacted: list[str] = []
    mask_next = False
    for item in argv:
        if mask_next:
            redacted.append("[REDACTED]")
            mask_next = False
        elif item == "--token":
            redacted.append(item)
            mask_next = True
        elif item.startswith("--token="):
            redacted.append("--token=[REDACTED]")
        else:
            redacted.append(_redact_secrets(item, extra_secrets=extra_secrets))
    return redacted


@dataclass(frozen=True)
class FileDigest:
    size_bytes: int
    sha256: str


@dataclass(frozen=True)
class HttpResponse:
    status: int
    body_text: str


@dataclass(frozen=True)
class DaemonHandoffResult:
    size_bytes: int
    sha256: str


class TransferMode(Enum):
    DIRECT = "direct"
    DIRECT_R2 = "direct-r2"
    DAEMON = "daemon"
    STREAM_SPOOL = "stream-spool"
    REDIRECT_R2 = "redirect-r2"
    LOCAL_LAN = "local-lan"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value


class LeaseMode(Enum):
    REDIRECT_R2 = "redirect_r2"
    R2_DIRECT = "r2_direct"
    STREAM_LEASE = "stream_lease"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value

    # stringly: edge
    @classmethod
    def from_wire(cls, value: str) -> LeaseMode:
        try:
            return cls(value)
        except ValueError as exc:
            raise RuntimeError(f"unknown lease mode: {value}") from exc


@dataclass(frozen=True)
class UploadResult:
    size_bytes: int
    sha256: str
    mode: TransferMode = TransferMode.DIRECT


@dataclass(frozen=True)
class DirectR2Part:
    part_number: int
    offset: int
    size: int
    url: str


@dataclass(frozen=True)
class DirectR2Session:
    upload_id: str
    r2_upload_id: str
    parts: tuple[DirectR2Part, ...]


@dataclass(frozen=True)
class DirectR2CompletedPart:
    part_number: int
    etag: str


@dataclass(frozen=True)
class StreamAttempt:
    redirect_url: str | None
    response: Any


@dataclass(frozen=True)
class DownloadResult:
    size_bytes: int
    sha256: str
    mode: TransferMode


@dataclass(frozen=True)
class LocalLanFetchResult:
    size_bytes: int
    sha256: str


@dataclass(frozen=True)
class LeaseResponse:
    mode: LeaseMode
    url: str | None
    stream_url: str | None
    sha256: str | None


@dataclass(frozen=True)
class NativeRunResult:
    returncode: int
    stdout: str
    elapsed_ms: int
    stderr: str = ""


@dataclass(frozen=True)
class NativeTelemetry:
    mode: TransferMode
    size_bytes: int


@dataclass(frozen=True)
class PurgePrefixResult:
    deleted: int
    bytes_reclaimed: int


def _default_daemon_url() -> str | None:
    return _env_get("FORGE_ARTIFACT_UPLOADER_URL") or _env_get("FORGE_ARTIFACT_DAEMON_URL") or None


# stringly: edge
def _default_use_oidc() -> bool:
    try:
        from clud import _env as clud_env
        from clud._env import EnvKey
    except ImportError:
        raw = _env_get("FORGE_ARTIFACT_USE_OIDC") or ""
        on = {
            "1",
            "true",
            "yes",
            "on",
        }  # env-flag-ok: standalone CI script fallback mirroring clud._env
        return raw.strip().lower() in on
    return clud_env.flag(EnvKey.FORGE_ARTIFACT_USE_OIDC)


def _oidc_env_available() -> bool:
    return bool(
        _optional_str(_env_get("ACTIONS_ID_TOKEN_REQUEST_URL"))
        and _optional_str(_env_get("ACTIONS_ID_TOKEN_REQUEST_TOKEN"))
    )


def sha256_file(path: Path) -> FileDigest:
    h = hashlib.sha256()
    total = 0
    with path.open("rb") as f:
        while True:
            chunk = f.read(CHUNK_SIZE)
            if not chunk:
                break
            h.update(chunk)
            total += len(chunk)
    return FileDigest(size_bytes=total, sha256=h.hexdigest())


def pack_tar(base_dir: Path | None, paths: list[Path], out_tar: Path) -> None:
    with tarfile.open(out_tar, "w") as tf:
        for p in paths:
            abs_p = p if p.is_absolute() else ((base_dir / p) if base_dir else p)
            if not abs_p.exists():
                raise FileNotFoundError(f"artifact path does not exist: {abs_p}")
            if base_dir is not None:
                try:
                    arcname = abs_p.relative_to(base_dir).as_posix()
                except ValueError:
                    arcname = abs_p.name
            else:
                arcname = abs_p.name
            tf.add(abs_p, arcname=arcname, recursive=True)


def safe_extract_tar(tar_path: Path, dest_dir: Path) -> None:
    dest_dir.mkdir(parents=True, exist_ok=True)
    dest_resolved = dest_dir.resolve()
    with tarfile.open(tar_path, "r") as tf:
        for member in tf.getmembers():
            target = (dest_dir / member.name).resolve()
            if not str(target).startswith(str(dest_resolved) + os.sep) and target != dest_resolved:
                raise ValueError(f"refusing path traversal tar entry: {member.name}")
        if sys.version_info >= (3, 12):
            tf.extractall(dest_dir, filter="tar")
        else:
            tf.extractall(dest_dir)


def _open_http_conn(parsed: urllib.parse.ParseResult, timeout: float) -> http.client.HTTPConnection:
    host = parsed.hostname or "127.0.0.1"
    if parsed.scheme == "https":
        port = parsed.port or 443
        return http.client.HTTPSConnection(
            host, port, timeout=timeout, context=ssl.create_default_context()
        )
    port = parsed.port or 80
    return http.client.HTTPConnection(host, port, timeout=timeout)


def _http_json_request(
    method: str,
    url: str,
    token: str | None = None,
    payload_json: str | None = None,
    timeout: float = 30.0,
) -> HttpResponse:
    data = payload_json.encode("utf-8") if payload_json is not None else None
    headers = {"Accept": "application/json"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", "replace")
            return HttpResponse(status=resp.status, body_text=raw)
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8", "replace")
        return HttpResponse(status=e.code, body_text=raw)


def _optional_str(value: object) -> str | None:
    return value if isinstance(value, str) and value else None


def _optional_int(value: object) -> int | None:
    return value if isinstance(value, int) and not isinstance(value, bool) else None


def _first_int(mapping: dict[str, JsonValue], *keys: str) -> int:
    for key in keys:
        val = _optional_int(mapping.get(key))
        if val is not None:
            return val
    return 0


def _as_json_object(value: object) -> dict[str, JsonValue] | None:
    if not isinstance(value, dict):
        return None
    raw = cast(dict[object, object], value)
    return {str(k): cast(JsonValue, v) for k, v in raw.items()}


def _extract_json_str_field(body_text: str, field: str, context: str) -> str:
    try:
        parsed: object = json.loads(body_text) if body_text.strip() else {}
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"{context} returned invalid JSON") from exc
    obj = _as_json_object(parsed)
    if obj is None:
        raise RuntimeError(f"{context} returned non-object JSON")
    value = _optional_str(obj.get(field))
    if value is None:
        raise RuntimeError(f"{context} missing '{field}'")
    return value


def _build_oidc_request_url(base_req_url: str, audience: str) -> str:
    if base_req_url.endswith(("?", "&")):
        sep = ""
    elif "?" in base_req_url:
        sep = "&"
    else:
        sep = "?"
    query = urllib.parse.urlencode({"audience": audience})
    return f"{base_req_url}{sep}{query}"


def exchange_github_oidc_token(
    cache_url: str,
    audience: str | None = None,
    timeout_s: float = OIDC_TIMEOUT_SECS,
) -> str:
    """Exchange a GitHub Actions OIDC JWT for a run-scoped `fo1.*` bearer token."""
    req_url = _optional_str(_env_get("ACTIONS_ID_TOKEN_REQUEST_URL"))
    req_token = _optional_str(_env_get("ACTIONS_ID_TOKEN_REQUEST_TOKEN"))
    if not req_url or not req_token:
        raise RuntimeError(
            "GitHub Actions OIDC environment variables "
            "ACTIONS_ID_TOKEN_REQUEST_URL and ACTIONS_ID_TOKEN_REQUEST_TOKEN "
            "are required"
        )
    base = cache_url.rstrip("/")
    resolved_audience = audience if audience else base
    oidc_url = _build_oidc_request_url(req_url, resolved_audience)
    try:
        oidc_resp = _http_json_request("GET", oidc_url, token=req_token, timeout=timeout_s)
    except urllib.error.URLError as exc:
        raise RuntimeError(f"GitHub OIDC token request failed: {exc.reason}") from exc
    if not (200 <= oidc_resp.status < 300):
        raise RuntimeError(f"GitHub OIDC token request failed: HTTP {oidc_resp.status}")
    jwt = _extract_json_str_field(oidc_resp.body_text, "value", "GitHub OIDC response")

    exchange_url = f"{base}/v1/auth/oidc"
    try:
        exchange_resp = _http_json_request(
            "POST",
            exchange_url,
            payload_json=json.dumps({"token": jwt}),
            timeout=timeout_s,
        )
    except urllib.error.URLError as exc:
        raise RuntimeError(f"OIDC token exchange failed: {exc.reason}") from exc
    if not (200 <= exchange_resp.status < 300):
        raise RuntimeError(f"OIDC token exchange failed: HTTP {exchange_resp.status}")
    return _extract_json_str_field(exchange_resp.body_text, "token", "OIDC exchange response")


def _resolve_auth_token(args: argparse.Namespace) -> str | None:
    static_token = _optional_str(getattr(args, "token", None))
    use_oidc = bool(getattr(args, "oidc", False)) or _default_use_oidc()
    should_try_oidc = _oidc_env_available() and (use_oidc or not static_token)
    if not should_try_oidc:
        return static_token
    try:
        return exchange_github_oidc_token(args.cache_url)
    except Exception as exc:
        if static_token:
            print(
                f"forge-artifact: OIDC token exchange failed ({exc}); falling back to static token",
                file=sys.stderr,
            )
            return static_token
        raise


def _stream_put_file(
    url: str,
    tar_path: Path,
    headers: dict[str, str],
    timeout: float,
) -> HttpResponse:
    parsed = urllib.parse.urlparse(url)
    conn = _open_http_conn(parsed, timeout=timeout)
    path = parsed.path + (f"?{parsed.query}" if parsed.query else "")
    try:
        conn.putrequest("PUT", path)
        for k, v in headers.items():
            conn.putheader(k, v)
        conn.endheaders()
        with tar_path.open("rb") as f:
            while True:
                chunk = f.read(CHUNK_SIZE)
                if not chunk:
                    break
                conn.send(chunk)
        resp = conn.getresponse()
        body = resp.read().decode("utf-8", "replace")
        return HttpResponse(status=resp.status, body_text=body)
    finally:
        conn.close()


def _parse_direct_r2_part(item: object, file_size: int) -> DirectR2Part:
    obj = _as_json_object(item)
    if obj is None:
        raise RuntimeError("direct-r2/init part entry must be a JSON object")
    part_number = _optional_int(obj.get("part_number"))
    offset = _optional_int(obj.get("offset"))
    size = _optional_int(obj.get("size"))
    url = _optional_str(obj.get("url"))
    if (
        part_number is None
        or part_number < 1
        or offset is None
        or offset < 0
        or size is None
        or size <= 0
        or offset + size > file_size
        or url is None
    ):
        raise RuntimeError(f"invalid direct-r2 part descriptor: {item!r}")
    return DirectR2Part(part_number=part_number, offset=offset, size=size, url=url)


def _init_direct_r2_session(
    base: str,
    token: str | None,
    key: str,
    file_digest: FileDigest,
    ttl_secs: int | None,
) -> DirectR2Session | None:
    payload: dict[str, JsonValue] = {
        "size_bytes": file_digest.size_bytes,
        "sha256": file_digest.sha256,
        "content_type": "application/octet-stream",
    }
    if ttl_secs is not None:
        payload["ttl_secs"] = ttl_secs
    resp = _http_json_request(
        "POST",
        f"{base}/v1/direct-r2/init/{key.lstrip('/')}",
        token=token,
        payload_json=json.dumps(payload),
        timeout=30.0,
    )
    if resp.status in (404, 405, 501):
        return None
    if not (200 <= resp.status < 300):
        raise RuntimeError(f"direct-r2/init HTTP {resp.status}: {resp.body_text}")
    parsed: object = json.loads(resp.body_text) if resp.body_text.strip() else {}
    obj = _as_json_object(parsed)
    if obj is None:
        raise RuntimeError(f"invalid direct-r2/init JSON: {resp.body_text}")
    mode = _optional_str(obj.get("mode"))
    if mode != "direct_r2":
        return None
    upload_id = _optional_str(obj.get("upload_id"))
    r2_upload_id = _optional_str(obj.get("r2_upload_id"))
    raw_parts = obj.get("parts")
    if not upload_id or not r2_upload_id or not isinstance(raw_parts, list) or not raw_parts:
        raise RuntimeError(f"invalid direct-r2/init response: {resp.body_text}")
    parts = tuple(
        _parse_direct_r2_part(item, file_digest.size_bytes)
        for item in cast(list[object], raw_parts)
    )
    return DirectR2Session(
        upload_id=upload_id,
        r2_upload_id=r2_upload_id,
        parts=parts,
    )


@dataclass(frozen=True)
class DirectR2PutResponse:
    status: int
    etag: str | None
    body: str


@dataclass(frozen=True)
class DirectR2PutAttempt:
    completed: DirectR2CompletedPart | None
    error: str | None


def _put_direct_r2_part_once(tar_path: Path, part: DirectR2Part) -> DirectR2PutResponse:
    parsed = urllib.parse.urlparse(part.url)
    conn = _open_http_conn(parsed, timeout=300.0)
    path = parsed.path + (f"?{parsed.query}" if parsed.query else "")
    try:
        # CRITICAL: zero Authorization header on presigned R2 URLs!
        conn.putrequest("PUT", path)
        conn.putheader("Content-Length", str(part.size))
        conn.endheaders()
        with tar_path.open("rb") as f:
            f.seek(part.offset)
            remaining = part.size
            while remaining > 0:
                chunk = f.read(min(CHUNK_SIZE, remaining))
                if not chunk:
                    raise RuntimeError(f"short read on direct-r2 part {part.part_number}")
                conn.send(chunk)
                remaining -= len(chunk)
        resp = conn.getresponse()
        body = resp.read().decode("utf-8", "replace")
        raw_etag = resp.getheader("ETag")
        etag = raw_etag.strip() if isinstance(raw_etag, str) and raw_etag.strip() else None
        return DirectR2PutResponse(status=resp.status, etag=etag, body=body)
    finally:
        conn.close()


def _attempt_direct_r2_part_put(tar_path: Path, part: DirectR2Part) -> DirectR2PutAttempt:
    try:
        resp = _put_direct_r2_part_once(tar_path, part)
    except (OSError, http.client.HTTPException) as exc:
        return DirectR2PutAttempt(completed=None, error=f"network error: {exc}")
    if 200 <= resp.status < 300:
        if resp.etag:
            return DirectR2PutAttempt(
                completed=DirectR2CompletedPart(part_number=part.part_number, etag=resp.etag),
                error=None,
            )
        return DirectR2PutAttempt(completed=None, error="missing ETag header")
    if resp.status in (400, 403, 404, 413):
        raise RuntimeError(f"direct-r2 part {part.part_number} HTTP {resp.status}: {resp.body}")
    return DirectR2PutAttempt(completed=None, error=f"HTTP {resp.status}: {resp.body}")


def _upload_direct_r2_part(
    tar_path: Path,
    part: DirectR2Part,
    *,
    max_retries: int | None = None,
    initial_backoff: float | None = None,
) -> DirectR2CompletedPart:
    retries = DIRECT_R2_MAX_PART_RETRIES if max_retries is None else max_retries
    backoff = DIRECT_R2_INITIAL_BACKOFF_SECS if initial_backoff is None else initial_backoff
    last_err = "unknown error"
    for attempt in range(retries + 1):
        outcome = _attempt_direct_r2_part_put(tar_path, part)
        if outcome.completed is not None:
            return outcome.completed
        last_err = outcome.error or last_err
        if attempt < retries:
            time.sleep(backoff)
            backoff = min(backoff * 2.0, DIRECT_R2_MAX_BACKOFF_SECS)
    raise RuntimeError(
        f"direct-r2 part {part.part_number} failed after {retries} retries: {last_err}"
    )


def _upload_direct_r2_parts_concurrent(
    tar_path: Path,
    parts: tuple[DirectR2Part, ...],
    *,
    max_workers: int | None = None,
) -> list[DirectR2CompletedPart]:
    workers = DIRECT_R2_MAX_WORKERS if max_workers is None else max_workers
    worker_count = max(1, min(workers, len(parts)))
    completed: list[DirectR2CompletedPart] = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=worker_count) as pool:
        futures = [pool.submit(_upload_direct_r2_part, tar_path, part) for part in parts]
        try:
            for fut in concurrent.futures.as_completed(futures):
                completed.append(fut.result())
        except Exception:
            for fut in futures:
                fut.cancel()
            raise
    completed.sort(key=lambda p: p.part_number)
    return completed


def _complete_direct_r2_upload(
    base: str,
    token: str | None,
    key: str,
    session: DirectR2Session,
    completed_parts: list[DirectR2CompletedPart],
    file_digest: FileDigest,
) -> UploadResult:
    payload: dict[str, JsonValue] = {
        "upload_id": session.upload_id,
        "r2_upload_id": session.r2_upload_id,
        "parts": [{"part_number": p.part_number, "etag": p.etag} for p in completed_parts],
        "sha256": file_digest.sha256,
        "size_bytes": file_digest.size_bytes,
    }
    resp = _http_json_request(
        "POST",
        f"{base}/v1/direct-r2/complete/{key.lstrip('/')}",
        token=token,
        payload_json=json.dumps(payload),
        timeout=300.0,
    )
    if not (200 <= resp.status < 300):
        raise RuntimeError(f"direct-r2/complete HTTP {resp.status}: {resp.body_text}")
    parsed_body: object = json.loads(resp.body_text) if resp.body_text.strip() else {}
    body_obj = _as_json_object(parsed_body)
    if body_obj is not None:
        remote_sha = _optional_str(body_obj.get("sha256"))
        if remote_sha and remote_sha.lower() != file_digest.sha256.lower():
            raise RuntimeError(
                f"upload SHA-256 mismatch: expected {file_digest.sha256}, "
                f"server reported {remote_sha}"
            )
    return UploadResult(
        size_bytes=file_digest.size_bytes,
        sha256=file_digest.sha256,
        mode=TransferMode.DIRECT_R2,
    )


def _try_upload_direct_r2(
    base: str,
    token: str | None,
    key: str,
    tar_path: Path,
    ttl_secs: int | None,
    file_digest: FileDigest,
    *,
    min_bytes: int | None = None,
) -> UploadResult | None:
    threshold = DIRECT_R2_MIN_BYTES if min_bytes is None else min_bytes
    if threshold <= 0 or file_digest.size_bytes < threshold:
        return None
    session = _init_direct_r2_session(base, token, key, file_digest, ttl_secs)
    if session is None:
        return None
    completed_parts = _upload_direct_r2_parts_concurrent(tar_path, session.parts)
    return _complete_direct_r2_upload(base, token, key, session, completed_parts, file_digest)


def upload_direct_streaming(
    cache_url: str,
    token: str | None,
    key: str,
    tar_path: Path,
    ttl_secs: int | None,
    digest: FileDigest | None = None,
    *,
    direct_r2_min_bytes: int | None = None,
) -> UploadResult:
    file_digest = digest if digest is not None else sha256_file(tar_path)
    base = cache_url.rstrip("/")
    direct_r2_res = _try_upload_direct_r2(
        base,
        token,
        key,
        tar_path,
        ttl_secs,
        file_digest,
        min_bytes=direct_r2_min_bytes,
    )
    if direct_r2_res is not None:
        return direct_r2_res

    headers = {
        "Content-Type": "application/octet-stream",
        "Content-Length": str(file_digest.size_bytes),
        "X-Artifact-Sha256": file_digest.sha256,
        "X-Artifact-Size": str(file_digest.size_bytes),
    }
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if ttl_secs is not None:
        headers["X-Artifact-Ttl-Secs"] = str(ttl_secs)

    resp = _stream_put_file(
        f"{base}/v1/upload/{key.lstrip('/')}",
        tar_path,
        headers=headers,
        timeout=600.0,
    )
    if not (200 <= resp.status < 300):
        raise RuntimeError(f"direct upload HTTP {resp.status}: {resp.body_text}")
    parsed_body: object = json.loads(resp.body_text) if resp.body_text.strip() else {}
    body_obj = _as_json_object(parsed_body)
    if body_obj is not None:
        remote_sha = _optional_str(body_obj.get("sha256"))
        if remote_sha and remote_sha.lower() != file_digest.sha256.lower():
            raise RuntimeError(
                f"upload SHA-256 mismatch: expected {file_digest.sha256}, "
                f"server reported {remote_sha}"
            )
    return UploadResult(
        size_bytes=file_digest.size_bytes,
        sha256=file_digest.sha256,
        mode=TransferMode.DIRECT,
    )


def _normalize_native_path(base_dir: Path, raw_path: str) -> str:
    """Strip `base_dir` prefix for native `forge-artifact` (which joins `base_dir.join(p)`)."""
    candidate = Path(raw_path)
    try:
        return candidate.relative_to(base_dir).as_posix()
    except ValueError:
        pass
    resolved_base = base_dir.resolve()
    resolved_candidate = (
        candidate.resolve() if candidate.is_absolute() else (Path.cwd() / candidate).resolve()
    )
    if resolved_candidate.exists():
        try:
            return resolved_candidate.relative_to(resolved_base).as_posix()
        except ValueError:
            pass
    return raw_path


def _native_subcommand_supports_flag(native: str, subcmd: str, flag: str) -> bool:
    """Return True if ``<native> <subcmd> --help`` advertises ``flag``.

    Fails closed (False) when the binary is absent or older (v0.3.0 vs v0.4.0+).
    """
    try:
        proc = RunningProcess.run(
            [native, subcmd, "--help"],
            stdout=PIPE,
            stderr=STDOUT,
            text=False,
            check=False,
            timeout=5.0,
        )
        raw_out = proc.stdout
        help_text = (
            raw_out.decode("utf-8", "replace") if isinstance(raw_out, bytes) else (raw_out or "")
        )
    except (OSError, TimeoutExpired):
        return False
    return proc.returncode == 0 and flag in help_text


def _maybe_append_native_flag(
    cmd: list[str],
    native: str,
    subcmd: str,
    flag: str,
    value: str,
    supported: bool | None = None,
) -> None:
    can_forward = (
        supported
        if supported is not None
        else _native_subcommand_supports_flag(native, subcmd, flag)
    )
    if can_forward:
        cmd += [flag, value]


def _build_native_handoff_cmd(
    native: str,
    args: argparse.Namespace,
    *,
    supports_priority: bool | None = None,
    supports_compress: bool | None = None,
    token: str | None = None,
) -> list[str]:
    cmd = [native, "handoff", "--key", args.key, "--cache-url", args.cache_url]
    base_dir = Path(args.base_dir) if args.base_dir else None
    if base_dir is not None:
        cmd += ["--base-dir", str(args.base_dir)]
    for p in args.paths:
        raw_p = str(p)
        norm_p = _normalize_native_path(base_dir, raw_p) if base_dir is not None else raw_p
        cmd += ["--path", norm_p]
    if args.daemon_url:
        cmd += ["--daemon-url", args.daemon_url]
    resolved_token = token if token is not None else _optional_str(getattr(args, "token", None))
    if resolved_token:
        cmd.append("--fallback-direct")
    if args.ttl_secs is not None:
        cmd += ["--ttl-secs", str(args.ttl_secs)]
    priority = _optional_str(getattr(args, "priority", None)) or DEFAULT_PRIORITY
    _maybe_append_native_flag(
        cmd, native, "handoff", "--priority", priority, supported=supports_priority
    )
    compress = _optional_str(getattr(args, "compress", None)) or DEFAULT_COMPRESS
    _maybe_append_native_flag(
        cmd, native, "handoff", "--compress", compress, supported=supports_compress
    )
    return cmd


def _decode_stream_piece(raw: object) -> str:
    if isinstance(raw, bytes):
        return raw.decode("utf-8", "replace")
    return str(raw) if raw is not None else ""


def _emit_stderr_line(
    raw: object,
    stderr_lines: list[str],
    *,
    extra_secrets: tuple[str, ...] = (),
) -> None:
    text = _redact_secrets(_decode_stream_piece(raw), extra_secrets=extra_secrets)
    stderr_lines.append(text)
    sys.stderr.write(text)
    if not text.endswith("\n"):
        sys.stderr.write("\n")
    sys.stderr.flush()


def _drain_remaining_stderr(
    proc: RunningProcess,
    stderr_lines: list[str],
    *,
    extra_secrets: tuple[str, ...] = (),
) -> None:
    for item in proc.drain_stderr():
        _emit_stderr_line(item, stderr_lines, extra_secrets=extra_secrets)


def _kill_and_raise_native_timeout(
    proc: RunningProcess,
    cmd: list[str],
    timeout_secs: float,
    stderr_lines: list[str],
    *,
    extra_secrets: tuple[str, ...] = (),
) -> NoReturn:
    _drain_remaining_stderr(proc, stderr_lines, extra_secrets=extra_secrets)
    try:
        proc.kill()
    except Exception:
        pass
    redacted_cmd = _redact_cmd(cmd, extra_secrets=extra_secrets)
    stderr_text = "\n".join(stderr_lines)
    raise TimeoutExpired(
        cmd=redacted_cmd,
        timeout=timeout_secs,
        output=None,
        stderr=stderr_text,
    ) from None


def _stream_stderr_until_eos(
    proc: RunningProcess,
    cmd: list[str],
    timeout_secs: float,
    deadline: float,
    stderr_lines: list[str],
    *,
    extra_secrets: tuple[str, ...],
) -> None:
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            _kill_and_raise_native_timeout(
                proc, cmd, timeout_secs, stderr_lines, extra_secrets=extra_secrets
            )
        try:
            item = proc.get_next_stderr_line(timeout=remaining)
        except TimeoutError:
            _kill_and_raise_native_timeout(
                proc, cmd, timeout_secs, stderr_lines, extra_secrets=extra_secrets
            )
        if item is EOS:
            return
        _emit_stderr_line(item, stderr_lines, extra_secrets=extra_secrets)


def _run_native_cmd(
    cmd: list[str],
    *,
    extra_env: dict[str, str] | None = None,
    timeout_secs: float = NATIVE_HANDOFF_TIMEOUT_SECS,
) -> NativeRunResult:
    start = time.monotonic()
    deadline = start + timeout_secs
    extra_secrets = tuple(v for v in (extra_env or {}).values() if len(v) >= 6)
    stderr_lines: list[str] = []
    proc_env = {**os.environ, **extra_env} if extra_env else None
    proc = RunningProcess(
        cmd,
        stderr=PIPE,
        text=False,
        env=proc_env,
        timeout=max(1, int(math.ceil(timeout_secs))),
    )
    try:
        _stream_stderr_until_eos(
            proc,
            cmd,
            timeout_secs,
            deadline,
            stderr_lines,
            extra_secrets=extra_secrets,
        )
        remaining = max(0.0, deadline - time.monotonic())
        try:
            wait_rc = proc.wait(timeout=remaining)
        except TimeoutError:
            _kill_and_raise_native_timeout(
                proc, cmd, timeout_secs, stderr_lines, extra_secrets=extra_secrets
            )
        _drain_remaining_stderr(proc, stderr_lines, extra_secrets=extra_secrets)
        elapsed_ms = int((time.monotonic() - start) * 1000)
        raw_stdout = _redact_secrets(_decode_stream_piece(proc.stdout), extra_secrets=extra_secrets)
        if raw_stdout:
            sys.stdout.write(raw_stdout)
            if not raw_stdout.endswith("\n"):
                sys.stdout.write("\n")
            sys.stdout.flush()
        rc = wait_rc if isinstance(wait_rc, int) else (proc.returncode or 0)
        return NativeRunResult(
            returncode=rc,
            stdout=raw_stdout,
            elapsed_ms=elapsed_ms,
            stderr="\n".join(stderr_lines),
        )
    finally:
        proc.close()


def _parse_last_json_object(stdout: str) -> object:
    text = stdout.strip()
    if not text:
        return None
    try:
        return json.loads(text)
    except json.JSONDecodeError:
        pass
    for idx in (text.rfind("\n{"), text.find("{")):
        if idx >= 0:
            candidate = text[idx:].lstrip()
            try:
                return json.loads(candidate)
            except json.JSONDecodeError:
                continue
    return None


def _normalize_handoff_mode(
    via: str | None, raw_mode: str | None, default_mode: TransferMode
) -> TransferMode:
    if via in ("direct_r2", "direct-r2") or raw_mode in ("direct_r2", "direct-r2"):
        return TransferMode.DIRECT_R2
    if via == "daemon":
        return TransferMode.DAEMON
    if via in ("direct_upload", "direct"):
        return TransferMode.DIRECT
    return default_mode


def _parse_native_handoff_telemetry(
    stdout: str, default_mode: TransferMode | str
) -> NativeTelemetry:
    fallback = (
        default_mode
        if isinstance(default_mode, TransferMode)
        else (TransferMode.DAEMON if default_mode == "daemon" else TransferMode.DIRECT)
    )
    parsed = _as_json_object(_parse_last_json_object(stdout))
    if parsed is not None:
        via = _optional_str(parsed.get("via"))
        raw_mode = _optional_str(parsed.get("mode"))
        mode = _normalize_handoff_mode(via, raw_mode, fallback)
        size_bytes = _optional_int(parsed.get("size_bytes")) or 0
        return NativeTelemetry(mode=mode, size_bytes=size_bytes)
    return NativeTelemetry(mode=fallback, size_bytes=0)


def _parse_native_fetch_telemetry(stdout: str) -> NativeTelemetry:
    parsed = _as_json_object(_parse_last_json_object(stdout))
    if parsed is not None:
        raw_mode = _optional_str(parsed.get("mode"))
        if raw_mode in ("r2_direct", "redirect_r2", "redirect-r2"):
            mode = TransferMode.REDIRECT_R2
        elif raw_mode in ("stream_lease", "stream_spool", "stream-spool"):
            mode = TransferMode.STREAM_SPOOL
        elif raw_mode in ("local_lan", "local-lan"):
            mode = TransferMode.LOCAL_LAN
        else:
            mode = TransferMode.REDIRECT_R2
        size_bytes = _optional_int(parsed.get("size_bytes")) or 0
        return NativeTelemetry(mode=mode, size_bytes=size_bytes)
    return NativeTelemetry(mode=TransferMode.REDIRECT_R2, size_bytes=0)


def _run_native_handoff(native: str, args: argparse.Namespace, *, token: str | None = None) -> int:
    resolved_token = token if token is not None else _optional_str(getattr(args, "token", None))
    cmd = _build_native_handoff_cmd(native, args, token=resolved_token)
    extra_env = {"FORGE_ARTIFACT_UPLOAD_TOKEN": resolved_token} if resolved_token else None
    res = _run_native_cmd(cmd, extra_env=extra_env, timeout_secs=NATIVE_HANDOFF_TIMEOUT_SECS)
    if res.returncode == 0:
        default_mode = TransferMode.DAEMON if args.daemon_url else TransferMode.DIRECT
        telem = _parse_native_handoff_telemetry(res.stdout, default_mode)
        print(
            f"[forge-artifact] action=handoff mode={telem.mode.to_wire()} "
            f"key={args.key} handoff_ms={res.elapsed_ms} "
            f"bytes={telem.size_bytes} sha256_ok=true"
        )
    return res.returncode


def _try_daemon_handoff(
    daemon_url: str,
    key: str,
    tmp_tar: Path,
    ttl_secs: int | None,
    digest: FileDigest,
    priority: str = DEFAULT_PRIORITY,
) -> DaemonHandoffResult | None:
    handoff_url = f"{daemon_url.rstrip('/')}/v1/handoff/{key.lstrip('/')}"
    headers = {
        "Content-Type": "application/x-tar",
        "Content-Length": str(digest.size_bytes),
        "X-Artifact-Sha256": digest.sha256,
        "X-Artifact-Priority": priority,
    }
    if ttl_secs is not None:
        headers["X-Artifact-Ttl-Secs"] = str(ttl_secs)

    try:
        resp = _stream_put_file(
            handoff_url,
            tmp_tar,
            headers=headers,
            timeout=120.0,
        )
        if resp.status in (200, 202):
            size_bytes = digest.size_bytes
            if resp.body_text.strip():
                try:
                    parsed: object = json.loads(resp.body_text)
                except json.JSONDecodeError:
                    parsed = None
                parsed_obj = _as_json_object(parsed)
                if parsed_obj is not None:
                    reported_size = _optional_int(parsed_obj.get("size_bytes"))
                    if reported_size is not None:
                        size_bytes = reported_size
                    remote_sha = _optional_str(parsed_obj.get("sha256"))
                    if remote_sha and remote_sha.lower() != digest.sha256.lower():
                        raise RuntimeError(
                            f"daemon SHA-256 mismatch: expected {digest.sha256}, "
                            f"daemon reported {remote_sha}"
                        )
            return DaemonHandoffResult(size_bytes=size_bytes, sha256=digest.sha256)
        print(
            f"forge-artifact: daemon returned HTTP {resp.status}: {resp.body_text}",
            file=sys.stderr,
        )
    except Exception as exc:
        print(
            f"forge-artifact: daemon handoff failed ({exc}); falling back to direct upload",
            file=sys.stderr,
        )
    return None


def cmd_handoff(args: argparse.Namespace) -> int:
    token = _resolve_auth_token(args)
    native = shutil.which("forge-artifact")
    if native and not args.force_python:
        return _run_native_handoff(native, args, token=token)

    start = time.monotonic()
    with tempfile.NamedTemporaryFile(prefix="forge-artifact-", suffix=".tar", delete=False) as tf:
        tmp_tar = Path(tf.name)
    try:
        pack_tar(
            Path(args.base_dir) if args.base_dir else None,
            [Path(p) for p in args.paths],
            tmp_tar,
        )
        digest = sha256_file(tmp_tar)
        if args.daemon_url:
            priority = _optional_str(getattr(args, "priority", None)) or DEFAULT_PRIORITY
            daemon_res = _try_daemon_handoff(
                args.daemon_url,
                args.key,
                tmp_tar,
                args.ttl_secs,
                digest,
                priority=priority,
            )
            if daemon_res is not None:
                elapsed_ms = int((time.monotonic() - start) * 1000)
                print(
                    f"[forge-artifact] action=handoff mode=daemon "
                    f"key={args.key} handoff_ms={elapsed_ms} "
                    f"bytes={daemon_res.size_bytes} sha256_ok=true"
                )
                return 0
        upload_res = upload_direct_streaming(
            args.cache_url,
            token,
            args.key,
            tmp_tar,
            args.ttl_secs,
            digest=digest,
        )
        elapsed_ms = int((time.monotonic() - start) * 1000)
        print(
            f"[forge-artifact] action=handoff mode={upload_res.mode.to_wire()} "
            f"key={args.key} handoff_ms={elapsed_ms} "
            f"bytes={upload_res.size_bytes} sha256_ok=true"
        )
        return 0
    finally:
        tmp_tar.unlink(missing_ok=True)


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):  # type: ignore[override]
        return None


def _header_value(headers: _HeaderMapping | None, name: str) -> str | None:
    if headers is None:
        return None
    raw = headers.get(name)
    return raw if isinstance(raw, str) else None


def _parse_content_length(headers: _HeaderMapping | None) -> int | None:
    raw = _header_value(headers, "Content-Length")
    if raw is None:
        return None
    try:
        value = int(raw.strip())
    except ValueError:
        return None
    return value if value >= 0 else None


def _parse_content_range_start_total(header: object) -> _ContentRange:
    if not isinstance(header, str):
        return _ContentRange(start=None, total=None)
    match = _CONTENT_RANGE_RE.match(header.strip())
    if match is None:
        return _ContentRange(start=None, total=None)
    start = int(match.group(1))
    total_raw = match.group(3)
    total = int(total_raw) if total_raw != "*" else None
    return _ContentRange(start=start, total=total)


def _prepare_resumable_target(
    resp: Any,
    state: _ResumableState,
) -> _ResumableTarget:
    status = getattr(resp, "status", 200)
    headers: _HeaderMapping | None = getattr(resp, "headers", None)
    resp_len = _parse_content_length(headers)
    if state.offset > 0 and status == 206:
        raw_cr = _header_value(headers, "Content-Range")
        cr = _parse_content_range_start_total(raw_cr)
        if cr.start is not None and cr.start != state.offset:
            raise RuntimeError(f"unexpected Content-Range {raw_cr!r} for offset {state.offset}")
        if cr.total is not None:
            state.expected_total = cr.total
        return _ResumableTarget(append=True, resp_len=resp_len)
    state.offset = 0
    state.hasher = hashlib.sha256()
    if resp_len is not None:
        state.expected_total = resp_len
    return _ResumableTarget(append=False, resp_len=resp_len)


def _read_resumable_body(resp: Any, dest_file: Path, state: _ResumableState) -> None:
    target = _prepare_resumable_target(resp, state)
    bytes_this_resp = 0
    read_chunk = getattr(resp, "read1", resp.read)
    with dest_file.open("ab" if target.append else "wb") as f:
        while True:
            chunk = read_chunk(CHUNK_SIZE)
            if not chunk:
                break
            f.write(chunk)
            state.hasher.update(chunk)
            state.offset += len(chunk)
            bytes_this_resp += len(chunk)
    if target.resp_len is not None and bytes_this_resp < target.resp_len:
        raise http.client.IncompleteRead(b"", target.resp_len - bytes_this_resp)
    if state.expected_total is not None and state.offset < state.expected_total:
        raise http.client.IncompleteRead(b"", state.expected_total - state.offset)


def _open_stream_once(
    opener: urllib.request.OpenerDirector,
    url: str,
    token: str | None,
    offset: int,
    *,
    timeout_s: float = HTTP_READ_TIMEOUT_SECS,
) -> StreamAttempt:
    headers: dict[str, str] = {}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    if offset > 0:
        headers["Range"] = f"bytes={offset}-"
    req = urllib.request.Request(url, headers=headers)
    try:
        return StreamAttempt(redirect_url=None, response=opener.open(req, timeout=timeout_s))
    except urllib.error.HTTPError as e:
        if e.code in (302, 307) and e.headers.get("Location"):
            return StreamAttempt(redirect_url=e.headers["Location"], response=None)
        if e.code == 416:
            raise
        detail = _redact_secrets(e.read().decode("utf-8", "replace"))
        raise RuntimeError(f"stream download HTTP {e.code}: {detail}") from e


def _stream_download(
    url: str,
    dest_file: Path,
    token: str | None,
    max_retries: int = 5,
    *,
    timeout_s: float = HTTP_READ_TIMEOUT_SECS,
) -> DownloadResult:
    state = _ResumableState(offset=0, hasher=hashlib.sha256())
    opener = urllib.request.build_opener(_NoRedirect())
    attempts = 0
    while True:
        try:
            attempt = _open_stream_once(opener, url, token, state.offset, timeout_s=timeout_s)
            if attempt.redirect_url is not None:
                return _download_plain(attempt.redirect_url, dest_file, timeout_s=timeout_s)
            resp = attempt.response
            try:
                _read_resumable_body(resp, dest_file, state)
                return DownloadResult(
                    size_bytes=state.offset,
                    sha256=state.hasher.hexdigest(),
                    mode=TransferMode.STREAM_SPOOL,
                )
            finally:
                resp.close()
        except urllib.error.HTTPError as exc:
            if (
                exc.code == 416
                and state.expected_total is not None
                and state.offset == state.expected_total
            ):
                return DownloadResult(
                    size_bytes=state.offset,
                    sha256=state.hasher.hexdigest(),
                    mode=TransferMode.STREAM_SPOOL,
                )
            if attempts >= max_retries:
                raise
            state.offset = 0
            state.hasher = hashlib.sha256()
            state.expected_total = None
            attempts += 1
            time.sleep(0.25 * attempts)
        except RuntimeError:
            raise
        except Exception:
            if attempts >= max_retries:
                raise
            attempts += 1
            time.sleep(0.25 * attempts)


_RETRYABLE_R2_GET_STATUSES = frozenset({429, 500, 502, 503, 504})
_DOWNLOAD_PLAIN_MAX_BACKOFF_SECS = 8.0


def _download_plain_once(
    url: str,
    dest_file: Path,
    state: _ResumableState,
    *,
    timeout_s: float = HTTP_READ_TIMEOUT_SECS,
) -> DownloadResult:
    headers: dict[str, str] = {}
    if state.offset > 0:
        headers["Range"] = f"bytes={state.offset}-"
    req = urllib.request.Request(url, headers=headers)
    with urllib.request.urlopen(req, timeout=timeout_s) as resp:
        _read_resumable_body(resp, dest_file, state)
    return DownloadResult(
        size_bytes=state.offset,
        sha256=state.hasher.hexdigest(),
        mode=TransferMode.REDIRECT_R2,
    )


def _plain_retry_delay(attempt: int, initial_backoff_s: float) -> float:
    return min(initial_backoff_s * (2**attempt), _DOWNLOAD_PLAIN_MAX_BACKOFF_SECS)


def _handle_plain_http_error(
    exc: urllib.error.HTTPError,
    state: _ResumableState,
    attempt: int,
    attempts: int,
    initial_backoff_s: float,
) -> DownloadResult | None:
    if (
        exc.code == 416
        and state.expected_total is not None
        and state.offset == state.expected_total
    ):
        return DownloadResult(
            size_bytes=state.offset,
            sha256=state.hasher.hexdigest(),
            mode=TransferMode.REDIRECT_R2,
        )
    if exc.code == 416 and attempt + 1 < attempts:
        state.offset = 0
        state.hasher = hashlib.sha256()
        state.expected_total = None
        return None
    if exc.code not in _RETRYABLE_R2_GET_STATUSES or attempt + 1 >= attempts:
        raise exc
    delay = _plain_retry_delay(attempt, initial_backoff_s)
    print(
        f"forge-artifact: presigned GET HTTP {exc.code} "
        f"(attempt {attempt + 1}/{attempts}, offset={state.offset}); "
        f"retrying in {delay:.2f}s",
        file=sys.stderr,
    )
    time.sleep(delay)
    return None


def _download_plain(
    url: str,
    dest_file: Path,
    *,
    max_attempts: int = 5,
    initial_backoff_s: float = 0.5,
    timeout_s: float = HTTP_READ_TIMEOUT_SECS,
) -> DownloadResult:
    attempts = max(1, max_attempts)
    state = _ResumableState(offset=0, hasher=hashlib.sha256())
    for attempt in range(attempts):
        try:
            return _download_plain_once(url, dest_file, state, timeout_s=timeout_s)
        except urllib.error.HTTPError as exc:
            completed = _handle_plain_http_error(exc, state, attempt, attempts, initial_backoff_s)
            if completed is not None:
                return completed
        except (
            urllib.error.URLError,
            http.client.IncompleteRead,
            http.client.HTTPException,
            TimeoutError,
            OSError,
        ) as exc:
            if attempt + 1 >= attempts:
                raise
            delay = _plain_retry_delay(attempt, initial_backoff_s)
            print(
                f"forge-artifact: presigned GET transient error ({type(exc).__name__}) "
                f"(attempt {attempt + 1}/{attempts}, offset={state.offset}); "
                f"retrying in {delay:.2f}s",
                file=sys.stderr,
            )
            time.sleep(delay)
    raise RuntimeError("presigned GET retry loop exhausted unexpectedly")


def _try_local_lan_fetch(
    daemon_url: str,
    key: str,
    dest_file: Path,
    *,
    probe_timeout: float = LOCAL_LAN_PROBE_TIMEOUT_SECS,
    stream_timeout: float = LOCAL_LAN_STREAM_TIMEOUT_SECS,
) -> LocalLanFetchResult | None:
    """Probe the local host daemon's LAN cache (`GET /v1/local/{key}`).

    Uses a tight 2s probe timeout so unreachable or cold daemons fall through
    immediately to `artifacts.forge-ci.com`, then raises the socket timeout
    once `200 OK` headers arrive so large tar streams complete cleanly.
    """
    local_url = f"{daemon_url.rstrip('/')}/v1/local/{key.lstrip('/')}"
    parsed = urllib.parse.urlparse(local_url)
    path = parsed.path + (f"?{parsed.query}" if parsed.query else "")
    conn = _open_http_conn(parsed, timeout=probe_timeout)
    try:
        conn.request("GET", path)
        resp = conn.getresponse()
        if resp.status != 200:
            resp.read(4096)
            return None
        if conn.sock is not None:
            conn.sock.settimeout(stream_timeout)
        expected_sha = _optional_str(resp.getheader("X-Artifact-Sha256"))
        hasher = hashlib.sha256()
        total = 0
        with dest_file.open("wb") as f:
            while True:
                chunk = resp.read(CHUNK_SIZE)
                if not chunk:
                    break
                f.write(chunk)
                hasher.update(chunk)
                total += len(chunk)
        actual_sha = hasher.hexdigest()
        if expected_sha and expected_sha.lower() != actual_sha.lower():
            raise RuntimeError(
                f"local-lan SHA-256 mismatch: expected {expected_sha}, got {actual_sha}"
            )
        return LocalLanFetchResult(size_bytes=total, sha256=actual_sha)
    except Exception as exc:
        print(
            f"forge-artifact: local-lan fetch failed ({exc}); falling back to artifact cache",
            file=sys.stderr,
        )
        return None
    finally:
        conn.close()


class NativeFetchTimeoutError(RuntimeError):
    """Raised when native ``forge-artifact fetch`` times out across all attempts."""


def _build_native_fetch_cmd(
    native: str,
    args: argparse.Namespace,
    *,
    supports_daemon_url: bool | None = None,
    token: str | None = None,
) -> list[str]:
    del token  # Passed strictly via FORGE_ARTIFACT_DOWNLOAD_TOKEN env, never argv (#3628).
    cmd = [
        native,
        "fetch",
        "--key",
        args.key,
        "--out",
        str(args.out),
        "--cache-url",
        args.cache_url,
        "--wait-secs",
        str(args.wait_secs),
    ]
    if args.extract:
        cmd.append("--extract")
    daemon_url = _optional_str(getattr(args, "daemon_url", None))
    if daemon_url:
        _maybe_append_native_flag(
            cmd,
            native,
            "fetch",
            "--daemon-url",
            daemon_url,
            supported=supports_daemon_url,
        )
    return cmd


def _extract_timeout_diagnostics(
    exc: BaseException,
    *,
    extra_secrets: tuple[str, ...] = (),
) -> str:
    raw_stderr = getattr(exc, "stderr", None)
    if raw_stderr:
        text = _redact_secrets(_decode_stream_piece(raw_stderr), extra_secrets=extra_secrets)
        lines = [line for line in text.splitlines() if line.strip()]
        if lines:
            return " | ".join(lines[-10:])
    return _redact_secrets(str(exc), extra_secrets=extra_secrets)


def _is_native_not_found(stderr: str) -> bool:
    return _NATIVE_NOT_FOUND_RE.search(stderr) is not None


def _run_native_fetch(
    native: str,
    args: argparse.Namespace,
    *,
    supports_daemon_url: bool | None = None,
    token: str | None = None,
    timeout_secs: float = NATIVE_FETCH_TIMEOUT_SECS,
    max_attempts: int = NATIVE_FETCH_MAX_ATTEMPTS,
    retry_backoff_secs: float = NATIVE_FETCH_RETRY_BACKOFF_SECS,
) -> int:
    resolved_token = token if token is not None else _optional_str(getattr(args, "token", None))
    cmd = _build_native_fetch_cmd(native, args, supports_daemon_url=supports_daemon_url)
    extra_env = {"FORGE_ARTIFACT_DOWNLOAD_TOKEN": resolved_token} if resolved_token else None
    extra_secrets = (resolved_token,) if resolved_token and len(resolved_token) >= 6 else ()
    attempts = max(1, max_attempts)
    last_diag = ""
    for attempt in range(1, attempts + 1):
        try:
            res = _run_native_cmd(cmd, extra_env=extra_env, timeout_secs=timeout_secs)
        except (TimeoutExpired, TimeoutError) as exc:
            last_diag = _extract_timeout_diagnostics(exc, extra_secrets=extra_secrets)
            print(
                f"[forge-artifact] action=fetch status=timeout key={args.key} "
                f"attempt={attempt}/{attempts} timeout_s={timeout_secs:g} "
                f"stderr={last_diag}",
                file=sys.stderr,
            )
            if attempt < attempts:
                if retry_backoff_secs > 0:
                    time.sleep(retry_backoff_secs)
                continue
            raise NativeFetchTimeoutError(
                f"native forge-artifact fetch timed out after {attempts} attempts "
                f"({timeout_secs:g}s each) for key={args.key}: {last_diag}"
            ) from None
        if res.returncode == 0:
            telem = _parse_native_fetch_telemetry(res.stdout)
            print(
                f"[forge-artifact] action=fetch mode={telem.mode.to_wire()} "
                f"key={args.key} fetch_ms={res.elapsed_ms} "
                f"bytes={telem.size_bytes} sha256_ok=true"
            )
            return 0
        if _is_native_not_found(res.stderr):
            return EXIT_NOT_FOUND
        return res.returncode
    raise NativeFetchTimeoutError(
        f"native forge-artifact fetch timed out for key={args.key}: {last_diag}"
    )


def _finalize_fetched_tar(tmp_tar: Path, out_path: Path, extract: bool) -> None:
    if extract:
        safe_extract_tar(tmp_tar, out_path)
    else:
        out_path.parent.mkdir(parents=True, exist_ok=True)
        shutil.move(str(tmp_tar), str(out_path))


DIRECT_R2_READY_MIN_WAIT_SECS = 180.0


class ArtifactNotFoundError(RuntimeError):
    """Raised when a lease request ends with HTTP 404 (not found)."""


def _is_direct_r2_inflight_conflict(resp: HttpResponse) -> bool:
    if resp.status != 409:
        return False
    body = resp.body_text.lower()
    return "directly to r2" in body or "retry once ready" in body


def _should_retry_lease(
    resp: HttpResponse,
    now: float,
    not_found_deadline: float,
    direct_r2_deadline: float,
) -> bool:
    if resp.status in (404, 429, 500, 502, 503, 504) and now < not_found_deadline:
        return True
    return _is_direct_r2_inflight_conflict(resp) and now < direct_r2_deadline


def _acquire_lease(
    base: str,
    key: str,
    token: str | None,
    wait_secs: int,
    *,
    direct_r2_min_wait_secs: float = DIRECT_R2_READY_MIN_WAIT_SECS,
    poll_interval_secs: float = 0.5,
) -> LeaseResponse:
    lease_url = f"{base}/v1/lease/{key.lstrip('/')}"
    start = time.monotonic()
    not_found_deadline = start + float(wait_secs)
    direct_r2_deadline = start + max(float(wait_secs), direct_r2_min_wait_secs)
    last_wait_log = 0.0
    while True:
        resp = _http_json_request("POST", lease_url, token=token, timeout=20.0)
        now = time.monotonic()
        if _should_retry_lease(resp, now, not_found_deadline, direct_r2_deadline):
            if _is_direct_r2_inflight_conflict(resp) and now - last_wait_log >= 15.0:
                print(
                    f"[forge-artifact] waiting for in-flight direct-to-R2 upload "
                    f"key={key} elapsed_s={int(now - start)}"
                )
                last_wait_log = now
            time.sleep(poll_interval_secs)
            continue
        if resp.status == 404:
            raise ArtifactNotFoundError(f"lease failed HTTP {resp.status}: {resp.body_text}")
        if not (200 <= resp.status < 300):
            raise RuntimeError(f"lease failed HTTP {resp.status}: {resp.body_text}")
        try:
            parsed: object = json.loads(resp.body_text) if resp.body_text else {}
        except json.JSONDecodeError as exc:
            raise RuntimeError(f"lease returned invalid JSON: {resp.body_text}") from exc
        parsed_lease = _as_json_object(parsed)
        if parsed_lease is None:
            raise RuntimeError(f"lease failed HTTP {resp.status}: {resp.body_text}")
        mode = _optional_str(parsed_lease.get("mode"))
        if mode is None:
            raise RuntimeError(f"lease missing mode: {resp.body_text}")
        return LeaseResponse(
            mode=LeaseMode.from_wire(mode),
            url=_optional_str(parsed_lease.get("url")),
            stream_url=_optional_str(parsed_lease.get("stream_url")),
            sha256=_optional_str(parsed_lease.get("sha256")),
        )


def _head_sha256(base: str, key: str, token: str | None) -> str | None:
    req = urllib.request.Request(
        f"{base}/v1/artifacts/{key.lstrip('/')}",
        method="HEAD",
        headers={"Authorization": f"Bearer {token}"} if token else {},
    )
    try:
        with urllib.request.urlopen(req, timeout=15.0) as resp:
            return resp.headers.get("X-Artifact-Sha256")
    except Exception:
        return None


def _resolve_fetch_daemon_url(args: argparse.Namespace) -> str | None:
    if hasattr(args, "daemon_url"):
        return _optional_str(args.daemon_url)
    return _default_daemon_url()


def _try_local_lan_fetch_and_extract(
    daemon_url: str,
    args: argparse.Namespace,
    start: float,
) -> bool:
    out_path = Path(args.out)
    with tempfile.NamedTemporaryFile(
        prefix="forge-artifact-lan-", suffix=".tar", delete=False
    ) as tf:
        tmp_tar = Path(tf.name)
    try:
        lan_res = _try_local_lan_fetch(daemon_url, args.key, tmp_tar)
        if lan_res is None:
            return False
        _finalize_fetched_tar(tmp_tar, out_path, args.extract)
        elapsed_ms = int((time.monotonic() - start) * 1000)
        print(
            f"[forge-artifact] action=fetch mode=local-lan "
            f"key={args.key} fetch_ms={elapsed_ms} "
            f"bytes={lan_res.size_bytes} sha256_ok=true"
        )
        return True
    finally:
        tmp_tar.unlink(missing_ok=True)


def _download_from_lease(
    base: str,
    lease: LeaseResponse,
    args: argparse.Namespace,
    tmp_tar: Path,
    *,
    token: str | None = None,
) -> DownloadResult:
    resolved_token = token if token is not None else _optional_str(getattr(args, "token", None))
    expected_sha = lease.sha256
    if lease.mode is LeaseMode.REDIRECT_R2 or lease.mode is LeaseMode.R2_DIRECT:
        if lease.url is None:
            raise RuntimeError("redirect_r2 lease missing url")
        dl = _download_plain(lease.url, tmp_tar)
    elif lease.mode is LeaseMode.STREAM_LEASE:
        if lease.stream_url is None:
            raise RuntimeError("stream_lease lease missing stream_url")
        surl = lease.stream_url
        if not surl.startswith(("http://", "https://")):
            surl = f"{base}{surl}"
        dl = _stream_download(surl, tmp_tar, token=resolved_token)
        if not expected_sha:
            expected_sha = _head_sha256(base, args.key, resolved_token)
    else:
        raise RuntimeError(f"unknown lease mode: {lease.mode.to_wire()}")

    if expected_sha and expected_sha.lower() != dl.sha256.lower():
        raise RuntimeError(f"SHA-256 mismatch: expected {expected_sha}, got {dl.sha256}")
    return dl


def _dispatch_native_fetch(
    native: str,
    daemon_url: str | None,
    args: argparse.Namespace,
    start: float,
    *,
    token: str | None = None,
) -> int:
    if daemon_url:
        if _native_subcommand_supports_flag(native, "fetch", "--daemon-url"):
            return _run_native_fetch(native, args, supports_daemon_url=True, token=token)
        if _try_local_lan_fetch_and_extract(daemon_url, args, start):
            return 0
    return _run_native_fetch(native, args, supports_daemon_url=False, token=token)


def cmd_fetch(args: argparse.Namespace) -> int:
    start = time.monotonic()
    daemon_url = _resolve_fetch_daemon_url(args)
    native = shutil.which("forge-artifact")
    if native and not args.force_python:
        token = _resolve_auth_token(args)
        try:
            return _dispatch_native_fetch(native, daemon_url, args, start, token=token)
        except NativeFetchTimeoutError as exc:
            print(
                f"[forge-artifact] action=fetch status=timeout key={args.key} "
                f"detail={_redact_secrets(str(exc))}",
                file=sys.stderr,
            )
            return EXIT_TIMEOUT

    if daemon_url and _try_local_lan_fetch_and_extract(daemon_url, args, start):
        return 0

    token = _resolve_auth_token(args)
    base = args.cache_url.rstrip("/")
    try:
        lease = _acquire_lease(base, args.key, token, args.wait_secs)
    except ArtifactNotFoundError as exc:
        print(
            f"[forge-artifact] action=fetch status=not_found key={args.key} detail={exc}",
            file=sys.stderr,
        )
        return EXIT_NOT_FOUND
    out_path = Path(args.out)

    with tempfile.NamedTemporaryFile(
        prefix="forge-artifact-dl-", suffix=".tar", delete=False
    ) as tf:
        tmp_tar = Path(tf.name)
    try:
        dl = _download_from_lease(base, lease, args, tmp_tar, token=token)
        _finalize_fetched_tar(tmp_tar, out_path, args.extract)
        elapsed_ms = int((time.monotonic() - start) * 1000)
        print(
            f"[forge-artifact] action=fetch mode={dl.mode.to_wire()} "
            f"key={args.key} fetch_ms={elapsed_ms} "
            f"bytes={dl.size_bytes} sha256_ok=true"
        )
        return 0
    finally:
        tmp_tar.unlink(missing_ok=True)


def purge_prefix(
    cache_url: str,
    prefix: str,
    token: str | None,
    timeout_s: float = 30.0,
) -> PurgePrefixResult:
    base = cache_url.rstrip("/")
    purge_url = f"{base}/v1/artifacts/prefix/{prefix.lstrip('/')}"
    resp = _http_json_request("DELETE", purge_url, token=token, timeout=timeout_s)
    if not (200 <= resp.status < 300):
        raise RuntimeError(f"purge-prefix HTTP {resp.status}: {resp.body_text}")
    deleted = 0
    bytes_reclaimed = 0
    if resp.body_text.strip():
        try:
            parsed: object = json.loads(resp.body_text)
        except json.JSONDecodeError:
            parsed = None
        parsed_purge = _as_json_object(parsed)
        if parsed_purge is not None:
            deleted = _first_int(
                parsed_purge,
                "deleted",
                "deleted_r2_objects",
                "deleted_entries",
                "deleted_count",
            )
            bytes_reclaimed = _first_int(
                parsed_purge, "bytes_reclaimed", "reclaimed_bytes", "freed_bytes"
            )
    return PurgePrefixResult(deleted=deleted, bytes_reclaimed=bytes_reclaimed)


def cmd_purge_prefix(args: argparse.Namespace) -> int:
    best_effort = bool(getattr(args, "best_effort", False))
    try:
        token = _resolve_auth_token(args)
        res = purge_prefix(args.cache_url, args.prefix, token)
    except Exception as exc:
        if best_effort:
            print(
                f"forge-artifact: purge-prefix failed for {args.prefix} "
                f"({exc}); ignoring (--best-effort)",
                file=sys.stderr,
            )
            return 0
        raise
    print(
        f"[forge-artifact] action=purge-prefix mode=r2 "
        f"prefix={args.prefix} deleted={res.deleted} "
        f"bytes_reclaimed={res.bytes_reclaimed}"
    )
    return 0


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Forge CI streaming artifact cache client")
    sub = parser.add_subparsers(dest="cmd", required=True)
    default_cache_url = _env_get("FORGE_ARTIFACT_CACHE_URL") or "https://artifacts.forge-ci.com"

    p_ho = sub.add_parser("handoff")
    p_ho.add_argument("--key", required=True)
    p_ho.add_argument("--path", dest="paths", action="append", required=True)
    p_ho.add_argument("--base-dir")
    p_ho.add_argument("--daemon-url", default=_default_daemon_url())
    p_ho.add_argument("--cache-url", default=default_cache_url)
    p_ho.add_argument("--token", default=_env_get("FORGE_ARTIFACT_UPLOAD_TOKEN"))
    p_ho.add_argument("--oidc", action="store_true")
    p_ho.add_argument("--ttl-secs", type=int, default=86400)
    p_ho.add_argument(
        "--priority",
        choices=VALID_PRIORITIES,
        default=DEFAULT_PRIORITY,
    )
    p_ho.add_argument(
        "--compress",
        choices=VALID_COMPRESS_MODES,
        default=DEFAULT_COMPRESS,
    )
    p_ho.add_argument("--fallback-direct", action="store_true")
    p_ho.add_argument("--force-python", action="store_true")

    p_fe = sub.add_parser("fetch")
    p_fe.add_argument("--key", required=True)
    p_fe.add_argument("--out", required=True)
    p_fe.add_argument("--extract", action="store_true")
    p_fe.add_argument("--daemon-url", default=_default_daemon_url())
    p_fe.add_argument("--cache-url", default=default_cache_url)
    p_fe.add_argument("--token", default=_env_get("FORGE_ARTIFACT_DOWNLOAD_TOKEN"))
    p_fe.add_argument("--oidc", action="store_true")
    p_fe.add_argument("--wait-secs", type=int, default=90)
    p_fe.add_argument("--force-python", action="store_true")

    p_purge = sub.add_parser("purge-prefix")
    p_purge.add_argument("--cache-url", default=default_cache_url)
    p_purge.add_argument("--prefix", required=True)
    p_purge.add_argument(
        "--token",
        default=(_env_get("FORGE_ARTIFACT_PURGE_TOKEN") or _env_get("FORGE_ARTIFACT_UPLOAD_TOKEN")),
    )
    p_purge.add_argument("--oidc", action="store_true")
    p_purge.add_argument("--best-effort", action="store_true")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = _build_parser().parse_args(argv)
    if args.cmd == "handoff":
        return cmd_handoff(args)
    if args.cmd == "fetch":
        return cmd_fetch(args)
    if args.cmd == "purge-prefix":
        return cmd_purge_prefix(args)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
