"""Session lifecycle, fan-out wait, and board long-poll orchestration for mcp_server."""

from __future__ import annotations

import asyncio
import http.client
import json
import logging
import os
import time
import urllib.error
import urllib.parse
import uuid
from collections.abc import Mapping
from pathlib import Path
from typing import Protocol

import anyio
from mcp.server.session import ServerSession

from clud import mcp_validate as v
from clud._mcp_helpers import (
    _SUPPORTED_API_VERSION,
    ApiDiscoveryResult,
    ApiResponse,
    BoardPollResult,
    CursorState,
    PolledSession,
    ProtocolIncompatibleError,
    ResolvedStart,
    SessionError,
    StartedTurn,
    TurnWaitResult,
    WaitAnyPartition,
    WaitAnyResult,
    elapsed_s,
    extract_text,
    is_antigravity_subcommand_error,
    parse_json_file_wire,
    resolve_cwd,
)
from clud.backend_protocol import (
    AgentCard,
    Backend,
    BoardPage,
    CollectedEvents,
    CreatedSession,
    CreateSession,
    DaemonEndpoint,
    EventPage,
    HttpMethod,
    SessionEvent,
    SessionRecord,
    SubmittedTurn,
    SubmitTurn,
    TurnState,
    UnreadableSession,
    WirePayload,
)

_logger = logging.getLogger(__name__)

TRANSPORT_ERRORS = (
    OSError,
    urllib.error.URLError,
    TimeoutError,
    http.client.HTTPException,
    json.JSONDecodeError,
)


class BridgeHost(Protocol):
    async def api(
        self,
        endpoint: DaemonEndpoint,
        method: HttpMethod,
        path: str,
        body: object = None,
        headers: Mapping[str, str] | None = None,
    ) -> ApiResponse: ...

    async def board_api(
        self,
        endpoint: DaemonEndpoint,
        method: HttpMethod,
        path: str,
        body: object = None,
        headers: Mapping[str, str] | None = None,
    ) -> ApiResponse: ...

    async def discover_api(self) -> DaemonEndpoint: ...
    async def session_record(self, endpoint: DaemonEndpoint, session_id: str) -> SessionRecord: ...
    async def wait_for_turn(
        self, endpoint: DaemonEndpoint, session_id: str, turn_id: str, wait_seconds: float
    ) -> TurnWaitResult: ...
    def board_identity(self) -> str: ...
    def cursor_for(self, identity: str) -> CursorState: ...
    def wait_tick_seconds(self) -> float: ...
    def seal_watch_seconds(self) -> float: ...
    def default_wait_seconds(self) -> int: ...
    def event_page_limit(self) -> int: ...
    def result_event_cap(self) -> int: ...
    def max_scan_events(self) -> int: ...
    def board_long_poll_slice_seconds(self) -> float: ...
    def daemon_state_dir(self) -> Path: ...
    async def run_api_info_cli(self, clud_bin: str, *extra_args: str) -> ApiDiscoveryResult: ...
    async def collect_events(
        self, endpoint: DaemonEndpoint, session_id: str, after: int = 0, turn_id: str = ""
    ) -> CollectedEvents: ...


async def discover_api_via_cli(host: BridgeHost, clud_bin: str) -> ApiDiscoveryResult:
    """Run ``<clud_bin> daemon api-info --json``, retrying legacy Antigravity refusal."""
    found = await host.run_api_info_cli(clud_bin)
    if found.endpoint is not None or not is_antigravity_subcommand_error(found.error):
        return found
    retry = await host.run_api_info_cli(clud_bin, "--harness", "default")
    if retry.endpoint is not None:
        return ApiDiscoveryResult(retry.endpoint)
    return ApiDiscoveryResult(None, retry.error or found.error)


# pyrighter: edge
# stringly: edge
async def probe_v1_health(
    host: BridgeHost, endpoint: DaemonEndpoint, daemon_version: str | None
) -> bool:
    """Verify the loopback daemon is alive, authenticated, and speaks ``/v1``."""
    try:
        resp = await host.api(endpoint, HttpMethod.GET, "/v1/health")
    except OSError:
        return False
    status, payload = resp.status, resp.payload
    if status != 200 or not isinstance(payload, dict):
        return False
    wire = WirePayload(payload)
    if wire.get("status") != "ok":
        return False
    api_version = wire.get("api_version")
    if api_version == _SUPPORTED_API_VERSION:
        return True
    if isinstance(api_version, str) and api_version:
        version_note = f" (version {daemon_version})" if daemon_version else ""
        raise ProtocolIncompatibleError(
            f"daemon at {endpoint.base_url}{version_note} serves API {api_version!r}, "
            f"incompatible with this MCP bridge (requires '{_SUPPORTED_API_VERSION}'); "
            "upgrade with `uv tool upgrade clud`"
        )
    return False


