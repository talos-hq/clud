"""Pure data models, HTTP JSON client, git-facts, and formatting helpers for mcp_server."""

from __future__ import annotations

import asyncio
import codecs
import hashlib
import json
import os
import re
import shlex
import shutil
import time
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import NamedTuple, Protocol

from clud import mcp_validate as v
from clud.backend_protocol import (
    Backend,
    BoardPage,
    DaemonEndpoint,
    HttpMethod,
    RepoLocation,
    SessionEvent,
    SessionRecord,
    UnreadableSession,
    WirePayload,
)

_HTTP_TIMEOUT = 20
_SUPPORTED_API_VERSION = "v1"
_VERSION_DIR_RE = re.compile(r"^v(\d+)\.(\d+)\.(\d+)")
_DEFAULT_WAIT_SECONDS = 300
BOARD_POLL_REARM_SECONDS = 120
_BUNDLED_CODEX_CHECKED_AT = "2026-12-15T00:00:00Z"
_CODEX_FAMILY_DEFAULT_EFFORTS: dict[str, str] = {
    "astra": "medium",
    "sol": "low",
    "terra": "medium",
    "luna": "medium",
}


class _LogCtx(Protocol):
    async def info(self, data: str, /) -> object: ...


class SessionError(RuntimeError):
    """A session lifecycle call failed, carrying the handle when one exists."""

    def __init__(self, message: str, session_id: str = "") -> None:
        super().__init__(message)
        self.session_id = session_id

    def payload(self) -> WirePayload:
        out = WirePayload({"error": str(self)})
        if self.session_id:
            out["session_id"] = self.session_id
        return v.normalize(out)


def dump_payload(payload: object) -> str:
    """Serialize a tool result in the ``{ok, code, message, fix}`` shape."""
    normalized: object = v.normalize(WirePayload(payload)) if isinstance(payload, dict) else payload
    try:
        return json.dumps(normalized, indent=2, default=str)
    except (TypeError, ValueError):
        return json.dumps({"error": "result was not JSON-serializable"})


class ProtocolIncompatibleError(RuntimeError):
    """The running daemon speaks an HTTP API version this bridge cannot drive."""


def is_daemon_version_skew(err_text: str) -> bool:
    """Whether ``clud daemon api-info`` failed because the live daemon is newer."""
    lowered = err_text.lower()
    return "newer than this clud" in lowered or "cannot compare" in lowered


def is_antigravity_subcommand_error(err_text: str) -> bool:
    """Whether ``clud daemon api-info`` failed on a saved Antigravity default."""
    return "antigravity cannot be combined" in err_text.lower()


class ProcOutput(NamedTuple):
    stdout: bytes
    stderr: bytes


async def communicate_bounded(proc: asyncio.subprocess.Process, timeout: float) -> ProcOutput:
    """Await ``proc.communicate()`` with a hard timeout, reaping the child on expiry."""
    try:
        stdout, stderr = await asyncio.wait_for(proc.communicate(), timeout=timeout)
    except asyncio.TimeoutError:
        try:
            proc.kill()
        except ProcessLookupError:
            pass
        await proc.wait()
        raise
    return ProcOutput(stdout, stderr)


@dataclass(frozen=True)
class ApiDiscoveryResult:
    endpoint: DaemonEndpoint | None
    error: str = ""


@dataclass(frozen=True, order=True)
class SemverKey:
    major: int
    minor: int
    patch: int


@dataclass(frozen=True)
class ApiResponse:
    status: int
    payload: object


@dataclass(frozen=True)
class StartedTurn:
    session_id: str
    turn_id: str


@dataclass(frozen=True)
class TurnWaitResult:
    record: SessionRecord
    waited_s: float


@dataclass(frozen=True)
class PolledSession:
    session_id: str
    record: SessionRecord | UnreadableSession


@dataclass(frozen=True)
class WaitAnyResult:
    records: tuple[PolledSession, ...]
    waited_s: float


