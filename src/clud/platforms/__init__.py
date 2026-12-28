# pyright: strict
"""Host-platform boundary for the shipped `clud` Python package (LAYOUT-001)."""

from __future__ import annotations

import os


# stringly: edge
def _is_windows() -> bool:
    return os.name == "nt"


IS_WINDOWS: bool = _is_windows()


def exe_name(name: str) -> str:
    """Return `name` with `.exe` appended on Windows hosts."""
    return f"{name}.exe" if IS_WINDOWS else name
