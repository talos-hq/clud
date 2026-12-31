"""Unit tests for ci/check_windows_wheel.py.

The checker parses real PE binaries; to avoid shelling out to cargo here,
the tests synthesize two in-memory wheels and run them through the same
entry point the CI step uses.
"""

from __future__ import annotations

import struct
import zipfile
from pathlib import Path

from ci.check_windows_wheel import (
    _is_clud_script_exe,
    _is_kitty_bundle_exe,
    check_no_debug_symbols,
    check_wheel,
    forbidden_imports,
    has_common_controls_v6_manifest,
    iter_imported_dll_names,
)

# A minimal PE32+ executable synthesized in-memory. The layout is chosen
# so the import table is parseable but still tiny; the test doesn't care
# about anything other than the import directory content.
DOS_STUB = b"MZ" + b"\x00" * 0x3A + struct.pack("<I", 0x40)
PE_SIG = b"PE\x00\x00"


def _make_pe_with_imports(dll_names: list[str]) -> bytes:
    """Build a bare-minimum PE32+ binary whose import table lists the given DLLs.

    Only the fields the checker reads are filled in: headers, import directory
    RVA + size, section table, and the embedded DLL name strings. Everything
    else is zeroed.
    """
    # Section layout: headers at start, one .idata section containing the
    # import descriptors + name strings, mapped at a fixed RVA.
    section_rva = 0x1000
    # Layout of the .idata section content:
    #   [IMAGE_IMPORT_DESCRIPTOR x (N+1)]  -- N descriptors + terminating null
    #   [dll name string x N]              -- zero-terminated ASCII
    import_desc_size = 20
    num_descriptors = len(dll_names) + 1  # +1 null terminator
    desc_table_size = num_descriptors * import_desc_size
    name_offsets_in_section: list[int] = []
    name_blob = bytearray()
    cursor = desc_table_size
    for name in dll_names:
        name_offsets_in_section.append(cursor)
        encoded = name.encode("ascii") + b"\x00"
        name_blob.extend(encoded)
        cursor += len(encoded)

    section_content = bytearray(b"\x00" * desc_table_size) + name_blob
    for i, name_offset in enumerate(name_offsets_in_section):
        descriptor_offset = i * import_desc_size
        # Field layout (20 bytes): OriginalFirstThunk(4), TimeDateStamp(4),
        # ForwarderChain(4), Name(4 RVA), FirstThunk(4). Only Name matters
        # here.
        struct.pack_into(
            "<IIIII",
            section_content,
            descriptor_offset,
            0,  # OriginalFirstThunk
            0,  # TimeDateStamp
            0,  # ForwarderChain
            section_rva + name_offset,  # Name RVA (absolute)
            0,  # FirstThunk
        )

    # File layout with raw offsets the checker can rva_to_offset.
    # DOS header + PE sig + COFF header + optional header + section header.
    pe_header_offset = 0x40
    coff_offset = pe_header_offset + 4
    optional_header_size = 240  # PE32+ has 240 bytes before NumberOfRvaAndSizes
    opt_offset = coff_offset + 20
    section_header_offset = opt_offset + optional_header_size
    section_raw_offset = 0x200  # start of section data in file

    total_size = section_raw_offset + len(section_content)
    pe = bytearray(b"\x00" * total_size)
    pe[0:2] = b"MZ"
    struct.pack_into("<I", pe, 0x3C, pe_header_offset)
    pe[pe_header_offset : pe_header_offset + 4] = PE_SIG

    # COFF header: Machine(2), NumberOfSections(2), TimeDateStamp(4),
    # PointerToSymbolTable(4), NumberOfSymbols(4), SizeOfOptionalHeader(2),
    # Characteristics(2).
    struct.pack_into(
        "<HHIIIHH",
        pe,
        coff_offset,
        0x8664,  # AMD64
        1,  # NumberOfSections
        0,
        0,
        0,
        optional_header_size,
        0,
    )
    # Optional header magic (PE32+).
    struct.pack_into("<H", pe, opt_offset, 0x20B)
    # NumberOfRvaAndSizes is at opt_offset + 108 for PE32+.
    struct.pack_into("<I", pe, opt_offset + 108, 16)
    # Data directories start right after. Index 1 = Import Table.
    data_dirs_start = opt_offset + 112
    struct.pack_into(
        "<II",
        pe,
        data_dirs_start + 8,  # dir[1]
        section_rva,  # Import Table RVA
        desc_table_size,  # Import Table Size
    )
    # Section header (40 bytes).
    section_name = b".idata\x00\x00"
    pe[section_header_offset : section_header_offset + 8] = section_name
    struct.pack_into("<I", pe, section_header_offset + 8, len(section_content))  # VirtualSize
    struct.pack_into("<I", pe, section_header_offset + 12, section_rva)  # VirtualAddress
    struct.pack_into("<I", pe, section_header_offset + 16, len(section_content))  # SizeOfRawData
    struct.pack_into("<I", pe, section_header_offset + 20, section_raw_offset)  # PointerToRawData

    # Section content.
    pe[section_raw_offset : section_raw_offset + len(section_content)] = section_content
    return bytes(pe)


