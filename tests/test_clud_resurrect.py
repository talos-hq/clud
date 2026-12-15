"""End-to-end CLI tests for `clud resurrect` and live hook token binding (#3286)."""

import json
import os
from pathlib import Path

from tests import process


def _clud_binary() -> str:
    exe = "clud.exe" if os.name == "nt" else "clud"
    return os.environ.get("CLUD_TEST_BINARY") or str(
        Path(__file__).resolve().parents[1] / "target" / "debug" / exe
    )


def test_resurrect_cli_round_trip_with_session_hook(tmp_path: Path) -> None:
    binary = _clud_binary()
    db_path = tmp_path / "data.redb"
    state_dir = tmp_path / "state"
    proj_dir = tmp_path / "proj"
    proj_dir.mkdir()

    env = dict(os.environ)
    env["HOME"] = str(tmp_path)
    env["USERPROFILE"] = str(tmp_path)
    env["CLUD_DATA_DB"] = str(db_path)
    env["CLUD_RESURRECT_TOKEN"] = "tok-e2e-1"

    empty = process.run(
        [binary, "--no-daemon", "resurrect", "list", "--json"],
        capture_output=True,
        text=True,
        env=env,
        timeout=30,
    )
    assert empty.returncode == 0, empty.stderr
    assert json.loads(empty.stdout) == []

    hook_payload = json.dumps(
        {
            "session_id": "sess-e2e-1",
            "cwd": str(proj_dir),
            "hook_event_name": "SessionStart",
            "source": "startup",
        }
    )
    hook_res = process.run(
        [
            binary,
            "session-hook",
            "--event",
            "SessionStart",
            "--route",
            "claude",
            "--state-dir",
            str(state_dir),
        ],
        input=hook_payload,
        capture_output=True,
        text=True,
        env=env,
        timeout=30,
    )
    assert hook_res.returncode == 0, hook_res.stderr

    listed = process.run(
        [binary, "--no-daemon", "resurrect", "list", "--json"],
        capture_output=True,
        text=True,
        env=env,
        timeout=30,
    )
    assert listed.returncode == 0, listed.stderr
    rows = json.loads(listed.stdout)
    assert len(rows) == 1
    assert rows[0]["token"] == "tok-e2e-1"
    assert rows[0]["conversation_id"] == "sess-e2e-1"

    shown = process.run(
        [binary, "--no-daemon", "resurrect", "show", "tok-e2e-1", "--json"],
        capture_output=True,
        text=True,
        env=env,
        timeout=30,
    )
    assert shown.returncode == 0, shown.stderr
    binding = json.loads(shown.stdout)
    assert binding["token"] == "tok-e2e-1"
    assert binding["conversation_id"] == "sess-e2e-1"

    missing = process.run(
        [binary, "--no-daemon", "resurrect", "show", "tok-missing"],
        capture_output=True,
        text=True,
        env=env,
        timeout=30,
    )
    assert missing.returncode != 0

    pruned = process.run(
        [binary, "--no-daemon", "resurrect", "gc", "--max-age-days", "30", "--json"],
        capture_output=True,
        text=True,
        env=env,
        timeout=30,
    )
    assert pruned.returncode == 0, pruned.stderr
    assert json.loads(pruned.stdout)["removed"] == 0
