#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "running-process==4.10.1",
# ]
# ///
# managed-by: clud
"""notify/watch.py — one watcher for N clud sessions and M PRs, with a
durable event log, pushed to subscribers through notify/bus.py.

Push: every recorded event is published to the notify/bus.py broker the
moment it is detected; `bus.py subscribe` blocks, prints it and exits, and
that exit is what wakes a Hermes agent. events.jsonl is the audit trail.

Why: a Telegram message reaches the *user* but does not wake the *agent*.
The agent wakes on a cron tick or a background-job completion. So this tool
writes every transition to an append-only JSONL log with a monotonically
increasing `seq`, and exposes a cursor read (`since N`) plus a stable
`tick` digest whose output only changes when a new event lands — exactly
what a Hermes `monitor_script` job hashes to decide whether to run a turn.

Usage (all via `"$CLUD_EXE" tool run notify/watch.py -- …`):
  add-session SESS_ID [--label L]     watch a daemon (API) or PTY session
  add-pr OWNER/REPO#N                 watch a PR: queued/merged/ejected/failed
  remove SUBJECT | list
  poll                                one pass; exit 2 if it emitted an error
  loop [--interval S]                 poll forever (until nothing is watched);
                                      with --telegram-env, typing while busy
  emit KIND SUBJECT DETAIL            record + publish one hand-made event
  since N [--json]                    events with seq > N, then `cursor M`
  tick [--tail K]                     poll, then print the last K events
                                      (stable bytes until something changes)

Event record (one JSON object per line in events.jsonl):
  seq, ts (UTC ISO), kind, subject, detail, key
  session terminal events also carry `ok` (bool) and `disposition`;
  branch on `ok`, never on `detail` prose. session-stalled carries
  `minutes_idle`. Stall keys are `session-stalled:<id>:<progress mark>`,
  so one stall episode fires once and a later stall after progress fires again.
Kinds: session-sealed (ok:true), session-terminated (ok:false; killed or
interrupted), session-failed (ok:false; nonzero exit or failed turn),
session-stalled (running but no progress for --stall-after minutes),
pr-queued, pr-merged, pr-ejected, pr-failed,
pr-closed, checks-timed-out, error. `key` is the dedupe identity, e.g.
`session-sealed:<id>:<turn>`, `pr-merged:<repo#n>:<sha>`; errors use
`error:<source>:<subject>:<UTC hour>` so a persistent outage is reported
once an hour, never silently. A key already in the bounded `seen` set is
never appended again, so restarts and double runs do not re-announce.

State lives in $CLUD_WATCH_DIR (default ~/.clud/state/watch/).
"""

from __future__ import annotations

import argparse
import enum
import importlib.util
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from contextlib import contextmanager
from dataclasses import dataclass, field
from datetime import UTC, datetime
from pathlib import Path
from typing import TYPE_CHECKING, NewType, NotRequired, TypedDict

from running_process import PIPE, RunningProcess, TimeoutExpired


def _load_bus():
    """The stdlib sibling notify/bus.py, also when this file was loaded by path."""
    try:
        import bus as module

        return module
    except ImportError:
        bus_path = Path(__file__).resolve().with_name("bus.py")
        spec = importlib.util.spec_from_file_location("notify_bus", bus_path)
        if spec is None or spec.loader is None:
            raise
        mod = importlib.util.module_from_spec(spec)
        sys.modules[spec.name] = mod
        spec.loader.exec_module(mod)
        return mod


if TYPE_CHECKING:
    import bus
    from bus import Event, KindTag
else:
    bus = _load_bus()
    Event, KindTag = bus.Event, bus.KindTag


# How a turn ended, as the daemon words it (`exit_1`, `terminal_kill`, ...).
Disposition = NewType("Disposition", str)
# The agent's own closing text.
TurnText = NewType("TurnText", str)


class WatchKind(enum.Enum):
    """The event kinds this tool detects (`emit` can record others by hand)."""

    SESSION_SEALED = "session-sealed"
    SESSION_TERMINATED = "session-terminated"
    SESSION_FAILED = "session-failed"
    SESSION_STALLED = "session-stalled"
    PR_QUEUED = "pr-queued"
    PR_MERGED = "pr-merged"
    PR_EJECTED = "pr-ejected"
    PR_FAILED = "pr-failed"
    PR_CLOSED = "pr-closed"
    CHECKS_TIMED_OUT = "checks-timed-out"
    ERROR = "error"

    def to_wire(self) -> KindTag:
        return KindTag(self.value)


class TurnState(enum.Enum):
    RUNNING = "running"
    COMPLETED = "completed"
    IDLE = "idle"
    KILLED = "killed"
    INTERRUPTED = "interrupted"
    TERMINATED = "terminated"
    CANCELLED = "cancelled"
    OTHER = "other"


