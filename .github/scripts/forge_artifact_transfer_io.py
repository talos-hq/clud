#!/usr/bin/env python
# pyright: strict, reportMissingTypeStubs=none
"""Types, redaction, tar/SHA-256, HTTP I/O, and CLI parser for forge_artifact_transfer."""

from __future__ import annotations

import argparse
import hashlib
import http.client
import os
import re
import ssl
import sys
import tarfile
import time
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Callable, Iterable, Sequence
from dataclasses import dataclass
from email.message import Message
from enum import Enum
from pathlib import Path
from typing import Any, Protocol

CHUNK_SIZE = 64 * 1024
HTTP_READ_TIMEOUT_SECS = 45.0


class HttpScheme(Enum):
    HTTP = "http"
    HTTPS = "https"


def parse_http_scheme(raw: str) -> HttpScheme:
    return HttpScheme.HTTPS if raw.lower() == "https" else HttpScheme.HTTP


def parse_handoff_mode(
    via: str | None, raw_mode: str | None, default_mode: TransferMode
) -> TransferMode:
    if via in ("direct_r2", "direct-r2") or raw_mode in ("direct_r2", "direct-r2"):
        return TransferMode.DIRECT_R2
    if via == "daemon":
        return TransferMode.DAEMON
    if via in ("direct_upload", "direct"):
        return TransferMode.DIRECT
    return default_mode


def parse_default_transfer_mode(default_mode: TransferMode | str) -> TransferMode:
    if isinstance(default_mode, TransferMode):
        return default_mode
    return TransferMode.DAEMON if default_mode == "daemon" else TransferMode.DIRECT


def parse_fetch_mode(raw_mode: str | None) -> TransferMode:
    if raw_mode in ("r2_direct", "redirect_r2", "redirect-r2"):
        return TransferMode.REDIRECT_R2
    if raw_mode in ("stream_lease", "stream_spool", "stream-spool"):
        return TransferMode.STREAM_SPOOL
    if raw_mode in ("local_lan", "local-lan"):
        return TransferMode.LOCAL_LAN
    return TransferMode.REDIRECT_R2


VALID_PRIORITIES = ("high", "normal", "low")
DEFAULT_PRIORITY = "normal"
VALID_COMPRESS_MODES = ("auto", "zstd", "none")
DEFAULT_COMPRESS = "auto"

_FO1_TOKEN_RE = re.compile(r"\bfo1\.[A-Za-z0-9._~+/=-]+")
_BEARER_TOKEN_RE = re.compile(r"(?i)(Bearer\s+)([^\s\"',;]+)")
_TOKEN_EQ_FLAG_RE = re.compile(r"(--token=)([^\s\"']+)")
_TOKEN_SP_FLAG_RE = re.compile(r"(--token\s+)([^\s\"']+)")
_AMZ_SIG_RE = re.compile(r"(X-Amz-(?:Signature|Credential|Security-Token)=)([^&\s\"']+)")
_CONTENT_RANGE_RE = re.compile(r"^bytes\s+(\d+)-(\d+)/(\d+|\*)$", re.IGNORECASE)
_NATIVE_NOT_FOUND_RE = re.compile(r"not_found|\b(?:http|status)\s+404\b", re.IGNORECASE)


class ByteHasher(Protocol):
    def update(self, data: bytes, /) -> None: ...
    def hexdigest(self) -> str: ...


class HttpMethod(Enum):
    GET = "GET"
    POST = "POST"
    DELETE = "DELETE"

    def to_wire(self) -> str:
        return self.value


@dataclass(frozen=True)
class ContentRange:
    start: int | None
    total: int | None


@dataclass(frozen=True)
class ResumableTarget:
    append: bool
    resp_len: int | None


@dataclass
class ResumableState:
    offset: int
    hasher: ByteHasher
    expected_total: int | None = None

def redact_secrets(text: str, *, extra_secrets: Iterable[str] = ()) -> str:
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


def redact_cmd(argv: Sequence[str], *, extra_secrets: Iterable[str] = ()) -> list[str]:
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
            redacted.append(redact_secrets(item, extra_secrets=extra_secrets))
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


def open_http_conn(parsed: urllib.parse.ParseResult, timeout: float) -> http.client.HTTPConnection:
    host = parsed.hostname or "127.0.0.1"
    if parse_http_scheme(parsed.scheme) is HttpScheme.HTTPS:
        port = parsed.port or 443
        return http.client.HTTPSConnection(
            host, port, timeout=timeout, context=ssl.create_default_context()
        )
    port = parsed.port or 80
    return http.client.HTTPConnection(host, port, timeout=timeout)


