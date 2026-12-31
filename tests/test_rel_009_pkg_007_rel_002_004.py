"""Tests for #3419: REL-009 sidecars + wheel/sdist gate, PKG-007 glibc floor, REL-002/004."""

from __future__ import annotations

import json
import shutil
import struct
import tarfile
import zipfile
from dataclasses import dataclass
from pathlib import Path

import pytest

from ci import (
    check_dist_symbols,
    check_wheel_glibc,
    process,
    release_manifest,
    stage_release_binaries,
    symbols,
)
from ci.platforms import IS_LINUX

ROOT = Path(__file__).resolve().parent.parent


@dataclass(frozen=True)
class _ElfSection:
    name_off: int
    sh_type: int
    offset: int
    size: int
    link: int


def _elf64_with_sections(
    section_names: list[str],
    *,
    verneed_glibc: list[str] | None = None,
) -> bytes:
    """Synthesize a minimal valid ELF64 binary with custom sections and optional VERNEED."""
    shstrtab = bytearray(b"\x00")
    name_offsets: list[int] = []
    for name in section_names:
        name_offsets.append(len(shstrtab))
        shstrtab.extend(name.encode("ascii") + b"\x00")
    shstr_name_off = len(shstrtab)
    shstrtab.extend(b".shstrtab\x00")

    dynstr = bytearray(b"\x00")
    verneed = bytearray()
    dynstr_name_off = 0
    verneed_name_off = 0
    if verneed_glibc is not None:
        dynstr_name_off = len(shstrtab)
        shstrtab.extend(b".dynstr\x00")
        verneed_name_off = len(shstrtab)
        shstrtab.extend(b".gnu.version_r\x00")
        libc_off = len(dynstr)
        dynstr.extend(b"libc.so.6\x00")
        aux_offsets: list[int] = []
        for sym in verneed_glibc:
            aux_offsets.append(len(dynstr))
            dynstr.extend(sym.encode("ascii") + b"\x00")
        if verneed_glibc:
            # One Elf64_Verneed followed by N Elf64_Vernaux entries.
            verneed.extend(struct.pack("<HHIII", 1, len(verneed_glibc), libc_off, 16, 0))
            for idx, sym_off in enumerate(aux_offsets):
                nxt = 16 if idx + 1 < len(aux_offsets) else 0
                verneed.extend(struct.pack("<IHHII", 0, 0, idx + 2, sym_off, nxt))

    header_size = 64
    cursor = header_size
    shstr_off = cursor
    cursor += len(shstrtab)
    dynstr_off = cursor
    cursor += len(dynstr)
    verneed_off = cursor
    cursor += len(verneed)
    shoff = cursor

    # Sections: [0]=NULL, [1..N]=section_names, [N+1]=.shstrtab, optional .dynstr, .gnu.version_r
    sections: list[_ElfSection] = [_ElfSection(0, 0, 0, 0, 0)]
    for off in name_offsets:
        sections.append(_ElfSection(off, 1, 0, 0, 0))
    shstr_idx = len(sections)
    sections.append(_ElfSection(shstr_name_off, 3, shstr_off, len(shstrtab), 0))
    if verneed_glibc is not None:
        dynstr_idx = len(sections)
        sections.append(_ElfSection(dynstr_name_off, 3, dynstr_off, len(dynstr), 0))
        sections.append(
            _ElfSection(verneed_name_off, 0x6FFFFFFE, verneed_off, len(verneed), dynstr_idx)
        )

    ehdr = bytearray(header_size)
    ehdr[:6] = b"\x7fELF\x02\x01"
    ehdr[6] = 1
    struct.pack_into("<HH", ehdr, 16, 2, 62)
    struct.pack_into("<Q", ehdr, 40, shoff)
    struct.pack_into("<HHH", ehdr, 58, 64, len(sections), shstr_idx)

    shdrs = bytearray()
    for section in sections:
        shdr = bytearray(64)
        struct.pack_into("<II", shdr, 0, section.name_off, section.sh_type)
        struct.pack_into("<QQI", shdr, 24, section.offset, section.size, section.link)
        shdrs.extend(shdr)

    return bytes(ehdr) + bytes(shstrtab) + bytes(dynstr) + bytes(verneed) + bytes(shdrs)


