"""End-to-end CLI tests for `clud resurrect` and live hook token binding (#3286)."""

import json
import os
import shutil
from pathlib import Path

from ci.platforms import IS_WINDOWS
from tests import process


def _clud_binary() -> str:
    exe = "clud.exe" if IS_WINDOWS else "clud"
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


def test_resurrect_codex_hook_capture_e2e(tmp_path: Path) -> None:
    binary = _clud_binary()
    db_path = tmp_path / "data.redb"
    proj_dir = tmp_path / "codex-proj"
    proj_dir.mkdir()
    scan_name = "clud-cmd-scan.exe" if IS_WINDOWS else "clud-cmd-scan"
    sibling_scan = Path(binary).with_name(scan_name)
    if sibling_scan.is_file():
        scan_bin = sibling_scan
    else:
        scan_bin = tmp_path / scan_name
        try:
            os.link(binary, scan_bin)
        except OSError:
            try:
                scan_bin.symlink_to(binary)
            except OSError:
                shutil.copy2(binary, scan_bin)

    env = dict(os.environ)
    env["HOME"] = str(tmp_path)
    env["USERPROFILE"] = str(tmp_path)
    env["CLUD_DATA_DB"] = str(db_path)
    env["CLUD_RESURRECT_TOKEN"] = "tok-codex-e2e-1"
    env["CODEX_THREAD_ID"] = "01a1a5ed-codex-thread-e2e"

    hook_payload = json.dumps(
        {
            "session_id": "01a1a5ed-codex-thread-e2e",
            "turn_id": "turn-1",
            "cwd": str(proj_dir),
            "tool_name": "exec_command",
            "tool_input": {"cmd": "echo ok"},
        }
    )
    scan_res = process.run(
        [str(scan_bin), "--event", "PreToolUse"],
        input=hook_payload,
        capture_output=True,
        text=True,
        env=env,
        timeout=30,
    )
    assert scan_res.returncode == 0, scan_res.stderr

    shown = process.run(
        [binary, "--no-daemon", "resurrect", "show", "tok-codex-e2e-1", "--json"],
        capture_output=True,
        text=True,
        env=env,
        timeout=30,
    )
    assert shown.returncode == 0, shown.stderr
    binding = json.loads(shown.stdout)
    assert binding["token"] == "tok-codex-e2e-1"
    assert binding["harness"] == "codex"
    assert binding["conversation_id"] == "01a1a5ed-codex-thread-e2e"


def test_resurrect_set_hint_single_and_batch_e2e(tmp_path: Path) -> None:
    binary = _clud_binary()
    db_path = tmp_path / "data.sqlite3"
    state_dir = tmp_path / "state"
    proj_dir = tmp_path / "proj"
    proj_dir.mkdir()

    env = dict(os.environ)
    env["HOME"] = str(tmp_path)
    env["USERPROFILE"] = str(tmp_path)
    env["CLUD_DATA_DB"] = str(db_path)

    for tok, sess in [("tok-hint-1", "sess-hint-1"), ("tok-hint-2", "sess-hint-2")]:
        hook_env = dict(env, CLUD_RESURRECT_TOKEN=tok)
        payload = json.dumps(
            {
                "session_id": sess,
                "cwd": str(proj_dir),
                "hook_event_name": "SessionStart",
                "source": "startup",
            }
        )
        res = process.run(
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
            input=payload,
            capture_output=True,
            text=True,
            env=hook_env,
            timeout=30,
        )
        assert res.returncode == 0, res.stderr

    single = process.run(
        [
            binary,
            "--no-daemon",
            "resurrect",
            "set-hint",
            "tok-hint-1",
            "--desktop-id",
            "Desktop_4",
            "--desktop-name",
            "Clud",
            "--output-name",
            "DP-3",
            "--kitty-window-id",
            "17",
            "--kitty-pid",
            "4242",
            "--json",
        ],
        capture_output=True,
        text=True,
        env=env,
        timeout=30,
    )
    assert single.returncode == 0, single.stderr
    assert json.loads(single.stdout) == {"token": "tok-hint-1", "updated": True}

    batch_payload = json.dumps(
        [
            {
                "token": "tok-hint-1",
                "workspace_group": "dev",
                "os_window_id": "os-win-1",
            },
            {
                "token": "tok-hint-missing",
                "desktop_id": "Desktop_99",
            },
            {
                "token": "tok-hint-2",
                "desktop_id": "Desktop_5",
                "desktop_name": "FastLED",
            },
        ]
    )
    batch = process.run(
        [binary, "--no-daemon", "resurrect", "set-hint", "--batch-json", "-", "--json"],
        input=batch_payload,
        capture_output=True,
        text=True,
        env=env,
        timeout=30,
    )
    assert batch.returncode == 0, batch.stderr
    assert json.loads(batch.stdout) == {"updated": 2, "requested": 3}

    shown_json = process.run(
        [binary, "--no-daemon", "resurrect", "show", "tok-hint-1", "--json"],
        capture_output=True,
        text=True,
        env=env,
        timeout=30,
    )
    assert shown_json.returncode == 0, shown_json.stderr
    hint1 = json.loads(shown_json.stdout)["terminal_hint"]
    assert hint1["desktop_id"] == "Desktop_4"
    assert hint1["desktop_name"] == "Clud"
    assert hint1["output_name"] == "DP-3"
    assert hint1["os_window_id"] == "os-win-1"
    assert hint1["workspace_group"] == "dev"
    assert hint1["kitty_window_id"] == "17"
    assert hint1["kitty_pid"] == 4242

    shown_human = process.run(
        [binary, "--no-daemon", "resurrect", "show", "tok-hint-1"],
        capture_output=True,
        text=True,
        env=env,
        timeout=30,
    )
    assert shown_human.returncode == 0, shown_human.stderr
    assert "desktop_id:      Desktop_4" in shown_human.stdout
    assert "desktop_name:    Clud" in shown_human.stdout
    assert "output_name:     DP-3" in shown_human.stdout

    listed = process.run(
        [binary, "--no-daemon", "resurrect", "list", "--json"],
        capture_output=True,
        text=True,
        env=env,
        timeout=30,
    )
    assert listed.returncode == 0, listed.stderr
    by_tok = {row["token"]: row for row in json.loads(listed.stdout)}
    assert by_tok["tok-hint-2"]["terminal_hint"]["desktop_id"] == "Desktop_5"
    assert by_tok["tok-hint-2"]["terminal_hint"]["desktop_name"] == "FastLED"
