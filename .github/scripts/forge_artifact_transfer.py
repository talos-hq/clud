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
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from types import MappingProxyType
import importlib.util
from typing import TYPE_CHECKING, NoReturn, TypedDict, cast

from running_process import PIPE, STDOUT, EndOfStream, RunningProcess, TimeoutExpired

if TYPE_CHECKING:
    from forge_artifact_transfer_io import (
        CHUNK_SIZE as CHUNK_SIZE,
        DEFAULT_COMPRESS as DEFAULT_COMPRESS,
        DEFAULT_PRIORITY as DEFAULT_PRIORITY,
        HTTP_READ_TIMEOUT_SECS as HTTP_READ_TIMEOUT_SECS,
        VALID_COMPRESS_MODES as VALID_COMPRESS_MODES,
        VALID_PRIORITIES as VALID_PRIORITIES,
        DaemonHandoffResult as DaemonHandoffResult,
        DirectR2CompletedPart as DirectR2CompletedPart,
        DirectR2Part as DirectR2Part,
        DirectR2Session as DirectR2Session,
        DownloadResult as DownloadResult,
        FileDigest as FileDigest,
        HttpMethod as HttpMethod,
        HttpResponse as HttpResponse,
        HttpScheme as HttpScheme,
        LeaseMode as LeaseMode,
        LeaseResponse as LeaseResponse,
        LocalLanFetchResult as LocalLanFetchResult,
        NativeRunResult as NativeRunResult,
        NativeTelemetry as NativeTelemetry,
        PurgePrefixResult as PurgePrefixResult,
        StreamAttempt as StreamAttempt,
        TransferMode as TransferMode,
        UploadResult as UploadResult,
        build_parser as _build_parser_impl,
        download_plain as _download_plain,
        http_json_request as _http_json_request,
        open_http_conn as _open_http_conn,
        pack_tar as pack_tar,
        parse_default_transfer_mode as parse_default_transfer_mode,
        parse_fetch_mode as parse_fetch_mode,
        parse_handoff_mode as parse_handoff_mode,
        parse_http_scheme as parse_http_scheme,
        redact_cmd as _redact_cmd,
        redact_secrets as _redact_secrets,
        safe_extract_tar as safe_extract_tar,
        sha256_file as sha256_file,
        stream_download as _stream_download,
        stream_put_file as _stream_put_file,
    )
else:
    _IO_NAME = "forge_artifact_transfer_io"
    _io_mod = sys.modules.get(_IO_NAME)
    if _io_mod is None:
        _io_path = Path(__file__).resolve().with_name("forge_artifact_transfer_io.py")
        _io_spec = importlib.util.spec_from_file_location(_IO_NAME, _io_path)
        if _io_spec is None or _io_spec.loader is None:
            raise ImportError(f"cannot load {_io_path}")
        _io_mod = importlib.util.module_from_spec(_io_spec)
        sys.modules[_IO_NAME] = _io_mod
        _io_spec.loader.exec_module(_io_mod)
    CHUNK_SIZE = _io_mod.CHUNK_SIZE
    DEFAULT_COMPRESS = _io_mod.DEFAULT_COMPRESS
    DEFAULT_PRIORITY = _io_mod.DEFAULT_PRIORITY
    HTTP_READ_TIMEOUT_SECS = _io_mod.HTTP_READ_TIMEOUT_SECS
    VALID_COMPRESS_MODES = _io_mod.VALID_COMPRESS_MODES
    VALID_PRIORITIES = _io_mod.VALID_PRIORITIES
    DaemonHandoffResult = _io_mod.DaemonHandoffResult
    DirectR2CompletedPart = _io_mod.DirectR2CompletedPart
    DirectR2Part = _io_mod.DirectR2Part
    DirectR2Session = _io_mod.DirectR2Session
    DownloadResult = _io_mod.DownloadResult
    FileDigest = _io_mod.FileDigest
    HttpMethod = _io_mod.HttpMethod
    HttpResponse = _io_mod.HttpResponse
    HttpScheme = _io_mod.HttpScheme
    LeaseMode = _io_mod.LeaseMode
    LeaseResponse = _io_mod.LeaseResponse
    LocalLanFetchResult = _io_mod.LocalLanFetchResult
    NativeRunResult = _io_mod.NativeRunResult
    NativeTelemetry = _io_mod.NativeTelemetry
    PurgePrefixResult = _io_mod.PurgePrefixResult
    StreamAttempt = _io_mod.StreamAttempt
    TransferMode = _io_mod.TransferMode
    UploadResult = _io_mod.UploadResult
    _build_parser_impl = _io_mod.build_parser
    _download_plain = _io_mod.download_plain
    _http_json_request = _io_mod.http_json_request
    _open_http_conn = _io_mod.open_http_conn
    pack_tar = _io_mod.pack_tar
    parse_default_transfer_mode = _io_mod.parse_default_transfer_mode
    parse_fetch_mode = _io_mod.parse_fetch_mode
    parse_handoff_mode = _io_mod.parse_handoff_mode
    parse_http_scheme = _io_mod.parse_http_scheme
    _redact_cmd = _io_mod.redact_cmd
    _redact_secrets = _io_mod.redact_secrets
    safe_extract_tar = _io_mod.safe_extract_tar
    sha256_file = _io_mod.sha256_file
    _stream_download = _io_mod.stream_download
    _stream_put_file = _io_mod.stream_put_file

