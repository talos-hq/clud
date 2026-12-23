"""Unit tests for tests/harness/record_workflow_identity.py flush retry (#3405)."""

from __future__ import annotations

import json
import threading
import time
from pathlib import Path

from tests.harness.record_workflow_identity import observe


def test_observe_waits_for_async_workflow_metadata_to_flush(tmp_path: Path) -> None:
    session = "sess-flush"
    agent = "agent-flush"
    meta_dir = (
        tmp_path
        / "projects"
        / "proj-a"
        / session
        / "subagents"
        / "workflows"
        / "wf-1"
    )
    meta_path = meta_dir / f"agent-{agent}.meta.json"

    def write_delayed() -> None:
        time.sleep(0.03)
        meta_dir.mkdir(parents=True, exist_ok=True)
        meta_path.write_text(
            json.dumps({"agentType": "grind-gate", "description": "gate:left"}),
            encoding="utf-8",
        )

    thread = threading.Thread(target=write_delayed)
    thread.start()
    try:
        row = observe(
            {
                "agent_id": agent,
                "session_id": session,
                "agent_type": "grind-gate",
                "tool_input": {"command": "echo ok"},
            },
            tmp_path,
        )
    finally:
        thread.join()

    assert len(row["metadata"]) == 1, row
    assert row["metadata"][0]["agent_type"] == "grind-gate"
    assert row["metadata"][0]["label"] == "gate:left"


def test_observe_returns_empty_when_metadata_never_appears(tmp_path: Path) -> None:
    row = observe(
        {
            "agent_id": "missing-agent",
            "session_id": "missing-session",
            "agent_type": "grind-gate",
            "tool_input": {"command": "echo ok"},
        },
        tmp_path,
    )
    assert row["metadata"] == []