def http_json_request(
    method: HttpMethod,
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
    req = urllib.request.Request(url, data=data, method=method.to_wire(), headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", "replace")
            return HttpResponse(status=resp.status, body_text=raw)
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8", "replace")
        return HttpResponse(status=e.code, body_text=raw)

def stream_put_file(
    url: str,
    tar_path: Path,
    headers: dict[str, str],
    timeout: float,
) -> HttpResponse:
    parsed = urllib.parse.urlparse(url)
    conn = open_http_conn(parsed, timeout=timeout)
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

class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(  # pyright: ignore[reportIncompatibleMethodOverride]
        self,
        req: urllib.request.Request,
        fp: Any,
        code: int,
        msg: str,
        headers: Any,
        newurl: str,
    ) -> None:
        return None


def _header_value(headers: Message | None, name: str) -> str | None:
    if headers is None:
        return None
    raw = headers.get(name)
    return raw if isinstance(raw, str) else None


def _parse_content_length(headers: Message | None) -> int | None:
    raw = _header_value(headers, "Content-Length")
    if raw is None:
        return None
    try:
        value = int(raw.strip())
    except ValueError:
        return None
    return value if value >= 0 else None


def _parse_content_range_start_total(header: object) -> ContentRange:
    if not isinstance(header, str):
        return ContentRange(start=None, total=None)
    match = _CONTENT_RANGE_RE.match(header.strip())
    if match is None:
        return ContentRange(start=None, total=None)
    start = int(match.group(1))
    total_raw = match.group(3)
    total = int(total_raw) if total_raw != "*" else None
    return ContentRange(start=start, total=total)


def _prepare_resumable_target(
    resp: Any,
    state: ResumableState,
) -> ResumableTarget:
    status = getattr(resp, "status", 200)
    headers: Message | None = getattr(resp, "headers", None)
    resp_len = _parse_content_length(headers)
    if state.offset > 0 and status == 206:
        raw_cr = _header_value(headers, "Content-Range")
        cr = _parse_content_range_start_total(raw_cr)
        if cr.start is not None and cr.start != state.offset:
            raise RuntimeError(f"unexpected Content-Range {raw_cr!r} for offset {state.offset}")
        if cr.total is not None:
            state.expected_total = cr.total
        return ResumableTarget(append=True, resp_len=resp_len)
    state.offset = 0
    state.hasher = hashlib.sha256()
    if resp_len is not None:
        state.expected_total = resp_len
    return ResumableTarget(append=False, resp_len=resp_len)


def _read_resumable_body(resp: Any, dest_file: Path, state: ResumableState) -> None:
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
        detail = redact_secrets(e.read().decode("utf-8", "replace"))
        raise RuntimeError(f"stream download HTTP {e.code}: {detail}") from e


def stream_download(
    url: str,
    dest_file: Path,
    token: str | None,
    max_retries: int = 5,
    *,
    timeout_s: float = HTTP_READ_TIMEOUT_SECS,
) -> DownloadResult:
    state = ResumableState(offset=0, hasher=hashlib.sha256())
    opener = urllib.request.build_opener(NoRedirect())
    attempts = 0
    while True:
        try:
            attempt = _open_stream_once(opener, url, token, state.offset, timeout_s=timeout_s)
            if attempt.redirect_url is not None:
                return download_plain(attempt.redirect_url, dest_file, timeout_s=timeout_s)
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


def download_plain_once(
    url: str,
    dest_file: Path,
    state: ResumableState,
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
    state: ResumableState,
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


def download_plain(
    url: str,
    dest_file: Path,
    *,
    max_attempts: int = 5,
    initial_backoff_s: float = 0.5,
    timeout_s: float = HTTP_READ_TIMEOUT_SECS,
) -> DownloadResult:
    attempts = max(1, max_attempts)
    state = ResumableState(offset=0, hasher=hashlib.sha256())
    for attempt in range(attempts):
        try:
            return download_plain_once(url, dest_file, state, timeout_s=timeout_s)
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

def build_parser(
    *,
    default_daemon_url: str | None,
    env_get: Callable[[str], str | None],
) -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Forge CI streaming artifact cache client")
    sub = parser.add_subparsers(dest="cmd", required=True)
    default_cache_url = env_get("FORGE_ARTIFACT_CACHE_URL") or "https://artifacts.forge-ci.com"

    p_ho = sub.add_parser("handoff")
    p_ho.add_argument("--key", required=True)
    p_ho.add_argument("--path", dest="paths", action="append", required=True)
    p_ho.add_argument("--base-dir")
    p_ho.add_argument("--daemon-url", default=default_daemon_url)
    p_ho.add_argument("--cache-url", default=default_cache_url)
    p_ho.add_argument("--token", default=env_get("FORGE_ARTIFACT_UPLOAD_TOKEN"))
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
    p_fe.add_argument("--daemon-url", default=default_daemon_url)
    p_fe.add_argument("--cache-url", default=default_cache_url)
    p_fe.add_argument("--token", default=env_get("FORGE_ARTIFACT_DOWNLOAD_TOKEN"))
    p_fe.add_argument("--oidc", action="store_true")
    p_fe.add_argument("--wait-secs", type=int, default=90)
    p_fe.add_argument("--force-python", action="store_true")

    p_purge = sub.add_parser("purge-prefix")
    p_purge.add_argument("--cache-url", default=default_cache_url)
    p_purge.add_argument("--prefix", required=True)
    p_purge.add_argument(
        "--token",
        default=(env_get("FORGE_ARTIFACT_PURGE_TOKEN") or env_get("FORGE_ARTIFACT_UPLOAD_TOKEN")),
    )
    p_purge.add_argument("--oidc", action="store_true")
    p_purge.add_argument("--best-effort", action="store_true")
    return parser
