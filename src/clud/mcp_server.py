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
import http.client
import json
import logging
import os
import secrets
import shlex
import time
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Mapping
from contextlib import asynccontextmanager
from pathlib import Path

import anyio
from mcp.server.mcpserver import MCPServer
from mcp.server.mcpserver.context import Context

from clud import _mcp_helpers as _h
from clud import _mcp_sessions as _sessions
from clud import mcp_validate as v
from clud._json_node import JsonNode, encode_json, parse_json_text, parse_json_tree
from clud._mcp_helpers import (
    ApiDiscoveryResult as _ApiDiscoveryResult,
)
from clud._mcp_helpers import (
    ApiResponse,
    SessionError,
    TurnWaitResult,
)
from clud._mcp_wire import (
    BoardUnreadWire,
    BoardWaitWire,
    ErrorWire,
    RunJsonWire,
    WhoamiWire,
    dump_page,
)
from clud._mcp_wire import dump_payload as _dump
from clud.backend_protocol import (
    AgentCard,
    AgentUpdate,
    ApiError,
    Backend,
    BoardPage,
    BoardPost,
    DaemonEndpoint,
    HttpMethod,
    InjectionKind,
    InjectionReply,
    InjectTurn,
    RequestBody,
    SessionRecord,
)
from clud.backend_protocol import (
    SessionEvent as SessionEvent,
)
from clud.serve_mcp import GatewayManager, parse_gateway_backend

#: Upper bound on harness output returned to the client, in characters. Hermes'
#: own MCP client hard-caps a single result at 2,000,000 chars; stay well under
#: it. Log notifications are additionally capped so a chatty harness cannot
#: flood the client's log stream.
_RESULT_CHAR_CAP = 1_000_000
_LOG_LINE_CAP = 2_000

_logger = logging.getLogger(__name__)
_gateway = GatewayManager()


#: The bridge keeps no per-connection lifespan state.
_ToolContext = Context[None]


@asynccontextmanager
async def _gateway_lifespan(app):
    del app
    try:
        yield None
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


def _build_argv(prompt: str, backend: Backend, model: str, extra_flags: str) -> list[str]:
    return _h.build_argv(os.environ.get("CLUD_BIN", "clud"), prompt, backend, model, extra_flags)


