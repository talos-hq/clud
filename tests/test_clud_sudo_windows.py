"""`clud sudo` on Windows (#3121 section 6.2): consent, elevated broker, durations.

The hosted Windows runner is already elevated, so every test sets
`CLUD_TEST_SUDO_FORCE_BROKER` to take the consent-and-broker path anyway.
Test mode never reaches UAC (the broker starts without `runas`) and never
opens a window (the consent is answered from fixtures), and `SUDO_ASKPASS`
is meaningless here.
"""

from __future__ import annotations

import os
import sys
from pathlib import Path

import pytest

from tests import process
from tests.test_hello import _isolated_clud_env, _session_clud_copy

pytestmark = pytest.mark.skipif(os.name != "nt", reason="UAC and the broker are Windows-only")

ECHO = ["--", "cmd", "/d", "/c", "echo RAN-ELEVATED& exit /b 7"]


def _clud() -> Path:
    # One image for every call: the broker and its clients check that the
    # other end is the same clud executable.
    return _session_clud_copy()[1]


def _env(tmp_path: Path, **extra: str) -> dict[str, str]:
    home = tmp_path / "home"
    home.mkdir(exist_ok=True)
    state = tmp_path / "state"
    state.mkdir(exist_ok=True)
    env = _isolated_clud_env(_clud(), home, state)
    env.update(
        CLUD_INTEGRATION_TESTS="1",
        CLUD_TEST_SUDO_FORCE_BROKER="1",
        SUDO_ASKPASS="",
        **extra,
    )
    env.pop("CLUD_TEST_LOKR_BINARY", None)
    return env


def _sudo(env: dict[str, str], *args: str) -> process.CompletedProcess[str]:
    return process.run(
        [str(_clud()), "sudo", *(args or ECHO)],
        capture_output=True,
        text=True,
        timeout=60,
        env=env,
    )


def _session(tmp_path: Path, **extra: str) -> dict[str, str]:
    return _env(
        tmp_path,
        CLUD_SESSION_ID=f"pytest-{os.getpid()}-{tmp_path.name}",
        # The broker watches this process as "the clud session" and only
        # serves its descendants.
        RUNNING_PROCESS_ORIGINATOR=f"CLUD:{os.getpid()}",
        **extra,
    )


def test_just_this_once_runs_one_command_and_relays_output_and_exit_code(tmp_path: Path) -> None:
    result = _sudo(_env(tmp_path))
    assert result.returncode == 7, result.stderr
    assert "RAN-ELEVATED" in result.stdout


def test_cancel_runs_nothing(tmp_path: Path) -> None:
    result = _sudo(_env(tmp_path, CLUD_TEST_SECRET_PROMPT_CANCEL="1"))
    assert result.returncode == 3, result.stderr
    assert "cancelled; nothing was run" in result.stderr
    assert "RAN-ELEVATED" not in result.stdout


def test_sudo_options_are_refused_on_windows(tmp_path: Path) -> None:
    result = _sudo(_env(tmp_path), "-u", "bob", "whoami")
    assert result.returncode == 2
    assert "not available on Windows" in result.stderr


def test_once_in_a_session_asks_again_next_time(tmp_path: Path) -> None:
    env = _session(tmp_path)
    assert _sudo(env).returncode == 7
    # No grant was kept: a cancelled consent now runs nothing.
    again = _sudo({**env, "CLUD_TEST_SECRET_PROMPT_CANCEL": "1"})
    assert again.returncode == 3, again.stderr
    status = _sudo(env, "--status")
    assert "no administrator access is active" in status.stdout


def test_a_session_grant_runs_later_commands_without_asking_until_forgotten(tmp_path: Path) -> None:
    env = _session(tmp_path, CLUD_TEST_SUDO_DURATION="session")
    try:
        first = _sudo(env)
        assert first.returncode == 7, first.stderr
        assert "RAN-ELEVATED" in first.stdout
        # The consent fixture would cancel now; the live broker means it is
        # never consulted.
        second = _sudo({**env, "CLUD_TEST_SECRET_PROMPT_CANCEL": "1"})
        assert second.returncode == 7, second.stderr
        assert "RAN-ELEVATED" in second.stdout
        status = _sudo(env, "--status")
        assert status.returncode == 0, status.stderr
        assert (
            "administrator access is active for this clud session (This session)" in status.stdout
        )
        records = list((Path(env["LOCALAPPDATA"]) / "clud" / "sudo").glob("*.json"))
        assert len(records) == 1
    finally:
        forgot = _sudo(env, "--forget")
    assert forgot.returncode == 0, forgot.stderr
    assert "forgot this session's administrator access" in forgot.stdout
    third = _sudo({**env, "CLUD_TEST_SECRET_PROMPT_CANCEL": "1"})
    assert third.returncode == 3, third.stderr


def test_forget_all_and_status_without_a_session(tmp_path: Path) -> None:
    env = _env(tmp_path)
    assert "no clud session" in _sudo(env, "--status").stdout
    result = _sudo(env, "--forget", "--all")
    assert result.returncode == 0, result.stderr
    assert "nothing is remembered for any session" in result.stdout


def test_dry_run_describes_consent_then_uac(tmp_path: Path) -> None:
    result = _sudo(_env(tmp_path), "--dry-run", "--", "net", "session")
    assert result.returncode == 0, result.stderr
    assert "Run as administrator: net session" in result.stdout
    assert "UAC" in result.stdout
    assert sys.platform == "win32"
