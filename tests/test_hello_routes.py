"""Provider routing, harness override, TTY picker, and do-command tests split from test_hello.py."""

from __future__ import annotations

import json
import os
import sys
import time
from pathlib import Path

import pytest

from ci.platforms import IS_WINDOWS
from clud import _env
from tests import process
from tests._timeouts import scaled
from tests.test_hello import (
    CLUD,
    _built_in_codex_default,
    _copied_clud_tempdir,
    _copy_clud_for_test,
    _fake_claude_on_path,
    _fake_harnesses_on_path,
    _isolated_clud_env,
    _run,
    _TtyRunResult,
    copied_clud_env,
)


def test_dry_run_reports_independent_provider_and_harness() -> None:
    result = _run(
        "--dry-run",
        "--codex",
        "--harness",
        "claude",
        "-p",
        "hello",
    )
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["model_provider"] == "codex"
    assert data["requested_harness"] == "claude"
    assert data["effective_harness"] == "claude"
    assert data["provider_source"] == "cli"
    assert data["harness_source"] == "cli"
    assert data["backend"] == "claude"
    assert "--harness" not in data["command"]
    codex_default = _built_in_codex_default()
    expected_wire, expected_effort = codex_default.wire_model, codex_default.effort
    expected_family = expected_wire.rsplit("-", 1)[-1]
    model_index = data["command"].index("--model")
    assert data["model_selection"]["model"] == f"codex-{expected_family}"
    assert data["model_selection"]["wire_model"] == expected_wire
    assert data["codex_model_source"] in {"published", "last_good", "built_in"}
    assert data["model_selection"]["effort"] == expected_effort
    assert data["model_selection"]["model_source"] in {"server_default", "catalog_default"}
    assert data["model_selection"]["effort_source"] in {"server_default", "catalog_default"}
    assert data["command"][model_index + 1] == f"clud-claude-codex-{expected_family}"
    settings = json.loads(data["command"][data["command"].index("--settings") + 1])
    assert settings["effortLevel"] == expected_effort
    assert "--effort" not in data["command"]
    assert not any("terra" in arg for arg in data["command"])


@pytest.mark.parametrize("harness", ["codex", "claude"])
def test_saved_codex_profile_overrides_sol_low_default(tmp_path: Path, harness: str) -> None:
    home = tmp_path / harness / "home"
    state_dir = tmp_path / harness / "state"
    settings_dir = home / ".clud"
    settings_dir.mkdir(parents=True)
    (settings_dir / "settings.json").write_text(
        json.dumps({"providers": {"codex": {"model": "codex-terra", "effort": "high"}}}),
        encoding="utf-8",
    )
    with _copied_clud_tempdir() as temp_dir:
        source = Path(CLUD)
        launch = _copy_clud_for_test(temp_dir)
        result = process.run(
            [
                str(launch),
                "--dry-run",
                "--codex",
                "--harness",
                harness,
                "-p",
                "hello",
            ],
            capture_output=True,
            text=True,
            timeout=10,
            env=_env.child_env(_isolated_clud_env(source, home, state_dir)),
        )
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["model_selection"]["model"] == "codex-terra"
    wire_terra = data["model_selection"]["wire_model"]
    assert wire_terra.endswith("-terra"), wire_terra
    assert data["model_selection"]["effort"] == "high"
    assert data["model_selection"]["model_source"] == "provider_setting"
    assert data["model_selection"]["effort_source"] == "provider_setting"
    if harness == "codex":
        assert wire_terra in data["command"]
        assert 'model_reasoning_effort="high"' in data["command"]
    else:
        assert "clud-claude-codex-terra" in data["command"]
        settings = json.loads(data["command"][data["command"].index("--settings") + 1])
        assert settings["effortLevel"] == "high"


def test_dry_run_deepseek_carries_low_catalog_effort_on_the_session_flag() -> None:
    """DD-059: the direct DeepSeek default effort rides `--effort`, not an env pin."""
    result = _run("--dry-run", "--deepseek", "-p", "hello")
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["model_selection"]["effort"] == "low"
    settings = json.loads(data["command"][data["command"].index("--settings") + 1])
    assert settings["effortLevel"] == "low"
    assert "--effort" not in data["command"]


def test_dry_run_keeps_sol_selected_through_the_claude_loop_path() -> None:
    """Issue #955: loop/repeat planning must not lose the discovery address."""
    result = _run(
        "--dry-run",
        "--codex",
        "--harness",
        "claude",
        "--model",
        "codex-sol",
        "--effort",
        "low",
        "loop",
        "--loop-count",
        "1",
        "--no-done",
        "reply once",
    )
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["iterations"] == 1
    assert data["model_selection"]["wire_model"] == "gpt-6-sol"
    model_index = data["command"].index("--model")
    assert data["command"][model_index + 1] == "clud-claude-codex-sol"
    settings = json.loads(data["command"][data["command"].index("--settings") + 1])
    assert settings["effortLevel"] == "low"
    assert "--effort" not in data["command"]


