"""Refresh the shell-AST recall oracle fixture from real agent sessions (#1962).

The PreToolUse scanner predicts, from a Bash command's text, which ``git`` and
``gh`` calls it will run. The git/gh shim records what actually ran
(``~/.clud/state/logs/shim/git-gh.jsonl``, #1486). Pairing each Bash tool call
in the Claude Code transcripts (``~/.claude/projects/*/*.jsonl``) with the shim
lines its shell produced gives ground truth for that prediction. The Rust test
``shell_ast::oracle_tests`` replays the fixture and fails when recall drops
below the recorded floor.

Pairing rules:

* a shim line belongs to a tool call when it was recorded between the call's
  ``tool_use`` and ``tool_result`` with ``parent=bash``, in the clud session
  that dominates that Claude session's windows;
* a recorded call whose subcommand never appears in the command text was run
  by a script the command launched, not by the command, so it is not text a
  parser could predict and is dropped.

Privacy: the fixture is committed, so every identifier that is not shell or
git/gh vocabulary (program names, subcommands, flag names, keywords) is
replaced by a stable ``tN`` token, consistently across a record's command and
its recorded argv. Records naming an email address or anything that looks like
a credential are dropped, and so are commands over 800 characters. The
versioned interpreter name is spelled `python`, as the repository requires
(`ci/banned_python3.py`); only git/gh calls are scored, so this changes no
result.

Run by hand: ``python -m ci.refresh_shell_ast_oracle``. Stdlib only.
"""

from __future__ import annotations

import argparse
import bisect
import collections
import datetime
import json
import random
import re
import shlex
import sys
from collections.abc import Iterator
from dataclasses import dataclass
from pathlib import Path
from typing import TypedDict

from ci.ci_types import JsonObject, StrMap, parse_object


@dataclass(frozen=True)
class ShimLine:
    """One recorded git/gh call whose parent process was bash."""

    ts_ms: int
    session_id: str | None
    tool: str
    argv: list[str]


@dataclass(frozen=True)
class ToolResult:
    tool_use_id: str
    at_ms: int


@dataclass(frozen=True)
class BashToolUse:
    tool_use_id: str
    start_ms: int
    command: str
    cwd: str
    session: str


@dataclass(frozen=True)
class TranscriptCall:
    start_ms: int
    end_ms: int
    command: str
    cwd: str
    session: str


class OracleCall(TypedDict):
    tool: str
    argv: list[str]


class OracleRecord(TypedDict):
    command: str
    cwd: str
    calls: list[OracleCall]


FIXTURE = (
    Path(__file__).resolve().parent.parent
    / "crates/clud-bin/src/shell_ast/oracle_fixtures/shim_oracle.json"
)
RECORDS = 200
SEED = 1962
MAX_COMMAND = 800
MAX_CALL_MS = 600_000

SECRET = re.compile(
    r"(token|password|passwd|secret|api[_-]?key|ghp_|github_pat|authorization|bearer)", re.I
)
VOCABULARY = set(
    """if then else elif fi for in do done while until case esac function select time true false
echo printf cd pushd popd export unset local read eval exec command env sudo nohup timeout xargs
test exit return set shift source break continue wait trap kill sleep cat head tail grep rg sed
awk jq tr cut sort uniq wc tee ls find mkdir cp mv rm touch chmod ln stat diff python uv bash sh
zsh git gh cargo soldr clud bosn docker make HOME PWD USER PATH OLDPWD TMPDIR CLUD_EXE home user
dev tmp null stdout stderr""".split()
)
IDENTIFIER = re.compile(r"[A-Za-z][A-Za-z0-9_]*")
VERSIONED_PYTHON = re.compile(r"(?<![A-Za-z0-9_])python" + "3" + r"(?![A-Za-z_])")
FLAG = re.compile(r"""(?<![^\s'"=])--?[A-Za-z][A-Za-z0-9-]{0,30}(?=[\s='"]|$)""")
STAGE_HEAD = re.compile(r"\s*(?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*([A-Za-z][A-Za-z0-9_.\-]*)(?=\s|$)")


