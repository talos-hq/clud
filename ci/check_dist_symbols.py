"""Universal wheel and sdist debug-symbol exclusion gate (REL-009, ci.yml#574).

Rejects debug-symbol sidecars (`.dSYM`, `.debug`, `.pdb`, `.dwp`,
`-symbols.tar.*`, `-symbols.zip`, `.build-id`) and embedded debug sections or static symbols
(ELF `.debug*`/`.zdebug*`, PE `.debug*`/`.zdebug*`, Mach-O `__DWARF` /
`__debug_*`) across all wheels (Linux, macOS, Windows), sdists, and loose files
in a PyPI upload directory.

Pure Python stdlib (plus `ci.check_windows_wheel.pe_debug_sections`, also
stdlib-only) so it runs in `publish-pypi` without extra packages or binutils.
"""

from __future__ import annotations

import argparse
import struct
import sys
import tarfile
import zipfile
from dataclasses import dataclass
from pathlib import Path

from ci.check_windows_wheel import pe_debug_sections

FORBIDDEN_SUFFIXES: tuple[str, ...] = (
    ".dsym",
    ".debug",
    ".pdb",
    ".dwp",
    ".build-id",
    "-symbols.tar.zst",
    "-symbols.tar.gz",
    "-symbols.tar.xz",
    "-symbols.tgz",
    "-symbols.zip",
)

_ELF_MAGIC = b"\x7fELF"
# Magic values as read in big-endian (`>I`) byte order from the file header:
# big-endian Mach-O starts with FE ED FA CF; little-endian Mach-O starts with CF FA ED FE.
_MACHO_64_BE = 0xFEEDFACF
_MACHO_64_LE = 0xCFFAEDFE
_MACHO_32_BE = 0xFEEDFACE
_MACHO_32_LE = 0xCEFAEDFE
_FAT_BE = 0xCAFEBABE
_FAT_LE = 0xBEBAFECA
_LC_DYSYMTAB = 0x0B
_LC_SEGMENT = 0x01
_LC_SEGMENT_64 = 0x19
_DWARF_SEGMENT = "__DWARF"


def is_forbidden_symbol_member(member: str) -> bool:
    """Return True if an archive member or filename is a debug-symbol artifact."""
    normalized = member.replace("\\", "/").strip("/")
    if not normalized:
        return False
    parts = [part.lower() for part in normalized.split("/") if part]
    if any(part.endswith(".dsym") for part in parts):
        return True
    leaf = parts[-1]
    return any(leaf.endswith(suffix) for suffix in FORBIDDEN_SUFFIXES)


def _cstr(blob: bytes, offset: int) -> str:
    if offset < 0 or offset >= len(blob):
        return ""
    end = blob.find(b"\x00", offset)
    raw = blob[offset:] if end == -1 else blob[offset:end]
    return raw.decode("ascii", errors="replace")


@dataclass(frozen=True)
class ElfSectionTable:
    endian: str
    shoff: int
    shentsize: int
    shnum: int
    shstrndx: int
    bits: int


def _elf_section_table(data: bytes) -> ElfSectionTable:
    """Return parsed ELF section header table metadata."""
    if len(data) < 64 or data[:4] != _ELF_MAGIC:
        raise ValueError("not an ELF binary")
    ei_class = data[4]
    ei_data = data[5]
    if ei_data not in (1, 2):
        raise ValueError(f"unsupported ELF endianness: {ei_data}")
    endian = "<" if ei_data == 1 else ">"
    if ei_class == 2:
        (shoff,) = struct.unpack_from(f"{endian}Q", data, 40)
        shentsize, shnum, shstrndx = struct.unpack_from(f"{endian}HHH", data, 58)
        return ElfSectionTable(endian, shoff, shentsize, shnum, shstrndx, 64)
    if ei_class == 1:
        (shoff,) = struct.unpack_from(f"{endian}I", data, 32)
        shentsize, shnum, shstrndx = struct.unpack_from(f"{endian}HHH", data, 46)
        return ElfSectionTable(endian, shoff, shentsize, shnum, shstrndx, 32)
    raise ValueError(f"unsupported ELF class: {ei_class}")