class Ending(enum.Enum):
    """What a turn's free-text disposition says about how it ended."""

    CLEAN = enum.auto()
    ABORTED = enum.auto()
    OTHER = enum.auto()


class PrState(enum.Enum):
    CLOSED = "CLOSED"
    OTHER = ""


class QueueState(enum.Enum):
    UNMERGEABLE = "UNMERGEABLE"
    OTHER = ""


class RollupState(enum.Enum):
    FAILURE = "FAILURE"
    ERROR = "ERROR"
    OTHER = ""

    def to_wire(self) -> str:
        return self.value


@dataclass(frozen=True)
class RunOutput:
    code: int
    stdout: str
    stderr: str


@dataclass(frozen=True)
class DaemonApi:
    base_url: str
    token: str


@dataclass(frozen=True)
class SessionTurn:
    turn_id: str
    disposition: Disposition
    tail: str


@dataclass(frozen=True)
class TurnOutcome:
    event_type: WatchKind
    ok: bool
    summary: str


@dataclass(frozen=True)
class StillRunning:
    activity: str = ""
    progress_mark: str = ""


@dataclass(frozen=True)
class SessionEnded:
    event_type: WatchKind
    detail: str
    key: str
    ok: bool
    disposition: Disposition


@dataclass(frozen=True)
class SessionUnknown:
    detail: str


@dataclass(frozen=True)
class Turn:
    turn_id: str
    state: TurnState
    disposition: Disposition


@dataclass(frozen=True)
class DaemonEvent:
    turn_id: str | None
    result: TurnText | None
    activity: str


@dataclass(frozen=True)
class SessionRecord:
    """The parts of a daemon session record the watcher reads."""

    state: TurnState
    state_text: Disposition  # stands in for the disposition when no turn exists
    turns: tuple[Turn, ...]
    events: tuple[DaemonEvent, ...]
    progress_mark: str  # changes whenever the daemon records new activity


@dataclass(frozen=True)
class QueueEntry:
    state: QueueState
    enqueued_at: str


@dataclass(frozen=True)
class PullRequest:
    state: PrState
    merged: bool
    merged_at: str
    merge_sha: str
    head_sha: str
    queue_entry: QueueEntry | None
    rollup: RollupState


class SessionWatchWire(TypedDict):
    added: NotRequired[float]
    label: NotRequired[str]
    progress_at: NotRequired[float]
    progress_mark: NotRequired[str]
    seen_running: NotRequired[bool]


class PrWatchWire(TypedDict):
    enqueued_at: str | None


class WatchListWire(TypedDict):
    seq: int
    sessions: dict[str, SessionWatchWire]
    prs: dict[str, PrWatchWire]


class WatchStateWire(WatchListWire):
    seen: list[str]
    telegram_cursor: int


class EventWire(TypedDict):
    seq: int
    ts: str
    kind: KindTag
    subject: str
    detail: str
    key: str
    ok: NotRequired[bool]
    disposition: NotRequired[Disposition]
    minutes_idle: NotRequired[float]


@dataclass
class SessionWatch:
    label: str | None = None
    added: float | None = None
    seen_running: bool = False
    progress_mark: str | None = None
    progress_at: float | None = None

    def to_wire(self) -> SessionWatchWire:
        """Keys in sorted order: `list` prints them as state.json stores them."""
        wire: SessionWatchWire = {}
        if self.added is not None:
            wire["added"] = self.added
        if self.label is not None:
            wire["label"] = self.label
        if self.progress_at is not None:
            wire["progress_at"] = self.progress_at
        if self.progress_mark is not None:
            wire["progress_mark"] = self.progress_mark
        if self.seen_running:
            wire["seen_running"] = True
        return wire


@dataclass
class PrWatch:
    enqueued_at: str | None = None

    def to_wire(self) -> PrWatchWire:
        return {"enqueued_at": self.enqueued_at}


@dataclass
class WatchState:
    seq: int = 0
    seen: list[str] = field(default_factory=list)
    sessions: dict[str, SessionWatch] = field(default_factory=dict)
    prs: dict[str, PrWatch] = field(default_factory=dict)
    telegram_cursor: int = 0

    def watch_list(self) -> WatchListWire:
        return {
            "seq": self.seq,
            "sessions": {sid: watch.to_wire() for sid, watch in self.sessions.items()},
            "prs": {subject: watch.to_wire() for subject, watch in self.prs.items()},
        }

    def to_wire(self) -> WatchStateWire:
        return {
            **self.watch_list(),
            "seen": self.seen,
            "telegram_cursor": self.telegram_cursor,
        }


