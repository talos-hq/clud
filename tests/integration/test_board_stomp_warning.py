"""End-to-end integration tests for `#3056`: PreToolUse advisory stomp warning
hook (`block_bad_cmd_stomp.rs`) against an isolated daemon.
"""

from __future__ import annotations

import json
import urllib.request
from pathlib import Path

import pytest

from tests import process
from tests._timeouts import scaled_urlopen

from ._daemon_helpers import daemon_env

pytestmark = pytest.mark.integration


def _make_git_repo(root: Path, branch: str = "main", slug: str = "talos-hq/clud") -> Path:
    git_dir = root / ".git"
    git_dir.mkdir(parents=True, exist_ok=True)
    (git_dir / "HEAD").write_text(f"ref: refs/heads/{branch}\n", encoding="utf-8")
    (git_dir / "config").write_text(
        f'[remote "origin"]\n\turl = https://github.com/{slug}.git\n',
        encoding="utf-8",
    )
    return root


def _post_agent(state_dir: Path, payload: dict) -> dict:
    info = json.loads((state_dir / "daemon.json").read_text(encoding="utf-8"))
    req = urllib.request.Request(
        f"http://127.0.0.1:{info['dashboard_port']}/v1/board/agents",
        data=json.dumps(payload).encode("utf-8"),
        headers={
            "Authorization": f"Bearer {info['api_token']}",
            "Content-Type": "application/json",
        },
        method="POST",
    )
    with scaled_urlopen(req, timeout=10) as resp:
        return json.loads(resp.read())


def _run_pre_tool_use(clud_binary: Path, payload: dict, env: dict[str, str]):
    result = process.run(
        [str(clud_binary), "__cmd-scan", "--event", "PreToolUse"],
        input=json.dumps(payload),
        capture_output=True,
        text=True,
        timeout=15,
        env=env,
    )
    # Strictly advisory: must never deny (always exit 0).
    assert result.returncode == 0, f"PreToolUse failed: {result.stderr}"
    return result


