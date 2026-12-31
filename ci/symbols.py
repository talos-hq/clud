"""Debug-symbol sidecars for release binaries (REL-009, #2995).

`[profile.release]` (Cargo.toml) links every binary with its debug info and
strips nothing at build time. This module turns that into the two things a
release ships:

- a shipped binary with no `.debug_*` data, as small as the old
  `strip = "debuginfo"` one, and
- one `clud-v<version>-<triple>-symbols.tar.zst` asset per target holding the
  debug info that was split off, listed in SHA256SUMS like every other asset.

Two halves, run in different jobs (the same split as `ci/build_ids.py`):

- `split_wheel` / `collect_native` run in the per-triple build job. On ELF the
  `clud` entry of the final wheel is split post-link -- `objcopy
  --only-keep-debug`, then `strip --strip-unneeded`, then `objcopy
  --add-gnu-debuglink` -- the carve-out forge-ci/soldr's
  `.github/scripts/stage_release_binaries.py` uses, because a `.dwp` from
  `split-debuginfo = "packed"` duplicates DWARF (soldr#3038). The debug file is
  staged as `clud-<triple>.debug` in `dist-debuginfo/`. MSVC's `clud.pdb` and
  Apple's `clud.dSYM` are staged as `clud-<triple>.pdb` / `clud-<triple>.dSYM`.
- `pack` runs in the release job, the only place every triple's staged debug
  info meets. It archives each into its `-symbols.tar.zst` asset and fails
  when a required target staged nothing: a release without its symbols is a
  broken release, not a degraded one.

Only `clud` itself gets a sidecar; the shims are stripped without one, as
before. `crates/clud-bin/src/main.rs` is the sole binary that installs the
crash reporter, and each shim shares clud-bin's whole dep tree, so their
sidecars would be ~90 MB of duplicate DWARF apiece for crashes nothing
reports.
"""

from __future__ import annotations

import argparse
import shlex
import shutil
import sys
import tarfile
import tempfile
import zipfile
from dataclasses import dataclass
from pathlib import Path

from ci import process

#: The binary that ships a sidecar, and the stem every sidecar asset carries.
BINARY = "clud"

#: Name of the split ELF debug file, both as `--add-gnu-debuglink` records it
#: and as it sits inside the archive. gdb, lldb and `clud symbols install` look
#: the debuglink name up beside the binary.
ELF_DEBUG_NAME = f"{BINARY}.debug"

#: Targets whose release must carry a sidecar (REL-009): all 6 PyPI wheel
#: targets plus both static musl binaries.
REQUIRED_TARGETS: tuple[str, ...] = (
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
)

#: Staged-file suffixes, in the order `pack` looks for them.
STAGED_SUFFIXES: tuple[str, ...] = (".debug", ".pdb", ".dSYM")


def symbols_asset_name(version: str, target: str, name: str = BINARY) -> str:
    """`<name>-v<version>-<triple>-symbols.tar.zst`, the REL-009 asset name.

    Must match `symbols_asset_name` in crates/clud-bin/src/symbols.rs.
    """
    return f"{name}-v{version}-{target}-symbols.tar.zst"


@dataclass(frozen=True)
class ElfTools:
    """The objcopy and strip used for one target's post-link split."""

    objcopy: str
    strip: str | None


def elf_tools(target: str | None) -> ElfTools:
    """Pick a target-capable objcopy, and the `strip` beside it when present.

    `strip` is resolved as the sibling of the chosen objcopy (`llvm-strip`
    beside `llvm-objcopy`, `<prefix>-strip` beside `<prefix>-objcopy`) so the
    two always read the same object format. With no sibling, `objcopy`
    performs the strip operation itself.
    """
    from ci.build_wheel import resolve_elf_objcopy

    objcopy = resolve_elf_objcopy(target)
    path = Path(objcopy)
    sibling = str(path.with_name(path.name.replace("objcopy", "strip")))
    strip = shutil.which(sibling) if sibling != objcopy else None
    return ElfTools(objcopy=objcopy, strip=strip)


def _run(argv: list[str], *, timeout: int | float = 300) -> None:
    result = process.run(argv, capture_output=True, text=True, check=False, timeout=timeout)
    if result.returncode != 0:
        detail = (result.stderr or result.stdout or "").strip()
        raise RuntimeError(f"{shlex.join(argv)} failed: {detail}")


