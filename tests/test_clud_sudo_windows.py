"""`clud sudo` on Windows (#3121 section 6.2): consent, elevated broker, durations.

The hosted Windows runner is already elevated, so every test sets
`CLUD_TEST_SUDO_FORCE_BROKER` to take the consent-and-broker path anyway.
Test mode never reaches UAC (the broker starts without `runas`) and never
opens a window (the consent is answered from fixtures), and `SUDO_ASKPASS`
is meaningless here.
"""

from __future__ import annotations

import os
from pathlib import Path

import pytest

from ci.ci_types import EnvDict
from ci.platforms import IS_WINDOWS
from tests import process
from tests.test_hello import _isolated_clud_env, _session_clud_copy

pytestmark = pytest.mark.skipif(not IS_WINDOWS, reason="UAC and the broker are Windows-only")

ECHO = ["--", "cmd", "/d", "/c", "echo RAN-ELEVATED& exit /b 7"]


def _clud() -> Path:
    # One image for every call: the broker and its clients check that the
    # other end is the same clud executable.
    return _session_clud_copy().copy


def _env(tmp_path: Path, **extra: str) -> EnvDict:
    home = tmp_path / "home"
    home.mkdir(exist_ok=True)
    state = tmp_path / "state"
    state.mkdir(exist_ok=True)
    env = EnvDict(_isolated_clud_env(_clud(), home, state))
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


def _session(tmp_path: Path, **extra: str) -> EnvDict:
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
    env["CLUD_SUDO_TEST_EXE"] = str(_clud())
    script = tmp_path / "sudo-session.cmd"
    sudo = '"%CLUD_SUDO_TEST_EXE%" sudo'
    run_command = f'{sudo} -- cmd /d /c "{ECHO[-1]}"'
    # Each process.run owns a kill-on-close Windows Job Object. The test-only
    # broker starts without UAC and inherits that job. Run the separate clud
    # callers inside one job so the broker can live for the whole session.
    script.write_text(
        "\n".join(
            [
                "@echo off",
                run_command,
                "echo FIRST:%errorlevel%",
                # Reuse must succeed even though a new consent would cancel.
                'set "CLUD_TEST_SECRET_PROMPT_CANCEL=1"',
                run_command,
                "echo SECOND:%errorlevel%",
                f"{sudo} --status",
                "echo STATUS:%errorlevel%",
                r'dir /b "%LOCALAPPDATA%\clud\sudo\*.json" > grant-records.txt',
                f"{sudo} --forget",
                "echo FORGOT:%errorlevel%",
                run_command,
                "echo THIRD:%errorlevel%",
                "exit /b 0",
                "",
            ]
        ),
        encoding="utf-8",
    )
    result = process.run(
        ["cmd", "/d", "/c", script.name],
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=60,
        env=env,
    )
    assert result.returncode == 0, result.stderr
    lines = result.stdout.splitlines()
    expected_codes = {"FIRST:7", "SECOND:7", "STATUS:0", "FORGOT:0", "THIRD:3"}
    assert expected_codes.issubset(lines), (result.stdout, result.stderr)
    assert lines.count("RAN-ELEVATED") == 2, result.stdout
    assert "administrator access is active for this clud session (This session)" in result.stdout
    assert "forgot this session's administrator access" in result.stdout
    records = (tmp_path / "grant-records.txt").read_text(encoding="utf-8").splitlines()
    assert len(records) == 1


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
    assert IS_WINDOWS
