"""Check the direct release downloads before hashing and publication.

macOS ships one universal binary and the stapled installer disk image
(#2863) instead of two thin binaries; the Pages catalog keeps resolving macOS
to the per-architecture wheels, which every installed clud already accepts.
"""

from __future__ import annotations

import hashlib
import struct
import sys
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

from installer.catalog import verify_native_executable
from installer.wire import DownloadFlavor, ReleaseOs


@dataclass(frozen=True)
class VerifiedAsset:
    size_bytes: int
    sha256: str


class NativeFormat(Enum):
    PE = "pe"
    ELF = "elf"
    MACHO = "macho"
    MACHO_UNIVERSAL = "macho-universal"
    UDIF = "udif"

    def to_wire(self) -> str:
        return self.value


def parse_native_format(text: str) -> NativeFormat:
    try:
        return NativeFormat(text)
    except ValueError:
        raise ValueError(f"unknown native format: {text}") from None


@dataclass(frozen=True)
class NativeTarget:
    format: NativeFormat
    arch: str


TARGETS = {
    "x86_64-pc-windows-msvc.exe": NativeTarget(NativeFormat.PE, "x86_64"),
    "aarch64-pc-windows-msvc.exe": NativeTarget(NativeFormat.PE, "aarch64"),
    "universal-apple-darwin": NativeTarget(NativeFormat.MACHO_UNIVERSAL, "universal"),
    "macos.dmg": NativeTarget(NativeFormat.UDIF, "universal"),
    "x86_64-unknown-linux-musl": NativeTarget(NativeFormat.ELF, "x86_64"),
    "aarch64-unknown-linux-musl": NativeTarget(NativeFormat.ELF, "aarch64"),
}
FAT_MAGIC = b"\xca\xfe\xba\xbe"
MACHO_CPUS = {0x01000007: "x86_64", 0x0100000C: "aarch64"}
UDIF_TRAILER = 512


def verify_universal_macho(data: bytes) -> None:
    """A fat Mach-O with exactly one x86_64 and one arm64 slice, in bounds."""
    if len(data) < 8 or data[:4] != FAT_MAGIC:
        raise ValueError("universal asset is not a fat Mach-O")
    count = struct.unpack_from(">I", data, 4)[0]
    if count != 2 or len(data) < 8 + 20 * count:
        raise ValueError("universal Mach-O must hold exactly two slices")
    archs = []
    for index in range(count):
        cpu, _sub, offset, size, _align = struct.unpack_from(">iiIII", data, 8 + 20 * index)
        if offset + size > len(data) or data[offset : offset + 4] != b"\xcf\xfa\xed\xfe":
            raise ValueError("universal Mach-O slice is out of bounds or not Mach-O 64")
        archs.append(MACHO_CPUS.get(cpu & 0xFFFFFFFF, hex(cpu)))
    if sorted(archs) != ["aarch64", "x86_64"]:
        raise ValueError(f"universal Mach-O architecture mismatch: {archs}")


def verify_udif(data: bytes) -> None:
    """An Apple disk image ends in a 512-byte ``koly`` trailer."""
    if len(data) < UDIF_TRAILER or data[-UDIF_TRAILER:][:4] != b"koly":
        raise ValueError("macOS disk image lacks the UDIF koly trailer")


def verify_target(data: bytes, target: NativeTarget) -> None:
    match target.format:
        case NativeFormat.MACHO_UNIVERSAL:
            verify_universal_macho(data)
        case NativeFormat.UDIF:
            verify_udif(data)
        case NativeFormat.ELF:
            verify_native_executable(
                data, ReleaseOs.LINUX, target.arch, DownloadFlavor.STATIC_MUSL
            )
        case NativeFormat.PE:
            verify_native_executable(data, ReleaseOs.WINDOWS, target.arch, None)
        case NativeFormat.MACHO:
            verify_native_executable(data, ReleaseOs.DARWIN, target.arch, None)


def verify_format(data: bytes, format_name: str, arch: str) -> None:
    """:func:`verify_target` for callers that hold the format's wire name."""
    verify_target(data, NativeTarget(parse_native_format(format_name), arch))


def verify(directory: Path, version: str) -> dict[str, VerifiedAsset]:
    expected = {f"clud-{version}-{suffix}": target for suffix, target in TARGETS.items()}
    actual = {path.name for path in directory.iterdir()}
    if actual != set(expected):
        missing = set(expected) - actual
        extra = actual - set(expected)
        raise ValueError(f"native asset set mismatch: missing={missing}, extra={extra}")
    results: dict[str, VerifiedAsset] = {}
    for name, target in expected.items():
        path = directory / name
        if not path.is_file() or path.is_symlink():
            raise ValueError(f"native asset is not a regular file: {name}")
        data = path.read_bytes()
        verify_target(data, target)
        verified = VerifiedAsset(len(data), hashlib.sha256(data).hexdigest())
        results[name] = verified
        print(f"{name}: {verified.size_bytes} bytes sha256={verified.sha256} arch={target.arch}")
    return results


def verify_one(directory: Path, version: str, target: str) -> VerifiedAsset:
    """Verify the exact uploaded musl artifact before native ARM execution."""
    spec = TARGETS.get(target)
    if spec is None or spec.format is not NativeFormat.ELF:
        raise ValueError(f"unsupported standalone target: {target}")
    path = directory / f"clud-{version}-{target}"
    if not path.is_file() or path.is_symlink():
        raise ValueError(f"missing standalone asset: {path.name}")
    data = path.read_bytes()
    verify_target(data, spec)
    digest = hashlib.sha256(data).hexdigest()
    print(f"{path.name}: {len(data)} bytes sha256={digest}")
    return VerifiedAsset(len(data), digest)


if __name__ == "__main__":
    if len(sys.argv) == 4:
        verify_one(Path(sys.argv[2]), sys.argv[1], sys.argv[3])
    else:
        verify(Path(sys.argv[2]), sys.argv[1])
