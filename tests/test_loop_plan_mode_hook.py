"""Loop-scoped plan-mode policy through the real hook and isolated daemon."""

from __future__ import annotations

import json
import shutil
from collections.abc import Iterator
from dataclasses import dataclass
from pathlib import Path
from uuid import uuid4

import pytest

from ci.ci_types import EnvDict
from src.clud import _env as clud_env
from src.clud._env import EnvKey
from tests import process
from tests.metered_consent import consent

DENIED = "loop-plan-mode"


@dataclass(frozen=True)
class _LoopDaemon:
    binary: str
    env: EnvDict


@dataclass(frozen=True)
class _LoopWorld:
    binary: str
    env: EnvDict
    repo: Path
    session_id: str


def _isolated_env(home: Path, state_dir: Path) -> _LoopDaemon:
    binary = clud_env.get(EnvKey.CLUD_TEST_BINARY) or shutil.which("clud")
    assert binary, "build the clud test binary first"
    env = EnvDict(clud_env.snapshot())
    for name in tuple(env):
        if name.startswith("CLUD_"):
            env.pop(name)
    env.update(
        {
            "HOME": str(home),
            "USERPROFILE": str(home),
            "CLUD_HOOK_HOME": str(home),
            "CLUD_DAEMON_STATE_DIR": str(state_dir),
            "CLUD_DAEMON_TEST_MODE": "1",
            "CLUD_INTEGRATION_TESTS": "1",
            "CLUD_NO_UNLOCK": "1",
            "CLUD_SERVER_SETTINGS": "0",
            "SOLDR_BROKER_AUTOSPAWN": "0",
        }
    )
    return _LoopDaemon(binary=binary, env=env)


@pytest.fixture(scope="module")
def loop_daemon(tmp_path_factory: pytest.TempPathFactory) -> Iterator[_LoopDaemon]:
    root = tmp_path_factory.mktemp("loop-plan-mode-daemon")
    home = root / "home"
    home.mkdir()
    daemon = _isolated_env(home, root / "state")
    try:
        started = process.run(
            [daemon.binary, "daemon", "api-info", "--json"],
            env=daemon.env,
            capture_output=True,
            text=True,
            timeout=60,
        )
        assert started.returncode == 0, started.stdout + started.stderr
        yield daemon
    finally:
        process.run(
            [daemon.binary, "daemon", "stop"],
            env=daemon.env,
            capture_output=True,
            text=True,
            timeout=30,
        )


@pytest.fixture
def loop_world(loop_daemon: _LoopDaemon, tmp_path: Path) -> _LoopWorld:
    repo = tmp_path / "repo"
    repo.mkdir()
    (repo / ".git").mkdir()
    return _LoopWorld(
        binary=loop_daemon.binary,
        env=EnvDict(loop_daemon.env),
        repo=repo,
        session_id=f"loop-plan-mode-{uuid4().hex[:12]}",
    )


def _hook(world: _LoopWorld, event: str, **fields: object) -> process.CompletedProcess[str]:
    return process.run(
        [world.binary, "__cmd-scan", "--event", event],
        input=json.dumps(
            {
                "session_id": world.session_id,
                "cwd": str(world.repo),
                "hook_event_name": event,
                **fields,
            }
        ),
        env=world.env,
        cwd=world.repo,
        capture_output=True,
        text=True,
        timeout=30,
    )


def test_loop_prompt_denies_plan_mode(loop_world: _LoopWorld) -> None:
    prompt = _hook(loop_world, "UserPromptSubmit", prompt="/loop 20m fix the next issue")
    assert prompt.returncode == 0, prompt.stderr
    result = _hook(loop_world, "PreToolUse", tool_name="EnterPlanMode", tool_input={})
    assert result.returncode == 2, result.stdout + result.stderr
    decision = json.loads(result.stdout)["hookSpecificOutput"]
    assert decision["permissionDecision"] == "deny"
    assert DENIED in decision["permissionDecisionReason"]


def _plan(world: _LoopWorld, **fields: object) -> int:
    return _hook(world, "PreToolUse", tool_name="EnterPlanMode", tool_input={}, **fields).returncode