def _macho64_with_segment(segname: str, sectname: str | None = None) -> bytes:
    """Synthesize a minimal little-endian 64-bit Mach-O with one LC_SEGMENT_64."""
    nsects = 1 if sectname else 0
    cmdsize = 72 + nsects * 80
    hdr = struct.pack("<IIIIIIII", 0xFEEDFACF, 0x01000007, 3, 2, 1, cmdsize, 0, 0)
    seg = bytearray(72)
    struct.pack_into("<II", seg, 0, 0x19, cmdsize)
    raw_seg = segname.encode("ascii")[:16]
    seg[8 : 8 + len(raw_seg)] = raw_seg
    struct.pack_into("<I", seg, 64, nsects)
    sect = bytearray()
    if sectname:
        sect = bytearray(80)
        raw_sect = sectname.encode("ascii")[:16]
        sect[: len(raw_sect)] = raw_sect
        sect[16 : 16 + len(raw_seg)] = raw_seg
    return hdr + bytes(seg) + bytes(sect)


# ── REL-009: required sidecars & musl split ─────────────────────────────────


def test_required_targets_cover_all_six_wheels_and_both_musl_targets() -> None:
    expected = {
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "x86_64-unknown-linux-musl",
        "aarch64-unknown-linux-musl",
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc",
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
    }
    assert set(symbols.REQUIRED_TARGETS) == expected


@pytest.mark.skipif(shutil.which("zstd") is None, reason="needs zstd")
@pytest.mark.parametrize("omitted", symbols.REQUIRED_TARGETS)
def test_pack_fails_if_any_required_target_sidecar_is_missing(
    tmp_path: Path, omitted: str, capsys: pytest.CaptureFixture[str]
) -> None:
    for target in symbols.REQUIRED_TARGETS:
        if target == omitted:
            continue
        staged = symbols.expected_staged_path(target, tmp_path)
        if staged.suffix == ".dSYM":
            (staged / "Contents").mkdir(parents=True)
            (staged / "Contents" / "Info.plist").write_text("plist")
        else:
            staged.write_bytes(b"symbols")
    assert symbols.pack(tmp_path, "2.8.86") == 1
    assert omitted in capsys.readouterr().err


@pytest.mark.skipif(
    not IS_LINUX or not all(shutil.which(tool) for tool in ("cc", "objcopy", "strip", "readelf")),
    reason="needs native ELF toolchain",
)
def test_split_binary_splits_standalone_elf_and_keeps_debug_sidecar(tmp_path: Path) -> None:
    source = tmp_path / "main.c"
    source.write_text("int main(void) { return 0; }\n")
    built = tmp_path / "clud-2.8.86-x86_64-unknown-linux-musl"
    process.run(["cc", "-g", "-Wl,--build-id=sha1", "-o", str(built), str(source)], check=True)
    out = tmp_path / "dist-debuginfo"
    staged = symbols.split_binary(
        built, "x86_64-unknown-linux-musl", out, symbols.ElfTools("objcopy", "strip")
    )
    assert staged == out / "clud-x86_64-unknown-linux-musl.debug"
    assert staged.is_file()
    assert check_dist_symbols.elf_debug_sections(built.read_bytes()) == []
    assert ".debug_info" in check_dist_symbols.elf_debug_sections(staged.read_bytes())