def test_pre_edit_advisory_stomp_warning_dedup_and_parent_exclusion(
    clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
) -> None:
    repo = _make_git_repo(tmp_path / "stomp-repo")
    target_file = repo / "src" / "lib.rs"
    target_file.parent.mkdir(parents=True, exist_ok=True)
    target_file.write_text("pub fn demo() {}\n", encoding="utf-8")

    state_dir = tmp_path / "daemon-state"
    home = tmp_path / "home"
    home.mkdir(exist_ok=True)
    env = daemon_env(mock_env, state_dir)
    env["HOME"] = str(home)
    env["USERPROFILE"] = str(home)
    env["CLUD_BOARD_ID"] = "editor-me"
    env.pop("CLUD_BOARD_PARENT", None)

    started = process.run(
        [str(clud_binary), "daemon", "restart"],
        capture_output=True,
        text=True,
        timeout=60,
        env=env,
    )
    assert started.returncode == 0, started.stderr

    try:
        # 1. Another active unrelated agent occupies `repo` -> first Edit emits
        #    advisory additionalContext JSON naming peer (exit 0, never blocks).
        _post_agent(
            state_dir,
            {
                "id": "peer-active",
                "cwd": str(repo),
                "working_on": "refactoring lib.rs",
                "active": True,
            },
        )
        edit_payload = {
            "tool_name": "Edit",
            "tool_input": {"file_path": str(target_file)},
            "cwd": str(repo),
            "session_id": "editor-me",
        }
        first = _run_pre_tool_use(clud_binary, edit_payload, env)
        ctx = json.loads(first.stdout)["hookSpecificOutput"]["additionalContext"]
        assert "peer-active" in ctx
        assert "refactoring lib.rs" in ctx

        # 2. Second Edit with the same peer set is deduplicated (no spam).
        second = _run_pre_tool_use(clud_binary, edit_payload, env)
        assert second.stdout.strip() == ""

        # 3. Clear cache and release peer to idle -> Edit emits no warning.
        for cache_file in (state_dir / "board-stomp-cache").glob("*.json"):
            cache_file.unlink()
        _post_agent(state_dir, {"id": "peer-active", "release": True})
        after_idle = _run_pre_tool_use(clud_binary, edit_payload, env)
        assert after_idle.stdout.strip() == ""

        # 4. Self occupying the worktree emits no warning.
        for cache_file in (state_dir / "board-stomp-cache").glob("*.json"):
            cache_file.unlink()
        _post_agent(
            state_dir,
            {
                "id": "editor-me",
                "cwd": str(repo),
                "working_on": "my edit",
                "active": True,
            },
        )
        self_only = _run_pre_tool_use(clud_binary, edit_payload, env)
        assert self_only.stdout.strip() == ""

        # 5. Subagent editing inside its own parent's active worktree emits no warning.
        sub_edit = {
            "tool_name": "Write",
            "tool_input": {"file_path": str(target_file)},
            "cwd": str(repo),
            "session_id": "editor-me",
            "agent_id": "subaaaa1111",
            "agent_type": "Explore",
        }
        sub_res = _run_pre_tool_use(clud_binary, sub_edit, env)
        assert sub_res.stdout.strip() == ""

        # 6. apply_patch targeting a file inside an occupied sibling repo warns once.
        repo2 = _make_git_repo(tmp_path / "stomp-repo-2")
        _post_agent(
            state_dir,
            {
                "id": "other-repo-worker",
                "cwd": str(repo2),
                "working_on": "updating docs",
                "active": True,
            },
        )
        patch_payload = {
            "tool_name": "apply_patch",
            "tool_input": {
                "patch": f"*** Begin Patch\n*** Update File: {repo2 / 'README.md'}\n*** End Patch\n"
            },
            "cwd": str(repo),
            "session_id": "editor-me",
        }
        patch_res = _run_pre_tool_use(clud_binary, patch_payload, env)
        patch_ctx = json.loads(patch_res.stdout)["hookSpecificOutput"]["additionalContext"]
        assert "other-repo-worker" in patch_ctx

        # 7. Non-mutating Read never triggers stomp warnings; MultiEdit/NotebookEdit
        #    and `--unsafe` mode (`CLUD_UNSAFE_MODE=1`) still emit advisory warnings.
        read_res = _run_pre_tool_use(
            clud_binary,
            {
                "tool_name": "Read",
                "tool_input": {"file_path": str(repo2 / "README.md")},
                "cwd": str(repo2),
                "session_id": "editor-reader",
            },
            {**env, "CLUD_BOARD_ID": "editor-reader"},
        )
        assert read_res.stdout.strip() == ""

        unsafe_nb = _run_pre_tool_use(
            clud_binary,
            {
                "tool_name": "NotebookEdit",
                "tool_input": {"notebook_path": str(repo2 / "demo.ipynb")},
                "cwd": str(repo2),
                "session_id": "editor-unsafe",
            },
            {**env, "CLUD_BOARD_ID": "editor-unsafe", "CLUD_UNSAFE_MODE": "1"},
        )
        unsafe_ctx = json.loads(unsafe_nb.stdout)["hookSpecificOutput"]["additionalContext"]
        assert "other-repo-worker" in unsafe_ctx

        multi_res = _run_pre_tool_use(
            clud_binary,
            {
                "tool_name": "MultiEdit",
                "tool_input": {"file_path": str(repo2 / "lib.rs")},
                "cwd": str(repo2),
                "session_id": "editor-multi",
            },
            {**env, "CLUD_BOARD_ID": "editor-multi"},
        )
        multi_ctx = json.loads(multi_res.stdout)["hookSpecificOutput"]["additionalContext"]
        assert "other-repo-worker" in multi_ctx

        # 8. Missing daemon.json fast-paths with zero output and exit 0.
        empty_state = tmp_path / "no-daemon-state"
        empty_state.mkdir()
        no_daemon_res = _run_pre_tool_use(
            clud_binary,
            edit_payload,
            {**env, "CLUD_DAEMON_STATE_DIR": str(empty_state)},
        )
        assert no_daemon_res.stdout.strip() == ""
    finally:
        process.run(
            [str(clud_binary), "daemon", "stop"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
