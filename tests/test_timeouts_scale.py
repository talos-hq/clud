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