def parse_state(text: str) -> WatchState:
    data = json.loads(text)
    return WatchState(
        seq=data.get("seq", 0),
        seen=list(data.get("seen", [])),
        sessions={
            sid: SessionWatch(
                label=watch.get("label"),
                added=watch.get("added"),
                seen_running=bool(watch.get("seen_running")),
                progress_mark=watch.get("progress_mark"),
                progress_at=watch.get("progress_at"),
            )
            for sid, watch in data.get("sessions", {}).items()
        },
        prs={
            subject: PrWatch(watch.get("enqueued_at"))
            for subject, watch in data.get("prs", {}).items()
        },
        telegram_cursor=data.get("telegram_cursor", 0),
    )


@dataclass(frozen=True)
class TelegramReply:
    ok: bool


def parse_telegram_reply(raw: bytes) -> TelegramReply:
    return TelegramReply(bool(json.loads(raw).get("ok")))




@dataclass(frozen=True)
class PollResult:
    active: int
    errored: bool


@dataclass(frozen=True)
class PrSubject:
    owner: str
    name: str
    number: int


@dataclass(frozen=True)
class PrTransition:
    event_type: WatchKind
    detail: str
    key: str


class EnvMap(dict[str, str]):
    """KEY=VALUE pairs parsed from an env file."""


@dataclass(frozen=True)
class TelegramCreds:
    bot_token: str
    channel: str


SEEN_LIMIT = 4096
TAIL_CHARS = 1500
TYPING_EVERY_S = 4.0
DEFAULT_QUEUE_TIMEOUT_S = 3600
DEFAULT_STALL_AFTER_MIN = 10.0
ACTIVITY_CHARS = 300
TERMINATED_STATES = frozenset(
    {TurnState.KILLED, TurnState.INTERRUPTED, TurnState.TERMINATED, TurnState.CANCELLED}
)
TELEGRAM_API = "https://api.telegram.org/bot{token}/{method}"

PR_QUERY = """query($o:String!,$r:String!,$n:Int!){repository(owner:$o,name:$r){
pullRequest(number:$n){state merged mergedAt mergeCommit{oid} headRefOid
mergeQueueEntry{state enqueuedAt}
commits(last:1){nodes{commit{statusCheckRollup{state}}}}}}}"""


# ---------------------------------------------------------------- storage


def state_dir() -> Path:
    raw = os.environ.get("CLUD_WATCH_DIR")
    base = Path(raw) if raw else Path.home() / ".clud" / "state" / "watch"
    base.mkdir(parents=True, exist_ok=True)
    return base


@contextmanager
def locked(base: Path):
    """Serialize writers (a cron tick and a `loop` may overlap)."""
    handle = (base / "lock").open("a+")
    try:
        try:
            import fcntl

            fcntl.flock(handle, fcntl.LOCK_EX)
        except ImportError:  # no flock on this host; single-writer by convention
            pass
        yield
    finally:
        handle.close()


def load_state(base: Path) -> WatchState:
    path = base / "state.json"
    return parse_state(path.read_text(encoding="utf-8")) if path.exists() else WatchState()


def save_state(base: Path, data: WatchState) -> None:
    data.seen = data.seen[-SEEN_LIMIT:]
    tmp = base / "state.json.tmp"
    tmp.write_text(json.dumps(data.to_wire(), indent=1, sort_keys=True), encoding="utf-8")
    tmp.replace(base / "state.json")


def emit(
    base: Path,
    data: WatchState,
    kind: KindTag,
    subject: str,
    detail: str,
    key: str,
    *,
    ok: bool | None = None,
    disposition: Disposition | None = None,
    minutes_idle: float | None = None,
) -> Event | None:
    """Append one event unless its key was already recorded. Returns it."""
    if key in data.seen:
        return None
    data.seq += 1
    wire: EventWire = {
        "seq": data.seq,
        "ts": datetime.now(UTC).isoformat(timespec="seconds"),
        "kind": kind,
        "subject": subject,
        "detail": detail,
        "key": key,
    }
    if ok is not None:
        wire["ok"] = ok
    if disposition is not None:
        wire["disposition"] = disposition
    if minutes_idle is not None:
        wire["minutes_idle"] = minutes_idle
    event = bus.parse_event(wire)
    with (base / "events.jsonl").open("a", encoding="utf-8") as fh:
        fh.write(event.json_text + "\n")
    data.seen.append(key)
    bus.publish_event(event)  # push to subscribers now; the log is only the audit trail
    return event