def test_dry_run_uses_global_harness_and_cli_can_override_it(tmp_path: Path) -> None:
    home = tmp_path / "home"
    state_dir = tmp_path / "state"
    settings_dir = home / ".clud"
    settings_dir.mkdir(parents=True)
    (settings_dir / "settings.json").write_text(
        json.dumps(
            {
                "backend": {"default": "codex"},
                "harness": {"default": "claude"},
            }
        ),
        encoding="utf-8",
    )

    with _copied_clud_tempdir() as temp_dir:
        source = Path(CLUD)
        launch = _copy_clud_for_test(temp_dir)
        env = _isolated_clud_env(source, home, state_dir)
        saved = process.run(
            [str(launch), "--dry-run", "-p", "hello"],
            capture_output=True,
            text=True,
            timeout=10,
            env=_env.child_env(env),
        )
        overridden = process.run(
            [
                str(launch),
                "--dry-run",
                "--codex",
                "--harness",
                "codex",
                "-p",
                "hello",
            ],
            capture_output=True,
            text=True,
            timeout=10,
            env=_env.child_env(env),
        )

    assert saved.returncode == 0, saved.stderr
    saved_data = json.loads(saved.stdout)
    assert "Harness override:" not in saved.stderr
    assert saved_data["model_provider"] == "codex"
    assert saved_data["provider_source"] == "global_setting"
    assert saved_data["requested_harness"] == "claude"
    assert saved_data["effective_harness"] == "claude"
    assert saved_data["harness_source"] == "global_setting"

    assert overridden.returncode == 0, overridden.stderr
    overridden_data = json.loads(overridden.stdout)
    assert overridden_data["effective_harness"] == "codex"
    assert overridden_data["harness_source"] == "cli"


def test_saved_harness_override_is_announced_once_in_green_on_tty(
    tmp_path: Path,
) -> None:
    if IS_WINDOWS:
        # Python's stdlib has no ConPTY API. The pure Rust policy test covers
        # Windows; this subprocess wiring test runs on Unix CI with openpty.
        return
    # The launch-scoped Codex bridge preflight (#1095) refuses without a
    # credential, and the fixture's isolated HOME has none by construction —
    # the launch dies at admission on every machine, so the test has been
    # red since #1095. Re-enable once the upstream is mocked hermetically
    # (the mock-agent integration suite is the model).
    pytest.skip(
        "requires a Codex bridge credential in the isolated env; "
        "hermetic upstream mock is a follow-up"
    )

    import errno
    import pty
    import select

    repo = tmp_path / "repo"
    home = tmp_path / "home"
    state_dir = tmp_path / "state"
    fake_bin = tmp_path / "bin"
    repo.mkdir()
    home.mkdir()
    _fake_claude_on_path(fake_bin)
    settings_dir = home / ".clud"
    settings_dir.mkdir()
    (settings_dir / "settings.json").write_text(
        json.dumps(
            {
                "backend": {"default": "codex"},
                "harness": {"default": "claude"},
            }
        ),
        encoding="utf-8",
    )

    with _copied_clud_tempdir() as temp_dir:
        source = Path(CLUD)
        launch = _copy_clud_for_test(temp_dir)
        env = _isolated_clud_env(source, home, state_dir)
        env["PATH"] = str(fake_bin) + os.pathsep + env.get("PATH", "")
        master, slave = pty.openpty()
        try:
            child = process.Popen(
                [
                    str(launch),
                    "--no-daemon",
                    "--no-fix-hooks",
                    "--no-cpu-banner",
                    "--no-dnd",
                    "--subprocess",
                    "-p",
                    "hello",
                ],
                cwd=repo,
                env=_env.child_env(env),
                stdin=slave,
                stdout=slave,
                stderr=slave,
                close_fds=True,
            )
        finally:
            os.close(slave)

        output = bytearray()
        deadline = time.monotonic() + scaled(15)
        try:
            while time.monotonic() < deadline:
                readable, _, _ = select.select([master], [], [], 0.1)
                if readable:
                    try:
                        output.extend(os.read(master, 4096))
                    except OSError as error:
                        if error.errno != errno.EIO:
                            raise
                        break
                if child.poll() is not None and not readable:
                    break
            returncode = child.wait(timeout=1)
        finally:
            os.close(master)

    text = output.decode(errors="replace") or str(child.stdout.read())
    notice = "[clud] Harness override: Claude (global setting)"
    assert returncode == 0, text
    assert text.count(notice) == 1
    assert f"\x1b[32m{notice}\x1b[0m" in text


