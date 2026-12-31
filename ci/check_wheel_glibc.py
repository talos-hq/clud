"""Verify Linux release wheels satisfy the glibc symbol floor (PKG-007).

Inspects every ELF binary inside a `*-linux*.whl` by parsing `SHT_GNU_VERNEED`
(`.gnu.version_r`) directly in pure Python — no host `readelf` needed, so both
`x86_64` and `aarch64` ELF64/ELF32 wheels validate identically on any OS. Also
checks that the wheel's filename platform tag matches the declared glibc floor.
"""

from __future__ import annotations

import argparse
import re
import struct
import sys
import zipfile
from dataclasses import dataclass
from pathlib import Path


@dataclass(frozen=True, order=True)
class GlibcVersion:
    major: int
    minor: int
    patch: int = 0


@dataclass(frozen=True)
class ElfSectionHeader:
    sh_type: int
    sh_offset: int
    sh_size: int
    sh_link: int


@dataclass(frozen=True)
class ElfSections:
    endian: str
    sections: list[ElfSectionHeader]


_ELF_MAGIC = b"\x7fELF"
_SHT_GNU_VERNEED = 0x6FFFFFFE
_GLIBC_RE = re.compile(r"^GLIBC_(\d+)\.(\d+)(?:\.(\d+))?$")
_MANYLINUX_RE = re.compile(r"^manylinux_(\d+)_(\d+)_")
_LEGACY_MANYLINUX: dict[str, GlibcVersion] = {
    "manylinux1": GlibcVersion(2, 5, 0),
    "manylinux2010": GlibcVersion(2, 12, 0),
    "manylinux2014": GlibcVersion(2, 17, 0),
}


def parse_glibc_version(raw: str) -> GlibcVersion:
    """Parse `'2.17'` or `'2.2.5'` into a comparable `GlibcVersion`."""
    parts = raw.strip().split(".")
    if len(parts) not in (2, 3) or not all(part.isdigit() for part in parts):
        raise ValueError(f"invalid glibc version: {raw!r}")
    major, minor = int(parts[0]), int(parts[1])
    patch = int(parts[2]) if len(parts) == 3 else 0
    return GlibcVersion(major, minor, patch)


def format_glibc_version(version: GlibcVersion) -> str:
    if version.patch:
        return f"{version.major}.{version.minor}.{version.patch}"
    return f"{version.major}.{version.minor}"


def _cstr(blob: bytes, offset: int) -> str:
    if offset < 0 or offset >= len(blob):
        return ""
    end = blob.find(b"\x00", offset)
    raw = blob[offset:] if end == -1 else blob[offset:end]
    return raw.decode("ascii", errors="replace")


def _elf_sections(data: bytes) -> ElfSections:
    """Return parsed ELF endianness and section headers."""
    if len(data) < 64 or data[:4] != _ELF_MAGIC:
        raise ValueError("not an ELF binary")
    ei_class, ei_data = data[4], data[5]
    if ei_data not in (1, 2):
        raise ValueError(f"unsupported ELF endianness: {ei_data}")
    endian = "<" if ei_data == 1 else ">"
    if ei_class == 2:
        (shoff,) = struct.unpack_from(f"{endian}Q", data, 40)
        shentsize, shnum = struct.unpack_from(f"{endian}HH", data, 58)
    elif ei_class == 1:
        (shoff,) = struct.unpack_from(f"{endian}I", data, 32)
        shentsize, shnum = struct.unpack_from(f"{endian}HH", data, 46)
    else:
        raise ValueError(f"unsupported ELF class: {ei_class}")
    if shoff == 0 or shnum == 0 or shentsize == 0:
        return ElfSections(endian, [])
    rows: list[ElfSectionHeader] = []
    for index in range(shnum):
        hdr = shoff + index * shentsize
        (sh_type,) = struct.unpack_from(f"{endian}I", data, hdr + 4)
        if ei_class == 2:
            sh_off, sh_size, sh_link = struct.unpack_from(f"{endian}QQI", data, hdr + 24)
        else:
            sh_off, sh_size, sh_link = struct.unpack_from(f"{endian}III", data, hdr + 16)
        rows.append(ElfSectionHeader(sh_type, sh_off, sh_size, sh_link))
    return ElfSections(endian, rows)


def _verneed_glibc_versions(
    data: bytes, endian: str, off: int, size: int, strtab: bytes
) -> set[GlibcVersion]:
    versions: set[GlibcVersion] = set()
    end = off + size
    pos = off
    while pos + 16 <= end:
        _ver, vn_cnt, _vn_file, vn_aux, vn_next = struct.unpack_from(f"{endian}HHIII", data, pos)
        aux = pos + vn_aux
        for _ in range(vn_cnt):
            if aux + 16 > end:
                break
            _hash, _flags, _other, vna_name, vna_next = struct.unpack_from(
                f"{endian}IHHII", data, aux
            )
            match = _GLIBC_RE.match(_cstr(strtab, vna_name))
            if match:
                versions.add(
                    GlibcVersion(int(match.group(1)), int(match.group(2)), int(match.group(3) or 0))
                )
            if vna_next == 0:
                break
            aux += vna_next
        if vn_next == 0:
            break
        pos += vn_next
    return versions