def emit_error(
    base: Path, data: WatchState, source: str, subject: str, detail: str
) -> Event | None:
    hour = datetime.now(UTC).strftime("%Y%m%dT%H")
    print(f"watch error [{source}] {subject}: {detail}", file=sys.stderr)
    return emit(
        base,
        data,
        WatchKind.ERROR.to_wire(),
        subject,
        f"{source}: {detail}",
        f"error:{source}:{subject}:{hour}",
    )


def parse_event_log(text: str) -> list[Event]:
    return [bus.parse_event(json.loads(line)) for line in text.splitlines() if line.strip()]


def read_events(base: Path) -> list[Event]:
    path = base / "events.jsonl"
    if not path.exists():
        return []
    return parse_event_log(path.read_text(encoding="utf-8"))


# ---------------------------------------------------------------- processes


def run(argv: list[str], timeout: int = 60) -> RunOutput:
    try:
        res = RunningProcess.run(
            argv,
            capture_output=True,
            stderr=PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
        )
    except (OSError, TimeoutError, TimeoutExpired) as exc:
        return RunOutput(124, "", f"{argv[0]}: {exc}")
    return RunOutput(res.returncode, res.stdout or "", res.stderr or "")


def clud_exe() -> str:
    return os.environ.get("CLUD_EXE") or "clud"


# ---------------------------------------------------------------- sessions


class DaemonDownError(Exception):
    pass


def run_clud(subargs: list[str], timeout: int) -> RunOutput:
    """Run a clud subcommand, retrying with `--harness default` on legacy Antigravity refusal."""
    res = run([clud_exe(), *subargs], timeout=timeout)
    if res.code != 0 and "antigravity cannot be combined" in res.stderr.lower():
        res = run([clud_exe(), "--harness", "default", *subargs], timeout=timeout)
    return res


def parse_api_info(text: str) -> DaemonApi | None:
    """None when the daemon reported no base_url."""
    info = json.loads(text)
    base_url = info.get("base_url")
    return DaemonApi(base_url, info.get("token", "")) if base_url else None


def daemon_info() -> DaemonApi:
    res = run_clud(["daemon", "api-info", "--json"], timeout=20)
    try:
        api = parse_api_info(res.stdout)
    except ValueError:
        raise DaemonDownError(
            f"`clud daemon api-info` failed (exit {res.code}): {res.stderr.strip()[:200]}"
        ) from None
    if api is None:
        raise DaemonDownError("`clud daemon api-info` returned no base_url")
    return api


def parse_turn_state(raw: object) -> TurnState:
    try:
        return TurnState(raw)
    except ValueError:
        return TurnState.OTHER


def parse_ending(disposition: Disposition) -> Ending:
    if parse_turn_state(disposition) in TERMINATED_STATES or disposition.endswith("_kill"):
        return Ending.ABORTED
    return Ending.CLEAN if disposition in ("exit_0", "completed") else Ending.OTHER


def parse_session(raw: bytes) -> SessionRecord:
    record = json.loads(raw)
    return SessionRecord(
        state=parse_turn_state(record.get("state")),
        state_text=Disposition(str(record.get("state", "?"))),
        turns=tuple(
            Turn(
                turn_id=str(turn.get("id", "")),
                state=parse_turn_state(turn.get("state")),
                disposition=Disposition(
                    str(turn.get("disposition") or turn.get("state", "?"))
                ),
            )
            for turn in record.get("turns") or []
        ),
        events=tuple(parse_daemon_event(event) for event in record.get("events", [])),
        progress_mark=f"{record.get('next_event_cursor', '')}:{record.get('updated_at_ms', '')}",
    )


def parse_daemon_event(raw: object) -> DaemonEvent:
    event = raw if isinstance(raw, dict) else {}
    payload = event.get("data")
    data = payload if isinstance(payload, dict) else {}
    turn_id, result = event.get("turn_id"), data.get("result")
    return DaemonEvent(
        turn_id=turn_id if isinstance(turn_id, str) else None,
        result=TurnText(result) if isinstance(result, str) else None,
        activity=json.dumps(payload, sort_keys=True) if payload else "",
    )


def fetch_session(base_url: str, token: str, sid: str) -> SessionRecord | None:
    """The daemon record, or None on 404. Raises DaemonDownError otherwise."""
    req = urllib.request.Request(
        f"{base_url}/v1/sessions/{urllib.parse.quote(sid)}",
        headers={"Authorization": f"Bearer {token}"},
    )
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            return parse_session(resp.read())
    except urllib.error.HTTPError as exc:
        if exc.code == 404:
            return None
        raise DaemonDownError(f"GET /v1/sessions/{sid}: HTTP {exc.code}") from None
    except (urllib.error.URLError, TimeoutError, ValueError) as exc:
        raise DaemonDownError(f"GET /v1/sessions/{sid}: {exc}") from None


