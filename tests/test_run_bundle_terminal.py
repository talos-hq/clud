"""Unit tests for how `ci/run_bundle.py` runs the PTY harness (#691).

The PTY tests used to skip silently whenever the harness's stdout was a pipe,
which is how CI ran every harness, so Windows had no coverage of clud under a
real console. Each `pty::` test now runs inside a pseudo-terminal with
`CLUD_REQUIRE_PTY=1`, which turns a canary failure into a red test (which
tests: `tests/test_harness_plan.py`).
"""

from __future__ import annotations

import os
import sys
from pathlib import Path

import pytest

from ci import run_bundle
from ci.platforms import IS_WINDOWS
from ci.run_bundle import REQUIRE_PTY_ENV, run_in_terminal


class FakeConPty:
    """A terminal that behaves as ConPTY does: exit is known, EOF never comes.

    Each scripted read is text to return or an exception to raise; a spent script
    times out. `wait()` is only legal when `poll()` has no exit code to give.
    """

    def __init__(self, reads: list[str | type[Exception]], code: int | None) -> None:
        self.reads = reads
        self.code = code
        self.closed = False

    def read_text(self, timeout: float | None = None) -> str:
        item = self.reads.pop(0) if self.reads else TimeoutError
        if isinstance(item, str):
            return item
        raise item

    def poll(self) -> int | None:
        return self.code

    def wait(self, timeout: float | None = None) -> int:
        assert self.code is None, "wait() drains for 2 s when the exit code is already known"
        return 5

    def close(self) -> None:
        self.closed = True


def _run_fake(monkeypatch: pytest.MonkeyPatch, fake: FakeConPty) -> int:
    monkeypatch.setattr(run_bundle, "PseudoTerminalProcess", lambda *_a, **_k: fake)
    return run_in_terminal(["harness"], {})


def test_output_arriving_after_exit_is_echoed_without_waiting_for_eof(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    fake = FakeConPty(["running\n", TimeoutError, "test result: ok\n"], code=7)
    assert _run_fake(monkeypatch, fake) == 7
    assert capsys.readouterr().out == "running\ntest result: ok\n"
    assert fake.closed


def test_eof_before_exit_still_waits_for_the_code(monkeypatch: pytest.MonkeyPatch) -> None:
    assert _run_fake(monkeypatch, FakeConPty([EOFError], code=None)) == 5


def test_an_interrupted_child_still_stops_the_run(monkeypatch: pytest.MonkeyPatch) -> None:
    code = next(iter(run_bundle.KEYBOARD_INTERRUPT_EXIT_CODES))
    fake = FakeConPty([TimeoutError], code=code)
    with pytest.raises(KeyboardInterrupt):
        _run_fake(monkeypatch, fake)
    assert fake.closed


def test_require_pty_env_matches_the_rust_harness() -> None:
    root = Path(__file__).resolve().parents[1]
    common = root / "crates/clud-bin/tests/integration/common/mod.rs"
    assert f'REQUIRE_PTY_ENV: &str = "{REQUIRE_PTY_ENV}"' in common.read_text(encoding="utf-8")


@pytest.mark.skipif(IS_WINDOWS, reason="POSIX tty check")
def test_run_in_terminal_gives_the_child_a_tty_and_the_require_flag(
    capsys: pytest.CaptureFixture[str],
) -> None:
    script = (
        "import os, sys; "
        "print('tty', sys.stdin.isatty() and sys.stdout.isatty()); "
        f"print('flag', os.environ.get('{REQUIRE_PTY_ENV}')); "
        "sys.exit(3)"
    )
    rc = run_in_terminal([sys.executable, "-c", script], dict(os.environ))
    out = capsys.readouterr().out
    assert rc == 3
    assert "tty True" in out
    assert "flag 1" in out


def test_run_in_terminal_scales_default_timeout_with_env_scale(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Default PTY test timeout must stretch when CLUD_TEST_TIMEOUT_SCALE > 1."""
    now = [100.0]

    def fake_monotonic() -> float:
        return now[0]

    class _SlowPty(FakeConPty):
        def read_text(self, timeout: float | None = None) -> str:
            now[0] += 30.0
            if now[0] >= 220.0:
                self.code = 0
            raise TimeoutError

    fake = _SlowPty([], code=None)
    monkeypatch.setattr(run_bundle, "PseudoTerminalProcess", lambda *_a, **_k: fake)
    monkeypatch.setattr(run_bundle.time, "monotonic", fake_monotonic)
    # 120s exceeds the unscaled 60s default, so scale=6 (360s) must let it succeed.
    assert run_in_terminal(["harness"], {"CLUD_TEST_TIMEOUT_SCALE": "6"}) == 0


def test_run_in_terminal_buffers_into_output_sink_without_writing_stdout(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    import io

    fake = FakeConPty(["line 1\n", TimeoutError, "line 2\n"], code=0)
    monkeypatch.setattr(run_bundle, "PseudoTerminalProcess", lambda *_a, **_k: fake)
    sink = io.StringIO()
    assert run_in_terminal(["harness"], {}, output_sink=sink) == 0
    assert sink.getvalue() == "line 1\nline 2\n"
    assert capsys.readouterr().out == ""
    assert fake.closed


def test_run_terminal_test_capture_output_logs_and_dumps_traces_on_failure(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    monkeypatch.setattr(run_bundle, "LOG_DIR", tmp_path / "logs")

    def fake_run_in_terminal(
        argv: list[str],
        env: dict[str, str],
        timeout: float | None = None,
        *,
        output_sink=None,
    ) -> int:
        assert output_sink is not None
        trace_dir = Path(env["MOCK_AGENT_TRACE_DIR"])
        trace_dir.mkdir(parents=True, exist_ok=True)
        (trace_dir / "stage.log").write_text("stage-1-ok\n", encoding="utf-8")
        if "fails" in argv:
            output_sink.write("test pty::fails ... FAILED\nassertion boom\n")
            return 101
        output_sink.write("running 1 test\ntest pty::passes ... ok\n")
        return 0

    monkeypatch.setattr(run_bundle, "run_in_terminal", fake_run_in_terminal)

    assert (
        run_bundle.run_terminal_test(["harness", "passes"], "pty::passes", {}, capture_output=True)
        == 0
    )
    pass_out = capsys.readouterr().out
    assert "test pty::passes ... ok" in pass_out
    assert "running 1 test" not in pass_out
    pass_log = run_bundle.rust_harness_log_path("pty-pty__passes")
    assert pass_log.is_file()
    assert "test pty::passes ... ok" in pass_log.read_text(encoding="utf-8")

    assert (
        run_bundle.run_terminal_test(["harness", "fails"], "pty::fails", {}, capture_output=True)
        == 101
    )
    fail_out = capsys.readouterr().out
    assert "assertion boom" in fail_out
    assert "[pty-trace] pty::fails: stage.log" in fail_out
    assert "stage-1-ok" in fail_out