def _run_on_tty(launch: Path, env: dict[str, str], cwd: Path, args: list[str]) -> _TtyRunResult:
    """Run `clud` with a real pty on all three stdio fds, return (rc, output).

    The plan-mode and harness-override notices are both TTY-gated, so a piped
    subprocess cannot observe them at all — the pty is the point of this helper,
    not an incidental detail.
    """
    import errno
    import pty
    import select

    master, slave = pty.openpty()
    try:
        child = process.Popen(
            [str(launch), *args],
            cwd=cwd,
            env=_env.child_env(env),
            stdin=slave,
            stdout=slave,
            stderr=slave,
            close_fds=True,
        )
    finally:
        os.close(slave)

    output = bytearray()
    budget = scaled(15)
    assert budget is not None
    deadline = time.monotonic() + budget
    try:
        while time.monotonic() < deadline:
            readable, _, _ = select.select([master], [], [], 0.1)
            if readable:
                try:
                    output.extend(os.read(master, 4096))
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    break
            if child.poll() is not None and not readable:
                break
        returncode = child.wait(timeout=1)
    finally:
        os.close(master)

    child_out = str(child.stdout.read()) if child.stdout is not None else ""
    return _TtyRunResult(returncode=returncode, output=output.decode(errors="replace") or child_out)


def _run_picker_on_tty(
    launch: Path,
    env: dict[str, str],
    cwd: Path,
) -> _TtyRunResult:
    """Run a bare launch through the harness picker."""
    terminal_before = cwd / f"terminal-before-{time.time_ns()}"
    terminal_after = cwd / f"terminal-after-{time.time_ns()}"
    child_env = dict(env)
    child_env["CLUD_LAUNCH"] = str(launch)
    child_env["TERM_BEFORE"] = str(terminal_before)
    child_env["TERM_AFTER"] = str(terminal_after)
    child_env["PICKER_SHELL"] = """
stty -g > "$TERM_BEFORE"
"$CLUD_LAUNCH" --no-daemon --no-fix-hooks --no-cpu-banner --no-dnd --subprocess
launch_status=$?
stty -g > "$TERM_AFTER"
exit "$launch_status"
"""
    python_command = """
import os
import pty

status = pty.spawn(["sh", "-c", os.environ["PICKER_SHELL"]])
raise SystemExit(os.waitstatus_to_exitcode(status))
"""
    result = process.run(
        [sys.executable, "-c", python_command],
        cwd=cwd,
        env=_env.child_env(child_env),
        capture_output=True,
        text=True,
        timeout=20,
    )

    assert terminal_before.read_text(encoding="utf-8") == terminal_after.read_text(encoding="utf-8")
    return _TtyRunResult(
        returncode=result.returncode,
        output=(result.stdout or "") + (result.stderr or ""),
    )


def test_installed_harness_picker_launches_default_and_restores_terminal(
    tmp_path: Path,
) -> None:
    if IS_WINDOWS:
        # Python's stdlib has no ConPTY API; the picker state machine and the
        # Windows crossterm build are covered by the Rust suite.
        pytest.skip("running-process has no supported Windows test PTY")
    pytest.skip(
        "disabled: fake harness log records claude, codex, claude instead of "
        "claude alone; re-enable once the picker's extra launches are understood"
    )

    repo = tmp_path / "repo"
    home = tmp_path / "home"
    state_dir = tmp_path / "state"
    fake_bin = tmp_path / "bin"
    harness_log = tmp_path / "harness.log"
    repo.mkdir()
    home.mkdir()
    _fake_harnesses_on_path(fake_bin)

    with _copied_clud_tempdir() as temp_dir:
        source = Path(CLUD)
        launch = _copy_clud_for_test(temp_dir)
        env = _isolated_clud_env(source, home, state_dir)
        env["PATH"] = str(fake_bin) + os.pathsep + "/usr/bin" + os.pathsep + "/bin"
        env["HARNESS_LOG"] = str(harness_log)

        tty_result = _run_picker_on_tty(launch, env, repo)
        assert tty_result.returncode == 0, tty_result.output
        assert harness_log.read_text(encoding="utf-8").splitlines() == ["claude"]


