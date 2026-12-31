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
from dataclasses import dataclass, replace
from enum import Enum
from pathlib import Path
from typing import NamedTuple, Protocol

from clud._json_node import (
    JsonNode,
    encode_json,
    parse_json_text,
    parse_json_tree,
    parse_member,
    parse_text_member,
)
from clud._mcp_wire import (
    BoardNoteWire,
    CodexModelsWire,
    EmptyBoardReadWire,
    ErrorWire,
    ManagedModelsWire,
    ModelsWire,
    SessionErrorWire,
    StillRunningWire,
    UnreadableWire,
    WorktreeWarningWire,
    dump_payload,
)
from clud.backend_protocol import (
    Backend,
    BoardPage,
    DaemonEndpoint,
    HttpMethod,
    RepoLocation,
    RequestBody,
    SessionEvent,
    SessionRecord,
    UnreadableSession,
)

_HTTP_TIMEOUT = 20
_SUPPORTED_API_VERSION = "v1"
_VERSION_DIR_RE = re.compile(r"^v(\d+)\.(\d+)\.(\d+)")
_DEFAULT_WAIT_SECONDS = 300
BOARD_POLL_REARM_SECONDS = 120
_BUNDLED_CODEX_CHECKED_AT = "2026-12-15T00:00:00Z"


class _LogCtx(Protocol):
    async def info(self, data: str, /) -> None: ...


class SessionError(RuntimeError):
    """A session lifecycle call failed, carrying the handle when one exists."""

    def __init__(self, message: str, session_id: str = "") -> None:
        super().__init__(message)
        self.session_id = session_id

    def payload(self) -> SessionErrorWire:
        out: SessionErrorWire = {"error": str(self)}
        if self.session_id:
            out["session_id"] = self.session_id
        return out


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
    payload: JsonNode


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
    still_running: tuple[StillRunningWire, ...]
    unreadable: tuple[UnreadableWire, ...]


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
    error: ErrorWire | None


class CodexEffort(Enum):
    """Efforts the daemon accepts (``EffortLevel`` in ``provider_catalog.rs``)."""

    NONE = "none"
    LOW = "low"
    MEDIUM = "medium"
    HIGH = "high"
    XHIGH = "xhigh"
    MAX = "max"

    def to_wire(self) -> str:
        return self.value


def parse_codex_effort(text: str | None) -> CodexEffort | None:
    try:
        return CodexEffort(text)
    except ValueError:
        return None


_CODEX_FAMILY_DEFAULT_EFFORTS: dict[str, CodexEffort] = {
    "astra": CodexEffort.MEDIUM,
    "sol": CodexEffort.LOW,
    "terra": CodexEffort.MEDIUM,
    "luna": CodexEffort.MEDIUM,
}


class CodexDefaultsSource(Enum):
    BUILT_IN = "built_in"
    PUBLISHED_CACHE = "published_cache"
    SERVER_SETTINGS_CACHE = "server_settings_cache"

    def to_wire(self) -> str:
        return self.value


@dataclass(frozen=True)
class ModelFamily:
    """The model a family name currently resolves to."""

    name: str
    model: str


@dataclass(frozen=True)
class CodexExtract:
    """What one cache file says about Codex; unset fields mean "not stated"."""

    model: str = ""
    effort: CodexEffort | None = None
    families: tuple[ModelFamily, ...] = ()


@dataclass(frozen=True)
class CodexDefaults:
    model: str
    effort: CodexEffort
    source: CodexDefaultsSource


def build_argv(
    clud_bin: str, prompt: str, backend: Backend, model: str, extra_flags: str
) -> list[str]:
    """Assemble the clud argv for a prompt run."""
    argv = [clud_bin, "-p", prompt, f"--{backend.to_wire()}"]
    if model:
        argv.extend(("--model", model))
    if extra_flags:
        argv.extend(shlex.split(extra_flags))
    return argv