@dataclass(frozen=True)
class WaitAnyPartition:
    sealed: tuple[str, ...]
    still_running: tuple[WirePayload, ...]
    unreadable: tuple[WirePayload, ...]


@dataclass(frozen=True)
class ResolvedStart:
    endpoint: DaemonEndpoint
    session_id: str
    turn_id: str


@dataclass(frozen=True)
class CursorState:
    cursor: int
    first_read_done: bool


@dataclass(frozen=True)
class GitDirInfo:
    worktree_root: Path
    git_dir: Path


@dataclass(frozen=True)
class StatusLocation:
    parent: str | None
    reported_cwd: str | None
    probe_cwd: str


@dataclass(frozen=True)
class BoardPollResult:
    page: BoardPage | None
    error: WirePayload | None


@dataclass(frozen=True)
class CodexExtract:
    section: WirePayload | None
    families: object


def build_argv(clud_bin: str, prompt: str, backend: str, model: str, extra_flags: str) -> list[str]:
    """Assemble the clud argv for a prompt run."""
    argv = [clud_bin, "-p", prompt]
    try:
        parsed_backend = Backend.from_wire(backend)
    except ValueError:
        parsed_backend = None
    if parsed_backend is Backend.CODEX:
        argv.append("--codex")
    elif parsed_backend is Backend.CLAUDE:
        argv.append("--claude")
    elif parsed_backend is Backend.ANTIGRAVITY:
        argv.append("--antigravity")
    if model:
        argv.extend(("--model", model))
    if extra_flags:
        argv.extend(shlex.split(extra_flags))
    return argv


def run_api_info_cli_parse(stdout: bytes) -> DaemonEndpoint:
    return DaemonEndpoint.from_discovery(parse_api_response(200, stdout.decode("utf-8")).payload)