async def discover_api_from_state_dir(host: BridgeHost) -> DaemonEndpoint | None:
    """Read ``daemon.json`` directly and verify liveness + ``/v1`` compatibility."""
    info_path = host.daemon_state_dir() / "daemon.json"
    payload = parse_json_file_wire(info_path)
    if payload is None:
        return None
    try:
        info = DaemonEndpoint.from_daemon_info(payload)
        endpoint, daemon_version = info.endpoint, info.version
    except ValueError:
        return None
    if await probe_v1_health(host, endpoint, daemon_version):
        return endpoint
    return None


async def agent_card(host: BridgeHost, endpoint: DaemonEndpoint, identity: str) -> AgentCard:
    """The daemon's card for an identity, or an empty card."""
    if not identity:
        return AgentCard()
    path = "/v1/board/agents/" + urllib.parse.quote(identity, safe="")
    resp = await host.board_api(endpoint, HttpMethod.GET, path)
    if resp.status != 200:
        return AgentCard()
    try:
        return AgentCard.from_wire(resp.payload)
    except ValueError:
        return AgentCard()


async def fetch_event_page(
    host: BridgeHost, endpoint: DaemonEndpoint, session_id: str, cursor: int
) -> EventPage:
    try:
        resp = await host.api(
            endpoint,
            HttpMethod.GET,
            f"/v1/sessions/{session_id}/events?after={cursor}&limit={host.event_page_limit()}",
        )
    except TRANSPORT_ERRORS as exc:
        raise SessionError(f"event fetch transport error: {exc}", session_id=session_id) from exc
    status, page = resp.status, resp.payload
    if status != 200:
        raise SessionError(f"event fetch failed ({status}): {page}", session_id=session_id)
    try:
        return EventPage.from_wire(page)
    except ValueError as exc:
        raise SessionError(f"invalid event page: {exc}", session_id=session_id) from exc


async def collect_events(
    host: BridgeHost,
    endpoint: DaemonEndpoint,
    session_id: str,
    after: int = 0,
    turn_id: str = "",
) -> CollectedEvents:
    """Page the cursor-addressable event log and assemble text for a turn."""
    cursor = max(0, int(after or 0))
    selected_list: list[SessionEvent] = []
    retention_gap = False
    truncated = False
    scanned = 0
    max_scan = host.max_scan_events()
    event_cap = host.result_event_cap()
    page_limit = host.event_page_limit()
    while scanned < max_scan:
        parsed = await fetch_event_page(host, endpoint, session_id, cursor)
        page_events = parsed.events
        if not page_events:
            break
        retention_gap = retention_gap or parsed.retention_gap
        scanned += len(page_events)
        matching = (
            page_events if not turn_id else tuple(e for e in page_events if e.turn_id == turn_id)
        )
        remaining = event_cap - len(selected_list)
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
        if len(page_events) < page_limit:
            break
    else:
        truncated = True
    selected = tuple(selected_list)
    return CollectedEvents(selected, extract_text(selected), cursor, retention_gap, truncated)


async def start_turn(
    host: BridgeHost,
    endpoint: DaemonEndpoint,
    *,
    prompt: str,
    backend: str,
    cwd: str,
    model: str,
    safe: bool,
    name: str,
    resume_session_id: str,
) -> StartedTurn:
    """Create (or resume) a session and submit one turn; return its ids."""
    workdir = resolve_cwd(cwd, os.getcwd())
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
            board_parent=host.board_identity() or None,
        )
        try:
            create_resp = await host.api(
                endpoint, HttpMethod.POST, "/v1/sessions", request.to_wire()
            )
        except TRANSPORT_ERRORS as exc:
            raise SessionError(f"create session transport error: {exc}") from exc
        status, created = create_resp.status, create_resp.payload
        try:
            if status != 201:
                raise ValueError("unexpected create status")
            session_id = CreatedSession.from_wire(created).id
        except ValueError as exc:
            raise SessionError(f"create session failed ({status}): {created}") from exc

    try:
        turn_resp = await host.api(
            endpoint,
            HttpMethod.POST,
            f"/v1/sessions/{session_id}/turns",
            SubmitTurn(prompt).to_wire(),
            {"Idempotency-Key": uuid.uuid4().hex},
        )
    except TRANSPORT_ERRORS as exc:
        raise SessionError(f"submit turn transport error: {exc}", session_id=session_id) from exc
    status, turn = turn_resp.status, turn_resp.payload
    try:
        if status not in (200, 202):
            raise ValueError("unexpected submit status")
        return StartedTurn(session_id, SubmittedTurn.from_wire(turn).turn_id)
    except ValueError as exc:
        raise SessionError(f"submit turn failed ({status}): {turn}", session_id=session_id) from exc


