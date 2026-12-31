"""Host-platform boundary for `ci/` and `tests/` (LAYOUT-001).

All host-OS queries (`sys.platform`, `platform.system()`, `os.name`) for CI
scripts and test suites live here so every other module stays host-neutral.
"""

from __future__ import annotations

import os
import platform
import sys
from enum import Enum


class OsFamily(Enum):
    """Operating systems CI distinguishes, for hosts and for target triples."""

    WINDOWS = "windows"
    LINUX = "linux"
    MACOS = "macos"
    OTHER = "other"


def parse_sys_platform(raw: str) -> OsFamily:
    """Parse a `sys.platform` value."""
    if raw.startswith("linux"):
        return OsFamily.LINUX
    return {"win32": OsFamily.WINDOWS, "darwin": OsFamily.MACOS}.get(raw, OsFamily.OTHER)


def parse_os_name(raw: str) -> OsFamily:
    """Parse an `os.name` value, which only tells Windows apart."""
    return OsFamily.WINDOWS if raw == "nt" else OsFamily.OTHER


def parse_system_name(raw: str) -> OsFamily:
    """Parse a `platform.system()` value."""
    return {
        "Windows": OsFamily.WINDOWS,
        "Linux": OsFamily.LINUX,
        "Darwin": OsFamily.MACOS,
    }.get(raw, OsFamily.OTHER)


def parse_target_os(triple: str) -> OsFamily:
    """Parse the operating system out of a Rust target triple."""
    if "windows" in triple:
        return OsFamily.WINDOWS
    if "apple-darwin" in triple:
        return OsFamily.MACOS
    return OsFamily.LINUX if "linux" in triple else OsFamily.OTHER


def is_windows_target(triple: str) -> bool:
    return parse_target_os(triple) is OsFamily.WINDOWS


IS_WINDOWS: bool = parse_sys_platform(sys.platform) is OsFamily.WINDOWS
IS_LINUX: bool = parse_sys_platform(sys.platform) is OsFamily.LINUX
IS_MACOS: bool = parse_sys_platform(sys.platform) is OsFamily.MACOS
IS_POSIX: bool = parse_os_name(os.name) is not OsFamily.WINDOWS

HOST_SYSTEM: str = platform.system()
HOST_PLATFORM: str = sys.platform
HOST_OS_NAME: str = os.name
EXE_SUFFIX: str = ".exe" if IS_WINDOWS else ""


def host_system() -> str:
    """Return the current host OS name (`Linux`, `Darwin`, `Windows`, ...)."""
    return platform.system()


def host_os() -> OsFamily:
    """Return the current host operating system."""
    return parse_system_name(host_system())


def host_machine() -> str:
    """Return the current host machine architecture string."""
    return platform.machine()


def is_windows() -> bool:
    """True when running on a Windows host."""
    return OsFamily.WINDOWS in (parse_sys_platform(sys.platform), parse_os_name(os.name))


def is_linux() -> bool:
    """True when running on a Linux host."""
    return parse_sys_platform(sys.platform) is OsFamily.LINUX


def is_macos() -> bool:
    """True when running on a macOS host."""
    return parse_sys_platform(sys.platform) is OsFamily.MACOS


def is_posix() -> bool:
    """True when running on a POSIX (non-Windows) host."""
    return parse_os_name(os.name) is not OsFamily.WINDOWS


def exe_name(name: str) -> str:
    """Return `name` with `.exe` appended on Windows hosts."""
    return f"{name}.exe" if is_windows() else name


def venv_scripts_dirname() -> str:
    """Return the virtualenv scripts directory name for this host."""
    return "Scripts" if is_windows() else "bin"


def venv_python_name() -> str:
    """Return the Python interpreter filename inside a virtualenv."""
    return "python.exe" if is_windows() else "python"


class MachineArch(Enum):
    X64 = "x86_64"
    OTHER = "other"


def parse_machine_arch(raw: str) -> MachineArch:
    """Parse a `platform.machine()` value; Windows spells x86_64 `AMD64`."""
    return MachineArch.X64 if raw.lower() in ("amd64", "x86_64") else MachineArch.OTHER


def is_windows_x64() -> bool:
    """True when running on a Windows x86_64/AMD64 host."""
    return host_os() is OsFamily.WINDOWS and parse_machine_arch(host_machine()) is MachineArch.X64