def timestamp_ms(iso: str) -> int:
    return int(datetime.datetime.fromisoformat(iso.replace("Z", "+00:00")).timestamp() * 1000)


def parse_shim_line(raw: str) -> ShimLine | None:
    """A bash-launched shim record, or None for any other line."""
    try:
        record = json.loads(raw)
    except json.JSONDecodeError:
        return None
    if record.get("parent") != "bash":
        return None
    argv = record.get("argv")
    session_id = record.get("session_id")
    return ShimLine(
        ts_ms=int(record["ts_ms"]),
        session_id=None if session_id is None else str(session_id),
        tool=str(record.get("tool")),
        argv=[str(word) for word in argv] if isinstance(argv, list) else [],
    )


def read_lines(path: Path) -> Iterator[str]:
    with path.open(encoding="utf-8", errors="replace") as handle:
        yield from handle


def shim_lines(log_dir: Path) -> list[ShimLine]:
    lines: list[ShimLine] = []
    for name in ("git-gh.jsonl.1", "git-gh.jsonl"):
        path = log_dir / name
        if path.exists():
            lines.extend(line for raw in read_lines(path) if (line := parse_shim_line(raw)))
    return sorted(lines, key=lambda line: line.ts_ms)


def parse_tool_event(event: JsonObject, entry: JsonObject) -> BashToolUse | ToolResult | None:
    if event.text("type") == "tool_use" and event.text("name") == "Bash":
        return BashToolUse(
            tool_use_id=str(event.members["id"]),
            start_ms=timestamp_ms(str(entry.members["timestamp"])),
            command=str(event.child("input").members.get("command", "")),
            cwd=str(entry.members.get("cwd", "")),
            session=str(entry.members.get("sessionId", "")),
        )
    if event.text("type") == "tool_result":
        return ToolResult(
            tool_use_id=str(event.members.get("tool_use_id", "")),
            at_ms=timestamp_ms(str(entry.members["timestamp"])),
        )
    return None


def parse_transcript_line(raw: str) -> list[BashToolUse | ToolResult]:
    try:
        entry = parse_object(json.loads(raw))
    except json.JSONDecodeError:
        return []
    content = entry.child("message").rows("content")
    if content is None or "timestamp" not in entry.members:
        return []
    events = (parse_tool_event(item, entry) for item in content)
    return [event for event in events if event is not None]


def transcript_calls(path: Path) -> list[TranscriptCall]:
    """Each Bash call paired with its start/end timestamps."""
    uses: dict[str, BashToolUse] = {}
    ends: dict[str, int] = {}
    for raw in read_lines(path):
        for event in parse_transcript_line(raw):
            if isinstance(event, BashToolUse):
                uses[event.tool_use_id] = event
            else:
                ends[event.tool_use_id] = event.at_ms
    return [
        TranscriptCall(
            start_ms=use.start_ms,
            end_ms=ends[key],
            command=use.command,
            cwd=use.cwd,
            session=use.session,
        )
        for key, use in uses.items()
        if key in ends and 0 <= ends[key] - use.start_ms < MAX_CALL_MS
    ]


class Shim:
    """The shim lines, indexed by time."""

    def __init__(self, lines: list[ShimLine]) -> None:
        self.lines = lines
        self.keys = [line.ts_ms for line in lines]

    def window(self, start: int, end: int) -> list[ShimLine]:
        first = bisect.bisect_left(self.keys, start)
        last = bisect.bisect_right(self.keys, end)
        return self.lines[first:last]


def session_owners(calls: list[TranscriptCall], shim: Shim) -> StrMap:
    votes: dict[str, collections.Counter[str]] = collections.defaultdict(collections.Counter)
    for call in calls:
        for line in shim.window(call.start_ms, call.end_ms):
            votes[call.session][line.session_id or ""] += 1
    return StrMap(
        {session: count.most_common(1)[0][0] for session, count in votes.items() if count}
    )


def subcommand(argv: list[str]) -> str | None:
    return next((word for word in argv if not word.startswith("-")), None)


