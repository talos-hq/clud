# pyright: strict
"""Host-platform boundary for the shipped `clud` Python package (LAYOUT-001)."""

from __future__ import annotations

import os
from enum import Enum


class HostOs(Enum):
    """Host families the package distinguishes, as ``os.name`` reports them."""

    WINDOWS = "nt"
    OTHER = "other"


def parse_host_os(os_name: str) -> HostOs:
    return HostOs.WINDOWS if os_name == "nt" else HostOs.OTHER


IS_WINDOWS: bool = parse_host_os(os.name) is HostOs.WINDOWS


def exe_name(name: str) -> str:
    """Return `name` with `.exe` appended on Windows hosts."""
    return f"{name}.exe" if IS_WINDOWS else name
