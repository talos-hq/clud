# pyright: strict
"""Bundle and content-hash cache the separately-built web terminal companion."""

from __future__ import annotations

import hashlib
import os
import shutil
import zipfile
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from uuid import uuid4

from ci.platforms import OsFamily, is_windows_target, parse_target_os
from ci.wheel_rewrite import new_entry, rewrite_wheel, wheel_dist_info_dir


class BinaryKind(Enum):
    PE = "pe"
    MACHO = "macho"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value


@dataclass(frozen=True)
class BinaryFormat:
    kind: BinaryKind
    arch: str


#: Expected native binary format per desktop target triple for fail-closed cache validation.
WEBTERM_TARGET_FORMATS: dict[str, BinaryFormat] = {
    "x86_64-pc-windows-msvc": BinaryFormat(BinaryKind.PE, "x86_64"),
    "aarch64-pc-windows-msvc": BinaryFormat(BinaryKind.PE, "aarch64"),
    "x86_64-apple-darwin": BinaryFormat(BinaryKind.MACHO, "x86_64"),
    "aarch64-apple-darwin": BinaryFormat(BinaryKind.MACHO, "aarch64"),
}

# stringly-ok: directory names on disk, an open vocabulary
_IGNORED_DIRS = frozenset({"target", ".git", "__pycache__"})


def desktop_target(target: str) -> bool:
    return parse_target_os(target) in (OsFamily.WINDOWS, OsFamily.MACOS)


def companion_name(target: str) -> str:
    return "clud-webterm.exe" if is_windows_target(target) else "clud-webterm"


def webterm_input_digest(
    source_dir: Path,
    target: str,
    profile: str,
    rustc_version: str,
) -> str:
    """Compute a deterministic content digest over all clud-webterm inputs (#3179)."""
    hasher = hashlib.sha256()
    for part in ("clud-webterm-v1", target, profile, rustc_version.strip()):
        hasher.update(part.encode("utf-8") + b"\0")
    files: list[Path] = []
    for root, dirs, names in os.walk(source_dir):
        dirs[:] = sorted(d for d in dirs if d not in _IGNORED_DIRS)
        root_path = Path(root)
        for name in sorted(names):
            candidate = root_path / name
            if candidate.is_file() and not candidate.is_symlink():
                files.append(candidate)
    for path in sorted(files, key=lambda p: p.relative_to(source_dir).as_posix()):
        rel = path.relative_to(source_dir).as_posix().encode("utf-8")
        data = path.read_bytes()
        hasher.update(rel + b"\0" + str(len(data)).encode("ascii") + b"\0")
        hasher.update(data)
    return hasher.hexdigest()[:24]


def cached_companion_path(cache_dir: Path, target: str, profile: str, digest: str) -> Path:
    return cache_dir / f"{target}-{profile}-{digest}-{companion_name(target)}"


def _verify_companion_bytes(data: bytes, target: str) -> bool:
    fmt = WEBTERM_TARGET_FORMATS.get(target)
    if fmt is None:
        return bool(data)
    from installer.verify_native_assets import verify_format

    try:
        verify_format(data, fmt.kind.to_wire(), fmt.arch)
    except ValueError:
        return False
    return True


def restore_cached_companion(
    cache_dir: Path,
    destination: Path,
    *,
    target: str,
    profile: str,
    digest: str,
) -> bool:
    """Copy a verified cached clud-webterm binary to ``destination``. Returns True on hit."""
    cached = cached_companion_path(cache_dir, target, profile, digest)
    if not cached.is_file() or cached.is_symlink():
        return False
    try:
        data = cached.read_bytes()
    except OSError:
        return False
    if not _verify_companion_bytes(data, target):
        print(f"webterm-cache: ignoring invalid cached binary {cached.name}", flush=True)
        return False
    destination.parent.mkdir(parents=True, exist_ok=True)
    tmp = destination.with_name(f".{destination.name}.{uuid4().hex}.tmp")
    try:
        tmp.write_bytes(data)
        if not is_windows_target(target):
            tmp.chmod(0o755)
        tmp.replace(destination)
    finally:
        tmp.unlink(missing_ok=True)
    return True


def store_cached_companion(
    cache_dir: Path,
    source: Path,
    *,
    target: str,
    profile: str,
    digest: str,
) -> Path | None:
    """Atomically store a verified built clud-webterm binary in ``cache_dir``."""
    if not source.is_file() or source.is_symlink():
        return None
    try:
        data = source.read_bytes()
    except OSError:
        return None
    if not _verify_companion_bytes(data, target):
        return None
    cache_dir.mkdir(parents=True, exist_ok=True)
    dest = cached_companion_path(cache_dir, target, profile, digest)
    tmp = dest.with_name(f".{dest.name}.{uuid4().hex}.tmp")
    try:
        shutil.copyfile(source, tmp)
        if not is_windows_target(target):
            tmp.chmod(0o755)
        tmp.replace(dest)
    except OSError:
        tmp.unlink(missing_ok=True)
        return None
    return dest


def add_companion(
    wheel: Path,
    companion: Path,
    target: str,
    *,
    compresslevel: int | None = None,
) -> None:
    """Atomically add a companion script and regenerate the wheel RECORD."""
    if not companion.is_file():
        raise RuntimeError(f"web terminal binary is missing: {companion}")
    dist_info = wheel_dist_info_dir(wheel)
    script = f"{dist_info.removesuffix('.dist-info')}.data/scripts/{companion_name(target)}"
    # A same-named old companion is replaced by the added entry.
    rewrite_wheel(
        wheel,
        add=[new_entry(script, companion.read_bytes())],
        compresslevel=compresslevel,
    )


def wheel_has_companion(wheel: Path, target: str) -> bool:
    needle = f".data/scripts/{companion_name(target)}"
    with zipfile.ZipFile(wheel) as archive:
        return any(name.endswith(needle) for name in archive.namelist())