def _make_pe_with_manifest(manifest: bytes) -> bytes:
    """Build a tiny PE32+ executable with RT_MANIFEST resource id 1."""
    section_rva = 0x1000
    root_dir = 0
    type_dir = 24
    name_dir = 48
    data_entry = 72
    payload = 88
    section = bytearray(payload) + bytearray(manifest)
    # IMAGE_RESOURCE_DIRECTORY headers: one integer-ID child at each level.
    for offset in (root_dir, type_dir, name_dir):
        struct.pack_into("<IIHHHH", section, offset, 0, 0, 0, 0, 0, 1)
    struct.pack_into("<II", section, root_dir + 16, 24, 0x80000000 | type_dir)
    struct.pack_into("<II", section, type_dir + 16, 1, 0x80000000 | name_dir)
    struct.pack_into("<II", section, name_dir + 16, 0x409, data_entry)
    struct.pack_into("<IIII", section, data_entry, section_rva + payload, len(manifest), 0, 0)

    pe_header_offset = 0x40
    coff_offset = pe_header_offset + 4
    optional_header_size = 240
    opt_offset = coff_offset + 20
    section_header_offset = opt_offset + optional_header_size
    section_raw_offset = 0x200
    pe = bytearray(section_raw_offset + len(section))
    pe[0:2] = b"MZ"
    struct.pack_into("<I", pe, 0x3C, pe_header_offset)
    pe[pe_header_offset : pe_header_offset + 4] = PE_SIG
    struct.pack_into("<HHIIIHH", pe, coff_offset, 0x8664, 1, 0, 0, 0, optional_header_size, 0)
    struct.pack_into("<H", pe, opt_offset, 0x20B)
    struct.pack_into("<I", pe, opt_offset + 108, 16)
    data_dirs_start = opt_offset + 112
    struct.pack_into("<II", pe, data_dirs_start + 16, section_rva, len(section))
    pe[section_header_offset : section_header_offset + 8] = b".rsrc\x00\x00\x00"
    struct.pack_into("<I", pe, section_header_offset + 8, len(section))
    struct.pack_into("<I", pe, section_header_offset + 12, section_rva)
    struct.pack_into("<I", pe, section_header_offset + 16, len(section))
    struct.pack_into("<I", pe, section_header_offset + 20, section_raw_offset)
    pe[section_raw_offset:] = section
    return bytes(pe)


def _make_wheel(
    tmp_path: Path,
    wheel_name: str,
    imports: list[str],
    *,
    scripts: list[str] | None = None,
) -> Path:
    scripts = scripts or ["clud.exe"]
    wheel_path = tmp_path / wheel_name
    with zipfile.ZipFile(wheel_path, "w") as archive:
        for script in scripts:
            archive.writestr(
                f"clud-2.0.0.data/scripts/{script}",
                _make_pe_with_imports(imports),
            )
        archive.writestr("clud-2.0.0.dist-info/RECORD", "")
    return wheel_path