_NATIVE_NOT_FOUND_RE = re.compile(r"not_found|\b(?:http|status)\s+404\b", re.IGNORECASE)


def _build_parser() -> argparse.ArgumentParser:
    return _build_parser_impl(
        default_daemon_url=_default_daemon_url(),
        env_get=_env_get,
    )

# Fallback for `clud._env` when this script runs without the package.
# stringly-ok: spellings accepted for an environment flag
_ON_SPELLINGS = frozenset({"1", "true", "yes", "on"})  # env-flag-ok: standalone CI script

LOCAL_LAN_PROBE_TIMEOUT_SECS = 2.0
LOCAL_LAN_STREAM_TIMEOUT_SECS = 120.0
OIDC_TIMEOUT_SECS = 10.0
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


def _env_get(name: str, default: str | None = None) -> str | None:
    return os.environ.get(name, default)



def _default_daemon_url() -> str | None:
    return _env_get("FORGE_ARTIFACT_UPLOADER_URL") or _env_get("FORGE_ARTIFACT_DAEMON_URL") or None


def _default_use_oidc() -> bool:
    try:
        from clud import _env as clud_env
        from clud._env import EnvKey
    except ImportError:
        raw = _env_get("FORGE_ARTIFACT_USE_OIDC") or ""
        return raw.strip().lower() in _ON_SPELLINGS
    return clud_env.flag(EnvKey.FORGE_ARTIFACT_USE_OIDC)


def _oidc_env_available() -> bool:
    return bool(
        parse_optional_str(_env_get("ACTIONS_ID_TOKEN_REQUEST_URL"))
        and parse_optional_str(_env_get("ACTIONS_ID_TOKEN_REQUEST_TOKEN"))
    )



def parse_optional_str(value: object) -> str | None:
    return value if isinstance(value, str) and value else None


def parse_optional_int(value: object) -> int | None:
    return value if isinstance(value, int) and not isinstance(value, bool) else None


@dataclass(frozen=True)
class JsonObject:
    """Narrowing reads over one decoded JSON object, for use inside `parse_*` edges."""

    members: MappingProxyType[object, object]

    def text(self, key: str) -> str | None:
        return parse_optional_str(self.members.get(key))

    def integer(self, key: str) -> int | None:
        return parse_optional_int(self.members.get(key))

    def first_integer(self, *keys: str) -> int:
        """The first of `keys` that holds an integer, else 0."""
        values = (self.integer(key) for key in keys)
        return next((value for value in values if value is not None), 0)


def parse_object(raw: object) -> JsonObject | None:
    if not isinstance(raw, dict):
        return None
    return JsonObject(MappingProxyType(cast(dict[object, object], raw)))


def parse_json_object(text: str) -> JsonObject | None:
    """Decode `text`; None when it is valid JSON of another shape."""
    return parse_object(json.loads(text))