def test_stage_release_binaries_collects_or_fails_loudly(tmp_path: Path) -> None:
    symbols_dir = tmp_path / "dist-debuginfo"
    target_dir = tmp_path / "target"
    win_release = target_dir / "x86_64-pc-windows-msvc" / "release"
    win_release.mkdir(parents=True)
    (win_release / "clud.pdb").write_bytes(b"pdb-bytes")

    rc = stage_release_binaries.main(
        [
            "--target",
            "x86_64-pc-windows-msvc",
            "--profile",
            "release",
            "--symbols-dir",
            str(symbols_dir),
            "--target-dir",
            str(target_dir),
        ]
    )
    assert rc == 0
    assert (symbols_dir / "clud-x86_64-pc-windows-msvc.pdb").read_bytes() == b"pdb-bytes"

    rc_missing = stage_release_binaries.main(
        [
            "--target",
            "aarch64-apple-darwin",
            "--profile",
            "release",
            "--symbols-dir",
            str(symbols_dir),
            "--target-dir",
            str(target_dir),
        ]
    )
    assert rc_missing == 1


# ── REL-009: universal wheel + sdist debug-symbol exclusion gate ────────────


@pytest.mark.parametrize(
    "bad_member",
    [
        "clud-2.8.86.data/scripts/clud.dSYM/Contents/Info.plist",
        "clud-2.8.86.data/scripts/clud.debug",
        "clud-2.8.86.data/scripts/clud.pdb",
        "clud-2.8.86.data/scripts/clud.dwp",
        "clud-v2.8.86-aarch64-apple-darwin-symbols.tar.zst",
    ],
)
def test_dist_symbols_gate_rejects_debug_files_in_wheels(tmp_path: Path, bad_member: str) -> None:
    wheel = tmp_path / "clud-2.8.86-py3-none-macosx_11_0_arm64.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr("clud/__init__.py", "__version__ = '2.8.86'\n")
        archive.writestr(bad_member, b"debug")
    errors = check_dist_symbols.check_wheel(wheel)
    assert len(errors) == 1
    assert bad_member in errors[0]


@pytest.mark.parametrize(
    "bad_member",
    [
        "clud-2.8.86/clud.dSYM/Contents/Info.plist",
        "clud-2.8.86/clud.debug",
        "clud-2.8.86/clud.pdb",
        "clud-2.8.86/clud.dwp",
        "clud-2.8.86/clud-v2.8.86-x86_64-unknown-linux-gnu-symbols.tar.zst",
    ],
)
def test_dist_symbols_gate_rejects_debug_files_in_sdist(tmp_path: Path, bad_member: str) -> None:
    sdist = tmp_path / "clud-2.8.86.tar.gz"
    payload = tmp_path / "payload"
    payload.write_bytes(b"debug")
    with tarfile.open(sdist, "w:gz") as archive:
        archive.add(payload, arcname=bad_member)
    errors = check_dist_symbols.check_sdist(sdist)
    assert len(errors) == 1
    assert bad_member in errors[0]


def test_dist_symbols_gate_rejects_embedded_elf_and_macho_debug_sections(
    tmp_path: Path,
) -> None:
    linux_whl = tmp_path / "clud-2.8.86-py3-none-manylinux_2_17_x86_64.whl"
    with zipfile.ZipFile(linux_whl, "w") as archive:
        archive.writestr("clud-2.8.86.data/scripts/clud", _elf64_with_sections([".debug_info"]))
    assert any(".debug_info" in err for err in check_dist_symbols.check_wheel(linux_whl))

    mac_whl = tmp_path / "clud-2.8.86-py3-none-macosx_11_0_arm64.whl"
    with zipfile.ZipFile(mac_whl, "w") as archive:
        archive.writestr(
            "clud-2.8.86.data/scripts/clud", _macho64_with_segment("__DWARF", "__debug_line")
        )
    mac_errors = check_dist_symbols.check_wheel(mac_whl)
    assert any("__DWARF" in err for err in mac_errors)


