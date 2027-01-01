"""`ci/lint.py` runs the type check beside the repo guards."""

from __future__ import annotations

import sys
import threading

import pytest

from ci import lint

_ARGS = ["--static-only", "--within-soldr-lint"]


@pytest.mark.parametrize(
    ("types_rc", "guards_rc", "expected"),
    [(0, 0, 0), (1, 0, 1), (0, 1, 1), (1, 1, 1)],
    ids=["both-pass", "type-check-fails", "guard-fails", "both-fail"],
)
def test_either_failure_fails_the_lint_command_and_output_stays_whole(
    monkeypatch: pytest.MonkeyPatch,
    capfd: pytest.CaptureFixture[str],
    types_rc: int,
    guards_rc: int,
    expected: int,
) -> None:
    # A real child stands in for the type checker, so its exit status and both
    # of its streams go through the code under test.
    child = (
        "import sys; print('types out', flush=True); "
        f"print('types err', file=sys.stderr); sys.exit({types_rc})"
    )
    types_done = threading.Event()
    real_run_captured = lint.run_captured

    def run_type_check(cmd: list[str]) -> lint.Captured:
        try:
            return real_run_captured(cmd)
        finally:
            types_done.set()

    def guards() -> int:
        print("guard first", flush=True)
        # The type check finishes while the guards are mid-output. A serial
        # implementation, or a streamed one, fails here or below.
        assert types_done.wait(timeout=60)
        print("guard last", flush=True)
        return guards_rc

    monkeypatch.setattr("ci.env.activate", lambda: None)
    monkeypatch.setattr("ci.env.soldr_path", lambda: None)
    monkeypatch.setattr(lint, "type_check_argv", lambda: [sys.executable, "-c", child])
    monkeypatch.setattr(lint, "run_captured", run_type_check)
    monkeypatch.setattr(lint, "run", lambda _cmd: 0)
    monkeypatch.setattr(lint, "run_py_lint", lambda: 0)
    monkeypatch.setattr(lint, "_run_repo_guards", guards)

    assert lint.main(_ARGS) == expected
    lines = capfd.readouterr().out.splitlines()
    assert lines == ["guard first", "guard last", "types out", "types err"]