def test_parses_imports_from_synthetic_pe():
    pe = _make_pe_with_imports(["VCRUNTIME140.dll", "KERNEL32.dll"])
    names = iter_imported_dll_names(pe)
    assert "VCRUNTIME140.dll" in names
    assert "KERNEL32.dll" in names


def test_clean_wheel_passes(tmp_path: Path):
    wheel = _make_wheel(tmp_path, "clud-2.0.0-py3-none-win_amd64.whl", ["VCRUNTIME140.dll"])
    assert check_wheel(wheel) == []


def test_incomplete_windows_wheel_reports_bundle_error_without_exe(tmp_path: Path):
    wheel = tmp_path / "clud-2.0.0-py3-none-win_amd64.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr("clud-2.0.0.dist-info/WHEEL", "Wheel-Version: 1.0\n")
        archive.writestr("clud-2.0.0.dist-info/RECORD", "")
    assert any("wezterm.exe" in error for error in check_wheel(wheel))


def test_kitty_executable_imports_are_scanned(tmp_path: Path):
    wheel = _make_wheel(tmp_path, "clud-2.0.0-py3-none-win_amd64.whl", ["KERNEL32.dll"])
    with zipfile.ZipFile(wheel, "a") as archive:
        archive.writestr(
            "clud-2.0.0.data/data/clud-kittyterm/wezterm-gui.exe",
            _make_pe_with_imports(["libstdc++-6.dll"]),
        )
    assert any("wezterm-gui.exe" in error and "libstdc++" in error for error in check_wheel(wheel))
    assert _is_kitty_bundle_exe("clud-2.0.0.data/data/clud-kittyterm/OpenConsole.exe")


def test_mingw_wheel_flags_every_forbidden_dll(tmp_path: Path):
    wheel = _make_wheel(
        tmp_path,
        "clud-2.0.0-py3-none-win_amd64.whl",
        ["libstdc++-6.dll", "libgcc_s_seh-1.dll", "libwinpthread-1.dll", "KERNEL32.dll"],
    )
    errors = check_wheel(wheel)
    assert len(errors) == 1
    msg = errors[0]
    assert "libstdc++-6.dll" in msg
    assert "libgcc_s_seh-1.dll" in msg
    assert "libwinpthread-1.dll" in msg
    # Non-MinGW imports aren't flagged by themselves.
    assert "KERNEL32.dll" not in forbidden_imports(["KERNEL32.dll"])


def test_windows_wheel_checks_every_clud_script_exe(tmp_path: Path):
    wheel = _make_wheel(
        tmp_path,
        "clud-2.0.0-py3-none-win_amd64.whl",
        ["libgcc_s_seh-1.dll"],
        scripts=["clud.exe", "clud-shim.exe", "clud-block-bad-cmd.exe"],
    )

    errors = check_wheel(wheel)

    assert len(errors) == 3
    assert any("clud.exe" in error for error in errors)
    assert any("clud-shim.exe" in error for error in errors)
    assert any("clud-block-bad-cmd.exe" in error for error in errors)


def test_clud_script_member_filter():
    assert _is_clud_script_exe("clud-2.0.0.data/scripts/clud.exe")
    assert _is_clud_script_exe("clud-2.0.0.data/scripts/clud-shim.exe")
    assert _is_clud_script_exe("clud-2.0.0.data/scripts/clud-block-bad-cmd.exe")
    assert not _is_clud_script_exe("clud-2.0.0.data/scripts/python.exe")
    assert not _is_clud_script_exe("clud-2.0.0.data/purelib/clud.exe")


def test_non_windows_wheel_is_skipped(tmp_path: Path):
    wheel = tmp_path / "clud-2.0.0-py3-none-manylinux_2_17_x86_64.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr("clud-2.0.0.data/scripts/clud", b"not-a-pe-binary")
        archive.writestr("clud-2.0.0.dist-info/RECORD", "")
    assert check_wheel(wheel) == []