def test_dist_gate_rejects_static_symbols_but_keeps_dynamic_links(tmp_path: Path) -> None:
    wheel = tmp_path / "clud.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr("clud", _elf64_with_sections([".symtab", ".dynsym"]))
        archive.writestr("shim", _elf64_with_sections([".dynsym", ".gnu_debuglink"]))
    errors = check_dist_symbols.check_wheel(wheel)
    assert len(errors) == 1
    assert ".symtab" in errors[0]


def test_dist_symbols_gate_accepts_clean_wheels_and_sdist(tmp_path: Path) -> None:
    linux_whl = tmp_path / "clud-2.8.86-py3-none-manylinux_2_17_x86_64.whl"
    with zipfile.ZipFile(linux_whl, "w") as archive:
        archive.writestr("clud-2.8.86.data/scripts/clud", _elf64_with_sections([".text"]))
    mac_whl = tmp_path / "clud-2.8.86-py3-none-macosx_11_0_arm64.whl"
    with zipfile.ZipFile(mac_whl, "w") as archive:
        archive.writestr("clud-2.8.86.data/scripts/clud", _macho64_with_segment("__TEXT", "__text"))
    sdist = tmp_path / "clud-2.8.86.tar.gz"
    readme = tmp_path / "README.md"
    readme.write_text("clean\n")
    with tarfile.open(sdist, "w:gz") as archive:
        archive.add(readme, arcname="clud-2.8.86/README.md")
    readme.unlink()
    assert check_dist_symbols.main(["--dist-dir", str(tmp_path)]) == 0


# ── PKG-007: glibc <= 2.17 symbol-floor verifier ────────────────────────────


def test_pkg_007_accepts_glibc_2_17_wheel_and_rejects_newer_symbols(tmp_path: Path) -> None:
    good = tmp_path / "clud-2.8.86-py3-none-manylinux_2_17_x86_64.manylinux2014_x86_64.whl"
    with zipfile.ZipFile(good, "w") as archive:
        archive.writestr(
            "clud-2.8.86.data/scripts/clud",
            _elf64_with_sections([".text"], verneed_glibc=["GLIBC_2.2.5", "GLIBC_2.17"]),
        )
    assert check_wheel_glibc.check_wheel(good, check_wheel_glibc.GlibcVersion(2, 17, 0)) == []
    assert check_wheel_glibc.main([str(good), "--max-glibc", "2.17"]) == 0

    bad_sym = tmp_path / "clud-2.8.86-py3-none-manylinux_2_17_aarch64.whl"
    with zipfile.ZipFile(bad_sym, "w") as archive:
        elf = _elf64_with_sections(
            [".text"], verneed_glibc=["GLIBC_2.17", "GLIBC_2.28", "GLIBC_2.34"]
        )
        archive.writestr("clud-2.8.86.data/scripts/clud", elf)
    errors = check_wheel_glibc.check_wheel(bad_sym, check_wheel_glibc.GlibcVersion(2, 17, 0))
    assert len(errors) == 1
    assert "GLIBC_2.28" in errors[0]
    assert "GLIBC_2.34" in errors[0]
    assert check_wheel_glibc.main([str(bad_sym), "--max-glibc", "2.17"]) == 1

    bad_tag = tmp_path / "clud-2.8.86-py3-none-manylinux_2_28_x86_64.whl"
    with zipfile.ZipFile(bad_tag, "w") as archive:
        archive.writestr(
            "clud-2.8.86.data/scripts/clud",
            _elf64_with_sections([".text"], verneed_glibc=["GLIBC_2.17"]),
        )
    tag_errors = check_wheel_glibc.check_wheel(bad_tag, check_wheel_glibc.GlibcVersion(2, 17, 0))
    assert any("platform tag claims glibc" in err for err in tag_errors)


@pytest.mark.skipif(
    not IS_LINUX or shutil.which("cc") is None,
    reason="needs native Linux C compiler",
)
def test_pkg_007_parses_real_compiled_elf_verneed(tmp_path: Path) -> None:
    src = tmp_path / "hello.c"
    src.write_text('#include <stdio.h>\nint main(void) { puts("ok"); return 0; }\n')
    out = tmp_path / "hello"
    process.run(["cc", "-o", str(out), str(src)], check=True)
    versions = check_wheel_glibc.elf_glibc_versions(out.read_bytes())
    assert versions, "expected at least one GLIBC_* symbol version from real libc link"