def seal_message(record: SessionRecord, session_id: str, turn_id: str, text: str = "") -> str:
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
        elapsed_ms = int(elapsed_s(record, turn_id) * 1000)
    first_line = text.splitlines()[0] if text else ""
    turn_state = turn.state if turn else None
    return json.dumps(
        WirePayload(
            {
                "kind": "clud.session.sealed",
                "schema": 1,
                "session_id": session_id,
                "turn_id": turn_id,
                "state": (
                    "idle"
                    if turn_state in (TurnState.COMPLETED, TurnState.INTERRUPTED)
                    else "failed"
                ),
                "exit_code": exit_code,
                "summary": first_line[:400],
                "elapsed_ms": elapsed_ms,
            }
        )
    )


async def announce_seal(
    host: BridgeHost,
    session: ServerSession,
    endpoint: DaemonEndpoint,
    session_id: str,
    turn_id: str,
    *,
    logger: logging.Logger | None = None,
) -> None:
    """Watch one submitted turn and make one delivery attempt when it seals."""
    log = logger or _logger
    watch_seconds = host.seal_watch_seconds()
    try:
        with anyio.move_on_after(watch_seconds):
            waited = await host.wait_for_turn(endpoint, session_id, turn_id, watch_seconds)
            record = waited.record
            if record.turn_done(turn_id):
                text = ""
                try:
                    collected = await host.collect_events(
                        endpoint, session_id, after=0, turn_id=turn_id
                    )
                    text = collected.text
                except Exception:
                    log.debug(
                        "Seal watcher could not fetch events for %s/%s",
                        session_id,
                        turn_id,
                        exc_info=True,
                    )
                await session.send_log_message(
                    level="info",
                    logger="clud.session",
                    data=seal_message(record, session_id, turn_id, text),
                )
    except (asyncio.CancelledError, Exception):
        log.debug("Seal watcher stopped for %s/%s", session_id, turn_id, exc_info=True)


async def gather_records(
    host: BridgeHost, endpoint: DaemonEndpoint, session_ids: list[str]
) -> list[PolledSession]:
    """Read a batch of session records concurrently, degrading per session."""
    results = await asyncio.gather(
        *(host.session_record(endpoint, session_id) for session_id in session_ids),
        return_exceptions=True,
    )
    records: list[PolledSession] = []
    for session_id, result in zip(session_ids, results, strict=True):
        if isinstance(result, BaseException):
            records.append(PolledSession(session_id, UnreadableSession(str(result))))
        else:
            records.append(PolledSession(session_id, result))
    return records


async def wait_for_any(
    host: BridgeHost, endpoint: DaemonEndpoint, session_ids: list[str], wait_seconds: float
) -> WaitAnyResult:
    """Poll a set of sessions until ONE turn seals, or the budget runs out."""
    started = time.monotonic()
    deadline = started + max(0.0, float(wait_seconds or 0.0))
    while True:
        records = tuple(await gather_records(host, endpoint, session_ids))
        if any(
            isinstance(item.record, SessionRecord) and item.record.turn_done() for item in records
        ):
            return WaitAnyResult(records, time.monotonic() - started)
        if all(isinstance(item.record, UnreadableSession) for item in records):
            return WaitAnyResult(records, time.monotonic() - started)
        if time.monotonic() >= deadline:
            return WaitAnyResult(records, time.monotonic() - started)
        await asyncio.sleep(host.wait_tick_seconds())


def wait_any_rows(records: tuple[PolledSession, ...]) -> WaitAnyPartition:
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
                        "elapsed_s": round(elapsed_s(record), 1),
                    }
                )
            )
    return WaitAnyPartition(tuple(sealed), tuple(still), tuple(unreadable))