def pty_running_ids() -> set[str]:
    """Ids in the RUNNING table of `clud list` (stops at the API table)."""
    res = run_clud(["list"], timeout=30)
    if res.code != 0:
        raise DaemonDownError(f"`clud list` failed (exit {res.code}): {res.stderr.strip()[:200]}")
    return parse_pty_running(res.stdout)


def parse_pty_running(text: str) -> set[str]:
    ids: set[str] = set()
    for line in text.splitlines():
        if line.startswith("API SESSION"):
            break
        word = line.split(" ", 1)[0]
        if word.startswith("sess-"):
            ids.add(word)
    return ids


def result_tail(record: SessionRecord, turn_id: str) -> str:
    for event in reversed(record.events):
        if event.turn_id == turn_id and event.result is not None:
            text = event.result.strip()
            return text if len(text) <= TAIL_CHARS else "…" + text[-TAIL_CHARS:]
    return ""


def session_verdict(record: SessionRecord) -> SessionTurn | None:
    """Sealed turn info when the latest turn sealed, else None."""
    if not record.turns:
        return (
            None
            if record.state is TurnState.RUNNING
            else SessionTurn("none", record.state_text, "")
        )
    turn = record.turns[-1]
    if turn.state is TurnState.RUNNING:
        return None
    return SessionTurn(turn.turn_id, turn.disposition, result_tail(record, turn.turn_id))


def classify_outcome(state: TurnState, disposition: Disposition) -> TurnOutcome:
    """Outcome record for a finished turn. Only a clean exit is ok."""
    ending = parse_ending(disposition)
    if state in TERMINATED_STATES or ending is Ending.ABORTED:
        return TurnOutcome(
            WatchKind.SESSION_TERMINATED, False, "KILLED — aborted, did not finish"
        )
    if ending is Ending.CLEAN and state in (TurnState.COMPLETED, TurnState.IDLE):
        return TurnOutcome(WatchKind.SESSION_SEALED, True, "completed successfully")
    return TurnOutcome(
        WatchKind.SESSION_FAILED, False, f"FAILED ({disposition}) — did not succeed"
    )


def last_activity(record: SessionRecord) -> str:
    """A short tail of the newest textual event, for stall reports."""
    text = next((event.activity for event in reversed(record.events) if event.activity), "")
    return text if len(text) <= ACTIVITY_CHARS else "…" + text[-ACTIVITY_CHARS:]


def check_session(
    sid: str, watch: SessionWatch, api: DaemonApi, pty_ids: set[str]
) -> StillRunning | SessionEnded | SessionUnknown:
    name = watch.label or sid
    record = fetch_session(api.base_url, api.token, sid)
    if record is not None:
        verdict = session_verdict(record)
        if verdict is None:
            return StillRunning(last_activity(record), record.progress_mark)
        state = record.turns[-1].state if record.turns else TurnState.OTHER
        outcome = classify_outcome(state, verdict.disposition)
        detail = f"{name} {outcome.summary} [{verdict.disposition}]" + (
            f"\n{verdict.tail}" if verdict.tail else ""
        )
        return SessionEnded(
            outcome.event_type,
            detail,
            f"{outcome.event_type.to_wire()}:{sid}:{verdict.turn_id}",
            outcome.ok,
            verdict.disposition,
        )
    if sid in pty_ids:
        return StillRunning()
    if watch.seen_running:
        return SessionEnded(
            WatchKind.SESSION_FAILED,
            f"{name} pty session exited — outcome unknown, not confirmed successful",
            f"session-failed:{sid}:pty",
            False,
            Disposition("pty_exit"),
        )
    return SessionUnknown("session id not found in the daemon or `clud list`")


def note_progress(
    base: Path,
    data: WatchState,
    sid: str,
    watch: SessionWatch,
    running: StillRunning,
    stall_after: float,
) -> None:
    """Track the progress mark; emit one session-stalled per frozen episode."""
    now = time.time()
    mark, activity = running.progress_mark, running.activity
    if not mark:
        return
    if watch.progress_mark != mark:
        watch.progress_mark, watch.progress_at = mark, now
        return
    idle_min = (now - (now if watch.progress_at is None else watch.progress_at)) / 60.0
    if idle_min < stall_after:
        return
    name = watch.label or sid
    detail = f"{name} STALLED — running but no progress for {idle_min:.0f} min" + (
        f"\nlast activity: {activity}" if activity else ""
    )
    key = f"session-stalled:{sid}:{mark}"
    kind = WatchKind.SESSION_STALLED.to_wire()
    emit(base, data, kind, sid, detail, key, minutes_idle=round(idle_min, 1))


