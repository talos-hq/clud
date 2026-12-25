"""The test-timeout scale knob (CLUD_TEST_TIMEOUT_SCALE)."""

from __future__ import annotations

import pytest

from tests._timeouts import SCALE_ENV, scale, scaled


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