def run_api_info_cli_parse(stdout: bytes) -> DaemonEndpoint:
    return DaemonEndpoint.parse_discovery(parse_api_response(200, stdout.decode("utf-8")).payload)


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


def parse_api_response(status: int, raw: str, *, allow_error_wrap: bool = False) -> ApiResponse:
    if not raw:
        return ApiResponse(status, JsonNode())
    try:
        return ApiResponse(status, parse_json_text(raw))
    except json.JSONDecodeError:
        if allow_error_wrap:
            return ApiResponse(status, parse_json_tree(ErrorWire(error=raw)))
        raise


def http_json(
    endpoint: DaemonEndpoint,
    method: HttpMethod,
    path: str,
    body: RequestBody | None = None,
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
        data = encode_json(parse_json_tree(body)).encode()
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


@dataclass(frozen=True)
class WorktreeConflicts:
    """Other active agents the daemon found in the caller's worktree."""

    peers: tuple[str, ...]


def parse_worktree_conflicts(payload: JsonNode) -> WorktreeConflicts:
    conflicts = parse_member(payload, "conflicts")
    entries = conflicts.items if conflicts is not None and conflicts.items else ()
    return WorktreeConflicts(
        tuple(
            peer_id for entry in entries if (peer_id := parse_text_member(entry, "id")) is not None
        )
    )


def format_status_result(payload: JsonNode) -> str:
    """Attach an actionable warning when other active agents share the worktree."""
    peers = parse_worktree_conflicts(payload).peers
    if not peers:
        return dump_payload(payload)
    warning: WorktreeWarningWire = {
        "warning": f"active agent(s) already occupy this worktree: {', '.join(peers)}. "
        "Coordinate via board_post or work in a separate worktree before editing."
    }
    return dump_payload(payload.merged(parse_json_tree(warning)))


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


def bound_first_read(page: BoardPage, broadcast_cap: int) -> JsonNode:
    """Keep direct messages and cap initial broadcast replay."""
    limited = page.with_broadcast_limit(broadcast_cap)
    page, skipped = limited.page, limited.skipped
    if not skipped:
        return page.wire
    note: BoardNoteWire = {
        "skipped_broadcasts": skipped,
        "note": (
            f"{skipped} older broadcast message(s) withheld from this first read; "
            "they are still on the board. Call board_read(after=0) to replay the "
            "whole backlog."
        ),
    }
    return page.wire.merged(parse_json_tree(note))


def format_empty_board_read(
    payload: JsonNode, waited_s: float, budget: float, capped: bool
) -> JsonNode:
    """Annotate an empty `board_read` page with wait/re-arm guidance."""
    note = f"nothing on the board; waited {waited_s:.0f}s. " + (
        "Call board_read with wait_seconds instead of polling again: "
        f"wait_seconds={int(budget)} blocks until a message arrives."
        if budget
        else "If you are polling, call board_read(wait_seconds="
        f"{BOARD_POLL_REARM_SECONDS}) so one call covers the wait."
    )
    out: EmptyBoardReadWire = {
        "waited_s": waited_s,
        "next_wait_seconds": BOARD_POLL_REARM_SECONDS if not budget else int(budget),
        "note": note,
    }
    if capped:
        out["wait_seconds_capped_to"] = int(budget)
    return payload.merged(parse_json_tree(out))


def parse_model_families(node: JsonNode | None) -> tuple[ModelFamily, ...]:
    members = (node.members if node is not None else None) or {}
    return tuple(
        ModelFamily(name, val.scalar)
        for name, val in members.items()
        if isinstance(val.scalar, str)
    )


@dataclass(frozen=True)
class ProviderModels:
    """One backend's entry in the model catalog, relayed as is."""

    listed: JsonNode | None


def parse_provider_models(catalog: JsonNode, backend: Backend) -> ProviderModels:
    return ProviderModels(parse_member(catalog, backend.to_wire()))


def only_provider(catalog: JsonNode, backend: Backend) -> JsonNode:
    """The catalog cut down to ``backend``, with a note when it has no entry."""
    managed: ManagedModelsWire = {"note": "managed by harness default"}
    listed = parse_provider_models(catalog, backend).listed
    return parse_json_tree(
        {backend.to_wire(): parse_json_tree(managed) if listed is None else listed}
    )


def parse_manifest_codex(doc: JsonNode) -> CodexExtract:
    checked_at = parse_text_member(doc, "checked_at")
    if checked_at is None or checked_at < _BUNDLED_CODEX_CHECKED_AT:
        return CodexExtract()
    defaults = parse_member(doc, "defaults")
    codex = parse_member(defaults, "codex") if defaults is not None else None
    return CodexExtract(
        model=(parse_text_member(codex, "model") if codex is not None else None) or "",
        effort=parse_codex_effort(
            parse_text_member(codex, "effort") if codex is not None else None
        ),
        families=parse_model_families(parse_member(doc, "families")),
    )


def parse_server_settings_codex(doc: JsonNode) -> CodexExtract:
    sections = parse_member(doc, "sections")
    codex = parse_member(sections, "codex") if sections is not None else None
    if codex is None:
        return CodexExtract()
    return CodexExtract(
        model=parse_text_member(codex, "default_model") or "",
        effort=parse_codex_effort(parse_text_member(codex, "default_effort")),
        families=parse_model_families(parse_member(codex, "families")),
    )


def parse_json_file_wire(path: Path) -> JsonNode | None:
    """The JSON object in ``path``; ``None`` when unreadable or not an object."""
    try:
        doc = parse_json_text(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    return doc if doc.is_object else None


def apply_codex_cache(
    path: Path,
    extract: Callable[[JsonNode], CodexExtract],
    source: CodexDefaultsSource,
    defaults: CodexDefaults,
    families: dict[str, str],
) -> CodexDefaults:
    """Overlay one cache file on ``defaults`` and merge its ``families`` in place."""
    doc = parse_json_file_wire(path)
    if doc is None:
        return defaults
    found = extract(doc)
    families.update((family.name, family.model) for family in found.families)
    if found.model:
        defaults = replace(defaults, model=found.model, source=source)
    if found.effort:
        defaults = replace(defaults, effort=found.effort)
    return defaults


def cached_codex_models_fallback() -> ModelsWire:
    """Read server-updated Codex models from clud's local caches when talking to an older daemon."""
    cache = Path.home() / ".clud" / "cache"
    families: dict[str, str] = {
        "astra": "gpt-6.3-astra",
        "sol": "gpt-6.2-sol",
        "terra": "gpt-6.1-terra",
        "luna": "gpt-6-luna",
    }
    defaults = CodexDefaults("gpt-6.3-astra", CodexEffort.MEDIUM, CodexDefaultsSource.BUILT_IN)
    defaults = apply_codex_cache(
        cache / "models" / "manifest.json",
        parse_manifest_codex,
        CodexDefaultsSource.PUBLISHED_CACHE,
        defaults,
        families,
    )
    defaults = apply_codex_cache(
        cache / "server-settings" / "server-settings.json",
        parse_server_settings_codex,
        CodexDefaultsSource.SERVER_SETTINGS_CACHE,
        defaults,
        families,
    )
    source = defaults.source.to_wire()
    codex: CodexModelsWire = {
        "default_model": defaults.model,
        "default_effort": defaults.effort.to_wire(),
        "default_source": source,
        "families": families,
        "models": [
            {
                "id": wire_id,
                "cli_id": f"codex-{family}",
                "discovery_id": f"clud-claude-codex-{family}",
                "default": wire_id == defaults.model,
                "default_effort": (
                    defaults.effort
                    if wire_id == defaults.model
                    else _CODEX_FAMILY_DEFAULT_EFFORTS.get(family, CodexEffort.MEDIUM)
                ).to_wire(),
                "source": source,
            }
            for family, wire_id in families.items()
        ],
    }
    return {"codex": codex}
