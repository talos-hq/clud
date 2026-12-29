"""Extended mock-agent integration tests split from test_mock_agents.py."""

from __future__ import annotations

import json
import os
import re
import signal
import time
from pathlib import Path

import pytest

from ci.platforms import IS_WINDOWS
from clud import _env
from tests import process
from tests._subprocess_helpers import is_ctrl_c_exit
from tests._timeouts import scaled

from ._daemon_helpers import (
    describe_process_tree,
    kill_process,
    tail_file,
    tail_text,
    wait_for_file,
    wait_for_pids_to_exit,
    wait_for_tree_pids,
)
from .test_mock_agents import (
    _BigFileRepo,
    _parse_agent_report,
    _run,
    _strip_ansi,
    _tiny_git_repo,
    _wait_for_pid_log,
)

pytestmark = pytest.mark.integration


class TestYoloMode:
    """Verify YOLO mode (--dangerously-skip-permissions) injection."""

    def test_yolo_injected_by_default(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(clud_binary, "-p", "hello", env=_env.child_env(mock_env))
        assert result.returncode == 0
        report = _parse_agent_report(result)
        assert "--dangerously-skip-permissions" in report["args"]

    def test_safe_mode_no_yolo(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(clud_binary, "--safe", "-p", "hello", env=_env.child_env(mock_env))
        assert result.returncode == 0
        report = _parse_agent_report(result)
        assert "--dangerously-skip-permissions" not in report["args"]


class TestPromptDelivery:
    """Verify prompts are correctly delivered to the backend."""

    def test_prompt_flag(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(clud_binary, "-p", "hello world", env=_env.child_env(mock_env))
        assert result.returncode == 0
        report = _parse_agent_report(result)
        assert "-p" in report["args"]
        assert "hello world" in report["args"]

    def test_message_flag(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(clud_binary, "-m", "fix the bug", env=_env.child_env(mock_env))
        assert result.returncode == 0
        report = _parse_agent_report(result)
        assert "-m" in report["args"]
        assert "fix the bug" in report["args"]


class TestSessionManagement:
    """Verify continue/resume flags are forwarded."""

    def test_continue_flag(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(clud_binary, "-c", env=_env.child_env(mock_env))
        assert result.returncode == 0
        report = _parse_agent_report(result)
        assert "--continue" in report["args"]


class TestModelSelection:
    """Verify model preference is forwarded."""

    def test_model_flag(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(clud_binary, "--model", "opus", "-p", "hello", env=_env.child_env(mock_env))
        assert result.returncode == 0
        report = _parse_agent_report(result)
        assert "--model" in report["args"]
        assert "opus" in report["args"]


class TestLaunchMode:
    """Verify launch-mode selection and overrides."""

    def test_dry_run_defaults_to_subprocess(
        self, clud_binary: Path, mock_env: dict[str, str]
    ) -> None:
        result = _run(clud_binary, "--dry-run", "-p", "hello", env=_env.child_env(mock_env))
        assert result.returncode == 0
        report = json.loads(result.stdout)
        assert report["launch_mode"] == "subprocess"

    def test_dry_run_pty_override(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(
            clud_binary, "--dry-run", "--pty", "-p", "hello", env=_env.child_env(mock_env)
        )
        assert result.returncode == 0
        report = json.loads(result.stdout)
        assert report["launch_mode"] == "pty"


class TestExitCodePropagation:
    """Verify clud propagates the backend's exit code."""

    def test_exit_code_zero(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(clud_binary, "-p", "hello", env=_env.child_env(mock_env))
        assert result.returncode == 0

    def test_exit_code_nonzero(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(
            clud_binary, "-p", "hello", "--", "--mock-exit-code", "42", env=_env.child_env(mock_env)
        )
        assert result.returncode == 42


class TestCommandPrompts:
    """Verify special commands inject the expected prompt text."""

    def test_up_command(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(clud_binary, "up", env=_env.child_env(mock_env))
        assert result.returncode == 0
        report = _parse_agent_report(result)
        idx = report["args"].index("-p")
        prompt = report["args"][idx + 1]
        assert "lint" in prompt.lower()
        assert "codeup" in prompt.lower()
        assert "<your one-line summary>" in prompt

    def test_up_with_message(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(clud_binary, "up", "-m", "bump version", env=_env.child_env(mock_env))
        assert result.returncode == 0
        report = _parse_agent_report(result)
        idx = report["args"].index("-p")
        prompt = report["args"][idx + 1]
        assert 'codeup -m "bump version"' in prompt
        assert "<your one-line summary>" not in prompt

    def test_up_with_publish(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(clud_binary, "up", "--publish", env=_env.child_env(mock_env))
        assert result.returncode == 0
        report = _parse_agent_report(result)
        idx = report["args"].index("-p")
        prompt = report["args"][idx + 1]
        assert "codeup" in prompt
        assert "-p" in prompt.split("codeup")[1]

    def test_up_with_message_and_publish(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(
            clud_binary, "up", "-m", "release v2", "--publish", env=_env.child_env(mock_env)
        )
        assert result.returncode == 0
        report = _parse_agent_report(result)
        idx = report["args"].index("-p")
        prompt = report["args"][idx + 1]
        assert 'codeup -m "release v2" -p' in prompt

    def test_rebase_command(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(clud_binary, "rebase", env=_env.child_env(mock_env))
        assert result.returncode == 0
        report = _parse_agent_report(result)
        idx = report["args"].index("-p")
        prompt = report["args"][idx + 1]
        assert "git fetch" in prompt
        assert "rebase" in prompt.lower()

    def test_fix_command(self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path) -> None:
        result = _run(
            clud_binary, "fix", env=_env.child_env(mock_env), cwd=_tiny_git_repo(tmp_path)
        )
        assert result.returncode == 0
        report = _parse_agent_report(result)
        idx = report["args"].index("-p")
        prompt = report["args"][idx + 1]
        assert "linting" in prompt.lower()
        assert "unit tests" in prompt.lower()

    def test_fix_with_github_url(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        url = "https://github.com/user/repo/actions/runs/123"
        result = _run(
            clud_binary, "fix", url, env=_env.child_env(mock_env), cwd=_tiny_git_repo(tmp_path)
        )
        assert result.returncode == 0
        report = _parse_agent_report(result)
        idx = report["args"].index("-p")
        prompt = report["args"][idx + 1]
        assert url in prompt
        assert "gh run view" in prompt
        assert "lint-test" in prompt


class TestEnvTracking:
    """Verify clud injects tracking env vars into the child process."""

    def test_session_child_does_not_inherit_clud_uv_cache(
        self, clud_binary: Path, mock_env: dict[str, str]
    ) -> None:
        # #1964: only bundled tools get ~/.clud/cache/uv; user commands in a
        # session keep uv's own default cache.
        env = {k: v for k, v in mock_env.items() if k != "UV_CACHE_DIR"}
        result = _run(clud_binary, "-p", "hello", env=_env.child_env(env))
        assert result.returncode == 0
        report = _parse_agent_report(result)
        assert report["env"]["UV_CACHE_DIR"] is None

    def test_user_uv_cache_dir_passes_through(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        mine = str(tmp_path / "my-uv-cache")
        result = _run(
            clud_binary, "-p", "hello", env=_env.child_env({**mock_env, "UV_CACHE_DIR": mine})
        )
        assert result.returncode == 0
        report = _parse_agent_report(result)
        assert report["env"]["UV_CACHE_DIR"] == mine

    def test_in_clud_set(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(clud_binary, "-p", "hello", env=_env.child_env(mock_env))
        assert result.returncode == 0
        report = _parse_agent_report(result)
        assert report["env"]["IN_CLUD"] == "1"

    def test_originator_set(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(clud_binary, "-p", "hello", env=_env.child_env(mock_env))
        assert result.returncode == 0
        report = _parse_agent_report(result)
        originator = report["env"]["RUNNING_PROCESS_ORIGINATOR"]
        assert originator is not None
        assert originator.startswith("CLUD:")
        pid_str = originator.split(":")[1]
        assert pid_str.isdigit()


class TestFlagForwarding:
    """Verify unknown flags are forwarded to the backend."""

    def test_unknown_flag(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(
            clud_binary, "--some-unknown-flag", "-p", "hello", env=_env.child_env(mock_env)
        )
        assert result.returncode == 0
        report = _parse_agent_report(result)
        assert "--some-unknown-flag" in report["args"]

    def test_passthrough_after_separator(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(
            clud_binary, "-p", "hello", "--", "--verbose", "--debug", env=_env.child_env(mock_env)
        )
        assert result.returncode == 0
        report = _parse_agent_report(result)
        assert "--verbose" in report["args"]
        assert "--debug" in report["args"]


class TestPipeMode:
    """Verify piped stdin is delivered to the backend."""

    def test_pipe_input(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(clud_binary, env=_env.child_env(mock_env), input_data="piped prompt\n")
        assert result.returncode == 0
        report = _parse_agent_report(result)
        assert "-p" in report["args"]
        assert "piped prompt" in report["args"]


class TestLoopMode:
    """Verify loop mode runs multiple iterations."""

    def test_loop_iterations(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        # --no-done: this test only verifies the loop runs N times;
        # without it, the DONE-marker contract would make exit code 2 (not
        # converged) the expected outcome when no marker is written.
        result = _run(
            clud_binary,
            "loop",
            "--loop-count",
            "3",
            "--no-done",
            "do stuff",
            env=_env.child_env(mock_env),
        )
        assert result.returncode == 0
        # `clud loop` against the claude backend now injects
        # `--output-format stream-json --verbose` in subprocess mode and
        # routes the child's stdout through the renderer, so the
        # mock-agent's own JSON report no longer arrives on the parent's
        # stdout verbatim. Count iterations via the `[clud] iteration N/3`
        # banner clud itself prints on stderr, which the renderer doesn't
        # touch.
        cleaned_stderr = _strip_ansi(result.stderr)
        iter_lines = [
            line
            for line in cleaned_stderr.splitlines()
            # Match the start-of-iteration banner specifically (it has the
            # form `[clud] iteration N/M`), not the per-iteration failure
            # diagnostic (`[clud] iteration N failed with exit code X`).
            if re.match(r"\[clud\] iteration \d+/\d+", line.strip())
        ]
        assert len(iter_lines) == 3, (
            f"expected 3 iteration banners, got {len(iter_lines)}: {iter_lines!r}"
        )
        assert "[clud] iteration 1/3" in cleaned_stderr
        assert "[clud] iteration 2/3" in cleaned_stderr
        assert "[clud] iteration 3/3" in cleaned_stderr

    def test_loop_stops_on_failure(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        result = _run(
            clud_binary,
            "loop",
            "--loop-count",
            "5",
            "task",
            "--",
            "--mock-exit-code",
            "1",
            env=_env.child_env(mock_env),
        )
        assert result.returncode == 1
        # Same rationale as `test_loop_iterations`: iteration banners on
        # stderr are the post-renderer way to count iterations. We expect
        # exactly one because the failure aborts the loop.
        cleaned_stderr = _strip_ansi(result.stderr)
        iter_lines = [
            line
            for line in cleaned_stderr.splitlines()
            # Match the start-of-iteration banner specifically (it has the
            # form `[clud] iteration N/M`), not the per-iteration failure
            # diagnostic (`[clud] iteration N failed with exit code X`).
            if re.match(r"\[clud\] iteration \d+/\d+", line.strip())
        ]
        assert len(iter_lines) == 1, (
            f"expected loop to stop after iteration 1, got banners: {iter_lines!r}"
        )
        assert "[clud] iteration 1/5" in cleaned_stderr

    # ---- Issue #48: `clud --codex loop "..."` must work against codex ----

    def test_codex_loop_iterations(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        """`clud --codex loop ...` drives the codex backend for N iterations."""
        result = _run(
            clud_binary,
            "--no-daemon",
            "--codex",
            "loop",
            "--loop-count",
            "3",
            "--no-done",
            "do stuff",
            env=_env.child_env(mock_env),
        )
        assert result.returncode == 0, f"stderr: {result.stderr}"
        cleaned = _strip_ansi(result.stdout)
        json_lines = [line.strip() for line in cleaned.splitlines() if line.strip().startswith("{")]
        assert len(json_lines) == 3
        for line in json_lines:
            report = json.loads(line)
            # Each iteration invoked the codex mock agent.
            assert "codex" in report["program"].lower()
            # Codex uses `exec` subcommand + positional prompt (no `-p` flag).
            assert "exec" in report["args"]
            assert "-p" not in report["args"]
            assert "--dangerously-bypass-approvals-and-sandbox" in report["args"]
            # The prompt appears as a positional arg somewhere in the args.
            assert any("do stuff" in a for a in report["args"])

    def test_codex_loop_dry_run(self, clud_binary: Path, mock_env: dict[str, str]) -> None:
        """`clud --codex --dry-run loop ...` emits the codex command."""
        result = _run(
            clud_binary,
            "--codex",
            "--dry-run",
            "loop",
            "task",
            env=_env.child_env(mock_env),
        )
        assert result.returncode == 0, f"stderr: {result.stderr}"
        report = json.loads(result.stdout)
        assert report["backend"] == "codex"
        assert report["launch_mode"] == "subprocess"
        assert report["loop_markers"] is not None
        assert report["loop_markers"]["done_path"].replace("\\", "/").endswith(".clud/loop/DONE")
        assert report["iterations"] == 50
        cmd = report["command"]
        assert Path(cmd[0]).stem == "codex"
        assert "-c" in cmd
        assert 'plugins."github@openai-curated".enabled=false' in cmd
        assert cmd.index("exec") > 0
        assert "--dangerously-bypass-approvals-and-sandbox" in cmd
        assert "-p" not in cmd

    @pytest.mark.skipif(not IS_WINDOWS, reason="Windows-only codex.cmd repro")
    def test_codex_loop_with_cmd_wrapper(
        self, clud_binary: Path, mock_env_codex_cmd: dict[str, str]
    ) -> None:
        result = _run(
            clud_binary,
            "--codex",
            "loop",
            "--loop-count",
            "2",
            "--no-done",
            "batch wrapper loop",
            env=_env.child_env(mock_env_codex_cmd),
        )
        assert result.returncode == 0, f"stderr: {result.stderr}"
        cleaned = _strip_ansi(result.stdout)
        json_lines = [line.strip() for line in cleaned.splitlines() if line.strip().startswith("{")]
        assert len(json_lines) == 2
        for line in json_lines:
            report = json.loads(line)
            assert "exec" in report["args"]
            assert "--dangerously-bypass-approvals-and-sandbox" in report["args"]
            assert any("batch wrapper loop" in arg for arg in report["args"])


class TestInterruptReporting:
    """Verify Ctrl+C reports how clud was launched."""

    def test_timeout_diagnostics_describe_tree_and_tails(self, tmp_path: Path) -> None:
        log = tmp_path / "log.txt"
        log.write_text("x" * 5000 + "end", encoding="utf-8")
        report = describe_process_tree(os.getpid(), [os.getpid(), 2**22 + 1])
        assert f"client pid {os.getpid()}" in report
        assert "watched pids still alive" in report
        assert tail_file(log).endswith("end")
        assert len(tail_file(log)) == 2000
        assert tail_text(b"abc") == "abc"
        assert tail_file(tmp_path / "missing").startswith("<unreadable")

    @pytest.mark.skipif(not IS_WINDOWS, reason="Windows-only cmd.exe prompt repro")
    @pytest.mark.parametrize(
        ("backend_args", "backend_name"),
        [
            ([], "claude"),
            (["--codex"], "codex"),
        ],
    )
    def test_cmd_wrapper_ctrl_break_exit_does_not_prompt_or_orphan_children(
        self,
        clud_binary: Path,
        mock_env_cmd_wrappers: dict[str, str],
        tmp_path: Path,
        backend_args: list[str],
        backend_name: str,
    ) -> None:
        pid_log = Path(mock_env_cmd_wrappers["RUNNING_PROCESS_CHILD_PID_LOG_PATH"])
        tree_log = tmp_path / f"{backend_name}-tree.jsonl"
        proc = process.Popen(
            [
                str(clud_binary),
                "--no-daemon",
                *backend_args,
                "-p",
                f"{backend_name} clean interrupt",
                "--",
                "--mock-sleep-ms",
                "15000",
                "--mock-spawn-tree-log",
                str(tree_log),
            ],
            stdin=process.PIPE,
            stdout=process.PIPE,
            stderr=process.PIPE,
            text=True,
            env=_env.child_env(mock_env_cmd_wrappers),
            creationflags=process.CREATE_NEW_PROCESS_GROUP,
        )

        child_pids: list[int] = []
        tree_pids: list[int] = []
        try:
            child_pids = _wait_for_pid_log(pid_log, minimum=1)
            tree_pids = wait_for_tree_pids(tree_log, minimum=3)

            proc.send_signal(signal.CTRL_BREAK_EVENT)
            time.sleep(0.1)
            if proc.poll() is None:
                proc.send_signal(signal.CTRL_BREAK_EVENT)
            # 30s, not 10. This budget bounds *teardown* -- clud receiving the
            # break, reaping a three-process tree, and closing its pipes. The
            # Windows integration lane timed out here at 10s on a run that
            # changed only an unrelated unit-test file, and `main` fails this
            # lane in two of its last three runs, so 10 was measuring the
            # runner rather than the code (#994).
            #
            # Raising it past the mock's own 15s sleep is safe *because of the
            # `returncode == 130` assertion below*, not by accident: if the
            # break were dropped, the mock would run to completion and clud
            # would exit with its code, not 128+SIGINT, and the test would
            # still fail. Do not delete that assertion and leave this budget
            # alone -- together they are what makes a dropped break loud.
            #
            # 30 also has to fit. The waits here are sequential, and
            # pytest-timeout caps each test at 90s (pyproject.toml); exceeding
            # that trades a diagnosable TimeoutExpired for the timeout killer.
            try:
                stdout, stderr = proc.communicate(timeout=30)
            except process.TimeoutExpired as exc:
                # Snapshot before the finally block kills the tree (#2272).
                raise AssertionError(
                    f"{backend_name} client {proc.pid} did not exit 30s after Ctrl-Break\n"
                    f"{describe_process_tree(proc.pid or 0, child_pids + tree_pids)}\n"
                    f"--- client stdout tail ---\n{tail_text(exc.output)}\n"
                    f"--- client stderr tail ---\n{tail_text(exc.stderr)}\n"
                    f"--- mock child pid log ---\n{tail_file(pid_log)}\n"
                    f"--- mock tree log ---\n{tail_file(tree_log)}"
                ) from exc
        finally:
            if proc.poll() is None:
                if proc.pid is not None:
                    kill_process(proc.pid)
                proc.wait(timeout=5)

        combined = f"{stdout}\n{stderr}"
        # 15, not the 30 above: by the time communicate() has returned, clud
        # has already exited and these children have already been signalled, so
        # this waits for handles to close rather than for reaping to run.
        # It also has to fit -- 10 + 10 + 30 + 30 = 80 against a 90s ceiling is
        # not margin. This way the worst case is 65s.
        wait_for_pids_to_exit(child_pids + tree_pids, timeout=15)
        assert proc.returncode == 130, combined
        assert "Terminate batch job" not in combined

    def test_ctrl_c_reports_pty_mode_when_forced(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        started = tmp_path / "pty-ctrl-c-started.json"
        kwargs: dict[str, int] = {}
        if IS_WINDOWS:
            kwargs["creationflags"] = process.CREATE_NEW_PROCESS_GROUP

        # PR #145 gated the "[clud] interrupted via Ctrl+C (pty)" diagnostic
        # behind `--verbose`; pass that flag here so the assertion below has
        # the message to check against. Without `--verbose` the diagnostic is
        # silenced by design and the test had been failing on every platform's
        # integration run since #145 landed.
        # PR #251 added a second variant on the daemon-handoff path
        # ("(pty, handed to daemon)"). The assertion below matches the common
        # prefix "(pty" so it accepts both forms.
        proc = process.Popen(
            [
                str(clud_binary),
                "--verbose",
                "--pty",
                "-p",
                "hello",
                "--",
                "--mock-started-file",
                str(started),
                "--mock-sleep-ms",
                "30000",
            ],
            cwd=str(tmp_path),
            stdout=process.PIPE,
            stderr=process.PIPE,
            text=True,
            env=_env.child_env(mock_env),
            **kwargs,
        )

        try:
            wait_timeout = scaled(30)
            assert wait_timeout is not None
            wait_for_file(started, timeout=wait_timeout)
            if IS_WINDOWS:
                proc.send_signal(signal.CTRL_BREAK_EVENT)
            else:
                proc.send_signal(signal.SIGINT)
            _stdout, stderr = proc.communicate(timeout=scaled(15))
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)

        if IS_WINDOWS:
            assert is_ctrl_c_exit(proc.returncode), proc.returncode
        else:
            assert proc.returncode == 130

        if proc.returncode == 130:
            stderr_text = stderr if isinstance(stderr, str) else stderr.decode("utf-8", "replace")
            assert "[clud] interrupted via Ctrl+C (pty" in stderr_text


class TestStdinForwarding:
    """Verify stdin data reaches the backend in subprocess mode.

    When clud is launched with an explicit prompt (-p), the pipe-mode stdin
    detection is skipped.  Any data written to clud's stdin should be
    inherited by the child process (subprocess mode uses StdinMode::Inherit).

    The mock agent's --mock-read-stdin-ms flag makes it read from stdin for
    a specified duration and report what it received.
    """

    def _parse_report(
        self,
        report_file: Path,
        stdout: str,
        stderr: str,
    ) -> dict:
        """Parse the mock agent report from file or stdout."""
        if report_file.exists():
            return json.loads(report_file.read_text())
        return _parse_agent_report(
            process.CompletedProcess(args=[], returncode=0, stdout=stdout, stderr=stderr)
        )

    def test_subprocess_stdin_forwarding(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        """Data written to clud's stdin reaches the child in subprocess mode."""
        report_file = tmp_path / "report.json"
        result = _run(
            clud_binary,
            "-p",
            "hello",
            "--",
            "--mock-read-stdin-ms",
            "3000",
            "--mock-report-file",
            str(report_file),
            env=_env.child_env(mock_env),
            input_data="dropped-file.txt\n",
        )
        assert result.returncode == 0, f"stderr: {result.stderr}"

        report = self._parse_report(report_file, result.stdout, result.stderr)
        assert report["stdin"] is not None, "mock agent received no stdin data"
        assert "dropped-file.txt" in report["stdin"]

    def test_subprocess_stdin_is_not_terminal_when_piped(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        """When test pipes stdin, the child sees a pipe (not a terminal)."""
        report_file = tmp_path / "report.json"
        result = _run(
            clud_binary,
            "-p",
            "hello",
            "--",
            "--mock-read-stdin-ms",
            "1000",
            "--mock-report-file",
            str(report_file),
            env=_env.child_env(mock_env),
            input_data="",
        )
        assert result.returncode == 0, f"stderr: {result.stderr}"

        report = self._parse_report(report_file, result.stdout, result.stderr)
        # With piped stdin, the child should NOT see a terminal
        assert report["stdin_is_terminal"] is False

    def test_subprocess_multiline_stdin(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        """Multi-line paste (simulated drag-and-drop of multiple files) works."""
        report_file = tmp_path / "report.json"
        payload = "file1.txt\nfile2.txt\npath/to/file3.txt\n"

        result = _run(
            clud_binary,
            "-p",
            "hello",
            "--",
            "--mock-read-stdin-ms",
            "3000",
            "--mock-report-file",
            str(report_file),
            env=_env.child_env(mock_env),
            input_data=payload,
        )
        assert result.returncode == 0, f"stderr: {result.stderr}"

        report = self._parse_report(report_file, result.stdout, result.stderr)
        assert report["stdin"] is not None
        assert "file1.txt" in report["stdin"]
        assert "file2.txt" in report["stdin"]
        assert "path/to/file3.txt" in report["stdin"]

    def test_subprocess_bracketed_paste_forwarding(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        """Bracketed paste sequences are forwarded to the child."""
        report_file = tmp_path / "report.json"
        # Simulate bracketed paste: ESC[200~ ... ESC[201~
        pasted = "\x1b[200~/path/to/dropped.txt\x1b[201~"

        result = _run(
            clud_binary,
            "-p",
            "hello",
            "--",
            "--mock-read-stdin-ms",
            "3000",
            "--mock-report-file",
            str(report_file),
            env=_env.child_env(mock_env),
            input_data=pasted,
        )
        assert result.returncode == 0, f"stderr: {result.stderr}"

        report = self._parse_report(report_file, result.stdout, result.stderr)
        assert report["stdin"] is not None
        assert "/path/to/dropped.txt" in report["stdin"]


class TestLargeFileWarningStartup:
    """Regression for zackees/clud#515: the large-source-file warning must
    list every offending file (path + size) on a verbose backend launch,
    not just the header. The bug wiped the detail lines during Codex PTY
    startup while `--dry-run` (which never starts a backend) showed them.
    """

    def _repo_with_big_file(self, tmp_path: Path) -> _BigFileRepo:
        repo = tmp_path / "repo"
        repo.mkdir()
        (repo / ".git").mkdir()
        name = "huge.rs"
        # Comfortably over the 40 kB / ~1000 LOC guard threshold.
        (repo / name).write_text("x" * (60 * 1024))
        return _BigFileRepo(repo=repo, name=name)

    def test_entries_present_on_normal_codex_startup(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        fixture = self._repo_with_big_file(tmp_path)
        repo, name = fixture.repo, fixture.name
        result = _run(
            clud_binary,
            "--codex",
            "--verbose",
            "-p",
            "hello",
            env=_env.child_env(mock_env),
            cwd=repo,
        )
        assert result.returncode == 0, f"stderr: {result.stderr}"
        assert "large source files" in result.stderr, (
            f"warning header missing on normal startup:\n{result.stderr}"
        )
        # The regression: the file entry (not only the header) must be present.
        assert name in result.stderr, (
            f"file entry '{name}' missing from normal-startup warning:\n{result.stderr}"
        )

    def test_normal_startup_matches_dry_run_entries(
        self, clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
    ) -> None:
        fixture = self._repo_with_big_file(tmp_path)
        repo, name = fixture.repo, fixture.name
        normal = _run(
            clud_binary,
            "--codex",
            "--verbose",
            "-p",
            "hello",
            env=_env.child_env(mock_env),
            cwd=repo,
        )
        dry = _run(
            clud_binary,
            "--codex",
            "--verbose",
            "--dry-run",
            "-p",
            "hello",
            env=_env.child_env(mock_env),
            cwd=repo,
        )
        # Both paths surface the same file entry — parity is the acceptance
        # criterion: normal startup must not silently drop what dry-run shows.
        assert name in dry.stderr, f"dry-run missing entry:\n{dry.stderr}"
        assert name in normal.stderr, f"normal startup missing entry:\n{normal.stderr}"


@pytest.mark.parametrize("backend", ["claude", "codex"])
@pytest.mark.parametrize("bias", ["merge", "pr", "off"])
def test_land_bias_reaches_mock_agent(
    clud_binary: Path, mock_env: dict[str, str], backend: str, bias: str
) -> None:
    mock_env["CLUD_LAND_BIAS"] = bias
    result = _run(
        clud_binary, f"--{backend}", "--safe", "-p", "hello", env=_env.child_env(mock_env)
    )
    assert result.returncode == 0, result.stderr
    report = _parse_agent_report(result)
    argv = " ".join(report["args"])
    assert ("Land the work" in argv) == (bias != "off")
    if bias == "pr":
        assert "Do not merge unless" in argv
    if bias == "merge":
        assert "merged PR" in argv
    assert "--dangerously-skip-permissions" not in report["args"]
    assert "--dangerously-bypass-approvals-and-sandbox" not in report["args"]