def elf_debug_sections(data: bytes) -> list[str]:
    """Report embedded ELF debug sections and the static symbol table."""
    table = _elf_section_table(data)
    endian = table.endian
    shoff = table.shoff
    shentsize = table.shentsize
    shnum = table.shnum
    shstrndx = table.shstrndx
    bits = table.bits
    if shoff == 0 or shnum == 0 or shentsize == 0 or shstrndx >= shnum:
        return []
    str_hdr = shoff + shstrndx * shentsize
    if bits == 64:
        str_off, str_size = struct.unpack_from(f"{endian}QQ", data, str_hdr + 24)
    else:
        str_off, str_size = struct.unpack_from(f"{endian}II", data, str_hdr + 16)
    if str_off + str_size > len(data):
        raise ValueError("ELF section string table out of bounds")
    shstrtab = data[str_off : str_off + str_size]
    found: list[str] = []
    for index in range(shnum):
        hdr = shoff + index * shentsize
        if hdr + 4 > len(data):
            raise ValueError("ELF section header table out of bounds")
        (name_off,) = struct.unpack_from(f"{endian}I", data, hdr)
        name = _cstr(shstrtab, name_off)
        if name == ".symtab" or name.startswith((".debug", ".zdebug")):
            found.append(name)
    return found


def _macho_segment_debug(data: bytes, offset: int, endian: str, is_64: bool) -> list[str]:
    segname = data[offset + 8 : offset + 24].split(b"\x00", 1)[0].decode("ascii", errors="replace")
    found: list[str] = []
    if segname == _DWARF_SEGMENT:
        found.append(_DWARF_SEGMENT)
    nsects_off = offset + (64 if is_64 else 48)
    sect_start = offset + (72 if is_64 else 56)
    sect_size = 80 if is_64 else 68
    (nsects,) = struct.unpack_from(f"{endian}I", data, nsects_off)
    for index in range(nsects):
        sect_off = sect_start + index * sect_size
        sectname = (
            data[sect_off : sect_off + 16].split(b"\x00", 1)[0].decode("ascii", errors="replace")
        )
        if sectname.startswith("__debug_"):
            found.append(f"{segname},{sectname}")
    return found


def _single_macho_debug_sections(data: bytes) -> list[str]:
    if len(data) < 28:
        return []
    (magic,) = struct.unpack_from(">I", data, 0)
    if magic in (_MACHO_64_BE, _MACHO_64_LE):
        endian = ">" if magic == _MACHO_64_BE else "<"
        is_64 = True
        hdr_size = 32
    elif magic in (_MACHO_32_BE, _MACHO_32_LE):
        endian = ">" if magic == _MACHO_32_BE else "<"
        is_64 = False
        hdr_size = 28
    else:
        return []
    (ncmds,) = struct.unpack_from(f"{endian}I", data, 16)
    cursor = hdr_size
    found: list[str] = []
    for _ in range(ncmds):
        if cursor + 8 > len(data):
            break
        cmd, cmdsize = struct.unpack_from(f"{endian}II", data, cursor)
        if cmdsize < 8 or cursor + cmdsize > len(data):
            break
        if (is_64 and cmd == _LC_SEGMENT_64) or (not is_64 and cmd == _LC_SEGMENT):
            found.extend(_macho_segment_debug(data, cursor, endian, is_64))
        if cmd == _LC_DYSYMTAB and cmdsize >= 16:
            (local_count,) = struct.unpack_from(f"{endian}I", data, cursor + 12)
            if local_count:
                found.append(f"{local_count} local Mach-O symbols")
        cursor += cmdsize
    return found


def macho_debug_sections(data: bytes) -> list[str]:
    """Report local symbols and debug sections in a Mach-O or fat binary."""
    if len(data) < 8:
        return []
    (magic,) = struct.unpack_from(">I", data, 0)
    if magic in (_FAT_BE, _FAT_LE):
        endian = ">" if magic == _FAT_BE else "<"
        (nfat,) = struct.unpack_from(f"{endian}I", data, 4)
        found: list[str] = []
        for index in range(nfat):
            arch_off = 8 + index * 20
            if arch_off + 20 > len(data):
                break
            _, _, offset, size, _ = struct.unpack_from(f"{endian}IIIII", data, arch_off)
            if offset + size <= len(data):
                found.extend(_single_macho_debug_sections(data[offset : offset + size]))
        return found
    return _single_macho_debug_sections(data)