def poll_sessions(
    base: Path, data: WatchState, stall_after: float = DEFAULT_STALL_AFTER_MIN
) -> PollResult:
    """Returns count still running and whether an error was emitted."""
    if not data.sessions:
        return PollResult(0, False)
    try:
        api = daemon_info()
        pty_ids = pty_running_ids()
    except DaemonDownError as exc:
        emit_error(base, data, "daemon", "clud-daemon", str(exc))
        return PollResult(len(data.sessions), True)
    running, errored = 0, False
    for sid, watch in list(data.sessions.items()):
        try:
            checked = check_session(sid, watch, api, pty_ids)
        except DaemonDownError as exc:
            emit_error(base, data, "daemon", sid, str(exc))
            errored = True
            continue
        if isinstance(checked, StillRunning):
            watch.seen_running = True
            running += 1
            note_progress(base, data, sid, watch, checked, stall_after)
        elif isinstance(checked, SessionEnded):
            emit(
                base,
                data,
                checked.event_type.to_wire(),
                sid,
                checked.detail,
                checked.key,
                ok=checked.ok,
                disposition=checked.disposition,
            )
            del data.sessions[sid]
        else:
            emit_error(base, data, "session", sid, checked.detail)
            errored = True
    return PollResult(running, errored)


# ---------------------------------------------------------------- PRs


def parse_pr_subject(subject: str) -> PrSubject:
    repo, _, num = subject.partition("#")
    owner, _, name = repo.partition("/")
    if not owner or not name or not num.isdigit():
        raise ValueError(f"PR subject must look like OWNER/REPO#N, got {subject!r}")
    return PrSubject(owner, name, int(num))


def parse_pr_state(raw: object) -> PrState:
    return PrState.CLOSED if raw == PrState.CLOSED.value else PrState.OTHER


def parse_queue_state(raw: object) -> QueueState:
    return QueueState.UNMERGEABLE if raw == QueueState.UNMERGEABLE.value else QueueState.OTHER


def parse_rollup_state(raw: object) -> RollupState:
    try:
        return RollupState(raw)
    except ValueError:
        return RollupState.OTHER


def parse_pull_request(text: str) -> PullRequest | None:
    """The PR in a GraphQL response, or None when the repository or PR is not visible."""
    doc = json.loads(text)
    pr = ((doc.get("data") or {}).get("repository") or {}).get("pullRequest")
    if pr is None:
        return None
    entry = pr.get("mergeQueueEntry")
    nodes = (pr.get("commits") or {}).get("nodes") or []
    rollup = (nodes[-1].get("commit") or {}).get("statusCheckRollup") if nodes else None
    return PullRequest(
        state=parse_pr_state(pr.get("state")),
        merged=bool(pr.get("merged")),
        merged_at=str(pr.get("mergedAt")),
        merge_sha=str((pr.get("mergeCommit") or {}).get("oid", "")),
        head_sha=str(pr.get("headRefOid", "")),
        queue_entry=QueueEntry(
            parse_queue_state(entry.get("state")), str(entry.get("enqueuedAt") or "")
        )
        if entry
        else None,
        rollup=parse_rollup_state((rollup or {}).get("state")),
    )


def fetch_pr(subject: str) -> PullRequest:
    parsed = parse_pr_subject(subject)
    res = run(
        [
            "gh",
            "api",
            "graphql",
            "-f",
            f"query={PR_QUERY}",
            "-f",
            f"o={parsed.owner}",
            "-f",
            f"r={parsed.name}",
            "-F",
            f"n={parsed.number}",
        ]
    )
    if res.code != 0:
        raise RuntimeError(
            f"gh api graphql exit {res.code}: {(res.stderr or res.stdout).strip()[:300]}"
        )
    pr = parse_pull_request(res.stdout)
    if pr is None:
        raise RuntimeError("PR not found (or token lacks access)")
    return pr


