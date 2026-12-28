"""MCP bridge exposing the `clud` agent harness to MCP clients (e.g. Hermes Agent).

Runs as a stdio MCP server. It exposes three families of tools:

* ``run`` / ``dry_run`` — launch ``clud -p <prompt>`` as a child process and
  stream its output back (the original blocking surface).
* ``serve_start`` / ``serve_status`` / ``serve_stop`` — expose a local
  Anthropic-compatible Claude/Codex API gateway for clients such as Hermes.
* ``session_*`` — drive clud's durable ``/v1/sessions`` daemon API as an
  explicit session handle: create + submit a turn and get a ``session_id``
  back immediately, then probe, collect, wait on, or kill that session.

Why the session surface exists: a client-imposed tool-call deadline (Hermes
abandons a tool call after ``timeouts.tools.sequential_call``, 420 s by
default) cuts the *wait*, not the work. With ``run`` the caller loses the
handle while clud keeps going. With ``session_start`` the daemon — not the MCP
call — owns the run, so the id is a durable handle: probe it later, and a
caller that wants a synchronous answer can still block via ``session_wait``,
which returns the moment the turn seals instead of erroring at a deadline.

Process execution uses :mod:`asyncio` subprocess primitives (never the blocking
``subprocess`` module) so clud's stdout/stderr stream back incrementally without
a blocking read — the same non-blocking-streaming rationale that clud's
``running-process`` rule encodes for its own process tree.
"""

from __future__ import annotations

import asyncio
import codecs
import hashlib
import http.client
import json
import logging
import os
import re
import secrets
import shlex
import shutil
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from contextlib import asynccontextmanager
from dataclasses import dataclass
from pathlib import Path
from typing import NamedTuple

import anyio
from mcp.server.mcpserver import MCPServer
from mcp.server.mcpserver.context import Context
from mcp.server.session import ServerSession

from clud import mcp_validate as v
from clud.backend_protocol import (
    AgentCard,
    AgentUpdate,
    ApiError,
    Backend,
    BoardPage,
    BoardPost,
    CollectedEvents,
    CreatedSession,
    CreateSession,
    DaemonEndpoint,
    EventPage,
    HttpMethod,
    InjectionKind,
    InjectionReply,
    InjectTurn,
    RepoLocation,
    SessionEvent,
    SessionRecord,
    SubmittedTurn,
    SubmitTurn,
    TurnState,
    UnreadableSession,
    WirePayload,
)
from clud.serve_mcp import GatewayManager

#: Upper bound on harness output returned to the client, in characters. Hermes'
#: own MCP client hard-caps a single result at 2,000,000 chars; stay well under
#: it. Log notifications are additionally capped so a chatty harness cannot
#: flood the client's log stream.
_RESULT_CHAR_CAP = 1_000_000
_LOG_LINE_CAP = 2_000

_logger = logging.getLogger(__name__)
_gateway = GatewayManager()


@asynccontextmanager
async def _gateway_lifespan(app):
    del app
    try:
        yield {}
    finally:
        with anyio.CancelScope(shield=True):
            await _release_fallback_board_lease()
            await _gateway.stop()


server = MCPServer(
    name="clud",
    title="clud — agent harness runner and local model gateway",
    lifespan=_gateway_lifespan,
    instructions=(
        "To delegate work to a Codex (OpenAI), Claude, or Antigravity sub-agent, "
        'call session_start with backend="codex", backend="claude", or '
        'backend="antigravity" and a self-contained prompt and cwd, then '
        "session_wait or session_result for its result. Use run for short blocking "
        "jobs. Pass model to pick a specific model, or call list_models to inspect "
        "the current server-updated defaults (including Codex Astra 6.3). Read the "
        "board with board_read "
        "— pass wait_seconds instead of polling, it blocks until a message arrives "
        "— for messages from clud, Hermes or other agents, and answer with "
        "board_post. To steer a running session_start session without restarting "
        'it, call session_inject (kind="directive" replaces the earlier directive; '
        'kind="note" only informs). '
        "When you own more than one child session, prefer session_wait_any with the "
        "whole set of session_ids over one session_wait per child: it returns as soon "
        "as any child seals and reports the rest by id in the same bounded payload."
    ),
    description=(
        "Run the clud agent harness (Claude Code / Codex / Antigravity in YOLO mode) on a "
        "prompt — either as a blocking child process, or as a durable session "
        "you can probe, wait on, and collect. Discover and manage local Claude/Codex "
        "Anthropic Messages endpoints with serve_start, serve_status, and serve_stop."
    ),
)


def _build_argv(prompt: str, backend: str, model: str, extra_flags: str) -> list[str]:
    """Assemble the clud argv for a prompt run."""
    argv = [os.environ.get("CLUD_BIN", "clud"), "-p", prompt]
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


def _resolve_cwd(raw: str, default: str) -> str:
    """Expand ``~``/env vars and make a cwd absolute (relative to the bridge's cwd).

    The daemon's ``/v1/sessions`` contract only accepts an absolute, existing
    cwd, so a bare ``~`` or relative path must be normalised before it is sent.
    """
    value = (raw or "").strip()
    if not value:
        return default
    value = os.path.expandvars(os.path.expanduser(value))
    if not os.path.isabs(value):
        value = os.path.join(os.getcwd(), value)
    # Normalise separators, not just make it absolute. `~/work` and `rel/dir`
    # expand to `C:\\Users\\x/work` on Windows -- a mixed-separator path that
    # most APIs tolerate and no reader or comparison does. The docstring above
    # already promised a normalised value.
    return os.path.normpath(value)


async def _stream_and_capture(proc: asyncio.subprocess.Process, ctx: Context) -> str:
    """Pump stdout+stderr to the client and accumulate the full transcript."""
    parts: list[str] = []
    total = 0
    log_count = 0

    async def _pump(stream: asyncio.StreamReader | None, label: str) -> None:
        nonlocal total, log_count
        if stream is None:
            return
        # One incremental decoder and line carry per stream, so a character or
        # line split across reads is not mangled (#1916).
        decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")
        carry = ""
        logging = True
        while True:
            chunk = await stream.read(8192)
            text = decoder.decode(chunk, final=not chunk)
            if total < _RESULT_CHAR_CAP:
                parts.append(text)
                total += len(text)
            carry += text
            lines = carry.split("\n")
            carry = "" if not chunk else lines.pop()
            for line in lines:
                # Stop forwarding logs at the cap or on a logging failure, but
                # keep reading until EOF so the child's pipe never fills and
                # blocks it (#1914).
                if not logging or log_count >= _LOG_LINE_CAP or not line.strip():
                    continue
                log_count += 1
                try:
                    await ctx.info(f"[{label}] {line.rstrip()}")
                except Exception:  # logging must never kill a run
                    logging = False
            if not chunk:
                break

    await asyncio.gather(_pump(proc.stdout, "stdout"), _pump(proc.stderr, "stderr"))
    return "".join(parts)[:_RESULT_CHAR_CAP]