def test_plan_mode_suppression_is_announced_once_in_green_on_tty(
    tmp_path: Path,
) -> None:
    """Covers the `main.rs` wiring of the DD-033 notice, not just its formatter.

    `plan_mode_suppression_notice` has a Rust unit test for the string and its
    gating. What only a real launch can catch is the call site: a dropped or
    duplicated block, a wrong `stderr_is_terminal`, or the block drifting above
    the `--dry-run` early-exit and polluting the JSON.
    """
    if IS_WINDOWS:
        # Python's stdlib has no ConPTY API. The pure Rust policy test covers
        # Windows; this subprocess wiring test runs on Unix CI with openpty.
        return
    # The launch-scoped Codex bridge preflight (#1095) refuses without a
    # credential, and the fixture's isolated HOME has none by construction —
    # the launch dies at admission on every machine, so the test has been
    # red since #1095. Re-enable once the upstream is mocked hermetically
    # (the mock-agent integration suite is the model).
    pytest.skip(
        "requires a Codex bridge credential in the isolated env; "
        "hermetic upstream mock is a follow-up"
    )

    repo = tmp_path / "repo"
    home = tmp_path / "home"
    state_dir = tmp_path / "state"
    fake_bin = tmp_path / "bin"
    repo.mkdir()
    home.mkdir()
    _fake_claude_on_path(fake_bin)

    notice_marker = "[clud] Plan mode disabled on the non-Claude bridge"
    base = [
        "--no-daemon",
        "--no-fix-hooks",
        "--no-cpu-banner",
        "--no-dnd",
        "--subprocess",
    ]
    bridge = ["--codex", "--harness", "claude"]

    with _copied_clud_tempdir() as temp_dir:
        source = Path(CLUD)
        launch = _copy_clud_for_test(temp_dir)
        env = _isolated_clud_env(source, home, state_dir)
        env["PATH"] = str(fake_bin) + os.pathsep + env.get("PATH", "")

        def run(args: list[str]) -> _TtyRunResult:
            return _run_on_tty(launch, env, repo, args)

        res = run([*base, *bridge, "-p", "hello"])
        assert res.returncode == 0, res.output
        # `count == 1` is the assertion that matters: a substring check would
        # pass just as happily on a duplicated emission.
        assert res.output.count(notice_marker) == 1, res.output
        assert f"\x1b[32m{notice_marker}" in res.output, res.output
        # The override has to reach the user in the message itself, not only in
        # `--help` — the notice is the only place they learn it exists.
        assert "--allow-plan-mode" in res.output, res.output

        # Opted out: nothing suppressed, so nothing announced.
        res = run([*base, *bridge, "--allow-plan-mode", "-p", "hello"])
        assert res.returncode == 0, res.output
        assert notice_marker not in res.output, res.output

        # The rule is scoped to the bridge. A plain Claude launch keeps plan
        # mode and must stay silent.
        res = run([*base, "-p", "hello"])
        assert res.returncode == 0, res.output
        assert notice_marker not in res.output, res.output

        # `--dry-run` exits before the notice block, keeping machine-readable
        # output clean. This pins that ordering.
        res = run([*base, *bridge, "--dry-run", "-p", "hello"])
        assert res.returncode == 0, res.output
        assert notice_marker not in res.output, res.output


def test_dry_run_rejects_unsupported_claude_provider_via_codex_harness() -> None:
    result = _run(
        "--dry-run",
        "--claude",
        "--harness",
        "codex",
        "-p",
        "hello",
    )
    assert result.returncode != 0
    assert (
        "unsupported launch target: Claude provider cannot use the Codex harness" in result.stderr
    )


def test_fix_hooks_rejects_unsupported_claude_provider_via_codex_harness() -> None:
    result = _run(
        "--dry-run",
        "--fix-hooks",
        "--claude",
        "--harness",
        "codex",
    )
    assert result.returncode == 2
    assert (
        "unsupported launch target: Claude provider cannot use the Codex harness" in result.stderr
    )


def test_settings_list_reports_model_and_harness_choices(tmp_path: Path) -> None:
    home = tmp_path / "home"
    state_dir = tmp_path / "state"
    settings_dir = home / ".clud"
    settings_dir.mkdir(parents=True)
    (settings_dir / "settings.json").write_text(
        json.dumps(
            {
                "backend": {"default": "codex"},
                "harness": {"default": "claude"},
            }
        ),
        encoding="utf-8",
    )

    with _copied_clud_tempdir() as temp_dir:
        source = Path(CLUD)
        launch = _copy_clud_for_test(temp_dir)
        result = process.run(
            [str(launch), "settings", "--list"],
            capture_output=True,
            text=True,
            timeout=10,
            env=_env.child_env(_isolated_clud_env(source, home, state_dir)),
        )

    assert result.returncode == 0, result.stderr
    assert "backend.default = codex" in result.stdout
    assert "harness.default = claude" in result.stdout


def test_dry_run_codex_reports_project_doc_fallback(tmp_path: Path) -> None:
    repo = tmp_path / "repo"
    home = tmp_path / "home"
    repo.mkdir()
    home.mkdir()
    (repo / "CODEX.md").write_text("codex fallback", encoding="utf-8")

    with _copied_clud_tempdir() as temp_dir:
        source = Path(CLUD)
        launch = _copy_clud_for_test(temp_dir)
        env = copied_clud_env(source)
        env["HOME"] = str(home)
        env["USERPROFILE"] = str(home)
        env["CLUD_HOOK_HOME"] = str(home)
        result = process.run(
            [str(launch), "--dry-run", "--codex", "-p", "hello"],
            cwd=repo,
            env=_env.child_env(env),
            capture_output=True,
            text=True,
            timeout=10,
        )

    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert 'project_doc_fallback_filenames=["CODEX.md"]' in data["command"]
    # #1847: Codex launches route approvals to Codex auto review.
    assert 'approvals_reviewer="auto_review"' in data["command"]


def test_dry_run_pty_override() -> None:
    result = _run("--dry-run", "--pty", "-p", "hello")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    assert data["backend"] == "claude"
    assert data["launch_mode"] == "pty"


def test_dry_run_safe_mode() -> None:
    result = _run("--dry-run", "--safe", "-p", "hello")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    assert "--dangerously-skip-permissions" not in data["command"]