def split_elf_debug(binary: Path, tools: ElfTools) -> Path:
    """Move ELF debug info and static symbols beside `binary`, then link them.

    Order matters: the debug file is copied out before anything is stripped,
    and the debuglink is added last because it records the CRC of the debug
    file, which must already be final. The runtime still has its dynamic symbols.
    """
    debug = binary.with_name(ELF_DEBUG_NAME)
    _run([tools.objcopy, "--only-keep-debug", str(binary), str(debug)])
    if tools.strip:
        _run([tools.strip, "--strip-unneeded", str(binary)])
    else:
        _run([tools.objcopy, "--strip-unneeded", str(binary)])
    _run(
        [
            tools.objcopy,
            "--remove-section=.gnu_debuglink",
            f"--add-gnu-debuglink={debug}",
            str(binary),
        ]
    )
    return debug


def is_wheel_binary(filename: str, name: str = BINARY) -> bool:
    """Is this wheel entry the `<name>` script itself (not a shim)?"""
    return ".data/scripts/" in filename and Path(filename).name == name


def split_wheel(wheel: Path, target: str, out_dir: Path, tools: ElfTools | None = None) -> Path:
    """Split the wheel's `clud` ELF in place and stage `clud-<triple>.debug`.

    Every other ELF script is stripped with no sidecar (see the module
    docstring). Raises when the wheel has no `clud` ELF: a Linux release
    wheel without one is already broken.
    """
    from ci.wheel_rewrite import rewrite_wheel

    with zipfile.ZipFile(wheel) as archive:
        if not any(
            is_wheel_binary(info.filename) and archive.read(info)[:4] == b"\x7fELF"
            for info in archive.infolist()
        ):
            raise RuntimeError(f"{wheel.name} has no {BINARY} ELF to split")
    tools = tools or elf_tools(target)
    out_dir.mkdir(parents=True, exist_ok=True)
    staged = out_dir / f"{BINARY}-{target}.debug"

    def transform(info: zipfile.ZipInfo, data: bytes) -> bytes:
        if ".data/scripts/" not in info.filename or data[:4] != b"\x7fELF":
            return data
        with tempfile.TemporaryDirectory(prefix="clud-symbols-") as temp_dir:
            binary = Path(temp_dir) / Path(info.filename).name
            binary.write_bytes(data)
            if is_wheel_binary(info.filename):
                debug = split_elf_debug(binary, tools)
                shutil.copyfile(debug, staged)
            elif tools.strip:
                _run([tools.strip, "--strip-unneeded", str(binary)])
            else:
                _run([tools.objcopy, "--strip-unneeded", str(binary)])
            return binary.read_bytes()

    rewrite_wheel(wheel, transform)
    print(f"debug info: {staged} ({staged.stat().st_size:,} bytes)", flush=True)
    return staged


def strip_macos_wheel(wheel: Path, dsym: Path) -> None:
    """Drop local symbols after dSYM staging and before signing the final scripts."""
    from ci.check_dist_symbols import macho_debug_sections
    from ci.sign_macos_release import is_macho, macho_uuid
    from ci.wheel_rewrite import rewrite_wheel

    dwarf = dsym / "Contents" / "Resources" / "DWARF" / BINARY
    if not dwarf.is_file() or not dwarf.stat().st_size:
        raise RuntimeError(f"missing dSYM payload: {dwarf}")
    expected_uuid = macho_uuid(dwarf.read_bytes())
    names = ["llvm-strip", *(f"llvm-strip-{version}" for version in range(24, 15, -1))]
    tool = next((path for name in names if (path := shutil.which(name))), None)
    if not tool:
        raise RuntimeError("llvm-strip required to remove local Mach-O symbols")

    def transform(info: zipfile.ZipInfo, data: bytes) -> bytes:
        if ".data/scripts/" not in info.filename or not is_macho(data):
            return data
        with tempfile.TemporaryDirectory(prefix="clud-macho-") as tmp:
            binary = Path(tmp) / "payload"
            binary.write_bytes(data)
            _run([tool, "-x", str(binary)])
            stripped = binary.read_bytes()
        if is_wheel_binary(info.filename) and macho_uuid(stripped) != expected_uuid:
            raise RuntimeError(f"{info.filename} UUID differs from {dsym.name}")
        issues = macho_debug_sections(stripped)
        if issues:
            raise RuntimeError(f"{info.filename} retained symbols: {issues}")
        return stripped

    rewrite_wheel(wheel, transform)


def split_binary(binary: Path, target: str, out_dir: Path, tools: ElfTools | None = None) -> Path:
    """Split a standalone ELF binary in place and stage `clud-<triple>.debug`.

    Used for static musl release binaries (`ci/xbuild.py::cmd_standalone`) so
    DWARF is preserved as a REL-009 sidecar rather than discarded.
    """
    from ci.check_dist_symbols import elf_debug_sections

    if binary.read_bytes()[:4] != b"\x7fELF":
        raise RuntimeError(f"{binary.name} is not an ELF binary")
    tools = tools or elf_tools(target)
    out_dir.mkdir(parents=True, exist_ok=True)
    staged = out_dir / f"{BINARY}-{target}.debug"
    with tempfile.TemporaryDirectory(prefix="clud-symbols-") as temp_dir:
        work = Path(temp_dir) / BINARY
        shutil.copyfile(binary, work)
        debug = split_elf_debug(work, tools)
        _run([tools.objcopy, "--remove-section=.debug_gdb_scripts", str(work)])
        shutil.copyfile(debug, staged)
        if issues := elf_debug_sections(work.read_bytes()):
            raise RuntimeError(f"{target} retained symbols: {issues}")
        shutil.copyfile(work, binary)
    print(f"debug info: {staged} ({staged.stat().st_size:,} bytes)", flush=True)
    return staged


