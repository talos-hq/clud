"""REL-009 debug-symbol sidecars (#2995): ci/symbols.py and the release profile."""

from __future__ import annotations

import shutil
import tarfile
import zipfile
from pathlib import Path

import pytest
import tomllib

from ci import build_ids, process, release_payload, symbols
from ci.platforms import IS_LINUX
from ci.symbols import ElfTools

ROOT = Path(__file__).resolve().parents[1]


def test_release_profile_keeps_debug_info_for_the_sidecar() -> None:
    profile = tomllib.loads((ROOT / "Cargo.toml").read_text())["profile"]["release"]
    # REL-009: build-time stripping of debug info is banned, and a Linux `.dwp`
    # duplicates DWARF (soldr#3038); the split happens post-link instead.
    assert "strip" not in profile
    assert profile["split-debuginfo"] == "off"
    assert profile["debug"] in ("line-tables-only", "limited", 1, "full", 2, True)


def test_asset_name_matches_the_rel_009_contract() -> None:
    assert (
        symbols.symbols_asset_name("2.8.40", "x86_64-unknown-linux-gnu")
        == "clud-v2.8.40-x86_64-unknown-linux-gnu-symbols.tar.zst"
    )


def test_asset_name_matches_the_rust_fetcher() -> None:
    source = (ROOT / "crates/clud-bin/src/symbols.rs").read_text()
    assert 'format!("clud-v{version}-{triple}-symbols.tar.zst")' in source
    assert "TargetTriple::parse(target)" in source


