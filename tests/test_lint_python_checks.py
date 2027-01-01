"""`ci/lint.py` runs the type check beside the repo guards."""

from __future__ import annotations

import threading

import pytest

from ci import lint


@pytest.mark.parametrize(
    ("types_rc", "guards_rc", "expected"),
    [(0, 0, True), (1, 0, False), (0, 1, False)],
)
def test_type_check_overlaps_the_guards_and_either_failure_fails(
    monkeypatch: pytest.MonkeyPatch, types_rc: int, guards_rc: int, expected: bool
) -> None:
    # Each side waits for the other, so a serial implementation times out.
    meet = threading.Barrier(2, timeout=30)

    def fake_run(cmd: list[str]) -> int:
        if "pyrighter" in cmd:
            meet.wait()
            return types_rc
        return 0

    def fake_guards() -> int:
        meet.wait()
        return guards_rc

    monkeypatch.setattr(lint, "run", fake_run)
    monkeypatch.setattr(lint, "run_py_lint", lambda: 0)
    monkeypatch.setattr(lint, "_run_repo_guards", fake_guards)

    assert lint._run_python_checks() is expected
