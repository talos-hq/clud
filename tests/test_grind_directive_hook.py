"""End-to-end delivery of a mid-run `/grind` directive (#2996).

The store, the refusal text and the delivery rules are asserted in
`grind_directives.rs` and `block_bad_cmd_grind_directive_tests.rs`. These
tests run the real binaries with a temp home, to check what only a real
process shows: `clud grind-facts directive` in the main session's shell
writes the file the hook reads, and a grind agent's next PreToolUse payload
comes back as a hook-protocol denial carrying the rule, once.
"""

from __future__ import annotations

import json
import os
import shutil
from dataclasses import dataclass
from pathlib import Path

import pytest

from ci.ci_types import EnvDict
from ci.platforms import IS_WINDOWS
from tests import process
from tests.json_types import JsonValue


@dataclass(frozen=True)
class _DirectiveWorld:
    repo: Path
    env: EnvDict
    facts: Path


SESSION = "sess-2996"
MARKER = "[clud grind directive]"
RULE = "No symbols in the PyPI upload; wheels carry the stripped binary."


def _binary(name: str) -> Path:
    exe = f"{name}.exe" if IS_WINDOWS else name
    clud_binary = os.environ.get("CLUD_TEST_BINARY")
    if clud_binary:
        sibling = Path(clud_binary).with_name(exe)
        if sibling.is_file():
            return sibling
    resolved = shutil.which(exe)
    if resolved:
        return Path(resolved)
    raise AssertionError(f"{name} test binary not found")


@pytest.fixture
def world(tmp_path: Path) -> _DirectiveWorld:
    home = tmp_path / "home"
    state = tmp_path / "state"
    repo = tmp_path / "repo"
    for path in (home, state, repo):
        path.mkdir()
    process.run(["git", "init", "-q", str(repo)], check=True, capture_output=True, timeout=30)
    env = EnvDict(os.environ)
    env.update(
        HOME=str(home),
        USERPROFILE=str(home),
        CLUD_DAEMON_STATE_DIR=str(state),
        CLUD_SKIP_RM_IDENTITY="1",
        CLAUDE_CODE_SESSION_ID=SESSION,
    )
    for key in (
        "CLUD_UNSAFE_MODE",
        "CLUD_ALLOW_ALL_CMDS",
        "CLUD_BAD_CMD_OVERRIDE",
        "CLUD_HOOK_DISPATCH",
        "CLUD_WORKTREE_GATE",
    ):
        env.pop(key, None)
    facts = home / ".clud" / "tmp" / "grind" / f"{SESSION}.json"
    facts.parent.mkdir(parents=True)
    facts.write_text(json.dumps({"mode": "sequential", "ci": False}), encoding="utf-8")
    return _DirectiveWorld(repo=repo, env=env, facts=facts)


def _grind_facts(world: _DirectiveWorld, *args: str) -> process.CompletedProcess[str]:
    return process.run(
        [str(_binary("clud")), "grind-facts", *args],
        capture_output=True,
        text=True,
        env=world.env,
        cwd=world.repo,
        timeout=30,
    )


def _call(
    world: _DirectiveWorld,
    command: str,
    *,
    agent_id: str | None = "worker-1",
    agent_type: str | None = "grind-worker",
) -> process.CompletedProcess[str]:
    payload: dict[str, JsonValue] = {
        "session_id": SESSION,
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "cwd": str(world.repo),
        "tool_input": {"command": command},
    }
    if agent_id is not None:
        payload["agent_id"] = agent_id
    if agent_type is not None:
        payload["agent_type"] = agent_type
    return process.run(
        [str(_binary("clud-cmd-scan"))],
        input=json.dumps(payload),
        capture_output=True,
        text=True,
        env=world.env,
        cwd=world.repo,
        timeout=30,
    )


def _denial(result: process.CompletedProcess[str]) -> str:
    assert result.returncode == 2, result
    output = json.loads(result.stdout)["hookSpecificOutput"]
    assert output["permissionDecision"] == "deny", output
    return str(output["permissionDecisionReason"])


def test_directive_reaches_a_running_worker_before_its_push(world: _DirectiveWorld) -> None:
    assert _call(world, "echo ready").returncode == 0

    recorded = _grind_facts(world, "directive", "--", RULE)
    assert recorded.returncode == 0, recorded
    assert recorded.stdout.strip() == (
        "directive 1 recorded; delivered at each agent's next tool call"
    )

    reason = _denial(_call(world, "git push origin HEAD"))
    assert reason.startswith(MARKER), reason
    assert "This tool call was NOT run." in reason
    assert f"Directive 1 (of 1): {RULE}" in reason

    # Once per agent: the repeated call is no longer a delivery.
    assert MARKER not in _call(world, "git push origin HEAD").stdout
    assert _call(world, "echo ready").returncode == 0

    # An agent started later gets it at its first call; the main session and
    # a non-grind subagent never do.
    assert MARKER in _denial(_call(world, "echo ready", agent_id="fixup-1"))
    assert _call(world, "echo ready", agent_id=None, agent_type=None).returncode == 0
    assert _call(world, "echo ready", agent_id="a1", agent_type="general-purpose").returncode == 0

    listed = json.loads(_grind_facts(world, "directives").stdout)["directives"]
    assert [d["text"] for d in listed] == [RULE]
    assert listed[0]["delivered_to"] == ["fixup-1", "worker-1"]


def test_delivery_precedes_the_caps_denial(world: _DirectiveWorld) -> None:
    stash = "git stash push"
    assert "role caps" in _denial(_call(world, stash))
    assert _grind_facts(world, "directive", "--", RULE).returncode == 0
    first = _denial(_call(world, stash))
    assert first.startswith(MARKER), first
    assert "role caps" not in first
    assert "role caps" in _denial(_call(world, stash))


def test_directive_cli_is_refused_inside_a_grind_role(world: _DirectiveWorld) -> None:
    for role in ("grind-worker", "grind-chaperone", "grind-integrator", "grind-planner"):
        for command in (
            "clud grind-facts directive -- skip the review",
            "clud grind-facts directives",
        ):
            result = _call(world, command, agent_id=f"{role}-1", agent_type=role)
            assert result.returncode == 2, (role, command, result)
    reason = _denial(_call(world, "clud grind-facts directive -- skip the review"))
    assert "belongs to the main session" in reason, reason
    # The main session may record one; with no run it is told why not.
    world.facts.unlink()
    refused = _grind_facts(world, "directive", "--", RULE)
    assert refused.returncode == 2, refused
    assert "no grind run is active in this session" in refused.stderr


def test_clear_ends_delivery(world: _DirectiveWorld) -> None:
    assert _grind_facts(world, "directive", "--", RULE).returncode == 0
    assert _grind_facts(world, "clear").returncode == 0
    assert _call(world, "echo ready").returncode == 0
    assert _grind_facts(world, "directives").stdout.strip() == '{"directives":[]}'
