"""Observe native workflow metadata at PreToolUse time; capability probe only."""

from __future__ import annotations

import json
import re
import sys
import time
from dataclasses import asdict, dataclass
from pathlib import Path

_METADATA_FLUSH_DELAYS_S = (0.01, 0.02, 0.04, 0.08, 0.16, 0.32)


@dataclass(frozen=True)
class _MetadataEntry:
    path: str
    agent_type: object
    label: object


def _read_metadata_entries(config: Path, pattern: str) -> list[_MetadataEntry]:
    entries: list[_MetadataEntry] = []
    for path in sorted((config / "projects").glob(pattern)):
        try:
            metadata = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            return []
        entries.append(
            _MetadataEntry(
                path=str(path.relative_to(config)),
                agent_type=metadata.get("agentType"),
                label=metadata.get("description"),
            )
        )
    return entries


def _collect_metadata(config: Path, pattern: str) -> list[_MetadataEntry]:
    entries = _read_metadata_entries(config, pattern)
    for delay in _METADATA_FLUSH_DELAYS_S:
        if entries:
            return entries
        time.sleep(delay)
        entries = _read_metadata_entries(config, pattern)
    return entries


def observe(event: dict, config: Path) -> dict:
    agent = event.get("agent_id")
    session = event.get("session_id")
    row = {
        "agent_id": agent,
        "session_id": session,
        "agent_type": event.get("agent_type"),
        "transcript_path": event.get("transcript_path"),
        "cwd": event.get("cwd"),
        "command": event.get("tool_input", {}).get("command"),
        "metadata": [],
    }
    if not all(
        isinstance(value, str) and re.fullmatch(r"[A-Za-z0-9_-]+", value)
        for value in (agent, session)
    ):
        return row
    pattern = f"*/{session}/subagents/workflows/*/agent-{agent}.meta.json"
    row["metadata"] = [asdict(entry) for entry in _collect_metadata(config, pattern)]
    return row


def main() -> None:
    event = json.load(sys.stdin)
    row = observe(event, Path(sys.argv[1]))
    with Path(sys.argv[2]).open("a", encoding="utf-8") as stream:
        stream.write(json.dumps(row) + "\n")


if __name__ == "__main__":
    main()
