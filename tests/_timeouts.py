"""One load scale factor for every wait a Python test makes.

CI runs on shared runners that sit at load 60-90 on 4 cores, where a fixed
10-15 s subprocess/PTY/socket wait that passes in a second on a laptop
expires. Fixed per-test bumps keep losing that race, so the budget scales in
one place: ``CLUD_TEST_TIMEOUT_SCALE`` (default 1) multiplies every timeout
that passes through :func:`scaled`. ``tests/process.py`` applies it to every
child-process wait, so tests that go through it need no edit.
"""

from __future__ import annotations

import http.client
import math
import os
import time
import urllib.request
from collections.abc import Callable
from typing import Any

SCALE_ENV = "CLUD_TEST_TIMEOUT_SCALE"


def scale() -> float:
    """The multiplier from the environment; invalid or non-positive means 1."""
    try:
        value = float(os.environ.get(SCALE_ENV, "1"))
    except ValueError:
        return 1.0
    return value if math.isfinite(value) and value > 0 else 1.0


def scaled(seconds: float | None) -> float | None:
    """`seconds` stretched by the load scale; None (no limit) passes through."""
    return None if seconds is None else seconds * scale()


def scaled_float(seconds: float) -> float:
    """Non-optional float timeout stretched by `CLUD_TEST_TIMEOUT_SCALE`."""
    return seconds * scale()


def scaled_deadline(seconds: float) -> float:
    """Monotonic deadline `seconds * scale()` from now."""
    return time.monotonic() + scaled_float(seconds)


def scaled_urlopen(
    url: str | urllib.request.Request,
    data: bytes | None = None,
    timeout: float = 10.0,
    **kwargs: Any,
) -> Any:
    """`urllib.request.urlopen` with `timeout` stretched by `CLUD_TEST_TIMEOUT_SCALE`."""
    return urllib.request.urlopen(url, data=data, timeout=scaled_float(timeout), **kwargs)


def scaled_http_conn(
    host: str,
    port: int | None = None,
    timeout: float = 15.0,
    **kwargs: Any,
) -> http.client.HTTPConnection:
    """`http.client.HTTPConnection` with `timeout` stretched by `CLUD_TEST_TIMEOUT_SCALE`."""
    return http.client.HTTPConnection(host, port, timeout=scaled_float(timeout), **kwargs)


def poll_until(
    predicate: Callable[[], bool],
    *,
    timeout: float = 5.0,
    interval: float = 0.05,
) -> bool:
    """Poll `predicate()` until True or `scaled_deadline(timeout)` expires."""
    deadline = scaled_deadline(timeout)
    while time.monotonic() < deadline:
        if predicate():
            return True
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        time.sleep(min(interval, remaining))
    return predicate()