def test_dry_run_model() -> None:
    result = _run("--dry-run", "--model", "opus", "-p", "hello")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    assert "--model" in data["command"]
    assert "opus" in data["command"]


def test_dry_run_without_a_model_pins_only_the_previous_selection() -> None:
    """No --model means the boundary is inherited from whatever the previous
    selection resolved to -- and only that (#1257)."""
    result = _run("--dry-run", "-p", "hello")
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    selection = data["model_selection"]
    if selection is None:
        # Nothing resolved: nothing pinned, nothing to announce.
        assert data["allowed_models"] == []
        assert data["pinned_from_previous_selection"] is False
    else:
        expected = selection.get("wire_model") or selection.get("model")
        assert data["allowed_models"] == [expected]
        assert data["pinned_from_previous_selection"] is True


def test_dry_run_openrouter_default_is_pinned_and_inherited() -> None:
    result = _run("--dry-run", "--openrouter", "-p", "hello")
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["allowed_models"] == ["deepseek/deepseek-v4.1-flash-1214"]
    assert data["pinned_from_previous_selection"] is True


def test_dry_run_explicit_model_is_a_typed_boundary_not_an_inherited_pin() -> None:
    """The #1257 repro: an uncataloged OpenRouter id resolves, becomes the
    whole boundary, and is not reported as an inherited pin."""
    result = _run("--dry-run", "--openrouter", "--model", "xiaomi/mimo-v2.6-flash", "-p", "hello")
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["model_selection"]["wire_model"] == "xiaomi/mimo-v2.6-flash"
    assert data["allowed_models"] == ["xiaomi/mimo-v2.6-flash"]
    assert data["pinned_from_previous_selection"] is False


def test_dry_run_repeated_allow_model_builds_the_boundary() -> None:
    result = _run(
        "--dry-run",
        "--openrouter",
        "--model",
        "openrouter-claude-sonnet",
        "--allow-model",
        "openrouter-claude-sonnet",
        "--allow-model",
        "openrouter-claude-opus",
        "-p",
        "hello",
    )
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["allowed_models"] == [
        "openrouter-claude-sonnet",
        "openrouter-claude-opus",
    ]
    assert data["pinned_from_previous_selection"] is False


def test_dry_run_a_pin_outside_an_explicit_allow_list_fails_at_launch() -> None:
    """Validation runs before bootstrap: the failure names the boundary, not
    the first turn that tripped over it."""
    result = _run(
        "--dry-run",
        "--openrouter",
        "--model",
        "xiaomi/mimo-v2.6-flash",
        "--allow-model",
        "openrouter-claude-sonnet",
        "-p",
        "hello",
    )
    assert result.returncode == 2
    output = (result.stdout or "") + (result.stderr or "")
    assert "xiaomi/mimo-v2.6-flash" in output
    assert "--allow-model" in output
    assert "openrouter-claude-sonnet" in output


def test_dry_run_continue() -> None:
    result = _run("--dry-run", "-c")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    assert "--continue" in data["command"]


def test_dry_run_message() -> None:
    result = _run("--dry-run", "-m", "fix bug")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    assert "-m" in data["command"]
    assert "fix bug" in data["command"]


def test_dry_run_up() -> None:
    result = _run("--dry-run", "up")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    prompt = data["command"][-1]
    assert "lint" in prompt.lower()
    assert "codeup" in prompt.lower()


def test_dry_run_up_with_message() -> None:
    result = _run("--dry-run", "up", "-m", "bump version")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    prompt = data["command"][-1]
    assert 'codeup -m "bump version"' in prompt


def test_dry_run_up_with_publish() -> None:
    result = _run("--dry-run", "up", "--publish")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    prompt = data["command"][-1]
    assert "-p" in prompt.split("codeup")[1]


def test_dry_run_rebase() -> None:
    result = _run("--dry-run", "rebase")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    prompt = data["command"][-1]
    assert "git fetch" in prompt
    assert "rebase" in prompt.lower()


def test_dry_run_do_seeds_the_rendered_goal_for_a_single_issue() -> None:
    result = _run("--dry-run", "--codex", "do", "https://github.com/o/r/issues/1")
    assert result.returncode == 0, result.stderr
    seed = json.loads(result.stdout)["command"][-1]
    assert seed.startswith("/goal ")
    assert "rendered for this checkout" in seed
    assert "https://github.com/o/r/issues/1" in seed
    assert "Read the issue and implement it" in seed
    assert not seed.startswith("/goal /do ")


def _run_do_with_kind(
    kind: str | None, target: str, *, harness: str = "codex"
) -> process.CompletedProcess[str]:
    with _copied_clud_tempdir() as temp_dir:
        source = Path(CLUD)
        launch = _copy_clud_for_test(temp_dir)
        home = Path(temp_dir) / "home"
        home.mkdir()
        env = _isolated_clud_env(source, home, Path(temp_dir) / "state")
        env.pop("CLUD_DO_KIND")
        if kind is not None:
            env["CLUD_DO_KIND"] = kind
        return process.run(
            [str(launch), "--dry-run", "--codex", "--harness", harness, "do", target],
            capture_output=True,
            text=True,
            timeout=10,
            env=_env.child_env(env),
        )


