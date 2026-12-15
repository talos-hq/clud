"""One load scale factor for every wait a Python test makes.

CI runs on shared runners that sit at load 60-90 on 4 cores, where a fixed
10-15 s subprocess/PTY/socket wait that passes in a second on a laptop
expires. Fixed per-test bumps keep losing that race, so the budget scales in
one place: ``CLUD_TEST_TIMEOUT_SCALE`` (default 1) multiplies every timeout
that passes through :func:`scaled`. ``tests/process.py`` applies it to every
child-process wait, so tests that go through it need no edit.
"""

from __future__ import annotations

import os

SCALE_ENV = "CLUD_TEST_TIMEOUT_SCALE"


def scale() -> float:
    """The multiplier from the environment; invalid or non-positive means 1."""
    try:
        value = float(os.environ.get(SCALE_ENV, "1"))
    except ValueError:
        return 1.0
    return value if value > 0 else 1.0


def scaled(seconds: float | None) -> float | None:
    """`seconds` stretched by the load scale; None (no limit) passes through."""
    return None if seconds is None else seconds * scale()