def test_split_runs_keep_debug_then_strip_then_debuglink(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    calls: list[list[str]] = []
    monkeypatch.setattr(symbols, "_run", calls.append)
    binary = tmp_path / "clud"
    debug = symbols.split_elf_debug(binary, ElfTools(objcopy="objcopy", strip="strip"))
    assert debug == tmp_path / "clud.debug"
    assert calls[0] == ["objcopy", "--only-keep-debug", str(binary), str(debug)]
    assert calls[1] == ["strip", "--strip-unneeded", str(binary)]
    assert calls[2][0] == "objcopy"
    assert f"--add-gnu-debuglink={debug}" in calls[2]
    assert calls[2][-1] == str(binary)


def test_split_falls_back_to_objcopy_strip_unneeded(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    calls: list[list[str]] = []
    monkeypatch.setattr(symbols, "_run", calls.append)
    binary = tmp_path / "clud"
    symbols.split_elf_debug(binary, ElfTools(objcopy="llvm-objcopy", strip=None))
    assert calls[1] == ["llvm-objcopy", "--strip-unneeded", str(binary)]


def _sections(path: Path) -> str:
    return process.run(
        ["readelf", "-SW", str(path)], check=True, capture_output=True, text=True
    ).stdout


@pytest.mark.skipif(
    not IS_LINUX or not all(shutil.which(tool) for tool in ("cc", "objcopy", "strip", "readelf")),
    reason="needs a native ELF C compiler and GNU binutils (Windows cc writes built.exe, a PE)",
)
def test_split_wheel_moves_dwarf_into_the_sidecar(tmp_path: Path) -> None:
    source = tmp_path / "main.c"
    source.write_text("int main(void) { return 0; }\n")
    built = tmp_path / "built"
    process.run(["cc", "-g", "-Wl,--build-id=sha1", "-o", str(built), str(source)], check=True)
    build_id = build_ids.read_gnu_build_id(built.read_bytes())
    assert build_id is not None
    assert ".debug_info" in _sections(built)

    wheel = tmp_path / "clud-1.0-py3-none-linux_x86_64.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        for name in ("clud", "clud-shim"):
            info = zipfile.ZipInfo(f"clud-1.0.data/scripts/{name}")
            info.external_attr = 0o755 << 16
            archive.writestr(info, built.read_bytes())
        archive.writestr("clud-1.0.dist-info/RECORD", "")

    out = tmp_path / "dist-debuginfo"
    staged = symbols.split_wheel(
        wheel, "x86_64-unknown-linux-gnu", out, ElfTools(objcopy="objcopy", strip="strip")
    )
    assert staged == out / "clud-x86_64-unknown-linux-gnu.debug"
    assert ".debug_info" in _sections(staged)
    assert ".symtab" in _sections(staged)
    assert build_ids.read_gnu_build_id(staged.read_bytes()) == build_id
    release_payload.check_split(wheel, staged)
    with pytest.raises(ValueError, match="matching GNU build IDs"):
        release_payload.check_split(wheel, source)

    with zipfile.ZipFile(wheel) as archive:
        for name in ("clud", "clud-shim"):
            shipped = tmp_path / f"shipped-{name}"
            shipped.write_bytes(archive.read(f"clud-1.0.data/scripts/{name}"))
            sections = _sections(shipped)
            assert ".debug_" not in sections, name
            assert (".gnu_debuglink" in sections) == (name == "clud"), name
            assert ".symtab" not in sections, name
            if name == "clud":
                assert ".dynsym" in sections
                assert build_ids.read_gnu_build_id(shipped.read_bytes()) == build_id
            assert (archive.getinfo(f"clud-1.0.data/scripts/{name}").external_attr >> 16) & 0o111


def test_split_wheel_refuses_a_wheel_without_clud(tmp_path: Path) -> None:
    wheel = tmp_path / "x.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr("x-1.0.data/scripts/other", b"\x7fELF")
    with pytest.raises(RuntimeError, match="no clud ELF"):
        symbols.split_wheel(wheel, "x86_64-unknown-linux-gnu", tmp_path / "out")


@pytest.mark.skipif(shutil.which("zstd") is None, reason="needs zstd")
def test_pack_archives_each_target_and_lists_its_member(tmp_path: Path) -> None:
    (tmp_path / "clud-x86_64-unknown-linux-gnu.debug").write_bytes(b"x86 dwarf")
    (tmp_path / "clud-aarch64-unknown-linux-gnu.debug").write_bytes(b"arm dwarf")
    (tmp_path / "clud-x86_64-unknown-linux-musl.debug").write_bytes(b"x86 musl dwarf")
    (tmp_path / "clud-aarch64-unknown-linux-musl.debug").write_bytes(b"arm musl dwarf")
    (tmp_path / "clud-x86_64-pc-windows-msvc.pdb").write_bytes(b"pdb")
    (tmp_path / "clud-aarch64-pc-windows-msvc.pdb").write_bytes(b"arm64 pdb")
    for darwin_target in ("aarch64-apple-darwin", "x86_64-apple-darwin"):
        dsym = tmp_path / f"clud-{darwin_target}.dSYM" / "Contents"
        dsym.mkdir(parents=True)
        (dsym / "Info.plist").write_text("plist")
    (tmp_path / "BUILD-IDS.txt").write_text("ab  x86_64-unknown-linux-gnu\n")

    assert symbols.pack(tmp_path, "2.8.40") == 0

    names = sorted(path.name for path in tmp_path.iterdir())
    assert names == [
        "BUILD-IDS.txt",
        "clud-v2.8.40-aarch64-apple-darwin-symbols.tar.zst",
        "clud-v2.8.40-aarch64-pc-windows-msvc-symbols.tar.zst",
        "clud-v2.8.40-aarch64-unknown-linux-gnu-symbols.tar.zst",
        "clud-v2.8.40-aarch64-unknown-linux-musl-symbols.tar.zst",
        "clud-v2.8.40-x86_64-apple-darwin-symbols.tar.zst",
        "clud-v2.8.40-x86_64-pc-windows-msvc-symbols.tar.zst",
        "clud-v2.8.40-x86_64-unknown-linux-gnu-symbols.tar.zst",
        "clud-v2.8.40-x86_64-unknown-linux-musl-symbols.tar.zst",
    ]
    asset = tmp_path / "clud-v2.8.40-x86_64-unknown-linux-gnu-symbols.tar.zst"
    tar = tmp_path / "check.tar"
    process.run(["zstd", "-q", "-d", "-o", str(tar), str(asset)], check=True)
    with tarfile.open(tar) as archive:
        assert archive.getnames() == ["clud.debug"]
        member = archive.extractfile("clud.debug")
        assert member is not None
        assert member.read() == b"x86 dwarf"


def test_pack_fails_when_a_required_sidecar_is_missing(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    assert symbols.pack(tmp_path / "absent", "2.8.40") == 1
    err = capsys.readouterr().err
    for target in symbols.REQUIRED_TARGETS:
        assert target in err


def test_collect_native_stages_pdb_and_dsym(tmp_path: Path) -> None:
    out = tmp_path / "out"
    win = tmp_path / "target" / "x86_64-pc-windows-msvc" / "release"
    win.mkdir(parents=True)
    (win / "clud.pdb").write_bytes(b"pdb")
    mac = tmp_path / "target" / "aarch64-apple-darwin" / "release" / "clud.dSYM" / "Contents"
    mac.mkdir(parents=True)
    target_dir = tmp_path / "target"
    assert symbols.collect_native("x86_64-pc-windows-msvc", target_dir, "release", out) == (
        out / "clud-x86_64-pc-windows-msvc.pdb"
    )
    assert (
        symbols.collect_native("aarch64-apple-darwin", target_dir, "release", out)
        == out / "clud-aarch64-apple-darwin.dSYM"
    )
    assert symbols.collect_native("x86_64-apple-darwin", target_dir, "release", out) is None
    assert symbols.collect_native("x86_64-unknown-linux-gnu", target_dir, "release", out) is None


def test_macos_stripping_requires_matching_dsym(tmp_path: Path, monkeypatch) -> None:
    import struct

    def macho(uuid: bytes) -> bytes:
        header = struct.pack("<8I", 0xFEEDFACF, 0x01000007, 3, 2, 1, 24, 0, 0)
        return header + struct.pack("<II", 0x1B, 24) + uuid

    calls: list[list[str]] = []
    monkeypatch.setattr(symbols, "_run", calls.append)
    monkeypatch.setattr(shutil, "which", lambda name: name)
    wheel = tmp_path / "clud.whl"
    dsym = tmp_path / "clud.dSYM"
    dwarf = dsym / "Contents" / "Resources" / "DWARF" / "clud"
    dwarf.parent.mkdir(parents=True)
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr("clud-1.data/scripts/clud", macho(b"a" * 16))
        archive.writestr("clud-1.data/scripts/clud-webterm", macho(b"b" * 16))
        archive.writestr("clud-1.dist-info/RECORD", "")
    dwarf.write_bytes(macho(b"c" * 16))
    with pytest.raises(RuntimeError, match="UUID"):
        symbols.strip_macos_wheel(wheel, dsym)
    calls.clear()
    dwarf.write_bytes(macho(b"a" * 16))
    symbols.strip_macos_wheel(wheel, dsym)
    assert [cmd[:2] for cmd in calls] == [["llvm-strip", "-x"]] * 2