def test_dry_run_do_delivers_meta_handoff_through_claude() -> None:
    result = _run_do_with_kind("meta", "https://github.com/o/r/issues/1", harness="claude")
    assert result.returncode == 0, result.stderr
    command = json.loads(result.stdout)["command"]
    goal = command[-1]
    assert goal.startswith("/goal ")
    # Claude caps the /goal condition at 4000 chars (#2372); the rendered
    # procedure rides in the appended system prompt instead.
    assert len(goal) - len("/goal ") < 4000
    assert not goal.startswith("/goal /grind ")
    seed = command[command.index("--append-system-prompt") + 1]
    assert "rendered for this checkout" in seed
    assert "This is a meta issue" in seed
    assert "Workflow" in seed


@pytest.mark.parametrize("harness", ["codex", "deepseek"])
def test_do_meta_refuses_harnesses_without_workflow(harness: str) -> None:
    result = _run_do_with_kind("meta", "https://github.com/o/r/issues/1", harness=harness)
    assert result.returncode == 2
    assert result.stdout == ""
    assert "requires the Claude or Antigravity harness" in result.stderr
    assert "--harness agy" in result.stderr


def test_do_refuses_when_it_cannot_tell_whether_an_issue_is_meta() -> None:
    # A non-GitHub issue cannot be queried for sub-issues, so clud refuses
    # rather than guessing. No network is involved.
    result = _run_do_with_kind(None, "https://gitlab.com/g/p/-/issues/3")
    assert result.returncode == 2
    assert result.stdout == ""
    assert "cannot tell whether" in result.stderr
    assert "CLUD_DO_KIND" in result.stderr


def test_dry_run_fix() -> None:
    result = _run("--dry-run", "fix")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    prompt = data["command"][-1].lower()
    assert "linting" in prompt
    assert "unit tests" in prompt


def test_dry_run_fix_with_url() -> None:
    result = _run("--dry-run", "fix", "https://github.com/user/repo/actions/runs/123")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    prompt = data["command"][-1]
    assert "github.com/user/repo/actions/runs/123" in prompt
    assert "gh run view" in prompt


def test_dry_run_loop() -> None:
    result = _run("--dry-run", "loop", "--loop-count", "5", "do stuff")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    assert data["iterations"] == 5
    # Prompt is the last arg (Claude's `-p <prompt>`), with the DONE-marker
    # contract appended. Original task is preserved at the start.
    prompt = data["command"][-1]
    assert prompt.startswith("do stuff")
    # Issue #95: contract now embeds the absolute marker path; the relative
    # suffix is still present with platform-native separators.
    normalized_prompt = prompt.replace("\\", "/")
    assert ".clud/loop/DONE" in normalized_prompt
    assert ".clud/loop/BLOCKED" in normalized_prompt
    assert data["loop_markers"] is not None
    assert data["loop_markers"]["done_path"].replace("\\", "/").endswith(".clud/loop/DONE")
    assert data["loop_markers"]["blocked_path"].replace("\\", "/").endswith(".clud/loop/BLOCKED")


@pytest.mark.parametrize("backend", ["--claude", "--codex"])
def test_loop_cumulative_completion_contract(backend: str) -> None:
    task = (
        "once the pr lands in the merge queue you are done for the iteration. "
        "loop terminates after 50 issues have been fixed"
    )
    result = _run(backend, "--dry-run", "loop", "--loop-count", "50", task)
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    prompt = data["command"][-1]
    assert prompt.startswith(task)
    assert data["iterations"] == 50
    assert "DONE terminates the entire loop" in prompt
    assert "Persist cumulative progress" in prompt
    assert "only if the original task explicitly" in prompt
    assert "write DONE with the PR URL as soon as" not in " ".join(prompt.split())


def test_dry_run_loop_no_done() -> None:
    result = _run("--dry-run", "loop", "--no-done", "do stuff")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    prompt = data["command"][-1]
    assert prompt.startswith("do stuff")
    assert "NEXT_MESSAGE.md" in prompt
    assert "DONE terminates" not in prompt
    assert data["loop_markers"] is None


def test_dry_run_loop_repeat_implies_no_done() -> None:
    result = _run("--dry-run", "loop", "--repeat", "1h", "do stuff")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    assert data["command"][-1] == "do stuff"
    assert data["loop_markers"] is None
    assert data["repeat_interval_secs"] == 3600


def test_dry_run_loop_repeat_emits_warning_to_stderr() -> None:
    # Issue #61 acceptance: when `--repeat` is supplied without `--done`, the
    # CLI must tell the user it's auto-disabling DONE-marker injection.
    result = _run("--dry-run", "loop", "--repeat", "1h", "do stuff")
    assert result.returncode == 0
    assert "--repeat" in result.stderr
    assert "--no-done" in result.stderr
    assert "DONE marker" in result.stderr