def _extract_json_str_field(body_text: str, field: str, context: str) -> str:
    try:
        obj = parse_json_object(body_text.strip() or "{}")
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"{context} returned invalid JSON") from exc
    if obj is None:
        raise RuntimeError(f"{context} returned non-object JSON")
    value = obj.text(field)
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
    req_url = parse_optional_str(_env_get("ACTIONS_ID_TOKEN_REQUEST_URL"))
    req_token = parse_optional_str(_env_get("ACTIONS_ID_TOKEN_REQUEST_TOKEN"))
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
        oidc_resp = _http_json_request(HttpMethod.GET, oidc_url, token=req_token, timeout=timeout_s)
    except urllib.error.URLError as exc:
        raise RuntimeError(f"GitHub OIDC token request failed: {exc.reason}") from exc
    if not (200 <= oidc_resp.status < 300):
        raise RuntimeError(f"GitHub OIDC token request failed: HTTP {oidc_resp.status}")
    jwt = _extract_json_str_field(oidc_resp.body_text, "value", "GitHub OIDC response")

    exchange_url = f"{base}/v1/auth/oidc"
    try:
        exchange_resp = _http_json_request(
            HttpMethod.POST,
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
    static_token = parse_optional_str(getattr(args, "token", None))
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



def _parse_direct_r2_part(item: object, file_size: int) -> DirectR2Part:
    obj = parse_object(item)
    if obj is None:
        raise RuntimeError("direct-r2/init part entry must be a JSON object")
    part_number = obj.integer("part_number")
    offset = obj.integer("offset")
    size = obj.integer("size")
    url = obj.text("url")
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


def parse_direct_r2_session(body_text: str, file_size: int) -> DirectR2Session | None:
    """Decode the init reply; None when the server chose another transfer mode."""
    obj = parse_json_object(body_text.strip() or "{}")
    if obj is None:
        raise RuntimeError(f"invalid direct-r2/init JSON: {body_text}")
    mode = parse_handoff_mode(None, obj.text("mode"), TransferMode.DIRECT)
    if mode is not TransferMode.DIRECT_R2:
        return None
    upload_id = obj.text("upload_id")
    r2_upload_id = obj.text("r2_upload_id")
    raw_parts = obj.members.get("parts")
    if not upload_id or not r2_upload_id or not isinstance(raw_parts, list) or not raw_parts:
        raise RuntimeError(f"invalid direct-r2/init response: {body_text}")
    parts = tuple(
        _parse_direct_r2_part(item, file_size) for item in cast(list[object], raw_parts)
    )
    return DirectR2Session(upload_id=upload_id, r2_upload_id=r2_upload_id, parts=parts)


class DirectR2File(TypedDict):
    size_bytes: int
    sha256: str
    content_type: str


class DirectR2InitRequest(DirectR2File, total=False):
    ttl_secs: int


class DirectR2PartWire(TypedDict):
    part_number: int
    etag: str


class DirectR2CompleteRequest(TypedDict):
    upload_id: str
    r2_upload_id: str
    parts: list[DirectR2PartWire]
    sha256: str
    size_bytes: int


def _init_direct_r2_session(
    base: str,
    token: str | None,
    key: str,
    file_digest: FileDigest,
    ttl_secs: int | None,
) -> DirectR2Session | None:
    payload: DirectR2InitRequest = {
        "size_bytes": file_digest.size_bytes,
        "sha256": file_digest.sha256,
        "content_type": "application/octet-stream",
    }
    if ttl_secs is not None:
        payload["ttl_secs"] = ttl_secs
    resp = _http_json_request(
        HttpMethod.POST,
        f"{base}/v1/direct-r2/init/{key.lstrip('/')}",
        token=token,
        payload_json=json.dumps(payload),
        timeout=30.0,
    )
    if resp.status in (404, 405, 501):
        return None
    if not (200 <= resp.status < 300):
        raise RuntimeError(f"direct-r2/init HTTP {resp.status}: {resp.body_text}")
    return parse_direct_r2_session(resp.body_text, file_digest.size_bytes)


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


def parse_reported_sha256(body_text: str) -> str | None:
    obj = parse_json_object(body_text.strip() or "{}")
    return None if obj is None else obj.text("sha256")


def _require_same_sha256(remote_sha: str | None, file_digest: FileDigest) -> None:
    if remote_sha and remote_sha.lower() != file_digest.sha256.lower():
        raise RuntimeError(
            f"upload SHA-256 mismatch: expected {file_digest.sha256}, "
            f"server reported {remote_sha}"
        )


def _complete_direct_r2_upload(
    base: str,
    token: str | None,
    key: str,
    session: DirectR2Session,
    completed_parts: list[DirectR2CompletedPart],
    file_digest: FileDigest,
) -> UploadResult:
    payload: DirectR2CompleteRequest = {
        "upload_id": session.upload_id,
        "r2_upload_id": session.r2_upload_id,
        "parts": [{"part_number": p.part_number, "etag": p.etag} for p in completed_parts],
        "sha256": file_digest.sha256,
        "size_bytes": file_digest.size_bytes,
    }
    resp = _http_json_request(
        HttpMethod.POST,
        f"{base}/v1/direct-r2/complete/{key.lstrip('/')}",
        token=token,
        payload_json=json.dumps(payload),
        timeout=300.0,
    )
    if not (200 <= resp.status < 300):
        raise RuntimeError(f"direct-r2/complete HTTP {resp.status}: {resp.body_text}")
    _require_same_sha256(parse_reported_sha256(resp.body_text), file_digest)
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
    _require_same_sha256(parse_reported_sha256(resp.body_text), file_digest)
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
    resolved_token = token if token is not None else parse_optional_str(getattr(args, "token", None))
    if resolved_token:
        cmd.append("--fallback-direct")
    if args.ttl_secs is not None:
        cmd += ["--ttl-secs", str(args.ttl_secs)]
    priority = parse_optional_str(getattr(args, "priority", None)) or DEFAULT_PRIORITY
    _maybe_append_native_flag(
        cmd, native, "handoff", "--priority", priority, supported=supports_priority
    )
    compress = parse_optional_str(getattr(args, "compress", None)) or DEFAULT_COMPRESS
    _maybe_append_native_flag(
        cmd, native, "handoff", "--compress", compress, supported=supports_compress
    )
    return cmd


def _decode_stream_piece(raw: bytes | str | None) -> str:
    if isinstance(raw, bytes):
        return raw.decode("utf-8", "replace")
    return str(raw) if raw is not None else ""


def _emit_stderr_line(
    raw: bytes | str | None,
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
        if isinstance(item, EndOfStream):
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


def _parse_last_json_object(stdout: str) -> JsonObject | None:
    text = stdout.strip()
    candidates = [text] if text else []
    for idx in (text.rfind("\n{"), text.find("{")):
        if idx >= 0:
            candidates.append(text[idx:].lstrip())
    for candidate in candidates:
        try:
            return parse_json_object(candidate)
        except json.JSONDecodeError:
            continue
    return None


def _parse_native_handoff_telemetry(
    stdout: str, default_mode: TransferMode | str
) -> NativeTelemetry:
    fallback = parse_default_transfer_mode(default_mode)
    parsed = _parse_last_json_object(stdout)
    if parsed is not None:
        via = parsed.text("via")
        raw_mode = parsed.text("mode")
        mode = parse_handoff_mode(via, raw_mode, fallback)
        size_bytes = parsed.integer("size_bytes") or 0
        return NativeTelemetry(mode=mode, size_bytes=size_bytes)
    return NativeTelemetry(mode=fallback, size_bytes=0)


def _parse_native_fetch_telemetry(stdout: str) -> NativeTelemetry:
    parsed = _parse_last_json_object(stdout)
    if parsed is not None:
        mode = parse_fetch_mode(parsed.text("mode"))
        size_bytes = parsed.integer("size_bytes") or 0
        return NativeTelemetry(mode=mode, size_bytes=size_bytes)
    return NativeTelemetry(mode=TransferMode.REDIRECT_R2, size_bytes=0)


def _run_native_handoff(native: str, args: argparse.Namespace, *, token: str | None = None) -> int:
    resolved_token = token if token is not None else parse_optional_str(getattr(args, "token", None))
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


@dataclass(frozen=True)
class DaemonReceipt:
    """What the daemon says it stored; None where it said nothing usable."""

    size_bytes: int | None = None
    sha256: str | None = None


def parse_daemon_receipt(body_text: str) -> DaemonReceipt:
    try:
        obj = parse_json_object(body_text)
    except json.JSONDecodeError:
        return DaemonReceipt()
    if obj is None:
        return DaemonReceipt()
    return DaemonReceipt(size_bytes=obj.integer("size_bytes"), sha256=obj.text("sha256"))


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
            receipt = parse_daemon_receipt(resp.body_text)
            if receipt.sha256 and receipt.sha256.lower() != digest.sha256.lower():
                raise RuntimeError(
                    f"daemon SHA-256 mismatch: expected {digest.sha256}, "
                    f"daemon reported {receipt.sha256}"
                )
            size_bytes = digest.size_bytes if receipt.size_bytes is None else receipt.size_bytes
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
            priority = parse_optional_str(getattr(args, "priority", None)) or DEFAULT_PRIORITY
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
        expected_sha = parse_optional_str(resp.getheader("X-Artifact-Sha256"))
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
    daemon_url = parse_optional_str(getattr(args, "daemon_url", None))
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
    resolved_token = token if token is not None else parse_optional_str(getattr(args, "token", None))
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


def parse_lease(resp: HttpResponse) -> LeaseResponse:
    try:
        obj = parse_json_object(resp.body_text or "{}")
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"lease returned invalid JSON: {resp.body_text}") from exc
    if obj is None:
        raise RuntimeError(f"lease failed HTTP {resp.status}: {resp.body_text}")
    mode = obj.text("mode")
    if mode is None:
        raise RuntimeError(f"lease missing mode: {resp.body_text}")
    return LeaseResponse(
        mode=LeaseMode.from_wire(mode),
        url=obj.text("url"),
        stream_url=obj.text("stream_url"),
        sha256=obj.text("sha256"),
    )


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
        resp = _http_json_request(HttpMethod.POST, lease_url, token=token, timeout=20.0)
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
        return parse_lease(resp)


def _head_sha256(base: str, key: str, token: str | None) -> str | None:
    req = urllib.request.Request(
        f"{base}/v1/artifacts/{key.lstrip('/')}",
        method="HEAD",
        headers={"Authorization": f"Bearer {token}"} if token else {},
    )
    try:
        with urllib.request.urlopen(req, timeout=15.0) as resp:
            return resp.getheader("X-Artifact-Sha256")
    except Exception:
        return None


def _resolve_fetch_daemon_url(args: argparse.Namespace) -> str | None:
    if hasattr(args, "daemon_url"):
        return parse_optional_str(args.daemon_url)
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
    resolved_token = token if token is not None else parse_optional_str(getattr(args, "token", None))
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


def parse_purge_result(body_text: str) -> PurgePrefixResult:
    """Decode the counts under any of the names servers used; 0 when unreported."""
    try:
        obj = parse_json_object(body_text)
    except json.JSONDecodeError:
        obj = None
    if obj is None:
        return PurgePrefixResult(deleted=0, bytes_reclaimed=0)
    return PurgePrefixResult(
        deleted=obj.first_integer(
            "deleted", "deleted_r2_objects", "deleted_entries", "deleted_count"
        ),
        bytes_reclaimed=obj.first_integer("bytes_reclaimed", "reclaimed_bytes", "freed_bytes"),
    )


def purge_prefix(
    cache_url: str,
    prefix: str,
    token: str | None,
    timeout_s: float = 30.0,
) -> PurgePrefixResult:
    base = cache_url.rstrip("/")
    purge_url = f"{base}/v1/artifacts/prefix/{prefix.lstrip('/')}"
    resp = _http_json_request(HttpMethod.DELETE, purge_url, token=token, timeout=timeout_s)
    if not (200 <= resp.status < 300):
        raise RuntimeError(f"purge-prefix HTTP {resp.status}: {resp.body_text}")
    return parse_purge_result(resp.body_text)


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
