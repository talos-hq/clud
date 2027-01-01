"""Tool-call statistics for `/grind` workflow runs (#1339).

Usage:
  python -m ci.grind_tool_stats [--json] [RUN_DIR ...]

Each RUN_DIR is a Claude Code workflow run directory
(`~/.claude/projects/<project>/<session>/subagents/workflows/wf_*`) holding
one `agent-*.jsonl` transcript and `agent-*.meta.json` per agent. With no
arguments every such directory under `~/.claude/projects` is read.

It reports the numbers #1339's Data table is built from: tool calls per
role, repeated and sliced `Read`s and their share of tool-result context,
repeated `gh issue view`s, improvised waits, Python edit scripts, failed
`Edit`s, manual CI polling, git state probes, shell `grep`/`ls` against the
Grep tool, and how often the bundled replacements are used. Run it over a
batch of runs before and after a change and compare.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from collections import Counter
from collections.abc import Iterator
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import TypedDict

from ci.ci_types import JsonObject, parse_object

WAIT = re.compile(r"\bsleep\s+\d|\b(until|while)\b[^;]*;\s*do\b")
PY_EDIT = re.compile(r"\bpython(?:3)?\s+(-c\b|-\s*<<|<<)")
GIT_PROBE = re.compile(r"\bgit\s+(?:-C\s+\S+\s+)?(log|status|diff|fetch|branch)\b")
REPO = r"(?:-R\s+\S+\s+|--repo\s+\S+\s+)?"
CI_POLL = re.compile(r"\bgh\s+" + REPO + r"(pr\s+checks|run\s+view|run\s+list)\b")
ISSUE_VIEW = re.compile(r"\bgh\s+issue\s+view\s+" + REPO + r"#?(\d+)")
SHELL_SEARCH = re.compile(r"(?:^|[;&|(]\s*)(grep|ls)\b")
_MONITOR_TOOL = "monitor"
BUNDLED = (
    "git/state.py",
    "code/outline.py",
    "code/slice.py",
    "code/patch.py",
    "code/ast_grep.py",
    "pr_merge_watch",
)


class Tool(Enum):
    """The tools whose calls are counted one by one."""

    READ = "Read"
    BASH = "Bash"
    GREP = "Grep"
    EDIT = "Edit"
    TOOL_SEARCH = "ToolSearch"
    OTHER = "other"


@dataclass(frozen=True)
class ToolUse:
    """One `tool_use` block, with the arguments the counters look at."""

    use_id: str
    tool: Tool
    name: str
    file_path: str
    sliced: bool
    command: str
    query: str


@dataclass(frozen=True)
class ToolResult:
    use_id: str
    size: int
    failed: bool


@dataclass(frozen=True)
class Turn:
    """The tool traffic of one transcript line."""

    uses: tuple[ToolUse, ...]
    results: tuple[ToolResult, ...]


@dataclass(frozen=True)
class AgentMeta:
    agent_type: str = ""
    description: str = ""


@dataclass
class Stats:
    runs: int = 0
    agents: Counter[str] = field(default_factory=Counter[str])
    calls: Counter[str] = field(default_factory=Counter[str])
    counts: Counter[str] = field(default_factory=Counter[str])
    result_chars: Counter[str] = field(default_factory=Counter[str])
    largest_result: int = 0


def parse_meta(text: str) -> AgentMeta:
    meta = parse_object(json.loads(text)).members
    return AgentMeta(str(meta.get("agentType") or ""), str(meta.get("description") or ""))


def role_of(meta: AgentMeta) -> str:
    if meta.agent_type.startswith("grind-"):
        return meta.agent_type.removeprefix("grind-")
    return (meta.description or meta.agent_type or "unknown").split(":")[0]


def parse_tool_use(block: JsonObject) -> ToolUse:
    name = str(block.members.get("name"))
    args = block.child("input").members
    return ToolUse(
        use_id=str(block.members.get("id")),
        tool=next((tool for tool in Tool if tool.value == name), Tool.OTHER),
        name=name,
        file_path=str(args.get("file_path")),
        sliced="offset" in args or "limit" in args,
        command=str(args.get("command", "")),
        query=str(args.get("query", "")),
    )


def parse_tool_result(block: JsonObject) -> ToolResult:
    parts = block.rows("content")
    if parts is None:
        size = len(str(block.members.get("content") or ""))
    else:
        size = sum(len(str(part.members.get("text", ""))) for part in parts)
    return ToolResult(
        use_id=str(block.members.get("tool_use_id")),
        size=size,
        failed=bool(block.members.get("is_error")),
    )


def parse_turn(line: str) -> Turn:
    blocks = parse_object(json.loads(line)).child("message").rows("content") or ()
    return Turn(
        uses=tuple(parse_tool_use(b) for b in blocks if b.text("type") == "tool_use"),
        results=tuple(parse_tool_result(b) for b in blocks if b.text("type") == "tool_result"),
    )


def turns(path: Path) -> Iterator[Turn]:
    with path.open(encoding="utf-8", errors="replace") as lines:
        for line in lines:
            try:
                yield parse_turn(line)
            except ValueError:
                continue


def count_bash(stats: Stats, command: str, issues: Counter[str]) -> None:
    c = stats.counts
    c["bash_wait_loops"] += bool(WAIT.search(command))
    c["bash_python_edit_scripts"] += bool(PY_EDIT.search(command))
    c["bash_git_probes"] += len(GIT_PROBE.findall(command))
    c["bash_ci_polls"] += len(CI_POLL.findall(command))
    for name in SHELL_SEARCH.findall(command):
        c[f"bash_{name}"] += 1
    for issue in ISSUE_VIEW.findall(command):
        c["gh_issue_view"] += 1
        c["gh_issue_view_repeat"] += issues[issue] > 0
        issues[issue] += 1
    for tool in BUNDLED:
        c[f"uses_{tool}"] += tool in command


def count_call(stats: Stats, use: ToolUse, reads: Counter[str], issues: Counter[str]) -> None:
    if use.tool is Tool.READ:
        stats.counts["read"] += 1
        stats.counts["read_repeat"] += reads[use.file_path] > 0
        stats.counts["read_sliced"] += use.sliced
        reads[use.file_path] += 1
    elif use.tool is Tool.BASH:
        count_bash(stats, use.command, issues)
    elif use.tool is Tool.GREP:
        stats.counts["grep_tool"] += 1
    elif use.tool is Tool.TOOL_SEARCH and _MONITOR_TOOL in use.query.lower():
        stats.counts["toolsearch_monitor"] += 1


def add_agent(stats: Stats, transcript: Path, reads: Counter[str], issues: Counter[str]) -> None:
    meta_path = transcript.with_name(transcript.name.removesuffix(".jsonl") + ".meta.json")
    try:
        meta = parse_meta(meta_path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        meta = AgentMeta()
    role = role_of(meta)
    stats.agents[role] += 1
    uses: dict[str, ToolUse] = {}
    for turn in turns(transcript):
        for use in turn.uses:
            uses[use.use_id] = use
            stats.calls[role] += 1
            count_call(stats, use, reads, issues)
        for result in turn.results:
            origin = uses.get(result.use_id)
            stats.result_chars[origin.name if origin else "?"] += result.size
            stats.largest_result = max(stats.largest_result, result.size)
            edited = origin is not None and origin.tool is Tool.EDIT
            stats.counts["edit_failed"] += edited and result.failed


def collect(run_dirs: list[Path]) -> Stats:
    stats = Stats()
    for run in run_dirs:
        transcripts = sorted(run.glob("agent-*.jsonl"))
        if not transcripts:
            continue
        stats.runs += 1
        reads: Counter[str] = Counter()
        issues: Counter[str] = Counter()
        for transcript in transcripts:
            add_agent(stats, transcript, reads, issues)
    return stats


class Summary(TypedDict):
    """The fixed members of the report; the counters follow them, sorted by name."""

    runs: int
    agents_by_role: dict[str, int]
    calls_per_agent_by_role: dict[str, float]
    read_result_share: float
    largest_result_chars: int


def summarize(stats: Stats) -> Summary:
    total_chars = sum(stats.result_chars.values()) or 1
    return {
        "runs": stats.runs,
        "agents_by_role": dict(stats.agents),
        "calls_per_agent_by_role": {
            role: round(stats.calls[role] / n, 1) for role, n in stats.agents.items() if n
        },
        "read_result_share": round(stats.result_chars["Read"] / total_chars, 3),
        "largest_result_chars": stats.largest_result,
    }


def default_dirs() -> list[Path]:
    return sorted((Path.home() / ".claude" / "projects").glob("*/*/subagents/workflows/wf_*"))


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").split("\n")[0])
    parser.add_argument("--json", action="store_true")
    parser.add_argument("runs", nargs="*", type=Path)
    args = parser.parse_args(argv)
    stats = collect(args.runs or default_dirs())
    result = {**summarize(stats), **dict(sorted(stats.counts.items()))}
    if args.json:
        print(json.dumps(result, indent=2))
        return 0
    for key, value in result.items():
        print(f"{key:32} {value}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