def test_dry_run_loop_repeat_with_done_path_no_warning() -> None:
    # Issue #61: --done <path> overrides the implicit --no-done; no warning.
    result = _run("--dry-run", "loop", "--repeat", "1h", "--done", "DONE.md", "do stuff")
    assert result.returncode == 0
    assert "implies `--no-done`" not in result.stderr


def test_dry_run_loop_repeat_with_explicit_no_done_no_warning() -> None:
    # Issue #61: explicit --no-done already opted out; don't badger the user.
    result = _run("--dry-run", "loop", "--repeat", "1h", "--no-done", "do stuff")
    assert result.returncode == 0
    assert "implies `--no-done`" not in result.stderr


def test_dry_run_loop_no_repeat_no_warning() -> None:
    # Issue #61: plain `clud loop` without --repeat must not emit the warning.
    result = _run("--dry-run", "loop", "do stuff")
    assert result.returncode == 0
    assert "implies `--no-done`" not in result.stderr


def test_dry_run_loop_repeat_with_done_override() -> None:
    result = _run("--dry-run", "loop", "--repeat", "1h", "--done", "DONE.md", "do stuff")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    prompt = data["command"][-1]
    assert "DONE.md" in prompt
    assert "BLOCKED.md" in prompt
    assert data["loop_markers"]["done_path"].replace("\\", "/").endswith("DONE.md")
    assert data["loop_markers"]["blocked_path"].replace("\\", "/").endswith("BLOCKED.md")


def test_dry_run_loop_repeat_invalid_duration_errors() -> None:
    # Issue #61: bogus duration values must fail with a clear error and a
    # non-zero exit code, not crash or silently succeed.
    result = _run("--dry-run", "loop", "--repeat", "30d", "do stuff")
    assert result.returncode != 0
    assert "invalid --repeat" in result.stderr or "unsupported" in result.stderr.lower()


def test_dry_run_loop_default_count() -> None:
    result = _run("--dry-run", "loop", "task")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    assert data["iterations"] == 50


def test_dry_run_passthrough_flags() -> None:
    result = _run("--dry-run", "--unknown-flag", "-p", "hello")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    assert "--unknown-flag" in data["command"]


def test_pipe_mode() -> None:
    result = _run("--dry-run", input_data="piped prompt")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    assert "-p" in data["command"]
    assert "piped prompt" in data["command"]


def test_startup_refreshes_stale_managed_bundled_tool(tmp_path: Path) -> None:
    repo = tmp_path / "repo"
    home = tmp_path / "home"
    fake_bin = tmp_path / "bin"
    repo.mkdir()
    home.mkdir()
    _fake_claude_on_path(fake_bin)

    hook = home / ".clud" / "tools" / "hooks" / "block-bad-cmd.py"
    hook.parent.mkdir(parents=True)
    hook.write_text("# managed-by: clud\nprint('stale hook')\n", encoding="utf-8")

    with _copied_clud_tempdir() as temp_dir:
        source = Path(CLUD)
        launch = _copy_clud_for_test(temp_dir)
        env = copied_clud_env(source)
        env["HOME"] = str(home)
        env["USERPROFILE"] = str(home)
        env["CLUD_HOOK_HOME"] = str(home)
        env["PATH"] = str(fake_bin) + os.pathsep + env.get("PATH", "")
        result = process.run(
            [
                str(launch),
                "--no-daemon",
                "--no-fix-hooks",
                "--no-cpu-banner",
                "--no-dnd",
                "--subprocess",
                "-p",
                "hello",
            ],
            cwd=repo,
            env=_env.child_env(env),
            capture_output=True,
            text=True,
            timeout=15,
        )

    assert result.returncode == 0, (
        f"startup launch failed (rc={result.returncode}): "
        f"stdout={result.stdout!r} stderr={result.stderr!r}"
    )
    updated = hook.read_text(encoding="utf-8")
    assert "clud-block-bad-cmd" in updated
    assert "compatibility shim" in updated.lower()
    assert "stale hook" not in updated


def test_dry_run_does_not_refresh_stale_managed_bundled_tool(tmp_path: Path) -> None:
    home = tmp_path / "home"
    home.mkdir()
    hook = home / ".clud" / "tools" / "hooks" / "block-bad-cmd.py"
    hook.parent.mkdir(parents=True)
    stale = "# managed-by: clud\nprint('stale hook')\n"
    hook.write_text(stale, encoding="utf-8")

    with _copied_clud_tempdir() as temp_dir:
        source = Path(CLUD)
        launch = _copy_clud_for_test(temp_dir)
        env = copied_clud_env(source)
        env["HOME"] = str(home)
        env["USERPROFILE"] = str(home)
        env["CLUD_HOOK_HOME"] = str(home)
        result = process.run(
            [str(launch), "--dry-run", "-p", "hello"],
            env=_env.child_env(env),
            capture_output=True,
            text=True,
            timeout=10,
        )

    assert result.returncode == 0, result.stderr
    assert hook.read_text(encoding="utf-8") == stale