def elf_glibc_versions(data: bytes) -> list[GlibcVersion]:
    """Return sorted unique `GLIBC_*` symbol versions required by an ELF binary."""
    parsed = _elf_sections(data)
    versions: set[GlibcVersion] = set()
    for sec in parsed.sections:
        if sec.sh_type != _SHT_GNU_VERNEED or sec.sh_size == 0:
            continue
        if sec.sh_link >= len(parsed.sections):
            raise ValueError(f"SHT_GNU_VERNEED sh_link out of range: {sec.sh_link}")
        linked = parsed.sections[sec.sh_link]
        if linked.sh_offset + linked.sh_size > len(data) or sec.sh_offset + sec.sh_size > len(data):
            raise ValueError("SHT_GNU_VERNEED or linked .dynstr out of bounds")
        strtab = data[linked.sh_offset : linked.sh_offset + linked.sh_size]
        versions.update(
            _verneed_glibc_versions(data, parsed.endian, sec.sh_offset, sec.sh_size, strtab)
        )
    return sorted(versions)


def wheel_tag_glibc_versions(wheel: Path) -> list[GlibcVersion]:
    """Return glibc versions implied by a wheel filename's manylinux platform tags."""
    platform_tag = wheel.stem.rsplit("-", 1)[-1]
    found: list[GlibcVersion] = []
    for tag in platform_tag.split("."):
        match = _MANYLINUX_RE.match(tag)
        if match:
            found.append(GlibcVersion(int(match.group(1)), int(match.group(2)), 0))
            continue
        prefix = tag.split("_", 1)[0]
        if prefix in _LEGACY_MANYLINUX:
            found.append(_LEGACY_MANYLINUX[prefix])
    return found


def check_wheel(wheel: Path, max_glibc: GlibcVersion) -> list[str]:
    """Return PKG-007 error messages for `wheel`; empty means compliant."""
    errors: list[str] = []
    limit_str = format_glibc_version(max_glibc)
    tag_versions = wheel_tag_glibc_versions(wheel)
    if not tag_versions:
        errors.append(
            f"{wheel.name}: platform tag lacks a manylinux glibc tag (expected <= {limit_str})"
        )
    elif max(tag_versions) > max_glibc:
        bad_tags = ", ".join(format_glibc_version(v) for v in sorted(set(tag_versions)))
        errors.append(f"{wheel.name}: wheel platform tag claims glibc {bad_tags} > max {limit_str}")

    elf_count = 0
    with zipfile.ZipFile(wheel) as archive:
        for info in archive.infolist():
            if info.is_dir():
                continue
            data = archive.read(info)
            if data[:4] != _ELF_MAGIC:
                continue
            elf_count += 1
            try:
                required = elf_glibc_versions(data)
            except (ValueError, struct.error) as exc:
                errors.append(f"{wheel.name}::{info.filename}: failed to parse ELF: {exc}")
                continue
            exceeded = [v for v in required if v > max_glibc]
            if exceeded:
                listed = ", ".join(f"GLIBC_{format_glibc_version(v)}" for v in exceeded)
                errors.append(
                    f"{wheel.name}::{info.filename}: requires {listed}, exceeding "
                    f"GLIBC_{limit_str} (PKG-007)"
                )
    if elf_count == 0:
        errors.append(f"{wheel.name}: no ELF binaries found to verify glibc floor")
    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("wheels", nargs="*", type=Path, help="Linux wheel path(s) to check")
    parser.add_argument("--dist-dir", type=Path, default=None, help="check *.whl in directory")
    parser.add_argument(
        "--max-glibc",
        default="2.17",
        help="maximum permitted GLIBC symbol version (default: 2.17)",
    )
    args = parser.parse_args(argv)
    max_glibc = parse_glibc_version(args.max_glibc)
    wheels = list(args.wheels)
    if args.dist_dir is not None:
        wheels.extend(sorted(args.dist_dir.glob("*.whl")))
    if not wheels:
        print("FAIL: no wheels found to check for glibc floor", file=sys.stderr)
        return 1

    errors: list[str] = []
    for wheel in wheels:
        wheel_errors = check_wheel(wheel, max_glibc)
        if not wheel_errors:
            print(f"OK: {wheel.name} satisfies GLIBC <= {args.max_glibc}", flush=True)
        errors.extend(wheel_errors)

    if errors:
        print("FAIL: Linux wheel glibc floor verification failed (PKG-007):", file=sys.stderr)
        for error in errors:
            print(f"  {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