@server.tool()
async def run(
    prompt: str,
    ctx: _ToolContext,
    backend: str = "claude",  # stringly-ok: MCP tool schema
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
    workdir = _h.resolve_cwd(cwd, "") if cwd else None
    try:
        harness = v.parse_launch_backend(backend, prompt, "run")
        v.raise_first(
            v.check_goal_length(prompt),
            v.check_model(model),
            v.check_extra_flags(extra_flags),
            v.check_cwd(cwd, workdir or ""),
            v.check_seconds("timeout", timeout, minimum=1, tool="run"),
            v.check_clud_bin(clud_bin),
        )
    except v.ToolError as rejected:
        return _dump(rejected.payload())

    argv = _build_argv(prompt, harness, model, extra_flags)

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
        output = await asyncio.wait_for(
            _h.stream_and_capture(
                proc, ctx, result_char_cap=_RESULT_CHAR_CAP, log_line_cap=_LOG_LINE_CAP
            ),
            timeout=timeout,
        )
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


def _clud_bin() -> str:
    return os.environ.get("CLUD_BIN", "clud")


def _daemon_state_dir() -> Path:
    """Resolve the daemon state directory (``CLUD_DAEMON_STATE_DIR`` or ``~/.clud/state``)."""
    explicit = os.environ.get("CLUD_DAEMON_STATE_DIR", "").strip()
    if explicit:
        return Path(explicit)
    return Path.home() / ".clud" / "state"


_CLI_API_INFO_TIMEOUT = 30.0
_CLI_DRY_RUN_TIMEOUT = 60.0


async def _run_api_info_cli(clud_bin: str, *extra_args: str) -> _ApiDiscoveryResult:
    return await _h.run_api_info_cli(clud_bin, *extra_args, timeout=_CLI_API_INFO_TIMEOUT)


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
    found = await _sessions.discover_api_via_cli(_HOST, clud_bin)
    if found.endpoint is not None:
        return found.endpoint
    cli_err = found.error
    explicit_bin = bool(os.environ.get("CLUD_BIN", "").strip())
    explicit_state_dir = bool(os.environ.get("CLUD_DAEMON_STATE_DIR", "").strip())
    if _h.allow_state_dir_fallback(cli_err, explicit_bin, explicit_state_dir):
        direct = await _sessions.discover_api_from_state_dir(
            _HOST,
        )
        if direct is not None:
            return direct
    if not explicit_bin:
        for candidate in _candidate_clud_bins(clud_bin):
            candidate_found = await _sessions.discover_api_via_cli(_HOST, candidate)
            if candidate_found.endpoint is not None:
                return candidate_found.endpoint
    raise RuntimeError(f"clud daemon api-info failed: {cli_err}")


async def _api(
    endpoint: DaemonEndpoint,
    method: HttpMethod,
    path: str,
    body: RequestBody | None = None,
    headers: Mapping[str, str] | None = None,
) -> ApiResponse:
    """Off-loop wrapper around :func:`_h.http_json`."""
    return await asyncio.to_thread(_h.http_json, endpoint, method, path, body, headers)


async def _board_api(
    endpoint: DaemonEndpoint,
    method: HttpMethod,
    path: str,
    body: RequestBody | None = None,
    headers: Mapping[str, str] | None = None,
) -> ApiResponse:
    """:func:`_api` for board tools: a transport failure becomes a payload.

    An uncaught timeout or connection error surfaced to the MCP client as a
    bare "Error executing tool" with no text (#3191). Status ``0`` marks a
    request that never got an HTTP response.
    """
    try:
        return await _api(endpoint, method, path, body, headers)
    except Exception as exc:  # any transport failure must reach the caller as text
        detail = _h.describe_exc(exc)
        error = ErrorWire(error=f"daemon API unreachable: {endpoint.base_url}{path}: {detail}")
        return ApiResponse(0, parse_json_tree(error))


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
        return SessionRecord.parse_wire(record)
    except ValueError as exc:
        raise SessionError(
            f"session lookup failed ({status}): {record}", session_id=session_id
        ) from exc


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


_MAX_WAIT_ANY_SESSIONS = 16


class _LiveBridgeHost:
    async def api(self, endpoint, method, path, body=None, headers=None):
        return await _api(endpoint, method, path, body, headers)

    async def board_api(self, endpoint, method, path, body=None, headers=None):
        return await _board_api(endpoint, method, path, body, headers)

    async def discover_api(self):
        return await _discover_api()

    async def session_record(self, endpoint, session_id):
        return await _session_record(endpoint, session_id)

    async def wait_for_turn(self, endpoint, session_id, turn_id, wait_seconds):
        return await _wait_for_turn(endpoint, session_id, turn_id, wait_seconds)

    def board_identity(self):
        return _board_identity()

    def cursor_for(self, identity):
        return _cursor_for(identity)

    def wait_tick_seconds(self):
        return _WAIT_TICK_SECONDS

    def seal_watch_seconds(self):
        return _SEAL_WATCH_SECONDS

    def default_wait_seconds(self):
        return _DEFAULT_WAIT_SECONDS

    def event_page_limit(self):
        return _EVENT_PAGE_LIMIT

    def result_event_cap(self):
        return _RESULT_EVENT_CAP

    def max_scan_events(self):
        return _MAX_SCAN_EVENTS

    def board_long_poll_slice_seconds(self):
        return _BOARD_LONG_POLL_SLICE_SECONDS

    def daemon_state_dir(self):
        return _daemon_state_dir()

    async def run_api_info_cli(self, clud_bin, *extra_args):
        return await _run_api_info_cli(clud_bin, *extra_args)

    async def collect_events(self, endpoint, session_id, after=0, turn_id=""):
        return await _collect_events(endpoint, session_id, after=after, turn_id=turn_id)


_HOST = _LiveBridgeHost()
EventPage = _sessions.EventPage
ResolvedStart = _h.ResolvedStart
_resolve_cwd = _h.resolve_cwd
_extract_text = _h.extract_text
_git_facts = _h.git_facts
_github_slug = _h.github_slug


async def _announce_seal(
    session: _sessions.ServerSession, endpoint: DaemonEndpoint, session_id: str, turn_id: str
) -> None:
    await _sessions.announce_seal(_HOST, session, endpoint, session_id, turn_id, logger=_logger)


async def _collect_events(
    endpoint: DaemonEndpoint, session_id: str, after: int = 0, turn_id: str = ""
):
    return await _sessions.collect_events(_HOST, endpoint, session_id, after=after, turn_id=turn_id)


async def _resolve_and_start(*args, **kwargs) -> ResolvedStart:
    return await _sessions.resolve_and_start(_HOST, *args, **kwargs)


async def _peek_unread_board_hint(endpoint: DaemonEndpoint) -> BoardUnreadWire | None:
    return await _sessions.peek_unread_board_hint(_HOST, endpoint)


def _candidate_clud_bins(exclude: str) -> list[str]:
    return _h.candidate_clud_bins(exclude, _daemon_state_dir())


def _bound_first_read(page: BoardPage) -> JsonNode:
    return _h.bound_first_read(page, _first_read_broadcast_cap())


@server.tool()
async def session_start(
    prompt: str,
    ctx: _ToolContext,
    backend: str = "claude",  # stringly-ok: MCP tool schema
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
        harness = v.parse_launch_backend(backend, prompt, "session_start")
        started = await _resolve_and_start(
            prompt, harness, cwd, model, safe, name, resume_session_id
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
        payload = await _sessions.result_payload(
            _HOST, endpoint, session_id, turn_id=turn_id, waited_s=waited.waited_s
        )
    except SessionError as exc:
        return _dump(exc.payload())
    return _dump(payload)


@server.tool()
async def session_status(session_id: str, ctx: _ToolContext) -> str:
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
        snapshot = await _sessions.snapshot(_HOST, endpoint, session_id)
    except SessionError as exc:
        return _dump(exc.payload())
    except Exception as exc:
        return _dump(v.daemon_unavailable(exc).payload())
    return _dump(snapshot.wire)


@server.tool()
async def session_result(
    session_id: str,
    ctx: _ToolContext,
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
        payload = await _sessions.result_payload(
            _HOST,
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
    ctx: _ToolContext,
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
        payload = await _sessions.result_payload(
            _HOST,
            endpoint,
            session_id,
            turn_id=turn_id,
            after=after,
            include_events=include_events,
            waited_s=waited.waited_s,
        )
        board_unread = await _sessions.peek_unread_board_hint(_HOST, endpoint)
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
    ctx: _ToolContext,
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
        wait_any = await _sessions.wait_for_any(_HOST, endpoint, unique, wait_seconds)
        payload = await _sessions.wait_any_payload(
            _HOST, endpoint, wait_any.records, wait_any.waited_s, include_events
        )
        board_unread = await _sessions.peek_unread_board_hint(_HOST, endpoint)
        if board_unread is not None:
            payload["board_unread"] = board_unread
    except SessionError as exc:
        return _dump(exc.payload())
    except Exception as exc:
        return _dump(v.daemon_unavailable(exc).payload())
    return _dump(payload)


@server.tool()
async def session_kill(session_id: str, ctx: _ToolContext) -> str:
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


@server.tool()
async def session_inject(
    session_id: str,
    message: str,
    ctx: _ToolContext,
    interrupt: bool = False,
    client_msg_id: str = "",
    ticket: str = "",
    kind: str = "directive",  # stringly-ok: MCP tool schema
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
        client_msg_id=client_msg_id or _h.default_client_msg_id(session_id, message),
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
            return _dump(InjectionReply.parse_wire(payload).to_wire())
        except ValueError as exc:
            return _dump({"accepted": False, "session_id": session_id, "error": str(exc)})
    detail = ApiError.parse_wire(payload)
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


def _cursor_for(identity: str) -> _h.CursorState:
    """Cursor and first-read state for ``identity``."""
    if _is_sub(identity):
        return _h.CursorState(_sub_cursors.get(identity, 0), identity in _sub_first_read_done)
    return _h.CursorState(_board_cursor, _board_first_read_done)


def _store_cursor(identity: str, cursor: int) -> None:
    global _board_cursor, _board_first_read_done
    if _is_sub(identity):
        _sub_cursors[identity] = cursor
        _sub_first_read_done.add(identity)
    else:
        _board_cursor = cursor
        _board_first_read_done = True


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
        card = await _sessions.agent_card(_HOST, endpoint, identity)
    except Exception:
        card = AgentCard()
    out: WhoamiWire = {"id": identity, **card.to_summary()}
    if not identity:
        out["note"] = "no board id: launch through clud or set CLUD_BOARD_ID"
    return _dump(out)


async def _resolve_status_location(
    endpoint: DaemonEndpoint, identity: str, cwd: str
) -> _h.StatusLocation:
    """Resolve ``(parent, reported_cwd, probe_cwd)`` for ``board_status``."""
    reported_cwd = _h.normalize_optional_cwd(cwd) or None
    if _is_sub(identity):
        existing = await _sessions.agent_card(_HOST, endpoint, identity)
        parent = None if existing.parent else (_board_identity() or None)
        if not existing.cwd and not reported_cwd:
            reported_cwd = os.getcwd()
        probe_cwd = reported_cwd or existing.cwd or os.getcwd()
        return _h.StatusLocation(parent, reported_cwd, probe_cwd)
    reported_cwd = reported_cwd or os.getcwd()
    parent = os.environ.get("CLUD_BOARD_PARENT") or None
    return _h.StatusLocation(parent, reported_cwd, reported_cwd)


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
    facts = _h.git_facts(loc.probe_cwd)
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
    return _h.format_status_result(resp.payload)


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
    path = "/v1/board/agents" + _h.board_query(
        parent=parent, repo=repo, cwd=cwd, active_only=active_only
    )
    resp = await _board_api(endpoint, HttpMethod.GET, path)
    if resp.status != 200 or not resp.payload.is_object:
        return _dump({"error": f"list failed ({resp.status}): {resp.payload}"})
    return dump_page(resp.payload)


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
    path = "/v1/board/repos" + _h.board_query(repo=repo, cwd=cwd, active_only=active_only)
    resp = await _board_api(endpoint, HttpMethod.GET, path)
    if resp.status != 200 or not resp.payload.is_object:
        return _dump({"error": f"repos list failed ({resp.status}): {resp.payload}"})
    return dump_page(resp.payload)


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


_BOARD_LONG_POLL_SLICE_SECONDS = 15.0


def _board_wait_budget(wait_seconds: int) -> float:
    """Seconds this call may block: ``wait_seconds`` capped for the client."""
    return min(float(wait_seconds), float(BOARD_MAX_WAIT_SECONDS))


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
    poll = await _sessions.board_read_poll(
        _HOST, endpoint, identity, cursor, dedup_direct=(after < 0), budget=budget
    )
    page, err = poll.page, poll.error
    if err is not None or page is None:
        return _dump(err or ErrorWire(error="board read failed"))
    payload = _bound_first_read(page) if first_read else page.wire
    _store_cursor(identity, page.next_cursor)
    waited_s = round(time.monotonic() - started, 1)
    if not page.messages:
        payload = _h.format_empty_board_read(payload, waited_s, budget, capped)
    elif waited_s >= _WAIT_TICK_SECONDS:
        waited: BoardWaitWire = {"waited_s": waited_s}
        payload = payload.merged(parse_json_tree(waited))
    return dump_page(payload)


@server.tool()
async def dry_run(
    prompt: str,
    ctx: _ToolContext,
    backend: str = "claude",  # stringly-ok: MCP tool schema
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
    try:
        harness = v.parse_launch_backend(backend, prompt, "dry_run")
        v.raise_first(
            v.check_model(model), v.check_extra_flags(extra_flags), v.check_clud_bin(clud_bin)
        )
    except v.ToolError as rejected:
        return _dump(rejected.payload())
    argv = [clud_bin, "--dry-run", "-p", prompt]
    if harness is not Backend.CLAUDE:
        argv.append(f"--{harness.to_wire()}")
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
        out, err = await _h.communicate_bounded(proc, _CLI_DRY_RUN_TIMEOUT)
    except asyncio.TimeoutError:
        return _dump({"error": f"clud --dry-run timed out after {int(_CLI_DRY_RUN_TIMEOUT)}s"})
    raw = out.decode("utf-8", "replace")
    start, end = raw.find("{"), raw.rfind("}")
    if start != -1 and end > start:
        try:
            return encode_json(parse_json_text(raw[start : end + 1]), indent=2)
        except json.JSONDecodeError:
            pass
    return raw + (("\n" + err.decode("utf-8", "replace")) if err else "")


@server.tool()
async def run_json(
    prompt: str,
    ctx: _ToolContext,
    backend: str = "claude",  # stringly-ok: MCP tool schema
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
        harness = v.parse_launch_backend(backend, prompt, "run_json")
        started = await _resolve_and_start(
            prompt, harness, cwd, model, safe, "", resume_session_id, tool="run_json"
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
    result: RunJsonWire = {
        "session_id": session_id,
        "turn_id": turn_id,
        "state": record.state,
        "text": collected.text,
        "events": collected.to_wire_events(),
        "truncated": collected.truncated,
    }
    _sessions.attach_antigravity_result(result, record, collected, record.turn(turn_id))
    return encode_json(parse_json_tree(result), indent=2)


@server.tool()
async def list_models(backend: str = "") -> str:  # stringly-ok: MCP tool schema
    """Return the current server-updated provider models and defaults (e.g. Codex Astra 6.3).

    Reads live server-side settings and published model manifests via the clud
    daemon so newly promoted models (such as Codex 6.3 / Astra 6.3 or future
    releases) appear automatically without upgrading the MCP bridge.

    Args:
        backend: Optional backend filter (currently "codex", or "" for all).
    """
    filter_text = (backend or "").strip().lower()
    try:
        provider = Backend.from_wire(filter_text) if filter_text else None
    except ValueError:
        return _dump(
            v.ToolError(
                "invalid_argument",
                f"backend must be '', 'codex', 'claude', or 'antigravity', not {backend!r}",
                "Pass backend='codex' or omit backend to inspect all server-updated models.",
            ).payload()
        )
    payload: JsonNode | None = None
    try:
        endpoint = await _discover_api()
        resp = await _api(endpoint, HttpMethod.GET, "/v1/models")
        if resp.status == 200 and resp.payload.is_object:
            payload = resp.payload
    except Exception:
        payload = None
    if payload is None:
        payload = parse_json_tree(_h.cached_codex_models_fallback())
    if provider is not None:
        return _dump(_h.only_provider(payload, provider))
    return _dump(payload)


@server.tool()
async def serve_start(
    backend: str = "codex",  # stringly-ok: MCP tool schema
    openrouter: bool = False,
    port: int = 0,
) -> str:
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
    try:
        provider = parse_gateway_backend(backend)
    except ValueError as exc:
        return _dump(ErrorWire(error=str(exc)))
    return _dump(await _gateway.start(_clud_bin(), provider, openrouter, port))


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
