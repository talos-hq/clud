"""The test-timeout scale knob (CLUD_TEST_TIMEOUT_SCALE)."""

from __future__ import annotations

import ast
import http.client
import urllib.request
from pathlib import Path
from typing import Any, NamedTuple

import pytest

from tests import process
from tests._timeouts import (
    SCALE_ENV,
    poll_until,
    scale,
    scaled,
    scaled_deadline,
    scaled_float,
    scaled_http_conn,
    scaled_urlopen,
)


def test_default_scale_is_one(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv(SCALE_ENV, raising=False)
    assert scale() == 1.0
    assert scaled(15) == 15
    assert scaled(None) is None


def test_scale_multiplies_every_timeout(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv(SCALE_ENV, "6")
    assert scaled(10) == 60
    assert scaled(0.5) == 3


@pytest.mark.parametrize("raw", ["", "abc", "0", "-3", "nan"])
def test_invalid_scale_falls_back_to_one(monkeypatch: pytest.MonkeyPatch, raw: str) -> None:
    monkeypatch.setenv(SCALE_ENV, raw)
    assert scale() == 1.0


def test_scale_timeout_markers_stretches_explicit_markers_under_load(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Explicit @pytest.mark.timeout(N) must scale with CLUD_TEST_TIMEOUT_SCALE instead of
    clamping a scaled CI run downward."""
    from tests.conftest import scale_timeout_markers

    class _FakeItem:
        def __init__(self, marker: pytest.Mark | None) -> None:
            self.own_markers: list[pytest.Mark] = [marker] if marker is not None else []

        def get_closest_marker(self, name: str) -> pytest.Mark | None:
            for marker in self.own_markers:
                if marker.name == name:
                    return marker
            return None

        def add_marker(self, marker: pytest.MarkDecorator, append: bool = True) -> None:
            if append:
                self.own_markers.append(marker.mark)
            else:
                self.own_markers.insert(0, marker.mark)

    monkeypatch.setenv(SCALE_ENV, "6")
    short_item = _FakeItem(pytest.mark.timeout(180).mark)
    long_item = _FakeItem(pytest.mark.timeout(1800).mark)
    unmarked_item = _FakeItem(None)
    scale_timeout_markers([short_item, long_item, unmarked_item])  # type: ignore[arg-type]

    short_mark = short_item.get_closest_marker("timeout")
    assert short_mark is not None
    assert short_mark.args[0] == 900.0

    long_mark = long_item.get_closest_marker("timeout")
    assert long_mark is not None
    assert long_mark.args[0] == 1800.0

    assert unmarked_item.get_closest_marker("timeout") is None


class _StreamTimeout(NamedTuple):
    stream: str
    timeout: float


class _ConnCall(NamedTuple):
    host: str
    port: int | None
    timeout: float


def test_running_child_next_stdout_and_stderr_apply_timeout_scale(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """RunningChild.next_stdout/next_stderr must forward scaled(timeout) under load."""
    seen: list[_StreamTimeout] = []

    class _FakeInner:
        def get_next_stdout_line(self, *, timeout: float) -> str:
            seen.append(_StreamTimeout("stdout", timeout))
            return "ready"

        def get_next_stderr_line(self, *, timeout: float) -> str:
            seen.append(_StreamTimeout("stderr", timeout))
            return "err"

    child = object.__new__(process.RunningChild)
    child._process = _FakeInner()  # type: ignore[assignment]

    monkeypatch.setenv(SCALE_ENV, "4")
    assert child.next_stdout(timeout=15) == "ready"
    assert child.next_stderr(timeout=5) == "err"
    assert seen == [_StreamTimeout("stdout", 60.0), _StreamTimeout("stderr", 20.0)]


def test_scaled_helpers_stretch_deadlines_http_and_polls(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv(SCALE_ENV, "4")
    assert scaled_float(10) == 40.0

    monkeypatch.setattr("tests._timeouts.time.monotonic", lambda: 1000.0)
    assert scaled_deadline(12.5) == 1050.0

    seen_urlopen: list[float] = []

    def _fake_urlopen(
        _url: object, _data: object = None, timeout: float | None = None, **_kw: object
    ) -> None:
        assert timeout is not None
        seen_urlopen.append(timeout)

    monkeypatch.setattr(urllib.request, "urlopen", _fake_urlopen)
    scaled_urlopen("http://127.0.0.1:1/health", timeout=10)
    assert seen_urlopen == [40.0]

    seen_conn: list[_ConnCall] = []

    class _FakeConn:
        def __init__(self, host: str, port: int | None = None, timeout: float = 0, **kw: Any):
            seen_conn.append(_ConnCall(host, port, timeout))

    monkeypatch.setattr(http.client, "HTTPConnection", _FakeConn)
    scaled_http_conn("127.0.0.1", 8080, timeout=15)
    assert seen_conn == [_ConnCall("127.0.0.1", 8080, 60.0)]

    ticks = iter([1000.0, 1000.1, 1000.2, 1000.3, 1000.4])
    monkeypatch.setattr("tests._timeouts.time.monotonic", lambda: next(ticks))
    monkeypatch.setattr("tests._timeouts.time.sleep", lambda _s: None)
    checks = iter([False, True])
    assert poll_until(lambda: next(checks), timeout=2.0) is True


def _is_scaled_call(expr: ast.AST) -> bool:
    return (
        isinstance(expr, ast.Call) and isinstance(expr.func, ast.Name) and "scaled" in expr.func.id
    )


def _unscaled_calls_in_file(path: Path, tree: ast.AST) -> list[str]:
    hits: list[str] = []
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        fname = (
            node.func.attr
            if isinstance(node.func, ast.Attribute)
            else (node.func.id if isinstance(node.func, ast.Name) else "")
        )
        if fname not in ("urlopen", "HTTPConnection", "create_connection", "join"):
            continue
        for kw in node.keywords:
            if kw.arg == "timeout" and not _is_scaled_call(kw.value):
                hits.append(f"{path.name}:{node.lineno} unscaled {fname}")
    return hits


def _unscaled_deadlines_in_file(path: Path, tree: ast.AST, dwell_allow: set[str]) -> list[str]:
    if path.name in dwell_allow:
        return []
    hits: list[str] = []
    for node in ast.walk(tree):
        if not (isinstance(node, ast.Assign) and isinstance(node.value, ast.BinOp)):
            continue
        val = node.value
        if not (
            isinstance(val.op, ast.Add)
            and isinstance(val.left, ast.Call)
            and isinstance(val.left.func, ast.Attribute)
            and val.left.func.attr in ("monotonic", "time")
        ):
            continue
        is_scaled = _is_scaled_call(val.right) or (
            isinstance(val.right, ast.Name) and val.right.id == "budget"
        )
        if not is_scaled:
            names = sorted(t.id for t in node.targets if isinstance(t, ast.Name))
            hits.append(f"{path.name}:{node.lineno} unscaled deadline ({names})")
    return hits


def test_integration_suite_has_no_unscaled_http_thread_or_readiness_waits() -> None:
    """AST guard preventing regression to unscaled urlopen/HTTPConnection/join/deadline waits."""
    root = Path(__file__).resolve().parent / "integration"
    # Intentional wall-clock idle-expiry dwell windows excluded by design (#3551).
    dwell_allow = {"test_daemon_runtime_profile.py", "test_daemon_restart.py"}
    offenders: list[str] = []
    for path in sorted(root.rglob("*.py")):
        tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
        offenders.extend(_unscaled_calls_in_file(path, tree))
        offenders.extend(_unscaled_deadlines_in_file(path, tree, dwell_allow))
    assert not offenders, "Unscaled timeouts remain in tests/integration/:\n" + "\n".join(offenders)