# ── REL-002 & REL-004: .gitignore, retention-days, release-manifest.json ────


def test_rel_002_gitignore_covers_soldr_cook_cache_side_files() -> None:
    lines = [
        line.strip()
        for line in (ROOT / ".gitignore").read_text(encoding="utf-8").splitlines()
        if line.strip() and not line.strip().startswith("#")
    ]
    assert "/target.soldr-*" in lines


def test_rel_004_release_manifest_write_and_verify_detects_tampering(tmp_path: Path) -> None:
    dist = tmp_path / "dist"
    dist.mkdir()
    whl = dist / "clud-2.8.86-py3-none-manylinux_2_17_x86_64.whl"
    sdist = dist / "clud-2.8.86.tar.gz"
    whl.write_bytes(b"wheel-bytes")
    sdist.write_bytes(b"sdist-bytes")
    sha = "a" * 40
    manifest_path = tmp_path / "release-manifest.json"

    assert (
        release_manifest.main(
            ["write", "--dist-dir", str(dist), "--sha", sha, "--output", str(manifest_path)]
        )
        == 0
    )
    payload = json.loads(manifest_path.read_text(encoding="utf-8"))
    assert payload["schema_version"] == 1
    assert payload["candidate_sha"] == sha
    assert len(payload["artifacts"]) == 2
    assert (
        release_manifest.main(
            ["verify", "--dist-dir", str(dist), "--manifest", str(manifest_path), "--sha", sha]
        )
        == 0
    )

    # Wrong SHA fails.
    assert release_manifest.verify_manifest(dist, manifest_path, "b" * 40)

    # Extra unlisted wheel fails.
    extra = dist / "clud-2.8.86-py3-none-win_amd64.whl"
    extra.write_bytes(b"unlisted")
    extra_errors = release_manifest.verify_manifest(dist, manifest_path, sha)
    assert any("absent from release-manifest.json" in e for e in extra_errors)
    extra.unlink()

    # Mutated bytes fail.
    whl.write_bytes(b"rebuilt-different-bytes")
    mutated_errors = release_manifest.verify_manifest(dist, manifest_path, sha)
    assert any("expected frozen" in e for e in mutated_errors)


def test_workflows_wire_rel_009_pkg_007_and_rel_004_gates() -> None:
    build_wf = (ROOT / ".github/workflows/_build-target.yml").read_text(encoding="utf-8")
    release_wf = (ROOT / ".github/workflows/auto-release.yml").read_text(encoding="utf-8")

    assert "ci.check_wheel_glibc --dist-dir dist/ --max-glibc 2.17" in build_wf
    assert "ci.check_dist_symbols --dist-dir dist/" in build_wf
    assert "ci/stage_release_binaries.py" in build_wf
    assert "if-no-files-found: ignore" not in build_wf
    assert "retention-days: 7" in build_wf

    assert "python -m ci.check_dist_symbols --dist-dir dist/" in release_wf
    assert "python -m ci.release_manifest write" in release_wf
    assert "python -m ci.release_manifest verify" in release_wf
    assert "retention-days: 7" in release_wf


@pytest.mark.parametrize("locals_count", [0, 20])
def test_macho_local_symbols_excluded_but_exports_allowed(locals_count: int) -> None:
    header = struct.pack("<8I", 0xFEEDFACF, 0x01000007, 3, 2, 1, 80, 0, 0)
    command = struct.pack("<20I", 0xB, 80, 0, locals_count, locals_count, 2, *([0] * 14))
    errors = check_dist_symbols.macho_debug_sections(header + command)
    assert bool(errors) == bool(locals_count)