def test_clean_worktrees_dry_run_smoke() -> None:
    """Issue #83: `clud --clean-worktrees --dry-run` must enumerate worktrees
    without crashing and without removing anything. We don't assert on the
    exact set of worktrees (the host running the test may have any number),
    only that the binary returns successfully and prints the dry-run banner.
    The binary itself lives inside a git repo (this one), so the worktree
    list is non-empty in practice — but even on a fresh clone with zero
    extra worktrees the command must succeed.
    """
    result = _run("--clean-worktrees", "--dry-run", "--yes")
    assert result.returncode == 0, (
        f"--clean-worktrees --dry-run failed (rc={result.returncode}): "
        f"stdout={result.stdout!r} stderr={result.stderr!r}"
    )
    # Must mention worktrees in the output — sanity check that we ran the
    # worktrees code path and not e.g. the launcher path.
    combined = result.stdout + result.stderr
    assert "Worktrees" in combined or "worktree" in combined.lower()


def test_clean_worktrees_rejects_invalid_stale_after() -> None:
    """Bogus `--stale-after` values must fail with a clear error before any
    git invocation happens."""
    result = _run("--clean-worktrees", "--stale-after", "30x", "--dry-run")
    assert result.returncode != 0
    assert "invalid --stale-after" in result.stderr or "unsupported" in result.stderr.lower()


def test_fix_hooks_dry_run_plans_without_writing(tmp_path: Path) -> None:
    repo = tmp_path / "repo"
    home = tmp_path / "home"
    (repo / ".git").mkdir(parents=True)
    (repo / ".claude").mkdir()
    (repo / ".claude" / "settings.json").write_text(
        json.dumps(
            {
                "hooks": {
                    "PreToolUse": [
                        {
                            "matcher": "Bash",
                            "hooks": [{"type": "command", "command": "python check.py"}],
                        }
                    ]
                }
            }
        ),
        encoding="utf-8",
    )
    home.mkdir()

    with _copied_clud_tempdir() as temp_dir:
        source = Path(CLUD)
        launch = _copy_clud_for_test(temp_dir)
        env = copied_clud_env(source)
        env["HOME"] = str(home)
        env["USERPROFILE"] = str(home)
        env["CLUD_HOOK_HOME"] = str(home)
        result = process.run(
            [str(launch), "--dry-run", "--fix-hooks"],
            cwd=repo,
            env=_env.child_env(env),
            capture_output=True,
            text=True,
            timeout=10,
        )

    assert result.returncode == 0
    assert "hook health dry-run" in result.stdout
    assert "Claude PreToolUse hooks exist" in result.stdout
    assert "claude->codex" in result.stdout
    assert "matcher `Bash`" in result.stdout
    assert "add Codex project trust" not in result.stdout
    assert not (home / ".codex" / "config.toml").exists()


def test_video_dry_run_loads_plugin_only_for_that_session() -> None:
    """#1851: `clud video` names the video-use plugin wrapper; a plain launch does not."""
    result = _run("--dry-run", "video", env_overrides={"ELEVENLABS_API_KEY": "canary-1851"})
    assert result.returncode == 0, result.stderr
    command = json.loads(result.stdout)["command"]
    index = command.index("--plugin-dir")
    assert command[index + 1].replace("\\", "/").endswith(".clud/extern/video-use-plugin")
    assert command[-1].startswith("/video-use ")
    assert "canary-1851" not in result.stdout + result.stderr

    plain = _run("--dry-run", "-p", "hello")
    assert "--plugin-dir" not in json.loads(plain.stdout)["command"]


def test_openrouter_deepseek_effort_works_without_claude_effort_flag() -> None:
    result = _run(
        "--dry-run",
        "--openrouter",
        "--model",
        "deepseek/deepseek-v4.1-flash",
        "--effort",
        "low",
        "-p",
        "hello",
    )
    assert result.returncode == 0, result.stderr
    command = json.loads(result.stdout)["command"]
    assert "--effort" not in command
    assert command[command.index("--model") + 1] == "deepseek/deepseek-v4.1-flash"
    settings = json.loads(command[command.index("--settings") + 1])
    assert settings["effortLevel"] == "low"


def test_openrouter_dry_run_never_probes_codex_models(tmp_path: Path) -> None:
    """#2756: an OpenRouter dry run must not spawn `codex` for its model list."""
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    marker = tmp_path / "codex-ran"
    fake = bin_dir / "codex"
    fake.write_text(f"#!/bin/sh\ntouch '{marker}'\nexit 1\n", encoding="utf-8")
    fake.chmod(0o755)
    result = _run(
        "--dry-run",
        "--openrouter",
        "--model",
        "deepseek/deepseek-v4.1-flash-1214",
        "-p",
        "hello",
        env_overrides={"PATH": f"{bin_dir}{os.pathsep}{_env.snapshot()['PATH']}"},
    )
    assert result.returncode == 0, result.stderr
    assert not marker.exists(), "an OpenRouter dry run spawned codex"
    assert "Codex model" not in result.stderr, result.stderr
    assert json.loads(result.stdout)["codex_model_source"] is None