def expected_staged_path(target: str, out_dir: Path) -> Path:
    """Return the staged debug-symbol path expected for `target`."""
    if "-windows-msvc" in target:
        return out_dir / f"{BINARY}-{target}.pdb"
    if target.endswith("-apple-darwin"):
        return out_dir / f"{BINARY}-{target}.dSYM"
    return out_dir / f"{BINARY}-{target}.debug"


def collect_native(target: str, target_dir: Path, profile: str, out_dir: Path) -> Path | None:
    """Stage MSVC's `clud.pdb` or Apple's `clud.dSYM` for `target`, if built.

    Returns None (and says so) when the toolchain produced none; `pack`
    decides whether that target was required.
    """
    source = target_dir / target / profile
    if "-windows-msvc" in target:
        found = source / f"{BINARY}.pdb"
        suffix = ".pdb"
    elif target.endswith("-apple-darwin"):
        found = source / f"{BINARY}.dSYM"
        suffix = ".dSYM"
    else:
        return None
    if not found.exists():
        print(f"no {found.name} under {source}", flush=True)
        return None
    out_dir.mkdir(parents=True, exist_ok=True)
    staged = out_dir / f"{BINARY}-{target}{suffix}"
    if found.is_dir():
        shutil.copytree(found, staged, dirs_exist_ok=True)
    else:
        shutil.copyfile(found, staged)
    print(f"debug info: {staged}", flush=True)
    return staged


@dataclass(frozen=True)
class Staged:
    """One target's staged debug info, found by `pack`."""

    target: str
    path: Path
    member: str


def find_staged(directory: Path) -> tuple[Staged, ...]:
    """Every `clud-<triple>.{debug,pdb,dSYM}` staged under `directory`."""
    found: list[Staged] = []
    prefix = f"{BINARY}-"
    for path in sorted(directory.iterdir()):
        for suffix in STAGED_SUFFIXES:
            if path.name.startswith(prefix) and path.name.endswith(suffix):
                target = path.name[len(prefix) : -len(suffix)]
                found.append(Staged(target, path, f"{BINARY}{suffix}"))
                break
    return tuple(found)


def write_tar_zst(source: Path, member: str, dest: Path) -> None:
    """Archive `source` (file or bundle directory) as `member` in `dest`."""
    zstd = shutil.which("zstd")
    if zstd is None:
        raise RuntimeError("zstd is required to pack symbol sidecars")
    tar_path = dest.with_suffix("")  # strip `.zst`
    with tarfile.open(tar_path, "w", format=tarfile.PAX_FORMAT) as archive:
        archive.add(source, arcname=member)
    try:
        _run([zstd, "-q", "-f", "-10", "-T0", "-o", str(dest), str(tar_path)])
    finally:
        tar_path.unlink(missing_ok=True)


def pack(directory: Path, version: str, required: tuple[str, ...] = REQUIRED_TARGETS) -> int:
    """Replace each staged debug file with its `-symbols.tar.zst` asset.

    Returns 1 when a required target staged nothing, after packing the rest.
    """
    staged = find_staged(directory) if directory.is_dir() else ()
    for item in staged:
        dest = directory / symbols_asset_name(version, item.target)
        write_tar_zst(item.path, item.member, dest)
        if item.path.is_dir():
            shutil.rmtree(item.path)
        else:
            item.path.unlink()
        print(f"symbols: {dest.name} ({dest.stat().st_size:,} bytes)", flush=True)
    missing = sorted(set(required) - {item.target for item in staged})
    for target in missing:
        print(
            f"error: release {version} has no debug-symbol sidecar for {target} (REL-009)",
            file=sys.stderr,
            flush=True,
        )
    return 1 if missing else 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="python -m ci.symbols")
    sub = parser.add_subparsers(dest="command", required=True)
    pack_parser = sub.add_parser("pack", help="Archive staged debug info as release assets.")
    pack_parser.add_argument("directory", type=Path)
    pack_parser.add_argument("--version", required=True)
    args = parser.parse_args(argv)
    return pack(args.directory, args.version)


if __name__ == "__main__":
    raise SystemExit(main())
