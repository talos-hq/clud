"""Host-platform boundary for `ci/` and `tests/` (LAYOUT-001).

All host-OS queries (`sys.platform`, `platform.system()`, `os.name`) for CI
scripts and test suites live here so every other module stays host-neutral.
"""

from __future__ import annotations

import os
import platform
import sys

IS_WINDOWS: bool = sys.platform == "win32"
IS_LINUX: bool = sys.platform.startswith("linux")
IS_MACOS: bool = sys.platform == "darwin"
IS_POSIX: bool = os.name != "nt"

HOST_SYSTEM: str = platform.system()
HOST_PLATFORM: str = sys.platform
HOST_OS_NAME: str = os.name
EXE_SUFFIX: str = ".exe" if IS_WINDOWS else ""


def host_system() -> str:
    """Return the current host OS name (`Linux`, `Darwin`, `Windows`, ...)."""
    return platform.system()


def host_machine() -> str:
    """Return the current host machine architecture string."""
    return platform.machine()


def is_windows() -> bool:
    """True when running on a Windows host."""
    return sys.platform == "win32" or os.name == "nt"


def is_linux() -> bool:
    """True when running on a Linux host."""
    return sys.platform.startswith("linux")


def is_macos() -> bool:
    """True when running on a macOS host."""
    return sys.platform == "darwin"


def is_posix() -> bool:
    """True when running on a POSIX (non-Windows) host."""
    return os.name != "nt"


def exe_name(name: str) -> str:
    """Return `name` with `.exe` appended on Windows hosts."""
    return f"{name}.exe" if is_windows() else name


def venv_scripts_dirname() -> str:
    """Return the virtualenv scripts directory name for this host."""
    return "Scripts" if is_windows() else "bin"


def venv_python_name() -> str:
    """Return the Python interpreter filename inside a virtualenv."""
    return "python.exe" if is_windows() else "python"


def is_windows_x64() -> bool:
    """True when running on a Windows x86_64/AMD64 host."""
    return host_system() == "Windows" and host_machine().lower() in {"amd64", "x86_64"}