@server.tool()
async def run(
    prompt: str,
    ctx: Context,
    backend: str = "claude",
    cwd: str = "",
    model: str = "",
    timeout: int = 1800,
    extra_flags: str = "",
) -> str:
    """Run `clud -p <prompt>` and return the harness's streamed output.

    Blocking, and the child is killed when `timeout` elapses, so prefer
    `session_start` / `session_wait` for anything that can run past a few
    minutes: those are owned by the clud daemon and survive a client-side
    tool-call deadline (a `session_id` keeps the work reachable even when the
    caller gives up waiting).

    Args:
        prompt: The prompt passed to `clud -p`. This is a full autonomous agent
            run: clud launches Claude Code (default), Codex, or Antigravity in
            YOLO mode and lets it work on the prompt (e.g. "write a 4-paragraph song").
        backend: Which harness clud drives: "claude" (default), "codex", or "antigravity".
        cwd: Working directory for the run (defaults to clud's current dir).
        model: Optional model override passed through as `--model <model>`.
        timeout: Maximum seconds to wait for the run before terminating it.
        extra_flags: Optional space-separated extra clud flags to pass through.
    """
    clud_bin = os.environ.get("CLUD_BIN", "clud")
    workdir = _resolve_cwd(cwd, "") if cwd else None
    rejected = v.first_error(
        v.check_prompt(prompt, "run"),
        v.check_backend(backend, "run"),
        v.check_goal_length(prompt),
        v.check_model(model),
        v.check_extra_flags(extra_flags),
        v.check_cwd(cwd, workdir or ""),
        v.check_seconds("timeout", timeout, minimum=1, tool="run"),
        v.check_clud_bin(clud_bin),
    )
    if rejected is not None:
        return _dump(rejected.payload())

    argv = _build_argv(prompt, backend, model, extra_flags)

    try:
        await ctx.info(f"running: {shlex.join(argv)}")
    except Exception:
        pass

    try:
        proc = await asyncio.create_subprocess_exec(
            *argv,
            cwd=workdir,
            stdin=asyncio.subprocess.DEVNULL,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
    except FileNotFoundError:
        return f"error: could not start '{clud_bin}'"
    except OSError as exc:
        return f"error: failed to launch clud: {exc}"

    try:
        output = await asyncio.wait_for(_stream_and_capture(proc, ctx), timeout=timeout)
    except asyncio.TimeoutError:
        try:
            proc.kill()
        except ProcessLookupError:
            pass
        await proc.wait()
        return f"error: clud run exceeded {timeout}s timeout; process terminated"

    rc = await proc.wait()
    output += f"\n\n[clud exited with code {rc}]"
    return output


# ---------------------------------------------------------------------------
# JSON translation layer — clud's machine-readable surfaces.
#
# clud natively normalises its backend JSON into a typed loopback HTTP API
# (`clud daemon api-info --json` → base_url + bearer token). Claude Code runs
# headless with `--output-format stream-json` (NDJSON); Codex runs `codex exec
# --json`. The daemon captures those lines and re-emits them as bounded,
# cursor-addressable `Event` records. The session tools below drive that API
# and hand the client a clean, structured handle instead of a raw stream.
# ---------------------------------------------------------------------------

_HTTP_TIMEOUT = 20  # seconds per HTTP round-trip
#: The daemon refuses `limit` above this (`MAX_EVENTS_PAGE`) — page accordingly.
_EVENT_PAGE_LIMIT = 128
#: Bound on events accumulated by one result/collect call, so a long run cannot
#: pull an unbounded transcript into a single tool result.
_RESULT_EVENT_CAP = 2048
#: Maximum total events scanned when filtering a multi-turn session by `turn_id`
#: so turn 2+ results are not lost behind 2048+ turn 1 events (#3279).
_MAX_SCAN_EVENTS = 16384
#: Poll cadence for `session_wait`. One second matches the daemon's own tick and
#: keeps a wait cheap (a local loopback GET) while still returning promptly.
_WAIT_TICK_SECONDS = 1.0
#: The tool-call deadline this bridge designs against. clud's own direct backend
#: caps one tool call at 600 s (`DIRECT_TIMEOUT_MS` in `route_plan.rs`), and the
#: MCP clients it serves sit at or below that, so a blocking wait has to leave
#: headroom under it.
_CLIENT_TOOL_DEADLINE_S = 600
#: Default `session_wait` / `session_wait_any` budget: 300 s leaves 120 s of
#: headroom below Hermes's documented 420 s `timeouts.tools.sequential_call`
#: ceiling (#3279) while staying long enough to cover most build/test turns
#: without chatter. Callers on a higher client deadline may pass a larger
#: `wait_seconds` explicitly; nothing here clamps an explicit budget.
_DEFAULT_WAIT_SECONDS = 300
_SEAL_WATCH_SECONDS = 24 * 60 * 60
_seal_watchers: set[asyncio.Task[None]] = set()
#: Session states in which no turn can still be running.
_TERMINAL_SESSION_STATES = frozenset({"idle", "failed", "terminated"})
#: Turn states that mean "this turn is over, for good or ill".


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


def _dump(payload: object) -> str:
    """Serialize a tool result in the ``{ok, code, message, fix}`` shape."""
    normalized: object = v.normalize(WirePayload(payload)) if isinstance(payload, dict) else payload
    try:
        return json.dumps(normalized, indent=2, default=str)
    except (TypeError, ValueError):
        return json.dumps({"error": "result was not JSON-serializable"})


_SUPPORTED_API_VERSION = "v1"
_VERSION_DIR_RE = re.compile(r"^v(\d+)\.(\d+)\.(\d+)")


class _ProtocolIncompatibleError(RuntimeError):
    """The running daemon speaks an HTTP API version this bridge cannot drive."""


def _clud_bin() -> str:
    return os.environ.get("CLUD_BIN", "clud")


def _daemon_state_dir() -> Path:
    """Resolve the daemon state directory (``CLUD_DAEMON_STATE_DIR`` or ``~/.clud/state``)."""
    explicit = os.environ.get("CLUD_DAEMON_STATE_DIR", "").strip()
    if explicit:
        return Path(explicit)
    return Path.home() / ".clud" / "state"


def _is_daemon_version_skew(err_text: str) -> bool:
    """Whether ``clud daemon api-info`` failed because the live daemon is newer."""
    lowered = err_text.lower()
    return "newer than this clud" in lowered or "cannot compare" in lowered


def _is_antigravity_subcommand_error(err_text: str) -> bool:
    """Whether ``clud daemon api-info`` failed on a saved Antigravity default."""
    return "antigravity cannot be combined" in err_text.lower()


_CLI_API_INFO_TIMEOUT = 30.0
_CLI_DRY_RUN_TIMEOUT = 60.0


class _ProcOutput(NamedTuple):
    stdout: bytes
    stderr: bytes


async def _communicate_bounded(proc: asyncio.subprocess.Process, timeout: float) -> _ProcOutput:
    """Run ``proc.communicate()`` with a hard timeout, killing and reaping on expiry."""
    try:
        out, err = await asyncio.wait_for(proc.communicate(), timeout=timeout)
        return _ProcOutput(out, err)
    except asyncio.TimeoutError:
        try:
            proc.kill()
        except ProcessLookupError:
            pass
        try:
            await asyncio.wait_for(proc.wait(), timeout=5.0)
        except asyncio.TimeoutError:
            pass
        raise


@dataclass(frozen=True)
class _ApiDiscoveryResult:
    endpoint: DaemonEndpoint | None
    error: str = ""


@dataclass(frozen=True, order=True)
class _SemverKey:
    major: int
    minor: int
    patch: int


@dataclass(frozen=True)
class ApiResponse:
    status: int
    payload: object


@dataclass(frozen=True)
class _StartedTurn:
    session_id: str
    turn_id: str


@dataclass(frozen=True)
class TurnWaitResult:
    record: SessionRecord
    waited_s: float


@dataclass(frozen=True)
class _PolledSession:
    session_id: str
    record: SessionRecord | UnreadableSession


@dataclass(frozen=True)
class _WaitAnyResult:
    records: tuple[_PolledSession, ...]
    waited_s: float


@dataclass(frozen=True)
class _WaitAnyPartition:
    sealed: tuple[str, ...]
    still_running: tuple[WirePayload, ...]
    unreadable: tuple[WirePayload, ...]


@dataclass(frozen=True)
class ResolvedStart:
    endpoint: DaemonEndpoint
    session_id: str
    turn_id: str


@dataclass(frozen=True)
class _CursorState:
    cursor: int
    first_read_done: bool


@dataclass(frozen=True)
class _GitDirInfo:
    worktree_root: Path
    git_dir: Path


@dataclass(frozen=True)
class _StatusLocation:
    parent: str | None
    reported_cwd: str | None
    probe_cwd: str


async def _run_api_info_cli(clud_bin: str, *extra_args: str) -> _ApiDiscoveryResult:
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
        return _ApiDiscoveryResult(None, f"clud binary '{clud_bin}' not found")
    try:
        out, err = await _communicate_bounded(proc, _CLI_API_INFO_TIMEOUT)
    except asyncio.TimeoutError:
        return _ApiDiscoveryResult(
            None, f"clud daemon api-info timed out after {int(_CLI_API_INFO_TIMEOUT)}s"
        )
    if proc.returncode != 0:
        return _ApiDiscoveryResult(None, err.decode("utf-8", "replace").strip())
    try:
        return _ApiDiscoveryResult(DaemonEndpoint.from_discovery(json.loads(out)))
    except (ValueError, UnicodeError) as exc:
        raise RuntimeError(f"unexpected api-info payload: {exc}") from exc


async def _discover_api_via_cli(clud_bin: str) -> _ApiDiscoveryResult:
    """Run ``<clud_bin> daemon api-info --json``, retrying legacy Antigravity refusal."""
    found = await _run_api_info_cli(clud_bin)
    if found.endpoint is not None or not _is_antigravity_subcommand_error(found.error):
        return found
    retry = await _run_api_info_cli(clud_bin, "--harness", "default")
    if retry.endpoint is not None:
        return _ApiDiscoveryResult(retry.endpoint)
    return _ApiDiscoveryResult(None, retry.error or found.error)


# stringly: edge
async def _probe_v1_health(endpoint: DaemonEndpoint, daemon_version: str | None) -> bool:
    """Verify the loopback daemon is alive, authenticated, and speaks ``/v1``."""
    try:
        resp = await _api(endpoint, HttpMethod.GET, "/v1/health")
    except OSError:
        return False
    status, payload = resp.status, resp.payload
    if status != 200 or not isinstance(payload, dict) or payload.get("status") != "ok":
        return False
    api_version = payload.get("api_version")
    if api_version == _SUPPORTED_API_VERSION:
        return True
    if isinstance(api_version, str) and api_version:
        version_note = f" (version {daemon_version})" if daemon_version else ""
        raise _ProtocolIncompatibleError(
            f"daemon at {endpoint.base_url}{version_note} serves API {api_version!r}, "
            f"incompatible with this MCP bridge (requires '{_SUPPORTED_API_VERSION}'); "
            "upgrade with `uv tool upgrade clud`"
        )
    return False


async def _discover_api_from_state_dir() -> DaemonEndpoint | None:
    """Read ``daemon.json`` directly and verify liveness + ``/v1`` compatibility."""
    info_path = _daemon_state_dir() / "daemon.json"
    try:
        payload = json.loads(info_path.read_text(encoding="utf-8"))
        info = DaemonEndpoint.from_daemon_info(payload)
        endpoint, daemon_version = info.endpoint, info.version
    except (OSError, ValueError):
        return None
    if await _probe_v1_health(endpoint, daemon_version):
        return endpoint
    return None


def _version_dir_sort_key(name: str) -> _SemverKey:
    match = _VERSION_DIR_RE.match(name)
    if not match:
        return _SemverKey(0, 0, 0)
    return _SemverKey(int(match.group(1)), int(match.group(2)), int(match.group(3)))


def _resolved_path_str(raw: str) -> str:
    found = shutil.which(raw) or raw
    try:
        return str(Path(found).resolve())
    except OSError:
        return found


def _candidate_clud_bins(exclude: str) -> list[str]:
    """Installed ``clud`` executables to try when ``CLUD_BIN`` is unset."""
    from clud.platforms import exe_name as platform_exe_name

    exe_name = platform_exe_name("clud")
    paths: list[Path] = []
    versions_dir = _daemon_state_dir() / "versions"
    if versions_dir.is_dir():
        try:
            entries = sorted(
                (entry for entry in versions_dir.iterdir() if entry.is_dir()),
                key=lambda entry: (_version_dir_sort_key(entry.name), entry.name),
                reverse=True,
            )
            paths.extend(entry / "image" / exe_name for entry in entries)
        except OSError:
            pass
    home = Path.home()
    paths.extend((home / ".local" / "bin" / exe_name, home / ".cargo" / "bin" / exe_name))
    seen = {_resolved_path_str(exclude)}
    candidates: list[str] = []
    for path in paths:
        if not path.is_file():
            continue
        key = _resolved_path_str(str(path))
        if key not in seen:
            seen.add(key)
            candidates.append(str(path))
    return candidates


def _allow_state_dir_fallback(cli_err: str, explicit_bin: bool, explicit_state_dir: bool) -> bool:
    """Whether CLI failure may fall back to reading ``daemon.json`` directly."""
    return (
        _is_daemon_version_skew(cli_err)
        or _is_antigravity_subcommand_error(cli_err)
        or explicit_state_dir
        or not explicit_bin
    )


async def _discover_api() -> DaemonEndpoint:
    """Return the daemon's ``(base_url, bearer_token)`` over CLI or versioned ``/v1`` metadata.

    First invokes ``clud daemon api-info --json`` so a stopped daemon is started
    on demand. When the bridge's ``clud`` binary is older than an already-running
    daemon (version skew, #2981), rejects subcommands under a saved Antigravity
    default harness, or is absent from a minimal host PATH, falls back to
    reading ``daemon.json`` directly and verifying ``GET /v1/health``
    (``api_version == "v1"``) rather than failing or downgrading the daemon.
    """
    clud_bin = _clud_bin()
    found = await _discover_api_via_cli(clud_bin)
    if found.endpoint is not None:
        return found.endpoint
    cli_err = found.error
    explicit_bin = bool(os.environ.get("CLUD_BIN", "").strip())
    explicit_state_dir = bool(os.environ.get("CLUD_DAEMON_STATE_DIR", "").strip())
    if _allow_state_dir_fallback(cli_err, explicit_bin, explicit_state_dir):
        direct = await _discover_api_from_state_dir()
        if direct is not None:
            return direct
    if not explicit_bin:
        for candidate in _candidate_clud_bins(clud_bin):
            candidate_found = await _discover_api_via_cli(candidate)
            if candidate_found.endpoint is not None:
                return candidate_found.endpoint
    raise RuntimeError(f"clud daemon api-info failed: {cli_err}")


def _http_json(
    endpoint: DaemonEndpoint,
    method: HttpMethod,
    path: str,
    body=None,
    headers: dict | None = None,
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
        with urllib.request.urlopen(req, data=data, timeout=_HTTP_TIMEOUT) as resp:
            raw = resp.read().decode()
            return ApiResponse(resp.status, json.loads(raw) if raw else None)
    except urllib.error.HTTPError as exc:
        raw = exc.read().decode()
        try:
            return ApiResponse(exc.code, json.loads(raw))
        except json.JSONDecodeError:
            return ApiResponse(exc.code, {"error": raw})


async def _api(
    endpoint: DaemonEndpoint, method: HttpMethod, path: str, body=None, headers=None
) -> ApiResponse:
    """Off-loop wrapper around :func:`_http_json`."""
    return await asyncio.to_thread(_http_json, endpoint, method, path, body, headers)


async def _board_api(
    endpoint: DaemonEndpoint, method: HttpMethod, path: str, body=None, headers=None
) -> ApiResponse:
    """:func:`_api` for board tools: a transport failure becomes a payload.

    An uncaught timeout or connection error surfaced to the MCP client as a
    bare "Error executing tool" with no text (#3191). Status ``0`` marks a
    request that never got an HTTP response.
    """
    try:
        return await _api(endpoint, method, path, body, headers)
    except Exception as exc:  # any transport failure must reach the caller as text
        detail = _describe_exc(exc)
        return ApiResponse(
            0, {"error": f"daemon API unreachable: {endpoint.base_url}{path}: {detail}"}
        )


def _describe_exc(exc: BaseException) -> str:
    """``TypeName: message``; never empty even when ``str(exc)`` is."""
    reason = getattr(exc, "reason", None)
    text = str(reason if reason is not None else exc).strip()
    return f"{type(exc).__name__}: {text}" if text else type(exc).__name__


def _append_fragment(deduped: list[str], part: str) -> None:
    if part and (not deduped or deduped[-1].strip() != part.strip()):
        deduped.append(part)


def _flush_deltas(deduped: list[str], pending: list[str]) -> None:
    if not pending:
        return
    combined = "".join(pending)
    pending.clear()
    _append_fragment(deduped, combined)


def _extract_text(events: tuple[SessionEvent, ...]) -> str:
    """Best-effort plain-text answer assembled from normalised backend events."""
    # A headless run's final `result` line echoes the last assistant message, so
    # the raw concatenation duplicates the answer. Collapse adjacent identical
    # blocks (whitespace-insensitive) without touching genuinely repeated prose
    # that is separated by other text. For Antigravity, streamed `step_update`
    # deltas supply mid-run partial text when a turn has no final
    # `backend_result` yet.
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
                _flush_deltas(deduped, pending_deltas)
            pending_turn = event.turn_id
            pending_deltas.append(delta)
            continue
        _flush_deltas(deduped, pending_deltas)
        for part in event.text_fragments():
            _append_fragment(deduped, part)
    _flush_deltas(deduped, pending_deltas)
    return "\n".join(deduped).strip()


def _elapsed_s(record: SessionRecord, turn_id: str = "") -> float:
    """Seconds from session creation until the requested turn completes."""
    if record.created_at_ms is None:
        return 0.0
    turn = record.turn(turn_id)
    completed = turn.completed_at_ms if turn else None
    end_ms = completed if completed is not None else time.time() * 1000
    return max(0.0, (end_ms - record.created_at_ms) / 1000)


#: Transport and wire-framing exceptions that daemon HTTP calls can raise on a
#: transient restart, socket reset, or truncated response (#3279).
_TRANSPORT_ERRORS = (
    OSError,
    urllib.error.URLError,
    TimeoutError,
    http.client.HTTPException,
    json.JSONDecodeError,
)


async def _session_record(endpoint: DaemonEndpoint, session_id: str) -> SessionRecord:
    """GET and decode one session record."""
    try:
        resp = await _api(endpoint, HttpMethod.GET, f"/v1/sessions/{session_id}")
    except _TRANSPORT_ERRORS as exc:
        raise SessionError(f"session lookup transport error: {exc}", session_id=session_id) from exc
    status, record = resp.status, resp.payload
    try:
        if status != 200:
            raise ValueError("unexpected session status")
        return SessionRecord.from_wire(record)
    except ValueError as exc:
        raise SessionError(
            f"session lookup failed ({status}): {record}", session_id=session_id
        ) from exc


async def _fetch_event_page(endpoint: DaemonEndpoint, session_id: str, cursor: int) -> EventPage:
    try:
        resp = await _api(
            endpoint,
            HttpMethod.GET,
            f"/v1/sessions/{session_id}/events?after={cursor}&limit={_EVENT_PAGE_LIMIT}",
        )
    except _TRANSPORT_ERRORS as exc:
        raise SessionError(f"event fetch transport error: {exc}", session_id=session_id) from exc
    status, page = resp.status, resp.payload
    if status != 200:
        raise SessionError(f"event fetch failed ({status}): {page}", session_id=session_id)
    try:
        return EventPage.from_wire(page)
    except ValueError as exc:
        raise SessionError(f"invalid event page: {exc}", session_id=session_id) from exc


async def _collect_events(
    endpoint: DaemonEndpoint, session_id: str, after: int = 0, turn_id: str = ""
) -> CollectedEvents:
    """Page the cursor-addressable event log and assemble text for a turn.

    Pages with `after=<cursor>` so a caller can continue from `next_cursor`
    without re-reading (and without losing output to the daemon's bounded event
    retention, which surfaces as `retention_gap`). Filters by `turn_id` before
    enforcing `_RESULT_EVENT_CAP` so multi-turn sessions with >2048 earlier
    events do not drop later turns' output (#3279).
    """
    cursor = max(0, int(after or 0))
    selected_list: list[SessionEvent] = []
    retention_gap = False
    truncated = False
    scanned = 0
    while scanned < _MAX_SCAN_EVENTS:
        parsed = await _fetch_event_page(endpoint, session_id, cursor)
        page_events = parsed.events
        if not page_events:
            break
        retention_gap = retention_gap or parsed.retention_gap
        scanned += len(page_events)
        matching = (
            page_events if not turn_id else tuple(e for e in page_events if e.turn_id == turn_id)
        )
        remaining = _RESULT_EVENT_CAP - len(selected_list)
        if len(matching) > remaining:
            if remaining > 0:
                taken = matching[:remaining]
                selected_list.extend(taken)
                last_seq = taken[-1].seq
                cursor = (
                    last_seq if last_seq is not None and last_seq > cursor else cursor + remaining
                )
            truncated = True
            break
        selected_list.extend(matching)
        cursor = parsed.next_cursor if parsed.next_cursor is not None else cursor + len(page_events)
        if len(page_events) < _EVENT_PAGE_LIMIT:
            break
    else:
        truncated = True
    selected = tuple(selected_list)
    return CollectedEvents(selected, _extract_text(selected), cursor, retention_gap, truncated)


async def _start_turn(
    endpoint: DaemonEndpoint,
    *,
    prompt: str,
    backend: str,
    cwd: str,
    model: str,
    safe: bool,
    name: str,
    resume_session_id: str,
) -> _StartedTurn:
    """Create (or resume) a session and submit one turn; return its ids.

    The turn POST is idempotent (`Idempotency-Key`), so a client retry after a
    dropped response replays the same turn instead of starting a second run.
    """
    workdir = _resolve_cwd(cwd, os.getcwd())
    if not os.path.isdir(workdir):
        raise SessionError(f"cwd '{workdir}' is not a directory")

    session_id = resume_session_id
    if not session_id:
        request = CreateSession(
            backend=Backend(backend),
            cwd=workdir,
            safe=bool(safe),
            name=name or None,
            model=model or None,
            board_parent=_board_identity() or None,
        )
        try:
            create_resp = await _api(endpoint, HttpMethod.POST, "/v1/sessions", request.to_wire())
        except _TRANSPORT_ERRORS as exc:
            raise SessionError(f"create session transport error: {exc}") from exc
        status, created = create_resp.status, create_resp.payload
        try:
            if status != 201:
                raise ValueError("unexpected create status")
            session_id = CreatedSession.from_wire(created).id
        except ValueError as exc:
            raise SessionError(f"create session failed ({status}): {created}") from exc

    try:
        turn_resp = await _api(
            endpoint,
            HttpMethod.POST,
            f"/v1/sessions/{session_id}/turns",
            SubmitTurn(prompt).to_wire(),
            {"Idempotency-Key": uuid.uuid4().hex},
        )
    except _TRANSPORT_ERRORS as exc:
        raise SessionError(f"submit turn transport error: {exc}", session_id=session_id) from exc
    status, turn = turn_resp.status, turn_resp.payload
    try:
        if status not in (200, 202):
            raise ValueError("unexpected submit status")
        return _StartedTurn(session_id, SubmittedTurn.from_wire(turn).turn_id)
    except ValueError as exc:
        raise SessionError(f"submit turn failed ({status}): {turn}", session_id=session_id) from exc


async def _wait_for_turn(
    endpoint: DaemonEndpoint, session_id: str, turn_id: str, wait_seconds: float
) -> TurnWaitResult:
    """Poll a turn until it seals or the wait budget runs out.

    Returns ``TurnWaitResult(record, waited_s)``. It NEVER raises for "not
    finished yet" and never interrupts the turn: running out of budget is a
    normal outcome, and the caller keeps the session handle.
    """
    started = time.monotonic()
    deadline = started + max(0.0, float(wait_seconds or 0.0))
    while True:
        record = await _session_record(endpoint, session_id)
        if record.turn_done(turn_id):
            return TurnWaitResult(record, time.monotonic() - started)
        if time.monotonic() >= deadline:
            return TurnWaitResult(record, time.monotonic() - started)
        await asyncio.sleep(_WAIT_TICK_SECONDS)


def _seal_message(record: SessionRecord, session_id: str, turn_id: str, text: str = "") -> str:
    turn = record.turn(turn_id)
    disposition = (turn.disposition if turn else None) or ""
    exit_code = None
    if disposition.startswith("exit_"):
        try:
            exit_code = int(disposition.removeprefix("exit_"))
        except ValueError:
            pass
    created = turn.created_at_ms if turn else None
    completed = turn.completed_at_ms if turn else None
    if isinstance(created, int) and isinstance(completed, int):
        elapsed_ms = max(0, completed - created)
    else:
        elapsed_ms = int(_elapsed_s(record, turn_id) * 1000)
    first_line = text.splitlines()[0] if text else ""
    turn_state = turn.state if turn else None
    return json.dumps(
        {
            "kind": "clud.session.sealed",
            "schema": 1,
            "session_id": session_id,
            "turn_id": turn_id,
            "state": (
                "idle" if turn_state in (TurnState.COMPLETED, TurnState.INTERRUPTED) else "failed"
            ),
            "exit_code": exit_code,
            "summary": first_line[:400],
            "elapsed_ms": elapsed_ms,
        }
    )


async def _announce_seal(
    session: ServerSession, endpoint: DaemonEndpoint, session_id: str, turn_id: str
) -> None:
    """Watch one submitted turn and make one delivery attempt when it seals."""
    try:
        with anyio.move_on_after(_SEAL_WATCH_SECONDS):
            waited = await _wait_for_turn(endpoint, session_id, turn_id, _SEAL_WATCH_SECONDS)
            record = waited.record
            if record.turn_done(turn_id):
                text = ""
                try:
                    collected = await _collect_events(
                        endpoint, session_id, after=0, turn_id=turn_id
                    )
                    text = collected.text
                except Exception:
                    _logger.debug(
                        "Seal watcher could not fetch events for %s/%s",
                        session_id,
                        turn_id,
                        exc_info=True,
                    )
                await session.send_log_message(
                    level="info",
                    logger="clud.session",
                    data=_seal_message(record, session_id, turn_id, text),
                )
    except (asyncio.CancelledError, Exception):
        _logger.debug("Seal watcher stopped for %s/%s", session_id, turn_id, exc_info=True)


_MAX_WAIT_ANY_SESSIONS = 16


async def _gather_records(endpoint: DaemonEndpoint, session_ids: list[str]) -> list[_PolledSession]:
    """Read a batch of session records concurrently, degrading per session.

    A child whose record cannot be read (killed, or the daemon restarted) is
    reported with ``state: "unreadable"`` instead of failing the whole wait:
    the supervisor still wants to hear about the *other* children.
    """
    results = await asyncio.gather(
        *(_session_record(endpoint, session_id) for session_id in session_ids),
        return_exceptions=True,
    )
    records: list[_PolledSession] = []
    for session_id, result in zip(session_ids, results, strict=True):
        if isinstance(result, BaseException):
            records.append(_PolledSession(session_id, UnreadableSession(str(result))))
        else:
            records.append(_PolledSession(session_id, result))
    return records


async def _wait_for_any(
    endpoint: DaemonEndpoint, session_ids: list[str], wait_seconds: float
) -> _WaitAnyResult:
    """Poll a set of sessions until ONE turn seals, or the budget runs out.

    The fan-out counterpart of :func:`_wait_for_turn`: the caller owns several
    children, and the useful event is "any one of them finished". Never raises
    for "not finished"; a set that is entirely unreadable returns immediately
    (there is nothing left to learn by blocking on it).
    """
    started = time.monotonic()
    deadline = started + max(0.0, float(wait_seconds or 0.0))
    while True:
        records = tuple(await _gather_records(endpoint, session_ids))
        if any(
            isinstance(item.record, SessionRecord) and item.record.turn_done() for item in records
        ):
            return _WaitAnyResult(records, time.monotonic() - started)
        if all(isinstance(item.record, UnreadableSession) for item in records):
            return _WaitAnyResult(records, time.monotonic() - started)
        if time.monotonic() >= deadline:
            return _WaitAnyResult(records, time.monotonic() - started)
        await asyncio.sleep(_WAIT_TICK_SECONDS)


def _wait_any_rows(records: tuple[_PolledSession, ...]) -> _WaitAnyPartition:
    """Split a polled fan-out into sealed ids, still-running rows, and unreadable rows."""
    sealed: list[str] = []
    still: list[WirePayload] = []
    unreadable: list[WirePayload] = []
    for item in records:
        session_id, record = item.session_id, item.record
        if isinstance(record, UnreadableSession):
            unreadable.append(WirePayload({"session_id": session_id, "error": record.error}))
        elif record.turn_done():
            sealed.append(session_id)
        else:
            still.append(
                WirePayload(
                    {
                        "session_id": session_id,
                        "state": record.state.to_wire(),
                        "current_turn_id": record.current_turn_id,
                        "elapsed_s": round(_elapsed_s(record), 1),
                    }
                )
            )
    return _WaitAnyPartition(tuple(sealed), tuple(still), tuple(unreadable))


async def _wait_any_payload(
    endpoint: DaemonEndpoint,
    records: tuple[_PolledSession, ...],
    waited_s: float,
    include_events: bool,
) -> dict:
    """Assemble the bounded fan-out wake payload.

    Exactly one sealed session carries its collected ``text`` — the one that
    woke the caller. Any *additional* session that sealed in the same tick is
    named but not expanded, so the payload stays flat however wide the fan-out
    is; the caller collects it with `session_result`.
    """
    partition = _wait_any_rows(records)
    sealed = partition.sealed
    still = list(partition.still_running)
    unreadable = list(partition.unreadable)
    payload: dict = {
        "session_id": sealed[0] if sealed else "",
        "done": bool(sealed),
        "waited_s": round(waited_s, 1),
        "sealed": [],
        "still_running": still,
        "unreadable": unreadable,
    }
    if sealed:
        try:
            first = await _result_payload(endpoint, sealed[0], include_events=include_events)
        except SessionError as exc:
            unreadable.append(WirePayload({"session_id": sealed[0], "error": str(exc)}))
            payload["session_id"] = ""
            payload["done"] = False
        else:
            payload["sealed"].append(
                {
                    key: first.get(key)
                    for key in (
                        "session_id",
                        "turn_id",
                        "state",
                        "elapsed_s",
                        "text",
                        "next_cursor",
                        "retention_gap",
                        "truncated",
                        "last_error",
                    )
                }
                | {"expanded": True}
            )
    for session_id in sealed[1:]:
        payload["sealed"].append(
            {
                "session_id": session_id,
                "expanded": False,
                "note": "collect with session_result(session_id=...)",
            }
        )
    if not payload["done"]:
        if still:
            payload["next_wait_seconds"] = _DEFAULT_WAIT_SECONDS
            payload["note"] = (
                "NO CHILD FINISHED inside the budget. Re-arm with session_wait_any("
                f"wait_seconds={_DEFAULT_WAIT_SECONDS}) and the same ids; do not fall "
                "back to session_status polling and do not relaunch the work."
            )
        else:
            payload["note"] = (
                "NO CHILD COULD BE READ - these session ids are gone (killed, or the "
                "daemon restarted). Drop them from the fan-out; do not relaunch the "
                "work from here."
            )
    elif still:
        payload["note"] = (
            f"{len(still)} child(ren) still running. Call session_wait_any again with "
            "the ids you have not collected yet (drop this one)."
        )
    return payload


async def _snapshot(endpoint: DaemonEndpoint, session_id: str, turn_id: str = "") -> dict:
    """State probe payload shared by status/result/wait."""
    record = await _session_record(endpoint, session_id)
    turn = record.turn(turn_id)
    return {
        "session_id": session_id,
        "state": record.state.to_wire(),
        "current_turn_id": record.current_turn_id,
        "done": record.turn_done(turn_id),
        "elapsed_s": round(_elapsed_s(record, turn_id), 1),
        "turn": turn.to_summary() if turn else {},
        "last_error": record.last_error,
        "directives": [
            entry.to_summary() for entry in record.injections if entry.visible_directive
        ],
        "_record": record,
    }


def _attach_antigravity_result(
    payload: dict,
    record: SessionRecord | None,
    collected: CollectedEvents,
    *,
    turn_state: TurnState | None = None,
    turn_disposition: str | None = None,
) -> None:
    if not record or record.backend is not Backend.ANTIGRAVITY:
        return
    provider_result = next(
        (event.result for event in reversed(collected.events) if event.result is not None),
        None,
    )
    if provider_result:
        if provider_result.has_conversation_id:
            payload["conversation_id"] = provider_result.conversation_id
        if provider_result.has_usage:
            payload["usage"] = provider_result.usage
    if turn_state is TurnState.FAILED:
        payload["last_error"] = (
            (provider_result.error if provider_result else None)
            or payload.get("last_error")
            or turn_disposition
        )


async def _result_payload(
    endpoint: DaemonEndpoint,
    session_id: str,
    *,
    turn_id: str = "",
    after: int = 0,
    include_events: bool = False,
    waited_s: float | None = None,
) -> dict:
    """Assemble the structured result for a session (safe to call mid-run)."""
    snapshot = await _snapshot(endpoint, session_id, turn_id)
    collected = await _collect_events(endpoint, session_id, after=after, turn_id=turn_id)
    payload = {
        "session_id": session_id,
        "turn_id": turn_id or snapshot["turn"].get("id") or "",
        "state": snapshot["state"],
        "done": snapshot["done"],
        "elapsed_s": snapshot["elapsed_s"],
        "turn": snapshot["turn"],
        "text": collected.text,
        "next_cursor": collected.next_cursor,
        "retention_gap": collected.retention_gap,
        "truncated": collected.truncated,
        "last_error": snapshot["last_error"],
        "directives": snapshot["directives"],
    }
    if waited_s is not None:
        payload["waited_s"] = round(waited_s, 1)
    record_obj = snapshot.get("_record")
    turn_record = record_obj.turn(turn_id) if record_obj is not None else None
    _attach_antigravity_result(
        payload,
        record_obj,
        collected,
        turn_state=turn_record.state if turn_record is not None else None,
        turn_disposition=payload["turn"].get("disposition"),
    )
    if include_events:
        payload["events"] = collected.to_wire_events()
    if not snapshot["done"]:
        if waited_s is None:
            payload["note"] = (
                "STILL RUNNING - the turn has not sealed. Keep the session_id and "
                "call session_wait to block on it (an unwaited probe only re-sends "
                "this answer); do not relaunch the work."
            )
        else:
            payload["next_wait_seconds"] = _DEFAULT_WAIT_SECONDS
            payload["note"] = (
                f"STILL RUNNING after a {round(waited_s, 1)} s wait - the budget ran "
                "out, not the work. Re-arm with "
                f"session_wait(wait_seconds={_DEFAULT_WAIT_SECONDS}) and repeat until "
                "done: true; keep the session_id, do not relaunch, and do not poll "
                "session_status/session_result between waits."
            )
    return payload


async def _resolve_and_start(
    prompt: str,
    backend: str,
    cwd: str,
    model: str,
    safe: bool,
    name: str,
    resume_session_id: str,
    tool: str = "session_start",
) -> ResolvedStart:
    """Validate + discover + submit. Returns ResolvedStart(endpoint, session_id, turn_id).

    Raises :class:`mcp_validate.ToolError` before any side effect on bad input.
    """
    resolved_cwd = _resolve_cwd(cwd, "") if cwd else ""
    rejected = v.first_error(
        v.check_prompt(prompt, tool),
        v.check_backend(backend, tool),
        v.check_goal_length(prompt),
        v.check_model(model),
        v.check_cwd(cwd, resolved_cwd),
        v.check_session_id(resume_session_id, tool) if resume_session_id else None,
    )
    if rejected is not None:
        raise rejected
    try:
        endpoint = await _discover_api()
    except Exception as exc:  # discovery must never mask a usable handle
        raise v.daemon_unavailable(exc) from exc
    started = await _start_turn(
        endpoint,
        prompt=prompt,
        backend=backend,
        cwd=cwd,
        model=model,
        safe=safe,
        name=name,
        resume_session_id=resume_session_id,
    )
    return ResolvedStart(endpoint, started.session_id, started.turn_id)


@server.tool()
async def session_start(
    prompt: str,
    ctx: Context,
    backend: str = "claude",
    cwd: str = "",
    model: str = "",
    safe: bool = False,
    name: str = "",
    resume_session_id: str = "",
    wait_seconds: int = 0,
) -> str:
    """Start a clud run as a DURABLE SESSION and return its handle immediately.

    Use this instead of `run` for anything that may outlast a tool-call
    deadline: the clud daemon owns the run, so the returned `session_id` keeps
    the work reachable (probe with `session_status`, collect with
    `session_result`, block with `session_wait`) even if this call's client
    stops waiting. Nothing here kills the run.

    At `wait_seconds=0` (default), this returns the handle as soon as the turn
    is submitted and schedules a seal notification. A positive value blocks
    until the turn seals or the wait expires, returning a partial result with
    `done: false` on expiry. Keep a positive value below
    the client's tool-call deadline (Hermes: `timeouts.tools.sequential_call`,
    420 s by default) or the client will abandon the wait while the turn keeps
    running. For longer work, return immediately and wait out-of-band.

    The returned `session_id` is also the agent's bulletin-board address:
    `board_post(to=session_id, body=...)` sends it instructions mid-run.

    Args:
        prompt: The task prompt. This is a full autonomous agent run under
            `clud` (Claude Code by default, Codex with backend="codex", or
            Antigravity with backend="antigravity") in YOLO mode unless `safe`
            is set; write it self-contained.
        backend: "claude" (default), "codex", or "antigravity".
        cwd: Absolute path (or `~`/relative, normalised) to run in. Defaults to
            the bridge's working directory.
        model: Optional model override (`--model`), e.g. "claude-opus-5" or,
            with backend="codex", "gpt-6.3-astra" (or leave empty to use the
            server-updated default; call `list_models` to inspect live models).
        safe: Create the session in non-YOLO ("safe") mode (omits the harness's
            permission-bypass flag).
        name: Optional human label for the session.
        resume_session_id: Continue an existing session instead of creating a
            new one (multi-turn). The stored settings/cwd are reused.
        wait_seconds: Seconds to block waiting for the turn before returning
            the handle (0 = return immediately, always async).
    """
    rejected = v.check_seconds("wait_seconds", wait_seconds, minimum=0, tool="session_start")
    if rejected is not None:
        return _dump(rejected.payload())
    try:
        started = await _resolve_and_start(
            prompt, backend, cwd, model, safe, name, resume_session_id
        )
    except (SessionError, v.ToolError) as exc:
        return _dump(exc.payload())
    endpoint, session_id, turn_id = started.endpoint, started.session_id, started.turn_id

    if not wait_seconds:
        mcp_session = getattr(ctx, "session", None)
        if mcp_session is not None:
            watcher = asyncio.create_task(
                _announce_seal(mcp_session, endpoint, session_id, turn_id)
            )
            _seal_watchers.add(watcher)
            watcher.add_done_callback(_seal_watchers.discard)
        return _dump(
            {
                "session_id": session_id,
                "turn_id": turn_id,
                "state": "submitted",
                "done": False,
                "waited_s": 0.0,
                "note": (
                    "Turn submitted; the daemon owns it. Probe with "
                    "session_status/session_result, or wait with session_wait. "
                    "The agent reads the bulletin board at its session_id: "
                    "board_post(to=session_id, ...) steers it."
                ),
            }
        )

    try:
        waited = await _wait_for_turn(endpoint, session_id, turn_id, wait_seconds)
        payload = await _result_payload(
            endpoint, session_id, turn_id=turn_id, waited_s=waited.waited_s
        )
    except SessionError as exc:
        return _dump(exc.payload())
    return _dump(payload)


@server.tool()
async def session_status(session_id: str, ctx: Context) -> str:
    """Probe a clud session: state, active turn, and whether it has sealed.

    Cheap, read-only, and safe to call as often as you like — but do not build
    a model-side sleep/poll loop with it: use `session_wait` to block with an
    early return, or `session_start` + an out-of-band waiter to be told when the
    run is done.

    Args:
        session_id: The id returned by `session_start` (`sess-...`).
    """
    rejected = v.check_session_id(session_id, "session_status")
    if rejected is not None:
        return _dump(rejected.payload())
    try:
        endpoint = await _discover_api()
        snapshot = await _snapshot(endpoint, session_id)
    except SessionError as exc:
        return _dump(exc.payload())
    except Exception as exc:
        return _dump(v.daemon_unavailable(exc).payload())
    snapshot.pop("_record", None)
    return _dump(snapshot)


@server.tool()
async def session_result(
    session_id: str,
    ctx: Context,
    turn_id: str = "",
    after: int = 0,
    include_events: bool = False,
) -> str:
    """Collect a session's answer so far — safe to call while it is running.

    `text` is the assembled plain-text answer from backend message events.
    When `done` is false, keep the handle to collect the rest of the answer.

    Args:
        session_id: The id returned by `session_start`.
        turn_id: Restrict text/events to one turn (e.g. the `turn_id` from
            `session_start`); empty means the whole session.
        after: Event cursor to continue from (use the `next_cursor` of a
            previous call). Events are retained on a bounded ring, so poll
            with cursors rather than expecting the whole log at the end; when
            `retention_gap` is true some early events have already rolled off.
        include_events: Include the normalised event records in the result
            (large; off by default).
    """
    rejected = v.check_session_id(session_id, "session_result")
    if rejected is not None:
        return _dump(rejected.payload())
    try:
        endpoint = await _discover_api()
        payload = await _result_payload(
            endpoint,
            session_id,
            turn_id=turn_id,
            after=after,
            include_events=include_events,
        )
    except SessionError as exc:
        return _dump(exc.payload())
    except Exception as exc:
        return _dump(v.daemon_unavailable(exc).payload())
    return _dump(payload)


@server.tool()
async def session_wait(
    session_id: str,
    ctx: Context,
    wait_seconds: int = _DEFAULT_WAIT_SECONDS,
    turn_id: str = "",
    after: int = 0,
    include_events: bool = False,
) -> str:
    """Block until a session's turn seals, or the wait budget expires.

    This is the synchronous-but-cheap path: one call, no model-side polling, and
    it returns THE MOMENT the turn finishes rather than burning the whole
    budget. When the budget runs out it returns `done: false` with the partial
    text, `next_wait_seconds`, and a note telling you to RE-ARM this wait —
    never an error, and the run keeps going on the daemon.

    The default budget is 300 s, leaving 120 s of headroom below Hermes's
    420 s `timeouts.tools.sequential_call` ceiling (#3279). Callers on a higher
    client deadline may pass a larger `wait_seconds` explicitly.

    Do NOT poll `session_status`/`session_result` in a loop between waits: those
    return instantly and usually just say "still running", which costs a full
    request each time. Wait instead.

    Args:
        session_id: The id returned by `session_start`.
        wait_seconds: Maximum seconds to block (default 300, under Hermes's
            420 s sequential tool-call ceiling).
        turn_id: Turn to wait for; empty means the session's latest turn.
        after: Event cursor to start collecting text from.
        include_events: Include the normalised event records in the result.
    """
    rejected = v.check_session_id(session_id, "session_wait")
    if rejected is not None:
        return _dump(rejected.payload())
    try:
        endpoint = await _discover_api()
        waited = await _wait_for_turn(endpoint, session_id, turn_id, wait_seconds)
        payload = await _result_payload(
            endpoint,
            session_id,
            turn_id=turn_id,
            after=after,
            include_events=include_events,
            waited_s=waited.waited_s,
        )
        board_unread = await _peek_unread_board_hint(endpoint)
        if board_unread is not None:
            payload["board_unread"] = board_unread
    except SessionError as exc:
        return _dump(exc.payload())
    except Exception as exc:
        return _dump(v.daemon_unavailable(exc).payload())
    return _dump(payload)


@server.tool()
async def session_wait_any(
    session_ids: list[str],
    ctx: Context,
    wait_seconds: int = _DEFAULT_WAIT_SECONDS,
    include_events: bool = False,
) -> str:
    """Block until ANY ONE of several sessions finishes, then report all of them.

    The fan-out counterpart of `session_wait`, and the right call when you own
    more than one child. Calling `session_wait` once per child spends most of
    those calls timing out on whichever child happens to be slow, and each of
    them costs a whole turn at the caller's live context size. Hand the whole
    set over here instead: the call returns THE MOMENT any child's turn seals,
    so one turn buys one real completion event.

    The session that woke you comes back with its collected `text`; any other
    session that sealed in the same tick, and every child still running, is
    reported by id so a wide fan-out stays one bounded payload. Collect the
    others with `session_result`.

    Args:
        session_ids: Session ids returned by `session_start` (1 to 16).
        wait_seconds: Maximum seconds to block (default 300, the same budget as
            `session_wait`, under Hermes's 420 s sequential tool-call ceiling).
            Pass a larger value explicitly if your client permits longer calls.
        include_events: Include the normalised event records for the session
            that woke you.

    """
    ids = [sid for sid in (session_ids or []) if sid]
    if not ids:
        return _dump(
            v.ToolError(
                "missing_argument",
                "session_ids is required",
                "Pass the ids session_start returned, e.g. "
                'session_wait_any(session_ids=["sess-...", "sess-..."]).',
            ).payload()
        )
    if len(ids) > _MAX_WAIT_ANY_SESSIONS:
        return _dump(
            v.ToolError(
                "invalid_argument",
                f"session_ids accepts at most {_MAX_WAIT_ANY_SESSIONS} ids (got {len(ids)})",
                "Wait on the live children only and re-arm with the rest once a batch returns.",
            ).payload()
        )
    for session_id in ids:
        rejected = v.check_session_id(session_id, "session_wait_any")
        if rejected is not None:
            return _dump(rejected.payload())
    rejected = v.check_seconds("wait_seconds", wait_seconds, minimum=0, tool="session_wait_any")
    if rejected is not None:
        return _dump(rejected.payload())
    unique = list(dict.fromkeys(ids))
    try:
        endpoint = await _discover_api()
        wait_any = await _wait_for_any(endpoint, unique, wait_seconds)
        payload = await _wait_any_payload(
            endpoint, wait_any.records, wait_any.waited_s, include_events
        )
        board_unread = await _peek_unread_board_hint(endpoint)
        if board_unread is not None:
            payload["board_unread"] = board_unread
    except SessionError as exc:
        return _dump(exc.payload())
    except Exception as exc:
        return _dump(v.daemon_unavailable(exc).payload())
    return _dump(payload)


@server.tool()
async def session_kill(session_id: str, ctx: Context) -> str:
    """Terminate a clud session (and any turn it is running).

    Args:
        session_id: The id returned by `session_start`.
    """
    rejected = v.check_session_id(session_id, "session_kill")
    if rejected is not None:
        return _dump(rejected.payload())
    try:
        endpoint = await _discover_api()
    except Exception as exc:
        return _dump(v.daemon_unavailable(exc).payload())
    try:
        resp = await _api(endpoint, HttpMethod.DELETE, f"/v1/sessions/{session_id}")
    except _TRANSPORT_ERRORS as exc:
        return _dump({"error": f"kill transport error: {exc}", "session_id": session_id})
    status, payload = resp.status, resp.payload
    if status != 200:
        return _dump({"error": f"kill failed ({status}): {payload}", "session_id": session_id})
    return _dump({"session_id": session_id, "status": "terminated"})


def _default_client_msg_id(session_id: str, message: str) -> str:
    """Stable id for one (session, message) pair, so a retried call dedupes."""
    digest = hashlib.sha256(f"{session_id}\n{message}".encode()).hexdigest()[:16]
    return f"mcp-{digest}"


@server.tool()
async def session_inject(
    session_id: str,
    message: str,
    ctx: Context,
    interrupt: bool = False,
    client_msg_id: str = "",
    ticket: str = "",
    kind: str = "directive",
) -> str:
    """Inject a user message into a RUNNING clud session (steer it mid-run).

    The message becomes the session's next user turn. By default it is queued
    and delivered when the current turn ends. With `interrupt=true`, the running
    turn is interrupted and the message starts right away. It is never a system
    override. Every call returns `{accepted, state, seq}`. `state` is
    `queued`, `delivered` (with `turn_id`), `failed` (with `error`) or
    `superseded` (a newer directive replaced it before delivery). The
    injection is recorded on the session (`injections[]` in its record) with
    who sent it and when.

    `kind="directive"` (the default) replaces earlier directives only from
    the same sender. Pending directives from other senders remain queued
    in submission order. Replaced directives stay in `injections[]` marked
    `superseded_by_seq`. `kind="note"` is informational and never supersedes.
    Each entry records
    `message_sha256` as provenance.

    Works for daemon sessions (`session_start`) on Claude, Codex, and
    Antigravity. A terminated session returns `session_sealed`. An unsupported
    harness returns `harness_not_supported` and names the harness.
    Interactive PTY sessions are not daemon sessions; use `board_post` for
    those.

    Args:
        session_id: The id returned by `session_start` (`sess-...`).
        message: The text the agent receives as its next user turn.
        interrupt: Interrupt the running turn instead of waiting for it.
        client_msg_id: Per-sender idempotency key. A repeat with the same key
            is never delivered twice. Defaults to a hash of session_id + message.
        ticket: Optional ticket/issue reference recorded with the injection.
        kind: `directive` (replaces earlier directives from this sender) or `note`.
    """
    try:
        injection_kind = InjectionKind(kind)
    except ValueError:
        return _dump(
            {
                "accepted": False,
                "session_id": session_id,
                "error": f"kind must be 'directive' or 'note', not {kind!r}",
            }
        )
    if not message.strip():
        return _dump(
            {"accepted": False, "session_id": session_id, "error": "message must not be empty"}
        )
    try:
        endpoint = await _discover_api()
    except Exception as exc:
        return _dump(
            {
                "accepted": False,
                "session_id": session_id,
                "error": f"could not discover clud daemon API: {exc}",
            }
        )
    request = InjectTurn(
        message=message,
        client_msg_id=client_msg_id or _default_client_msg_id(session_id, message),
        interrupt=bool(interrupt),
        sender=_board_identity() or "mcp",
        kind=injection_kind,
        ticket=ticket or None,
    )
    path = f"/v1/sessions/{urllib.parse.quote(session_id, safe='')}/inject"
    try:
        resp = await _api(endpoint, HttpMethod.POST, path, request.to_wire())
    except _TRANSPORT_ERRORS as exc:
        return _dump(
            {
                "accepted": False,
                "session_id": session_id,
                "error": f"inject transport error: {exc}",
            }
        )
    status, payload = resp.status, resp.payload
    if status == 202:
        try:
            return _dump(InjectionReply.from_wire(payload).to_wire())
        except ValueError as exc:
            return _dump({"accepted": False, "session_id": session_id, "error": str(exc)})
    detail = ApiError.from_wire(payload)
    return _dump(
        {
            "accepted": False,
            "session_id": session_id,
            "code": detail.code,
            "error": f"inject failed ({status}): {detail.message}",
        }
    )


#: Where this agent's next ``board_read`` resumes; per bridge process.
_board_cursor = 0

#: How many ``all``-broadcast messages a fresh bridge replays on its FIRST read.
#: A new session starts its cursor at zero, so it re-delivered the whole board
#: backlog: measured 2026-11-02, 38-39 unrelated progress reports from other
#: repos, ~26 KB, in every fresh session (46 such results in one day's
#: transcripts). Messages addressed to THIS agent are never capped — that is the
#: steering channel and dropping one would change behaviour. Older broadcasts
#: stay on the board and stay reachable with an explicit ``board_read(after=0)``.
DEFAULT_FIRST_READ_BROADCASTS = 8

#: Override for :data:`DEFAULT_FIRST_READ_BROADCASTS`. A negative number (or a
#: non-integer) replays the whole backlog — the rollback, since it restores the
#: pre-cap behaviour exactly. ``0`` means "no broadcasts on the first read".
FIRST_READ_BROADCASTS_ENV_VAR = "CLUD_BOARD_FIRST_READ_BROADCASTS"

#: True once this process has read the board; the cap is a first-read thing.
#: Later reads return deltas, which are small by construction.
_board_first_read_done = False

#: Longest single ``board_read`` block, in seconds.
#:
#: A caller that polls the board on a timer pays a WHOLE model turn per poll: a
#: measured 24 h window held 352 ``board_read`` calls of which 173 (49%) returned
#: ``messages: []`` — half the calls existed only to learn that nothing had been
#: said, at the session's live context (~250-360 k tokens) each. ``wait_seconds``
#: turns that loop into one call that returns the moment a message lands.
#:
#: The bridge cannot see the client's tool-call deadline (Hermes: 420 s by
#: default, 600 s in the observed harness), and a call that outlives it is
#: abandoned client-side — the agent pays the turn and gets nothing, the exact
#: waste this removes. So the wait is capped below the common deadline and the
#: payload says it was capped rather than silently shortening.
BOARD_MAX_WAIT_SECONDS = 540

#: Wait suggested to a caller that polled with no budget and found nothing.
#: Short enough that a truly empty board still returns promptly, long enough
#: that an idle supervisor stops spinning.
BOARD_POLL_REARM_SECONDS = 120


#: Stable per-process fallback board identity minted when neither
#: ``CLUD_BOARD_ID`` nor ``CLUD_SESSION_ID`` is set (e.g. Hermes or standalone
#: MCP clients, #3056). Released automatically on bridge shutdown if claimed,
#: using the cached endpoint directly (never spawning a stopped daemon).
_fallback_board_id: str | None = None
_fallback_lease_claimed: bool = False
_fallback_lease_endpoint: DaemonEndpoint | None = None
_FALLBACK_RELEASE_TIMEOUT_SECONDS = 2.0


def _board_identity() -> str:
    """This agent's bulletin-board address: ``CLUD_BOARD_ID``, ``CLUD_SESSION_ID``,
    or a stable per-process fallback ``mcp-<pid>-<hex>`` when both are unset.
    """
    explicit = (
        os.environ.get("CLUD_BOARD_ID", "").strip() or os.environ.get("CLUD_SESSION_ID", "").strip()
    )
    if explicit:
        return explicit
    global _fallback_board_id
    if _fallback_board_id is None:
        _fallback_board_id = f"mcp-{os.getpid()}-{secrets.token_hex(4)}"
    return _fallback_board_id


async def _release_fallback_board_lease() -> None:
    """Best-effort release of any board lease claimed under the fallback id.

    Uses the cached endpoint recorded when the lease was acquired rather than
    calling ``_discover_api()`` (which would spawn a stopped daemon via
    ``ensure_daemon``), bounded by a tight shutdown timeout.
    """
    global _fallback_lease_claimed, _fallback_lease_endpoint
    if not _fallback_lease_claimed or not _fallback_board_id or _fallback_lease_endpoint is None:
        return
    fallback_id = _fallback_board_id
    endpoint = _fallback_lease_endpoint
    _fallback_lease_claimed = False
    _fallback_lease_endpoint = None
    try:
        with anyio.move_on_after(_FALLBACK_RELEASE_TIMEOUT_SECONDS):
            await _api(
                endpoint,
                HttpMethod.POST,
                "/v1/board/agents",
                {"id": fallback_id, "release": True},
            )
    except Exception:
        pass


#: Per-subagent read state. Claude Code's subagents share their parent's
#: bridge process, so a subagent names itself with ``agent_id`` (handed to it
#: by clud's ``SubagentStart`` hook) and gets its own cursor here; the
#: process's own identity keeps using ``_board_cursor`` above.
_sub_cursors: dict[str, int] = {}
_sub_first_read_done: set[str] = set()


def _caller_identity(agent_id: str) -> str:
    """The board id a tool call speaks for: ``agent_id`` or this process's."""
    return (agent_id or "").strip() or _board_identity()


def _is_sub(identity: str) -> bool:
    return identity != _board_identity()


def _cursor_for(identity: str) -> _CursorState:
    """Cursor and first-read state for ``identity``."""
    if _is_sub(identity):
        return _CursorState(_sub_cursors.get(identity, 0), identity in _sub_first_read_done)
    return _CursorState(_board_cursor, _board_first_read_done)


def _store_cursor(identity: str, cursor: int) -> None:
    global _board_cursor, _board_first_read_done
    if _is_sub(identity):
        _sub_cursors[identity] = cursor
        _sub_first_read_done.add(identity)
    else:
        _board_cursor = cursor
        _board_first_read_done = True


def _github_slug(url: str) -> str:
    """``owner/repo`` from an https or ssh GitHub remote URL, else ``""``."""
    _, sep, rest = url.strip().partition("github.com")
    if not sep:
        return ""
    rest = rest.lstrip(":/").rstrip("/")
    rest = rest.removesuffix(".git")
    parts = rest.split("/")
    return rest if len(parts) == 2 and all(parts) else ""


def _find_worktree_and_git_dir(cwd: str) -> _GitDirInfo | None:
    """Worktree root and git_dir for the checkout containing ``cwd``."""
    here = Path(cwd).resolve()
    for root in (here, *here.parents):
        dot_git = root / ".git"
        if dot_git.is_dir():
            return _GitDirInfo(root, dot_git)
        if dot_git.is_file():
            pointer = dot_git.read_text(encoding="utf-8").strip()
            if not pointer.startswith("gitdir:"):
                return None
            target = pointer.removeprefix("gitdir:").strip()
            if not target:
                return None
            return _GitDirInfo(root, (root / target).resolve())
    return None


def _origin_slug(config_text: str) -> str:
    """GitHub slug of ``[remote "origin"]`` in a git config file's text."""
    in_origin = False
    for raw in config_text.splitlines():
        line = raw.strip()
        if line.startswith("["):
            in_origin = line.replace(" ", "") == '[remote"origin"]'
        elif in_origin and line.startswith("url"):
            return _github_slug(line.partition("=")[2])
    return ""


def _git_facts(cwd: str) -> RepoLocation:
    """``{"repo", "branch", "worktree"}`` for ``cwd``, read from ``.git`` files.

    No git process: the bridge may not spawn one (``subprocess`` is banned)
    and these facts are plain files. Missing facts are omitted.
    """
    branch = None
    repo = None
    worktree = None
    try:
        found = _find_worktree_and_git_dir(cwd)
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
        slug = _origin_slug((common / "config").read_text(encoding="utf-8"))
        if slug:
            repo = slug
    except OSError:
        pass
    return RepoLocation(repo, branch, worktree)


async def _agent_card(endpoint: DaemonEndpoint, identity: str) -> AgentCard:
    """The daemon's card for an identity, or an empty card."""
    if not identity:
        return AgentCard()
    path = "/v1/board/agents/" + urllib.parse.quote(identity, safe="")
    resp = await _board_api(endpoint, HttpMethod.GET, path)
    if resp.status != 200:
        return AgentCard()
    try:
        return AgentCard.from_wire(resp.payload)
    except ValueError:
        return AgentCard()


@server.tool()
async def board_whoami(agent_id: str = "") -> str:
    """Return this agent's bulletin-board address and its directory card.

    The card carries `parent` (who spawned you), `cwd` and `working_on` (the
    "what I'm working on now" slot; set it with `board_status`).

    Args:
        agent_id: A subagent's own board id, as given to it at start (clud's
            SubagentStart context). Leave empty in a top-level agent.
    """
    identity = _caller_identity(agent_id)
    try:
        endpoint = await _discover_api()
        card = await _agent_card(endpoint, identity)
    except Exception:
        card = AgentCard()
    out = {"id": identity, **card.to_summary()}
    if not identity:
        out["note"] = "no board id: launch through clud or set CLUD_BOARD_ID"
    return _dump(out)


def _normalize_optional_cwd(cwd: str) -> str:
    """Resolve a non-empty relative or ``~``-prefixed path against bridge cwd."""
    cleaned = cwd.strip()
    if not cleaned:
        return ""
    return _resolve_cwd(cleaned, os.getcwd())


async def _resolve_status_location(
    endpoint: DaemonEndpoint, identity: str, cwd: str
) -> _StatusLocation:
    """Resolve ``(parent, reported_cwd, probe_cwd)`` for ``board_status``."""
    reported_cwd = _normalize_optional_cwd(cwd) or None
    if _is_sub(identity):
        existing = await _agent_card(endpoint, identity)
        parent = None if existing.parent else (_board_identity() or None)
        if not existing.cwd and not reported_cwd:
            reported_cwd = os.getcwd()
        probe_cwd = reported_cwd or existing.cwd or os.getcwd()
        return _StatusLocation(parent, reported_cwd, probe_cwd)
    reported_cwd = reported_cwd or os.getcwd()
    parent = os.environ.get("CLUD_BOARD_PARENT") or None
    return _StatusLocation(parent, reported_cwd, reported_cwd)


def _format_status_result(payload: object) -> str:
    """Attach an actionable warning when other active agents share the worktree."""
    if isinstance(payload, dict):
        conflicts = payload.get("conflicts")
        if isinstance(conflicts, list) and conflicts:
            peers = [
                c["id"] for c in conflicts if isinstance(c, dict) and isinstance(c.get("id"), str)
            ]
            if peers:
                payload = {
                    **payload,
                    "warning": (
                        f"active agent(s) already occupy this worktree: {', '.join(peers)}. "
                        "Coordinate via board_post or work in a separate worktree before editing."
                    ),
                }
    return _dump(payload)


def _board_query(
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
        params["cwd"] = _normalize_optional_cwd(cwd)
    if active_only:
        params["active_only"] = "true"
    return ("?" + urllib.parse.urlencode(params)) if params else ""


@server.tool()
async def board_status(
    working_on: str,
    agent_id: str = "",
    cwd: str = "",
    lease_seconds: int = 0,
) -> str:
    """Set your "what I'm working on now" slot and renew your worktree lease.

    Others see your active/idle state and worktree through `board_agents` and
    `board_repos`. Update it when you start a new step; clear it with an empty
    string when you finish so idle agents do not hold onto the lease.

    If another active agent already occupies the same worktree, the response
    includes `conflicts` and a `warning`.

    Args:
        working_on: One line describing your current task, or `""` to release
            your active lease.
        agent_id: A subagent's own board id (see `board_whoami`); empty in a
            top-level agent.
        cwd: Your working directory; defaults to the bridge's (a subagent in
            a different worktree should pass its own).
        lease_seconds: Optional activity lease duration in seconds (default 0
            uses the daemon default of 300 s; clamped to 1..900 s).
    """
    identity = _caller_identity(agent_id)
    if not identity:
        return _dump({"error": "no board id: launch through clud or set CLUD_BOARD_ID"})
    rejected = v.check_seconds("lease_seconds", lease_seconds, minimum=0, tool="board_status")
    if rejected is not None:
        return _dump(rejected.payload())
    try:
        endpoint = await _discover_api()
    except Exception as exc:
        return _dump(v.daemon_unavailable(exc).payload())
    loc = await _resolve_status_location(endpoint, identity, cwd)
    facts = _git_facts(loc.probe_cwd)
    lease_ttl_ms = int(lease_seconds * 1000) if lease_seconds > 0 else None
    update = AgentUpdate(
        identity,
        working_on,
        loc.parent,
        loc.reported_cwd,
        facts.worktree,
        facts.repo,
        facts.branch,
        lease_ttl_ms,
    )
    resp = await _board_api(endpoint, HttpMethod.POST, "/v1/board/agents", update.to_wire())
    if resp.status != 200:
        return _dump({"error": f"status update failed ({resp.status}): {resp.payload}"})
    global _fallback_lease_claimed, _fallback_lease_endpoint
    if _fallback_board_id and identity == _fallback_board_id:
        active = bool(working_on.strip())
        _fallback_lease_claimed = active
        _fallback_lease_endpoint = endpoint if active else None
    return _format_status_result(resp.payload)


@server.tool()
async def board_agents(
    parent: str = "",
    repo: str = "",
    cwd: str = "",
    active_only: bool = False,
) -> str:
    """List agents on the board with worktree, activity state and lease info.

    Args:
        parent: Only this agent's direct children (pass your own id to see
            the sub-agents you spawned). Empty lists everyone.
        repo: Filter by GitHub `owner/repo` slug.
        cwd: Filter to agents in the same git worktree (or directory) as `cwd`.
        active_only: When true, return only agents holding an unexpired lease.
    """
    try:
        endpoint = await _discover_api()
    except Exception as exc:
        return _dump(v.daemon_unavailable(exc).payload())
    path = "/v1/board/agents" + _board_query(
        parent=parent, repo=repo, cwd=cwd, active_only=active_only
    )
    resp = await _board_api(endpoint, HttpMethod.GET, path)
    if resp.status != 200 or not isinstance(resp.payload, dict):
        return _dump({"error": f"list failed ({resp.status}): {resp.payload}"})
    return _dump_page(resp.payload)


@server.tool()
async def board_repos(
    repo: str = "",
    cwd: str = "",
    active_only: bool = False,
) -> str:
    """Show repo/worktree occupancy across main agents and sub-agents.

    Groups board agents by canonical git worktree so you can see who is
    actively working in each checkout vs idle before making edits.

    Args:
        repo: Filter by GitHub `owner/repo` slug.
        cwd: Filter to the worktree containing `cwd`.
        active_only: When true, include only active lease holders.
    """
    try:
        endpoint = await _discover_api()
    except Exception as exc:
        return _dump(v.daemon_unavailable(exc).payload())
    path = "/v1/board/repos" + _board_query(repo=repo, cwd=cwd, active_only=active_only)
    resp = await _board_api(endpoint, HttpMethod.GET, path)
    if resp.status != 200 or not isinstance(resp.payload, dict):
        return _dump({"error": f"repos list failed ({resp.status}): {resp.payload}"})
    return _dump_page(resp.payload)


@server.tool()
async def board_post(to: str, body: str, agent_id: str = "") -> str:
    """Post a message on clud's agent bulletin board.

    Args:
        to: The recipient's board id (see `board_whoami` / `board_agents`),
            or "all".
        body: The message text.
        agent_id: A subagent's own board id, so the message is from it; empty
            in a top-level agent.
    """
    try:
        endpoint = await _discover_api()
    except Exception as exc:
        return _dump(v.daemon_unavailable(exc).payload())
    message = BoardPost(to, _caller_identity(agent_id), body)
    resp = await _board_api(endpoint, HttpMethod.POST, "/v1/board/messages", message.to_wire())
    if resp.status != 201:
        return _dump({"error": f"post failed ({resp.status}): {resp.payload}"})
    return _dump(resp.payload)


def _first_read_broadcast_cap() -> int:
    """Broadcasts a fresh process replays on its first read; negative = no cap."""
    raw = os.environ.get(FIRST_READ_BROADCASTS_ENV_VAR, "").strip()
    if not raw:
        return DEFAULT_FIRST_READ_BROADCASTS
    try:
        return int(raw)
    except ValueError:
        # An unparseable override must not silently truncate the board: replay it.
        return -1


@dataclass(frozen=True)
class _BoardPollResult:
    page: BoardPage | None
    error: WirePayload | None


@dataclass(frozen=True)
class _CodexExtract:
    section: object
    families: object


def _bound_first_read(page: BoardPage) -> WirePayload:
    """Keep direct messages and cap initial broadcast replay."""
    limited = page.with_broadcast_limit(_first_read_broadcast_cap())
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


def _dump_page(payload: dict) -> str:
    """Serialize a board page without indentation.

    Board pages are parsed, not read: the pretty-printed form of a measured
    39-message page cost 27,359 bytes against 24,579 compact (10.2%), and the
    page is re-sent on every later request of the session.
    """
    try:
        return json.dumps(v.normalize(WirePayload(payload)), separators=(",", ":"), default=str)
    except (TypeError, ValueError):
        return json.dumps({"error": "result was not JSON-serializable"})


_BOARD_LONG_POLL_SLICE_SECONDS = 15.0


def _board_wait_budget(wait_seconds: int) -> float:
    """Seconds this call may block: ``wait_seconds`` capped for the client."""
    return min(float(wait_seconds), float(BOARD_MAX_WAIT_SECONDS))


async def _peek_unread_board_hint(endpoint: DaemonEndpoint) -> WirePayload | None:
    """Non-destructive unread direct-mail hint piggybacked on wait results (#2955)."""
    identity = _board_identity()
    if not identity:
        return None
    stored_cursor = _cursor_for(identity).cursor
    query = urllib.parse.urlencode(
        {
            "to": identity,
            "direct_only": "true",
            "dedup_direct": "true",
            "peek": "true",
            "limit": 8,
            "after": stored_cursor,
        }
    )
    try:
        resp = await _board_api(endpoint, HttpMethod.GET, f"/v1/board/messages?{query}")
    except Exception:
        return None
    if resp.status != 200 or not isinstance(resp.payload, dict):
        return None
    raw_messages = resp.payload.get("messages")
    if not isinstance(raw_messages, list):
        return None
    # Filter client-side as well so an older daemon that ignores `direct_only`
    # never triggers false-positive unread hints from broadcasts.
    messages = [m for m in raw_messages if isinstance(m, dict) and m.get("to") == identity]
    if not messages:
        return None
    senders = list(dict.fromkeys(str(m.get("from") or "unknown") for m in messages))
    latest_cursor = max(
        (int(m["cursor"]) for m in messages if isinstance(m.get("cursor"), int)),
        default=stored_cursor,
    )
    return WirePayload(
        {
            "count": len(messages),
            "senders": senders,
            "latest_cursor": latest_cursor,
            "note": (
                f"{len(messages)} unread direct board message(s) waiting for `{identity}`; "
                "call `board_read` to read them."
            ),
        }
    )


async def _board_read_poll(
    endpoint: DaemonEndpoint,
    identity: str,
    cursor: int,
    *,
    dedup_direct: bool,
    budget: float,
) -> _BoardPollResult:
    """Read (and optionally long-poll) `/v1/board/messages` via daemon `wait_ms`."""
    started = time.monotonic()
    attempt = 0
    while True:
        remaining = max(0.0, budget - (time.monotonic() - started)) if budget else 0.0
        if attempt > 0 and remaining < 0.001:
            empty = BoardPage(
                wire=WirePayload({"messages": [], "next_cursor": cursor}),
                messages=(),
                next_cursor=cursor,
            )
            return _BoardPollResult(empty, None)
        wait_ms = (
            max(1, int(min(remaining, _BOARD_LONG_POLL_SLICE_SECONDS) * 1000))
            if remaining >= 0.001
            else 0
        )
        params = WirePayload({"to": identity})
        if dedup_direct:
            params["dedup_direct"] = "true"
        if wait_ms > 0:
            params["wait_ms"] = wait_ms
        params["after"] = cursor
        req_started = time.monotonic()
        resp = await _board_api(
            endpoint, HttpMethod.GET, f"/v1/board/messages?{urllib.parse.urlencode(params)}"
        )
        if resp.status != 200:
            return _BoardPollResult(
                None, WirePayload({"error": f"read failed ({resp.status}): {resp.payload}"})
            )
        try:
            page = BoardPage.from_wire(resp.payload, cursor)
        except ValueError as exc:
            return _BoardPollResult(None, WirePayload({"error": f"invalid board page: {exc}"}))
        attempt += 1
        elapsed = time.monotonic() - started
        if page.messages or not budget or elapsed >= budget or (budget - elapsed) < 0.001:
            return _BoardPollResult(page, None)
        # Fallback for older daemons or unit-test fakes that ignore `wait_ms`:
        # sleep one tick so we never busy-spin.
        if wait_ms > 0 and (time.monotonic() - req_started) < min(0.25, wait_ms / 2000.0):
            await asyncio.sleep(min(_WAIT_TICK_SECONDS, max(0.0, budget - elapsed)))


def _format_empty_board_read(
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


@server.tool()
async def board_read(after: int = -1, wait_seconds: int = 0, agent_id: str = "") -> str:
    """Read new bulletin-board messages addressed to this agent or to "all".

    Each call returns only what arrived since the previous call. Act on any
    instructions from clud, Hermes or the user, and reply with `board_post`.

    Pass `wait_seconds` instead of polling on a timer: the call then blocks
    until a message arrives or the budget expires, so one turn covers the whole
    idle interval. The default 0 returns immediately, exactly as before.

    The first read of a fresh process returns every message addressed to this
    agent, plus the newest 8 broadcasts, and reports `skipped_broadcasts` when
    it withheld older ones — those are still on the board; pass `after=0` to
    replay them from the start.

    Args:
        after: Cursor to read from; -1 (default) continues from the last read.
        wait_seconds: Block up to this many seconds for the next message
            (default 0 = return immediately). Capped at 540 s.
        agent_id: A subagent's own board id, so it reads its own mail with
            its own cursor; empty in a top-level agent.
    """
    identity = _caller_identity(agent_id)
    rejected = v.check_seconds("wait_seconds", wait_seconds, minimum=0, tool="board_read")
    if rejected is not None:
        return _dump(rejected.payload())
    try:
        endpoint = await _discover_api()
    except Exception as exc:
        return _dump(v.daemon_unavailable(exc).payload())
    cursor_state = _cursor_for(identity)
    cursor = cursor_state.cursor if after < 0 else after
    first_read = not cursor_state.first_read_done and after < 0
    budget = _board_wait_budget(wait_seconds)
    capped = budget < float(wait_seconds)
    started = time.monotonic()
    poll = await _board_read_poll(
        endpoint, identity, cursor, dedup_direct=(after < 0), budget=budget
    )
    page, err = poll.page, poll.error
    if err is not None or page is None:
        return _dump(err or {"error": "board read failed"})
    payload = _bound_first_read(page) if first_read else page.wire
    _store_cursor(identity, page.next_cursor)
    waited_s = round(time.monotonic() - started, 1)
    if not page.messages:
        payload = _format_empty_board_read(payload, waited_s, budget, capped)
    elif waited_s >= _WAIT_TICK_SECONDS:
        payload = {**payload, "waited_s": waited_s}
    return _dump_page(payload)


@server.tool()
async def dry_run(
    prompt: str,
    ctx: Context,
    backend: str = "claude",
    model: str = "",
    extra_flags: str = "",
) -> str:
    """Resolve `clud -p <prompt>` to its LaunchPlan JSON without executing it.

    Args:
        prompt: The prompt that would be passed to `clud -p`.
        backend: "claude" (default), "codex", or "antigravity".
        model: Optional `--model` override.
        extra_flags: Optional space-separated extra clud flags.
    """
    clud_bin = _clud_bin()
    rejected = v.first_error(
        v.check_prompt(prompt, "dry_run"),
        v.check_backend(backend, "dry_run"),
        v.check_model(model),
        v.check_extra_flags(extra_flags),
        v.check_clud_bin(clud_bin),
    )
    if rejected is not None:
        return _dump(rejected.payload())
    argv = [clud_bin, "--dry-run", "-p", prompt]
    parsed_backend = Backend.from_wire(backend)
    if parsed_backend is Backend.CODEX:
        argv.append("--codex")
    elif parsed_backend is Backend.ANTIGRAVITY:
        argv.append("--antigravity")
    if model:
        argv.extend(("--model", model))
    if extra_flags:
        argv.extend(shlex.split(extra_flags))
    proc = await asyncio.create_subprocess_exec(
        *argv,
        stdin=asyncio.subprocess.DEVNULL,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    try:
        out, err = await _communicate_bounded(proc, _CLI_DRY_RUN_TIMEOUT)
    except asyncio.TimeoutError:
        return _dump({"error": f"clud --dry-run timed out after {int(_CLI_DRY_RUN_TIMEOUT)}s"})
    raw = out.decode("utf-8", "replace")
    start, end = raw.find("{"), raw.rfind("}")
    if start != -1 and end > start:
        try:
            plan = json.loads(raw[start : end + 1])
            return json.dumps(plan, indent=2)
        except json.JSONDecodeError:
            pass
    return raw + (("\n" + err.decode("utf-8", "replace")) if err else "")


@server.tool()
async def run_json(
    prompt: str,
    ctx: Context,
    backend: str = "claude",
    cwd: str = "",
    model: str = "",
    safe: bool = False,
    timeout: int = 1800,
    resume_session_id: str = "",
) -> str:
    """Run a headless clud turn and return the translated, structured JSON.

    Blocking convenience wrapper: `session_start` + `session_wait` + the
    collected result, with the same JSON shape it always returned. Prefer the
    `session_*` tools when the run may outlive the caller's tool-call deadline,
    since this one can only report what it managed to wait for.

    Args:
        prompt: The task message for the turn.
        backend: "claude" (default), "codex", or "antigravity".
        cwd: Working directory for the run (defaults to the bridge's cwd).
        model: Optional model override persisted on the session.
        safe: If true, create the session in `--safe` (non-YOLO) mode.
        timeout: Maximum seconds to wait for the turn to finish.
        resume_session_id: Reuse an existing logical session instead of
            creating a new one (enables multi-turn conversations).
    """
    rejected = v.check_seconds("timeout", timeout, minimum=1, tool="run_json")
    if rejected is not None:
        return _dump(rejected.payload())
    try:
        started = await _resolve_and_start(
            prompt, backend, cwd, model, safe, "", resume_session_id, tool="run_json"
        )
        endpoint, session_id, turn_id = started.endpoint, started.session_id, started.turn_id
        waited = await _wait_for_turn(endpoint, session_id, turn_id, timeout)
        record = waited.record
    except (SessionError, v.ToolError) as exc:
        return _dump(exc.payload())

    if not record.turn_done(turn_id):
        return (
            f"error: turn did not finish within {timeout}s "
            f"(last state '{record.state.to_wire()}'); session_id={session_id}, "
            f"turn_id={turn_id}. The daemon still owns the run - probe it with "
            "session_result instead of relaunching."
        )

    try:
        collected = await _collect_events(endpoint, session_id, turn_id=turn_id)
    except (SessionError, v.ToolError) as exc:
        return _dump(exc.payload())
    result = {
        "session_id": session_id,
        "turn_id": turn_id,
        "state": record.state.to_wire(),
        "text": collected.text,
        "events": collected.to_wire_events(),
        "truncated": collected.truncated,
    }
    turn = record.turn(turn_id)
    _attach_antigravity_result(
        result,
        record,
        collected,
        turn_state=turn.state if turn else None,
        turn_disposition=turn.disposition if turn else None,
    )
    return json.dumps(result, indent=2)


def _merge_str_map(target: dict[str, str], raw: object) -> None:
    if not isinstance(raw, dict):
        return
    for key, val in raw.items():
        if isinstance(key, str) and isinstance(val, str):
            target[key] = val


_BUNDLED_CODEX_CHECKED_AT = "2026-12-15T00:00:00Z"
_CODEX_FAMILY_DEFAULT_EFFORTS: dict[str, str] = {
    "astra": "medium",
    "sol": "low",
    "terra": "medium",
    "luna": "medium",
}


def _extract_manifest_codex(doc: WirePayload) -> _CodexExtract:
    checked_at = doc.get("checked_at")
    if not isinstance(checked_at, str) or checked_at < _BUNDLED_CODEX_CHECKED_AT:
        return _CodexExtract(None, None)
    defaults = doc.get("defaults")
    codex_default = defaults.get("codex") if isinstance(defaults, dict) else None
    return _CodexExtract(codex_default, doc.get("families"))


def _extract_server_settings_codex(doc: WirePayload) -> _CodexExtract:
    sections = doc.get("sections")
    if not isinstance(sections, dict):
        return _CodexExtract(None, None)
    codex = sections.get("codex")
    if not isinstance(codex, dict):
        return _CodexExtract(None, None)
    return _CodexExtract(codex, codex.get("families"))


def _apply_codex_cache(
    path: Path,
    *,
    extract_section,
    model_key: str,
    effort_key: str,
    source_name: str,
    state: WirePayload,
    families: dict[str, str],
) -> None:
    try:
        doc = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return
    if not isinstance(doc, dict):
        return
    extracted = extract_section(WirePayload(doc))
    section, fam_map = extracted.section, extracted.families
    _merge_str_map(families, fam_map)
    if not isinstance(section, dict):
        return
    model = section.get(model_key)
    if isinstance(model, str) and model:
        state["default_model"] = model
        state["source"] = source_name
    effort = section.get(effort_key)
    if isinstance(effort, str) and effort:
        state["default_effort"] = effort


def _cached_codex_models_fallback() -> WirePayload:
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
    # Apply Pages manifest first, then server-settings.json on top so live
    # server-settings overrides from `main` take precedence over stale Pages.
    _apply_codex_cache(
        home / ".clud" / "cache" / "models" / "manifest.json",
        extract_section=_extract_manifest_codex,
        model_key="model",
        effort_key="effort",
        source_name="published_cache",
        state=state,
        families=families,
    )
    _apply_codex_cache(
        home / ".clud" / "cache" / "server-settings" / "server-settings.json",
        extract_section=_extract_server_settings_codex,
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
        for family, wire_id in families.items()
    ]
    return WirePayload(
        {
            "codex": {
                "default_model": default_model,
                "default_effort": default_effort,
                "default_source": source,
                "families": families,
                "models": models,
            }
        }
    )


@server.tool()
async def list_models(backend: str = "") -> str:
    """Return the current server-updated provider models and defaults (e.g. Codex Astra 6.3).

    Reads live server-side settings and published model manifests via the clud
    daemon so newly promoted models (such as Codex 6.3 / Astra 6.3 or future
    releases) appear automatically without upgrading the MCP bridge.

    Args:
        backend: Optional backend filter (currently "codex", or "" for all).
    """
    filter_backend = (backend or "").strip().lower()
    if filter_backend:
        try:
            Backend.from_wire(filter_backend)
        except ValueError:
            return _dump(
                v.ToolError(
                    "invalid_argument",
                    f"backend must be '', 'codex', 'claude', or 'antigravity', not {backend!r}",
                    "Pass backend='codex' or omit backend to inspect all server-updated models.",
                ).payload()
            )
    payload: WirePayload | None = None
    try:
        endpoint = await _discover_api()
        resp = await _api(endpoint, HttpMethod.GET, "/v1/models")
        if resp.status == 200 and isinstance(resp.payload, dict):
            payload = WirePayload(resp.payload)
    except Exception:
        payload = None
    if payload is None:
        payload = _cached_codex_models_fallback()
    if filter_backend:
        if filter_backend in payload:
            return _dump({filter_backend: payload[filter_backend]})
        return _dump({filter_backend: {"note": "managed by harness default"}})
    return _dump(payload)


@server.tool()
async def serve_start(backend: str = "codex", openrouter: bool = False, port: int = 0) -> str:
    """Start a local Claude/Codex model API and return connection details for Hermes.

    Returns base_url, models_url, messages_url, auth_header and client_token.
    This exposes the Anthropic Messages protocol, including streaming and tools;
    it does not expose OpenAI Chat Completions or Responses endpoints. The token
    authenticates local clients; keep it private. Upstream credentials are never
    returned. An identical repeat reuses the running gateway. This MCP server
    owns the gateway and stops it on disconnect; use serve_stop to stop earlier.

    Args:
        backend: "codex" (default, clud auth login codex or OPENAI_API_KEY) or
            "claude" (ANTHROPIC_API_KEY).
        openrouter: Add the route configured by clud auth login openrouter.
        port: Loopback port; 0 chooses an available port.
    """
    return _dump(await _gateway.start(_clud_bin(), backend, openrouter, port))


@server.tool()
async def serve_status() -> str:
    """Discover the MCP-owned gateway's URL, protocol and client authentication.

    Returns running=false when no managed gateway is alive. Use serve_start to
    create one. No connection to an upstream model is required for this probe.
    """
    return _dump(_gateway.status())


@server.tool()
async def serve_stop() -> str:
    """Stop and reap the MCP-owned model gateway; safe to repeat."""
    return _dump(await _gateway.stop())


def main() -> None:
    """Run the bridge over stdio until the client disconnects."""
    server.run("stdio")


if __name__ == "__main__":
    main()