async def run_api_info_cli(clud_bin: str, *extra_args: str, timeout: float) -> ApiDiscoveryResult:
    """Invoke ``<clud_bin> [*extra_args] daemon api-info --json``."""
    try:
        proc = await asyncio.create_subprocess_exec(
            clud_bin,
            *extra_args,
            "daemon",
            "api-info",
            "--json",
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
    except FileNotFoundError:
        return ApiDiscoveryResult(None, f"clud binary '{clud_bin}' not found")
    try:
        out, err = await communicate_bounded(proc, timeout)
    except asyncio.TimeoutError:
        return ApiDiscoveryResult(
            None,
            f"clud daemon api-info timed out after {int(timeout)}s",
        )
    if proc.returncode != 0:
        return ApiDiscoveryResult(None, err.decode("utf-8", "replace").strip())
    try:
        return ApiDiscoveryResult(run_api_info_cli_parse(out))
    except (ValueError, UnicodeError) as exc:
        raise RuntimeError(f"unexpected api-info payload: {exc}") from exc


def resolve_cwd(raw: str, default: str) -> str:
    """Expand ``~``/env vars and make a cwd absolute (relative to the bridge's cwd)."""
    value = (raw or "").strip()
    if not value:
        return default
    value = os.path.expandvars(os.path.expanduser(value))
    if not os.path.isabs(value):
        value = os.path.join(os.getcwd(), value)
    return os.path.normpath(value)


async def stream_and_capture(
    proc: asyncio.subprocess.Process,
    ctx: _LogCtx,
    *,
    result_char_cap: int = 1_000_000,
    log_line_cap: int = 2_000,
) -> str:
    """Pump stdout+stderr to the client and accumulate the full transcript."""
    parts: list[str] = []
    total = 0
    log_count = 0

    async def _pump(stream: asyncio.StreamReader | None, label: str) -> None:
        nonlocal total, log_count
        if stream is None:
            return
        decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")
        carry = ""
        logging_active = True
        while True:
            chunk = await stream.read(8192)
            text = decoder.decode(chunk, final=not chunk)
            if total < result_char_cap:
                parts.append(text)
                total += len(text)
            carry += text
            lines = carry.split("\n")
            carry = "" if not chunk else lines.pop()
            for line in lines:
                if not logging_active or log_count >= log_line_cap or not line.strip():
                    continue
                log_count += 1
                try:
                    await ctx.info(f"[{label}] {line.rstrip()}")
                except Exception:
                    logging_active = False
            if not chunk:
                break

    await asyncio.gather(_pump(proc.stdout, "stdout"), _pump(proc.stderr, "stderr"))
    return "".join(parts)[:result_char_cap]


def version_dir_sort_key(name: str) -> SemverKey:
    match = _VERSION_DIR_RE.match(name)
    if not match:
        return SemverKey(0, 0, 0)
    return SemverKey(int(match.group(1)), int(match.group(2)), int(match.group(3)))


def resolved_path_str(raw: str) -> str:
    found = shutil.which(raw) or raw
    try:
        return str(Path(found).resolve())
    except OSError:
        return found


def candidate_clud_bins(exclude: str, daemon_state_dir: Path) -> list[str]:
    """Installed ``clud`` executables to try when ``CLUD_BIN`` is unset."""
    from clud.platforms import exe_name as platform_exe_name

    exe_name = platform_exe_name("clud")
    paths: list[Path] = []
    versions_dir = daemon_state_dir / "versions"
    if versions_dir.is_dir():
        try:
            entries = sorted(
                (entry for entry in versions_dir.iterdir() if entry.is_dir()),
                key=lambda entry: (version_dir_sort_key(entry.name), entry.name),
                reverse=True,
            )
            paths.extend(entry / "image" / exe_name for entry in entries)
        except OSError:
            pass
    home = Path.home()
    paths.extend((home / ".local" / "bin" / exe_name, home / ".cargo" / "bin" / exe_name))
    seen = {resolved_path_str(exclude)}
    candidates: list[str] = []
    for path in paths:
        if not path.is_file():
            continue
        resolved = resolved_path_str(str(path))
        if resolved in seen:
            continue
        seen.add(resolved)
        candidates.append(str(path))
    return candidates


def allow_state_dir_fallback(cli_err: str, explicit_bin: bool, explicit_state_dir: bool) -> bool:
    """Whether CLI failure may fall back to reading ``daemon.json`` directly."""
    return (
        is_daemon_version_skew(cli_err)
        or is_antigravity_subcommand_error(cli_err)
        or explicit_state_dir
        or not explicit_bin
    )


# pyrighter: edge
def parse_api_response(status: int, raw: str, *, allow_error_wrap: bool = False) -> ApiResponse:
    if not raw:
        return ApiResponse(status, None)
    try:
        return ApiResponse(status, json.loads(raw))
    except json.JSONDecodeError:
        if allow_error_wrap:
            return ApiResponse(status, WirePayload({"error": raw}))
        raise


def http_json(
    endpoint: DaemonEndpoint,
    method: HttpMethod,
    path: str,
    body: object = None,
    headers: Mapping[str, str] | None = None,
    *,
    timeout: float = _HTTP_TIMEOUT,
) -> ApiResponse:
    """Blocking JSON HTTP call against the loopback daemon API."""
    req = urllib.request.Request(endpoint.base_url + path, method=method.to_wire())
    req.add_header("Authorization", "Bearer " + endpoint.token)
    for name, value in (headers or {}).items():
        req.add_header(name, value)
    data = None
    if body is not None:
        req.add_header("Content-Type", "application/json")
        data = json.dumps(body).encode()
    try:
        with urllib.request.urlopen(req, data=data, timeout=timeout) as resp:
            raw = resp.read().decode()
            return parse_api_response(resp.status, raw)
    except urllib.error.HTTPError as exc:
        raw = exc.read().decode()
        return parse_api_response(exc.code, raw, allow_error_wrap=True)


def describe_exc(exc: BaseException) -> str:
    """``TypeName: message``; never empty even when ``str(exc)`` is."""
    reason = getattr(exc, "reason", None)
    text = str(reason if reason is not None else exc).strip()
    return f"{type(exc).__name__}: {text}" if text else type(exc).__name__


def append_fragment(deduped: list[str], part: str) -> None:
    if part and (not deduped or deduped[-1].strip() != part.strip()):
        deduped.append(part)


def flush_deltas(deduped: list[str], pending: list[str]) -> None:
    if not pending:
        return
    combined = "".join(pending)
    pending.clear()
    append_fragment(deduped, combined)


def extract_text(events: tuple[SessionEvent, ...]) -> str:
    """Best-effort plain-text answer assembled from normalised backend events."""
    turns_with_result = {
        event.turn_id
        for event in events
        if event.result is not None and event.result.response is not None
    }
    deduped: list[str] = []
    pending_deltas: list[str] = []
    pending_turn: str | None = None
    for event in events:
        delta = None if event.turn_id in turns_with_result else event.antigravity_text_delta()
        if delta is not None:
            if pending_deltas and pending_turn != event.turn_id:
                flush_deltas(deduped, pending_deltas)
            pending_turn = event.turn_id
            pending_deltas.append(delta)
            continue
        flush_deltas(deduped, pending_deltas)
        for part in event.text_fragments():
            append_fragment(deduped, part)
    flush_deltas(deduped, pending_deltas)
    return "\n".join(deduped).strip()


def elapsed_s(record: SessionRecord, turn_id: str = "") -> float:
    """Seconds from session creation until the requested turn completes."""
    if record.created_at_ms is None:
        return 0.0
    turn = record.turn(turn_id)
    completed = turn.completed_at_ms if turn else None
    end_ms = completed if completed is not None else time.time() * 1000
    return max(0.0, (end_ms - record.created_at_ms) / 1000)


def default_client_msg_id(session_id: str, message: str) -> str:
    """Stable id for one (session, message) pair, so a retried call dedupes."""
    digest = hashlib.sha256(f"{session_id}\n{message}".encode()).hexdigest()[:16]
    return f"mcp-{digest}"


def github_slug(url: str) -> str:
    """``owner/repo`` from an https or ssh GitHub remote URL, else ``""``."""
    _, sep, rest = url.strip().partition("github.com")
    if not sep:
        return ""
    rest = rest.lstrip(":/").rstrip("/")
    rest = rest.removesuffix(".git")
    parts = rest.split("/")
    return rest if len(parts) == 2 and all(parts) else ""


def find_worktree_and_git_dir(cwd: str) -> GitDirInfo | None:
    """Worktree root and git_dir for the checkout containing ``cwd``."""
    here = Path(cwd).resolve()
    for root in (here, *here.parents):
        dot_git = root / ".git"
        if dot_git.is_dir():
            return GitDirInfo(root, dot_git)
        if dot_git.is_file():
            pointer = dot_git.read_text(encoding="utf-8").strip()
            if not pointer.startswith("gitdir:"):
                return None
            target = pointer.removeprefix("gitdir:").strip()
            if not target:
                return None
            return GitDirInfo(root, (root / target).resolve())
    return None


def origin_slug(config_text: str) -> str:
    """GitHub slug of ``[remote "origin"]`` in a git config file's text."""
    in_origin = False
    for raw in config_text.splitlines():
        line = raw.strip()
        if line.startswith("["):
            in_origin = line.replace(" ", "") == '[remote"origin"]'
        elif in_origin and line.startswith("url"):
            return github_slug(line.partition("=")[2])
    return ""


def git_facts(cwd: str) -> RepoLocation:
    """``{"repo", "branch", "worktree"}`` for ``cwd``, read from ``.git`` files."""
    branch = None
    repo = None
    worktree = None
    try:
        found = find_worktree_and_git_dir(cwd)
        if found is None:
            return RepoLocation(repo, branch, worktree)
        root, git_dir = found.worktree_root, found.git_dir
        worktree = str(root)
        head = (git_dir / "HEAD").read_text(encoding="utf-8").strip()
        if head.startswith("ref: refs/heads/"):
            branch = head.removeprefix("ref: refs/heads/")
        common = git_dir
        if (git_dir / "commondir").is_file():
            pointer = (git_dir / "commondir").read_text(encoding="utf-8").strip()
            common = (git_dir / pointer).resolve()
        slug = origin_slug((common / "config").read_text(encoding="utf-8"))
        if slug:
            repo = slug
    except OSError:
        pass
    return RepoLocation(repo, branch, worktree)


def normalize_optional_cwd(cwd: str) -> str:
    """Resolve a non-empty relative or ``~``-prefixed path against bridge cwd."""
    cleaned = cwd.strip()
    if not cleaned:
        return ""
    return resolve_cwd(cleaned, os.getcwd())


# pyrighter: edge
def format_status_result(payload: object) -> str:
    """Attach an actionable warning when other active agents share the worktree."""
    if isinstance(payload, dict):
        wire = WirePayload(payload)
        conflicts = wire.get("conflicts")
        if isinstance(conflicts, list) and conflicts:
            peers: list[str] = []
            for entry in conflicts:
                if isinstance(entry, dict):
                    peer_id = WirePayload(entry).get("id")
                    if isinstance(peer_id, str):
                        peers.append(peer_id)
            if peers:
                wire["warning"] = (
                    f"active agent(s) already occupy this worktree: {', '.join(peers)}. "
                    "Coordinate via board_post or work in a separate worktree before editing."
                )
        return dump_payload(wire)
    return dump_payload(payload)


def board_query(
    *,
    parent: str = "",
    repo: str = "",
    cwd: str = "",
    active_only: bool = False,
) -> str:
    params: dict[str, str] = {}
    if parent:
        params["parent"] = parent
    if repo:
        params["repo"] = repo
    if cwd:
        params["cwd"] = normalize_optional_cwd(cwd)
    if active_only:
        params["active_only"] = "true"
    return ("?" + urllib.parse.urlencode(params)) if params else ""


def bound_first_read(page: BoardPage, broadcast_cap: int) -> WirePayload:
    """Keep direct messages and cap initial broadcast replay."""
    limited = page.with_broadcast_limit(broadcast_cap)
    page, skipped = limited.page, limited.skipped
    if not skipped:
        return page.wire
    return WirePayload(
        {
            **page.wire,
            "skipped_broadcasts": skipped,
            "note": (
                f"{skipped} older broadcast message(s) withheld from this first read; "
                "they are still on the board. Call board_read(after=0) to replay the "
                "whole backlog."
            ),
        }
    )


def dump_page(payload: object) -> str:
    """Serialize a board page without indentation."""
    normalized: object = v.normalize(WirePayload(payload)) if isinstance(payload, dict) else payload
    try:
        return json.dumps(normalized, separators=(",", ":"), default=str)
    except (TypeError, ValueError):
        return json.dumps({"error": "result was not JSON-serializable"})


def format_empty_board_read(
    payload: WirePayload, waited_s: float, budget: float, capped: bool
) -> WirePayload:
    """Annotate an empty `board_read` page with wait/re-arm guidance."""
    note = f"nothing on the board; waited {waited_s:.0f}s. " + (
        "Call board_read with wait_seconds instead of polling again: "
        f"wait_seconds={int(budget)} blocks until a message arrives."
        if budget
        else "If you are polling, call board_read(wait_seconds="
        f"{BOARD_POLL_REARM_SECONDS}) so one call covers the wait."
    )
    out = WirePayload(
        {
            **payload,
            "waited_s": waited_s,
            "next_wait_seconds": BOARD_POLL_REARM_SECONDS if not budget else int(budget),
            "note": note,
        }
    )
    if capped:
        out["wait_seconds_capped_to"] = int(budget)
    return out


def merge_str_map(target: dict[str, str], raw: object) -> None:
    if not isinstance(raw, dict):
        return
    for key, val in raw.items():
        if isinstance(key, str) and isinstance(val, str):
            target[key] = val


# pyrighter: edge
def parse_manifest_codex(doc: WirePayload) -> CodexExtract:
    checked_at = doc.get("checked_at")
    if not isinstance(checked_at, str) or checked_at < _BUNDLED_CODEX_CHECKED_AT:
        return CodexExtract(None, None)
    defaults = doc.get("defaults")
    codex_default = WirePayload(defaults).get("codex") if isinstance(defaults, dict) else None
    section = WirePayload(codex_default) if isinstance(codex_default, dict) else None
    return CodexExtract(section, doc.get("families"))


# pyrighter: edge
def parse_server_settings_codex(doc: WirePayload) -> CodexExtract:
    sections = doc.get("sections")
    if not isinstance(sections, dict):
        return CodexExtract(None, None)
    codex = WirePayload(sections).get("codex")
    if not isinstance(codex, dict):
        return CodexExtract(None, None)
    codex_wire = WirePayload(codex)
    return CodexExtract(codex_wire, codex_wire.get("families"))


# pyrighter: edge
def parse_json_file_wire(path: Path) -> WirePayload | None:
    try:
        doc = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    return WirePayload(doc) if isinstance(doc, dict) else None


def apply_codex_cache(
    path: Path,
    *,
    extract_section: Callable[[WirePayload], CodexExtract],
    model_key: str,
    effort_key: str,
    source_name: str,
    state: WirePayload,
    families: dict[str, str],
) -> None:
    doc = parse_json_file_wire(path)
    if doc is None:
        return
    extracted = extract_section(doc)
    section, fam_map = extracted.section, extracted.families
    merge_str_map(families, fam_map)
    if section is None:
        return
    model = section.get(model_key)
    if isinstance(model, str) and model:
        state["default_model"] = model
        state["source"] = source_name
    effort = section.get(effort_key)
    if isinstance(effort, str) and effort:
        state["default_effort"] = effort


def cached_codex_models_fallback() -> WirePayload:
    """Read server-updated Codex models from clud's local caches when talking to an older daemon."""
    home = Path.home()
    families: dict[str, str] = {
        "astra": "gpt-6.3-astra",
        "sol": "gpt-6.2-sol",
        "terra": "gpt-6.1-terra",
        "luna": "gpt-6-luna",
    }
    state = WirePayload(
        {
            "default_model": "gpt-6.3-astra",
            "default_effort": "medium",
            "source": "built_in",
        }
    )
    apply_codex_cache(
        home / ".clud" / "cache" / "models" / "manifest.json",
        extract_section=parse_manifest_codex,
        model_key="model",
        effort_key="effort",
        source_name="published_cache",
        state=state,
        families=families,
    )
    apply_codex_cache(
        home / ".clud" / "cache" / "server-settings" / "server-settings.json",
        extract_section=parse_server_settings_codex,
        model_key="default_model",
        effort_key="default_effort",
        source_name="server_settings_cache",
        state=state,
        families=families,
    )
    default_model = str(state["default_model"])
    default_effort = str(state["default_effort"])
    source = str(state["source"])
    models = [
        WirePayload(
            {
                "id": wire_id,
                "cli_id": f"codex-{family}",
                "discovery_id": f"clud-claude-codex-{family}",
                "default": wire_id == default_model,
                "default_effort": (
                    default_effort
                    if wire_id == default_model
                    else _CODEX_FAMILY_DEFAULT_EFFORTS.get(family, "medium")
                ),
                "source": source,
            }
        )
        for family, wire_id in families.items()
    ]
    return WirePayload(
        {
            "codex": WirePayload(
                {
                    "default_model": default_model,
                    "default_effort": default_effort,
                    "default_source": source,
                    "families": families,
                    "models": models,
                }
            )
        }
    )
