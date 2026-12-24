"""Host-platform boundary for the shipped `clud` Python package (LAYOUT-001)."""

from __future__ import annotations

import os

IS_WINDOWS: bool = os.name == "nt"


def exe_name(name: str) -> str:
    """Return `name` with `.exe` appended on Windows hosts."""
    return f"{name}.exe" if IS_WINDOWS else name