def pr_transitions(
    subject: str, pr: PullRequest, watch: PrWatch, now: float, queue_timeout: int
) -> list[PrTransition]:
    """Pure: the events this observation implies."""
    out: list[PrTransition] = []
    entry = pr.queue_entry
    if pr.merged:
        sha = pr.merge_sha
        out.append(
            PrTransition(
                WatchKind.PR_MERGED,
                f"merged {sha[:12]} at {pr.merged_at}",
                f"pr-merged:{subject}:{sha}",
            )
        )
        return out
    if pr.state is PrState.CLOSED:
        out.append(
            PrTransition(
                WatchKind.PR_CLOSED,
                "closed without merging",
                f"pr-closed:{subject}:{pr.head_sha}",
            )
        )
        return out
    if entry:
        enq = entry.enqueued_at
        out.append(
            PrTransition(
                WatchKind.PR_QUEUED,
                f"entered the merge queue at {enq}",
                f"pr-queued:{subject}:{enq}",
            )
        )
        if entry.state is QueueState.UNMERGEABLE:
            out.append(
                PrTransition(
                    WatchKind.PR_EJECTED,
                    "merge queue entry is UNMERGEABLE",
                    f"pr-ejected:{subject}:{enq}",
                )
            )
        age = now - datetime.fromisoformat(enq.replace("Z", "+00:00")).timestamp() if enq else 0
        if age > queue_timeout:
            out.append(
                PrTransition(
                    WatchKind.CHECKS_TIMED_OUT,
                    f"queued {int(age // 60)}m (> {queue_timeout // 60}m)",
                    f"checks-timed-out:{subject}:{enq}",
                )
            )
    elif watch.enqueued_at:
        out.append(
            PrTransition(
                WatchKind.PR_EJECTED,
                "left the merge queue without merging",
                f"pr-ejected:{subject}:{watch.enqueued_at}",
            )
        )
    if pr.rollup is not RollupState.OTHER:
        head = pr.head_sha
        out.append(
            PrTransition(
                WatchKind.PR_FAILED,
                f"checks {pr.rollup.to_wire()} on {head[:12]}",
                f"pr-failed:{subject}:{head}",
            )
        )
    return out


def poll_prs(base: Path, data: WatchState, queue_timeout: int) -> PollResult:
    open_count, errored = 0, False
    for subject, watch in list(data.prs.items()):
        try:
            pr = fetch_pr(subject)
        except (RuntimeError, ValueError) as exc:
            emit_error(base, data, "github", subject, str(exc))
            errored = True
            open_count += 1
            continue
        for transition in pr_transitions(subject, pr, watch, time.time(), queue_timeout):
            kind = transition.event_type.to_wire()
            emit(base, data, kind, subject, transition.detail, transition.key)
        watch.enqueued_at = pr.queue_entry.enqueued_at if pr.queue_entry else None
        if pr.merged or pr.state is PrState.CLOSED:
            del data.prs[subject]
        else:
            open_count += 1
    return PollResult(open_count, errored)


# ---------------------------------------------------------------- telegram


def load_env_file(path: Path) -> EnvMap:
    out = EnvMap()
    if not path.exists():
        return out
    for line in path.read_text(encoding="utf-8", errors="ignore").splitlines():
        line = line.strip()
        if line and not line.startswith("#") and "=" in line:
            key, value = line.split("=", 1)
            out[key.strip()] = value.strip().strip('"').strip("'")
    return out


def telegram_creds(env_path: str | None) -> TelegramCreds | None:
    if not env_path:
        return None
    env = load_env_file(Path(env_path).expanduser())
    return TelegramCreds(env.get("TELEGRAM_BOT_TOKEN", ""), env.get("TELEGRAM_HOME_CHANNEL", ""))


def telegram(creds: TelegramCreds, method: str, fields: dict[str, str]) -> str | None:
    """None on success, else the error text. Plain text only: no parse_mode,
    so a worker's stray `_` or `*` cannot 400 the message."""
    payload = urllib.parse.urlencode({"chat_id": creds.channel, **fields}).encode()
    req = urllib.request.Request(
        TELEGRAM_API.format(token=creds.bot_token, method=method), data=payload
    )
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            return None if parse_telegram_reply(resp.read()).ok else "telegram returned ok=false"
    except (urllib.error.URLError, TimeoutError, ValueError) as exc:
        return f"telegram {method}: {exc}"


def deliver(base: Path, data: WatchState, creds: TelegramCreds | None) -> bool:
    """Post every event after the delivery cursor; stop at the first failure
    so it is retried next pass instead of lost."""
    if creds is None:
        return False
    if not creds.bot_token or not creds.channel:
        emit_error(
            base, data, "telegram", "config", "TELEGRAM_BOT_TOKEN or TELEGRAM_HOME_CHANNEL missing"
        )
        return True
    for event in read_events(base):
        if event.seq <= data.telegram_cursor:
            continue
        text = f"[clud {event.kind}] {event.subject}\n{event.detail}"[:4000]
        failure = telegram(creds, "sendMessage", {"text": text})
        if failure:
            print(f"watch error [telegram] {failure}", file=sys.stderr)
            return True
        data.telegram_cursor = event.seq
    return False


# ---------------------------------------------------------------- commands


def poll_once(args: argparse.Namespace) -> PollResult:
    base = state_dir()
    with locked(base):
        data = load_state(base)
        sess = poll_sessions(base, data, args.stall_after)
        prs = poll_prs(base, data, args.queue_timeout)
        err_t = deliver(base, data, telegram_creds(args.telegram_env))
        save_state(base, data)
    return PollResult(sess.active + prs.active, sess.errored or prs.errored or err_t)