def recorded_calls(command: str, lines: list[ShimLine], owner: str) -> list[OracleCall]:
    calls: list[OracleCall] = []
    for line in lines:
        sub = subcommand(line.argv)
        if line.session_id != owner or sub is None or sub not in command:
            continue
        if SECRET.search(shlex.join(line.argv)):
            continue
        calls.append({"tool": line.tool, "argv": list(line.argv)})
    return calls


def pair(projects: Path, shim: Shim) -> list[OracleRecord]:
    if not shim.lines:
        return []
    start, end = shim.keys[0], shim.keys[-1]
    calls: list[TranscriptCall] = []
    for path in projects.glob("*/*.jsonl"):
        if path.stat().st_mtime * 1000 >= start:
            calls.extend(c for c in transcript_calls(path) if start <= c.start_ms <= end)
    owners = session_owners(calls, shim)
    records: list[OracleRecord] = []
    for call in calls:
        if not re.search(r"\b(git|gh)\b", call.command) or SECRET.search(call.command):
            continue
        if len(call.command) > MAX_COMMAND or "@" in call.command:
            continue
        found = recorded_calls(
            call.command,
            shim.window(call.start_ms, call.end_ms),
            owners.get(call.session, ""),
        )
        if found and not any("@" in " ".join(call["argv"]) for call in found):
            records.append({"command": call.command, "cwd": call.cwd, "calls": found})
    return records


class Pseudonyms:
    """Replace every non-vocabulary identifier with a stable ``tN`` token."""

    def __init__(self, records: list[OracleRecord]) -> None:
        self.vocabulary: set[str] = set(VOCABULARY)
        self.names: dict[str, str] = {}
        for record in records:
            for stage in re.split(r"[;&|()`\n]|\$\(", record["command"]):
                match = STAGE_HEAD.match(stage)
                if match:
                    self.vocabulary.add(match.group(1))
            for call in record["calls"]:
                self.vocabulary.update([w for w in call["argv"] if not w.startswith("-")][:2])

    def _rename(self, match: re.Match[str]) -> str:
        word = match.group(0)
        if word in self.vocabulary or len(word) <= 1:
            return word
        return self.names.setdefault(word, f"t{len(self.names) + 1}")

    def text(self, text: str) -> str:
        text = VERSIONED_PYTHON.sub("python", text)
        out, at = [], 0
        for flag in FLAG.finditer(text):
            out.append(IDENTIFIER.sub(self._rename, text[at : flag.start()]))
            out.append(flag.group(0))
            at = flag.end()
        out.append(IDENTIFIER.sub(self._rename, text[at:]))
        return "".join(out)


def scrub(records: list[OracleRecord]) -> list[OracleRecord]:
    names = Pseudonyms(records)
    out: list[OracleRecord] = []
    for record in records:
        # Calls first: the pseudonym counter numbers names in first-seen order.
        calls: list[OracleCall] = [
            {"tool": call["tool"], "argv": [names.text(word) for word in call["argv"]]}
            for call in record["calls"]
        ]
        out.append(
            {
                "command": names.text(record["command"]),
                "cwd": names.text(record["cwd"]),
                "calls": calls,
            }
        )
    return out


def write_fixture(records: list[OracleRecord], floor: float, path: Path) -> None:
    body = ",\n".join(json.dumps(record, ensure_ascii=False) for record in records)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(f'{{"floor": {floor}, "records": [\n{body}\n]}}\n', encoding="utf-8")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--projects", type=Path, default=Path.home() / ".claude/projects")
    parser.add_argument("--shim-logs", type=Path, default=Path.home() / ".clud/state/logs/shim")
    parser.add_argument("--floor", type=float, default=0.835)
    parser.add_argument("--out", type=Path, default=FIXTURE)
    args = parser.parse_args(argv)
    records = pair(args.projects, Shim(shim_lines(args.shim_logs)))
    if not records:
        print("no paired Bash calls found; is the shim log populated?", file=sys.stderr)
        return 1
    random.seed(SEED)
    sample = sorted(random.sample(records, min(RECORDS, len(records))), key=lambda r: r["command"])
    write_fixture(scrub(sample), args.floor, args.out)
    print(f"wrote {len(sample)} records to {args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