@pytest.mark.parametrize("prompt", ["fix this", "explain /loop", "/loophole", "don't use /loop"])
def test_plain_interactive_prompts_keep_plan_mode(loop_world: _LoopWorld, prompt: str) -> None:
    assert _hook(loop_world, "UserPromptSubmit", prompt=prompt).returncode == 0
    assert _plan(loop_world) == 0


def test_loop_state_is_session_scoped_and_opt_out_wins(loop_world: _LoopWorld) -> None:
    _hook(loop_world, "UserPromptSubmit", prompt="/loop fix it")
    assert _plan(loop_world, session_id="other-session") == 0
    assert _plan(loop_world) == 2
    loop_world.env["CLUD_ALLOW_PLAN_MODE"] = "1"
    assert _plan(loop_world) == 0


def _scheduled(world: _LoopWorld, tool: str, job: str) -> None:
    result = _hook(
        world, "PostToolUse", tool_name=tool, tool_input={"id": job}, tool_response={"id": job}
    )
    assert result.returncode == 0, result.stderr


def test_only_the_last_cron_delete_restores_plan_mode(loop_world: _LoopWorld) -> None:
    _scheduled(loop_world, "CronCreate", "first")
    _scheduled(loop_world, "CronCreate", "second")
    assert _plan(loop_world) == 2
    _scheduled(loop_world, "CronDelete", "first")
    assert _plan(loop_world) == 2
    _scheduled(loop_world, "CronDelete", "second")
    assert _plan(loop_world) == 0


def test_failed_schedule_and_unrelated_tools_do_not_start_a_loop(loop_world: _LoopWorld) -> None:
    _hook(
        loop_world,
        "PostToolUseFailure",
        tool_name="CronCreate",
        tool_input={},
        tool_response={"id": "failed"},
    )
    _scheduled(loop_world, "Read", "not-a-job")
    assert _plan(loop_world) == 0


def test_native_inventory_and_dynamic_stop_clear_scheduling_state(loop_world: _LoopWorld) -> None:
    _hook(
        loop_world,
        "PostToolUse",
        tool_name="ScheduleWakeup",
        tool_input={"delaySeconds": 60},
        tool_response={},
    )
    assert _plan(loop_world) == 2
    _hook(
        loop_world,
        "PostToolUse",
        tool_name="ScheduleWakeup",
        tool_input={"stop": True},
        tool_response={},
    )
    assert _plan(loop_world) == 0
    _scheduled(loop_world, "CronCreate", "expired")
    _hook(loop_world, "Stop", session_crons=[])
    assert _plan(loop_world) == 0


def test_an_existing_manual_plan_gets_recovery_context(loop_world: _LoopWorld) -> None:
    result = _hook(loop_world, "UserPromptSubmit", prompt="/loop fix it", permission_mode="plan")
    assert result.returncode == 0
    context = json.loads(result.stdout)["hookSpecificOutput"]["additionalContext"]
    assert "ExitPlanMode" in context
    assert "cannot force" in context


def test_session_end_releases_the_loop_marker(loop_world: _LoopWorld) -> None:
    _hook(loop_world, "UserPromptSubmit", prompt="/loop fix it")
    _hook(loop_world, "SessionEnd", reason="prompt_input_exit")
    assert _plan(loop_world) == 0


@pytest.mark.parametrize("allowed", [False, True])
def test_openrouter_launch_carries_explicit_plan_mode_choice(tmp_path: Path, allowed: bool) -> None:
    home = tmp_path / "home"
    home.mkdir()
    repo = tmp_path / "repo"
    repo.mkdir()
    (repo / ".git").mkdir()
    daemon = _isolated_env(home, tmp_path / "state")
    result = process.run(
        [
            daemon.binary,
            "--openrouter",
            "--model",
            "nvidia/nemotron-3-ultra-550b-a55b:free",
            "--dry-run",
            *(["--allow-plan-mode"] if allowed else []),
        ],
        env=consent(daemon.env, "openrouter"),
        cwd=repo,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    plan = json.loads(result.stdout)
    assert plan["allow_plan_mode"] is allowed
    assert not any(
        arg.startswith("--disallowedTools=") and "EnterPlanMode" in arg for arg in plan["command"]
    )