def test_forbidden_imports_is_case_insensitive():
    assert forbidden_imports(["LIBSTDC++-6.DLL"]) == ["LIBSTDC++-6.DLL"]
    assert forbidden_imports(["libgcc_s_dw2-1.dll"]) == ["libgcc_s_dw2-1.dll"]
    assert forbidden_imports(["libgcc_s_sjlj-1.dll"]) == ["libgcc_s_sjlj-1.dll"]
    assert forbidden_imports(["MSVCP140.dll"]) == []


def test_webterm_manifest_requires_common_controls_v6(tmp_path: Path):
    manifest = b"""<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
      <dependency><dependentAssembly><assemblyIdentity
        type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0"
        processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*" />
      </dependentAssembly></dependency></assembly>"""
    assert has_common_controls_v6_manifest(_make_pe_with_manifest(manifest))

    wheel = tmp_path / "clud-2.0.0-py3-none-win_amd64.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr(
            "clud-2.0.0.data/scripts/clud-webterm.exe", _make_pe_with_manifest(manifest)
        )
        archive.writestr("clud-2.0.0.dist-info/RECORD", "")
    assert check_wheel(wheel) == []


def test_webterm_without_a_common_controls_manifest_fails(tmp_path: Path):
    wheel = _make_wheel(
        tmp_path,
        "clud-2.0.0-py3-none-win_amd64.whl",
        ["KERNEL32.dll"],
        scripts=["clud-webterm.exe"],
    )

    errors = check_wheel(wheel)

    assert len(errors) == 1
    assert "Common Controls v6" in errors[0]


def test_release_rejects_symbol_sidecars(tmp_path: Path):
    wheel = tmp_path / "clud-2.8.31-py3-none-win_amd64.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr("clud.data/data/clud-kittyterm/GUI.PDB", b"symbols")
    errors = check_no_debug_symbols(wheel)
    assert len(errors) == 1
    assert "symbol sidecar" in errors[0]


def test_release_rejects_embedded_debug_in_bundled_dll(tmp_path: Path):
    data = bytearray(_make_pe_with_imports(["KERNEL32.dll"]))
    coff = struct.unpack_from("<I", data, 0x3C)[0] + 4
    section = coff + 20 + struct.unpack_from("<H", data, coff + 16)[0]
    data[section : section + 8] = b".debug\0\0"
    wheel = tmp_path / "clud-2.8.31-py3-none-win_amd64.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr("clud.data/data/clud-kittyterm/mesa/opengl32.dll", data)
    errors = check_no_debug_symbols(wheel)
    assert len(errors) == 1
    assert "embedded debug" in errors[0]


def test_release_accepts_windows_runtime_without_debug_symbols(tmp_path: Path):
    wheel = tmp_path / "clud-2.8.31-py3-none-win_amd64.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr("clud.data/scripts/clud.exe", _make_pe_with_imports(["KERNEL32.dll"]))
    assert check_no_debug_symbols(wheel) == []


def test_release_rejects_long_coff_debug_section_names(tmp_path: Path):
    data = bytearray(_make_pe_with_imports(["KERNEL32.dll"]))
    coff = struct.unpack_from("<I", data, 0x3C)[0] + 4
    section = coff + 20 + struct.unpack_from("<H", data, coff + 16)[0]
    data[section : section + 8] = b"/4\0\0\0\0\0\0"
    struct.pack_into("<II", data, coff + 8, len(data), 0)
    data.extend(struct.pack("<I", 16) + b".debug_info\0")
    wheel = tmp_path / "clud-2.8.31-py3-none-win_arm64.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr("clud.data/scripts/clud.exe", data)
    errors = check_no_debug_symbols(wheel)
    assert len(errors) == 1
    assert ".debug_info" in errors[0]


def test_release_rejects_embedded_coff_symbols(tmp_path: Path) -> None:
    data = bytearray(_make_pe_with_imports(["KERNEL32.dll"]))
    coff = struct.unpack_from("<I", data, 0x3C)[0] + 4
    struct.pack_into("<II", data, coff + 8, len(data), 1)
    data.extend(bytes(18) + struct.pack("<I", 4))
    wheel = tmp_path / "clud-2.8.92-py3-none-win_amd64.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr("clud.data/scripts/clud.exe", data)
    assert any("COFF" in error for error in check_no_debug_symbols(wheel))