def cmd_poll(args: argparse.Namespace) -> int:
    return 2 if poll_once(args).errored else 0


def cmd_loop(args: argparse.Namespace) -> int:
    creds = telegram_creds(args.telegram_env)
    while True:  # ci-lint: allow GHAPI-001 exits when active==0 (terminal PRs removed)
        if poll_once(args).active == 0:
            return 0
        deadline = time.monotonic() + args.interval
        while time.monotonic() < deadline:
            if creds and creds.bot_token and load_state(state_dir()).sessions:
                telegram(creds, "sendChatAction", {"action": "typing"})
            time.sleep(min(TYPING_EVERY_S, args.interval))


def format_event(event: Event) -> str:
    return f"#{event.seq} {event.ts} {event.kind} {event.subject}: {event.detail}"


def cmd_since(args: argparse.Namespace) -> int:
    events = [e for e in read_events(state_dir()) if e.seq > args.cursor]
    for event in events:
        print(event.json_text if args.json else format_event(event))
    last = events[-1].seq if events else args.cursor
    print(json.dumps({"cursor": last}) if args.json else f"cursor {last}")
    return 0


def cmd_tick(args: argparse.Namespace) -> int:
    errored = poll_once(args).errored
    for event in read_events(state_dir())[-args.tail :]:
        print(format_event(event))
    return 2 if errored else 0


def cmd_emit(args: argparse.Namespace) -> int:
    base = state_dir()
    with locked(base):
        data = load_state(base)
        key = args.key or f"{args.kind}:{args.subject}:{time.time()}"
        event = emit(base, data, KindTag(args.kind), args.subject, args.detail, key)
        save_state(base, data)
    print(format_event(event) if event else "duplicate key; not emitted")
    return 0


def cmd_add_session(args: argparse.Namespace) -> int:
    base = state_dir()
    with locked(base):
        data = load_state(base)
        data.sessions[args.session] = SessionWatch(label=args.label, added=time.time())
        save_state(base, data)
    print(f"watching session {args.session}")
    return 0


def cmd_add_pr(args: argparse.Namespace) -> int:
    parse_pr_subject(args.pr)
    base = state_dir()
    with locked(base):
        data = load_state(base)
        data.prs.setdefault(args.pr, PrWatch())
        save_state(base, data)
    print(f"watching PR {args.pr}")
    return 0


def cmd_remove(args: argparse.Namespace) -> int:
    base = state_dir()
    with locked(base):
        data = load_state(base)
        found = data.sessions.pop(args.subject, None) or data.prs.pop(args.subject, None)
        save_state(base, data)
    return 0 if found is not None else 1


def cmd_list(_: argparse.Namespace) -> int:
    print(json.dumps(load_state(state_dir()).watch_list(), indent=1))
    return 0


def build_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("add-session")
    p.add_argument("session")
    p.add_argument("--label", default="")
    p.set_defaults(func=cmd_add_session)
    p = sub.add_parser("add-pr")
    p.add_argument("pr", help="OWNER/REPO#N")
    p.set_defaults(func=cmd_add_pr)
    p = sub.add_parser("remove")
    p.add_argument("subject")
    p.set_defaults(func=cmd_remove)
    sub.add_parser("list").set_defaults(func=cmd_list)
    for name, func in (("poll", cmd_poll), ("loop", cmd_loop), ("tick", cmd_tick)):
        p = sub.add_parser(name)
        p.add_argument(
            "--telegram-env", help="env file with TELEGRAM_BOT_TOKEN / TELEGRAM_HOME_CHANNEL"
        )
        p.add_argument("--queue-timeout", type=int, default=DEFAULT_QUEUE_TIMEOUT_S)
        p.add_argument("--interval", type=float, default=30.0)
        p.add_argument("--tail", type=int, default=20)
        p.add_argument(
            "--stall-after",
            type=float,
            default=DEFAULT_STALL_AFTER_MIN,
            help="minutes without session progress before session-stalled",
        )
        p.set_defaults(func=func)
    p = sub.add_parser("emit", help="record and publish one hand-made event")
    p.add_argument("kind")
    p.add_argument("subject")
    p.add_argument("detail")
    p.add_argument("--key", default="")
    p.set_defaults(func=cmd_emit)
    p = sub.add_parser("since")
    p.add_argument("cursor", type=int)
    p.add_argument("--json", action="store_true")
    p.set_defaults(func=cmd_since)
    return ap


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        return args.func(args)
    except ValueError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