async def wait_any_payload(
    host: BridgeHost,
    endpoint: DaemonEndpoint,
    records: tuple[PolledSession, ...],
    waited_s: float,
    include_events: bool,
) -> WirePayload:
    """Assemble the bounded fan-out wake payload."""
    partition = wait_any_rows(records)
    sealed = partition.sealed
    still = list(partition.still_running)
    unreadable = list(partition.unreadable)
    sealed_rows: list[WirePayload] = []
    payload = WirePayload(
        {
            "session_id": sealed[0] if sealed else "",
            "done": bool(sealed),
            "waited_s": round(waited_s, 1),
            "sealed": sealed_rows,
            "still_running": still,
            "unreadable": unreadable,
        }
    )
    if sealed:
        try:
            first = await result_payload(host, endpoint, sealed[0], include_events=include_events)
        except SessionError as exc:
            unreadable.append(WirePayload({"session_id": sealed[0], "error": str(exc)}))
            payload["session_id"] = ""
            payload["done"] = False
        else:
            expanded = WirePayload(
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
            )
            expanded["expanded"] = True
            sealed_rows.append(expanded)
    for session_id in sealed[1:]:
        sealed_rows.append(
            WirePayload(
                {
                    "session_id": session_id,
                    "expanded": False,
                    "note": "collect with session_result(session_id=...)",
                }
            )
        )
    default_wait = host.default_wait_seconds()
    if not payload["done"]:
        if still:
            payload["next_wait_seconds"] = default_wait
            payload["note"] = (
                "NO CHILD FINISHED inside the budget. Re-arm with session_wait_any("
                f"wait_seconds={default_wait}) and the same ids; do not fall "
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


async def snapshot(
    host: BridgeHost, endpoint: DaemonEndpoint, session_id: str, turn_id: str = ""
) -> WirePayload:
    """State probe payload shared by status/result/wait."""
    record = await host.session_record(endpoint, session_id)
    turn = record.turn(turn_id)
    return WirePayload(
        {
            "session_id": session_id,
            "state": record.state.to_wire(),
            "current_turn_id": record.current_turn_id,
            "done": record.turn_done(turn_id),
            "elapsed_s": round(elapsed_s(record, turn_id), 1),
            "turn": turn.to_summary() if turn else WirePayload(),
            "last_error": record.last_error,
            "directives": [
                entry.to_summary() for entry in record.injections if entry.visible_directive
            ],
            "_record": record,
        }
    )


def attach_antigravity_result(
    payload: WirePayload,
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


async def result_payload(
    host: BridgeHost,
    endpoint: DaemonEndpoint,
    session_id: str,
    *,
    turn_id: str = "",
    after: int = 0,
    include_events: bool = False,
    waited_s: float | None = None,
) -> WirePayload:
    """Assemble the structured result for a session (safe to call mid-run)."""
    snap = await snapshot(host, endpoint, session_id, turn_id)
    collected = await host.collect_events(endpoint, session_id, after=after, turn_id=turn_id)
    raw_turn = snap.get("turn")
    turn_summary = raw_turn if isinstance(raw_turn, WirePayload) else WirePayload()
    payload = WirePayload(
        {
            "session_id": session_id,
            "turn_id": turn_id or turn_summary.get("id") or "",
            "state": snap.get("state"),
            "done": snap.get("done"),
            "elapsed_s": snap.get("elapsed_s"),
            "turn": turn_summary,
            "text": collected.text,
            "next_cursor": collected.next_cursor,
            "retention_gap": collected.retention_gap,
            "truncated": collected.truncated,
            "last_error": snap.get("last_error"),
            "directives": snap.get("directives"),
        }
    )
    if waited_s is not None:
        payload["waited_s"] = round(waited_s, 1)
    raw_record = snap.get("_record")
    record_obj = raw_record if isinstance(raw_record, SessionRecord) else None
    turn_record = record_obj.turn(turn_id) if record_obj is not None else None
    raw_disp = turn_summary.get("disposition")
    attach_antigravity_result(
        payload,
        record_obj,
        collected,
        turn_state=turn_record.state if turn_record is not None else None,
        turn_disposition=raw_disp if isinstance(raw_disp, str) else None,
    )
    if include_events:
        payload["events"] = collected.to_wire_events()
    if not snap.get("done"):
        if waited_s is None:
            payload["note"] = (
                "STILL RUNNING - the turn has not sealed. Keep the session_id and "
                "call session_wait to block on it (an unwaited probe only re-sends "
                "this answer); do not relaunch the work."
            )
        else:
            default_wait = host.default_wait_seconds()
            payload["next_wait_seconds"] = default_wait
            payload["note"] = (
                f"STILL RUNNING after a {round(waited_s, 1)} s wait - the budget ran "
                "out, not the work. Re-arm with "
                f"session_wait(wait_seconds={default_wait}) and repeat until "
                "done: true; keep the session_id, do not relaunch, and do not poll "
                "session_status/session_result between waits."
            )
    return payload


async def resolve_and_start(
    host: BridgeHost,
    prompt: str,
    backend: str,
    cwd: str,
    model: str,
    safe: bool,
    name: str,
    resume_session_id: str,
    tool: str = "session_start",
) -> ResolvedStart:
    """Validate + discover + submit. Returns ResolvedStart(endpoint, session_id, turn_id)."""
    resolved_cwd = resolve_cwd(cwd, "") if cwd else ""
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
        endpoint = await host.discover_api()
    except Exception as exc:
        raise v.daemon_unavailable(exc) from exc
    started = await start_turn(
        host,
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


# pyrighter: edge
def parse_unread_hint(payload: object, identity: str, stored_cursor: int) -> WirePayload | None:
    if not isinstance(payload, dict):
        return None
    wire = WirePayload(payload)
    raw_messages = wire.get("messages")
    if not isinstance(raw_messages, list):
        return None
    messages = [
        WirePayload(m)
        for m in raw_messages
        if isinstance(m, dict) and WirePayload(m).get("to") == identity
    ]
    if not messages:
        return None
    senders = list(dict.fromkeys(str(m.get("from") or "unknown") for m in messages))
    cursors: list[int] = []
    for m in messages:
        cur = m.get("cursor")
        if isinstance(cur, int):
            cursors.append(cur)
    latest_cursor = max(cursors, default=stored_cursor)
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


async def peek_unread_board_hint(host: BridgeHost, endpoint: DaemonEndpoint) -> WirePayload | None:
    """Non-destructive unread direct-mail hint piggybacked on wait results (#2955)."""
    identity = host.board_identity()
    if not identity:
        return None
    stored_cursor = host.cursor_for(identity).cursor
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
        resp = await host.board_api(endpoint, HttpMethod.GET, f"/v1/board/messages?{query}")
    except Exception:
        return None
    if resp.status != 200:
        return None
    return parse_unread_hint(resp.payload, identity, stored_cursor)


async def board_read_poll(
    host: BridgeHost,
    endpoint: DaemonEndpoint,
    identity: str,
    cursor: int,
    *,
    dedup_direct: bool,
    budget: float,
) -> BoardPollResult:
    """Read (and optionally long-poll) `/v1/board/messages` via daemon `wait_ms`."""
    started = time.monotonic()
    attempt = 0
    slice_s = host.board_long_poll_slice_seconds()
    while True:
        remaining = max(0.0, budget - (time.monotonic() - started)) if budget else 0.0
        if attempt > 0 and remaining < 0.001:
            empty = BoardPage(
                wire=WirePayload({"messages": [], "next_cursor": cursor}),
                messages=(),
                next_cursor=cursor,
            )
            return BoardPollResult(empty, None)
        wait_ms = max(1, int(min(remaining, slice_s) * 1000)) if remaining >= 0.001 else 0
        params = WirePayload({"to": identity})
        if dedup_direct:
            params["dedup_direct"] = "true"
        if wait_ms > 0:
            params["wait_ms"] = wait_ms
        params["after"] = cursor
        req_started = time.monotonic()
        resp = await host.board_api(
            endpoint, HttpMethod.GET, f"/v1/board/messages?{urllib.parse.urlencode(params)}"
        )
        if resp.status != 200:
            return BoardPollResult(
                None, WirePayload({"error": f"read failed ({resp.status}): {resp.payload}"})
            )
        try:
            page = BoardPage.from_wire(resp.payload, cursor)
        except ValueError as exc:
            return BoardPollResult(None, WirePayload({"error": f"invalid board page: {exc}"}))
        attempt += 1
        elapsed = time.monotonic() - started
        if page.messages or not budget or elapsed >= budget or (budget - elapsed) < 0.001:
            return BoardPollResult(page, None)
        if wait_ms > 0 and (time.monotonic() - req_started) < min(0.25, wait_ms / 2000.0):
            await asyncio.sleep(min(host.wait_tick_seconds(), max(0.0, budget - elapsed)))