def _binary_debug_sections(data: bytes) -> list[str]:
    if len(data) < 4:
        return []
    if data[:4] == _ELF_MAGIC:
        return elf_debug_sections(data)
    if data[:2] == b"MZ" and len(data) >= 0x40:
        pe_off = struct.unpack_from("<I", data, 0x3C)[0]
        if data[pe_off : pe_off + 4] == b"PE\x00\x00":
            return pe_debug_sections(data)
    (magic,) = struct.unpack_from(">I", data, 0)
    if magic in (_MACHO_64_BE, _MACHO_64_LE, _MACHO_32_BE, _MACHO_32_LE, _FAT_BE, _FAT_LE):
        return macho_debug_sections(data)
    return []


def check_wheel(wheel: Path) -> list[str]:
    """Check one `.whl` for forbidden debug sidecars or embedded debug sections."""
    errors: list[str] = []
    with zipfile.ZipFile(wheel) as archive:
        for info in archive.infolist():
            member = info.filename
            if is_forbidden_symbol_member(member):
                errors.append(f"{wheel.name}::{member}: debug symbol file is forbidden in wheels")
                continue
            if info.is_dir():
                continue
            data = archive.read(info)
            try:
                sections = _binary_debug_sections(data)
            except (ValueError, struct.error) as exc:
                errors.append(f"{wheel.name}::{member}: failed to inspect native binary: {exc}")
                continue
            if sections:
                errors.append(f"{wheel.name}::{member}: embedded debug sections: {sections}")
    return errors


def check_sdist(sdist: Path) -> list[str]:
    """Check one `.tar.gz` / `.tgz` / `.tar` sdist for forbidden debug files."""
    errors: list[str] = []
    with tarfile.open(sdist, "r:*") as archive:
        for member in archive.getmembers():
            if is_forbidden_symbol_member(member.name):
                errors.append(
                    f"{sdist.name}::{member.name}: debug symbol file is forbidden in sdists"
                )
    return errors


def check_dist_dir(dist_dir: Path) -> list[str]:
    """Validate every wheel, sdist, and loose file in `dist_dir`."""
    if not dist_dir.is_dir():
        return [f"{dist_dir}: not a directory"]
    errors: list[str] = []
    checked = 0
    for entry in sorted(dist_dir.iterdir()):
        if is_forbidden_symbol_member(entry.name):
            errors.append(f"{entry.name}: debug symbol artifact is forbidden in {dist_dir}")
            continue
        if not entry.is_file():
            continue
        if entry.suffix == ".whl":
            checked += 1
            errors.extend(check_wheel(entry))
        elif entry.name.endswith((".tar.gz", ".tgz", ".tar")):
            checked += 1
            errors.extend(check_sdist(entry))
    if checked == 0:
        errors.append(f"{dist_dir}: no wheels or sdists found to check")
    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("paths", nargs="*", type=Path, help="wheel or sdist files to check")
    parser.add_argument("--dist-dir", type=Path, default=None, help="directory of wheels/sdists")
    args = parser.parse_args(argv)
    errors: list[str] = []
    if args.dist_dir is not None:
        errors.extend(check_dist_dir(args.dist_dir))
    for path in args.paths:
        if is_forbidden_symbol_member(path.name):
            errors.append(f"{path.name}: debug symbol artifact is forbidden")
        elif path.suffix == ".whl":
            errors.extend(check_wheel(path))
        elif path.name.endswith((".tar.gz", ".tgz", ".tar")):
            errors.extend(check_sdist(path))
        else:
            errors.append(f"{path}: unsupported distribution archive")
    if errors:
        print("FAIL: debug-symbol exclusion gate rejected distribution artifacts:", file=sys.stderr)
        for error in errors:
            print(f"  {error}", file=sys.stderr)
        return 1
    print("OK: no debug symbols found in checked wheels/sdists", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
