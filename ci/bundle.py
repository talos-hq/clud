"""Pack/unpack the CI test bundle that crosses from a build job to an exec job.

A bundle is everything an exec runner needs to test one target triple without a
Rust toolchain: the workspace binaries, every `cargo test --no-run` harness
binary, and the dev wheel.

Why a tar rather than uploading the files directly: `actions/upload-artifact`
round-trips through a zip and **drops the POSIX executable bit**. Every binary
in the bundle would arrive on the macOS/Linux exec runner as mode 0644 and fail
with EACCES. Tar preserves permissions, so the archive is the unit of transfer
and the zip is just a container. (This repo has already been bitten by exactly
this failure mode from a different direction -- see the soldr#1880 note in
.github/actions/setup-build/action.yml.)

Layout produced under `--dest` after `unpack`:

    bundle/
      manifest.json                     triple, profile, sha, harness list
      target/<profile-dir>/             CARGO_TARGET_DIR points here, so
        clud, mock-agent, ...           crates/clud-bin/tests/integration/common/mod.rs:33
        mock-agent                      resolves mock_agent_path() with no
                                        source change
      tests/                            cargo test harness binaries
      dist/                             the dev wheel (test_trampoline.py)

Design: docs/architecture/ci.md
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import sys
import tarfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import TypedDict

from ci import platforms as host_platform
from ci import process
from ci.platforms import OsFamily, is_windows_target, parse_target_os

ROOT = Path(__file__).resolve().parent.parent
DIST = ROOT / "dist"

#: Scratch root for CI staging. NOT `ROOT / "build"` -- `build` is a tracked
#: shell script at the repo root (the `bash build` entrypoint), so creating a
#: directory of that name fails with NotADirectoryError on every platform.
CI_SCRATCH = ROOT / ".ci-build"

#: Workspace binaries the test suites resolve by name. `mock-agent`,
#: `daemon-stub` and the probe binaries come from testbins/.
WORKSPACE_BINARIES = (
    # The helper names (`clud-cmd-scan`, `clud-shim`, ...) are argv[0] aliases
    # of `clud` (#1551); `ci.aliases.materialize` creates them on the exec side.
    "clud",
    "clud-ctrlc-probe",
    "daemon-stub",
    "mock-agent",
    # #1067: `crates/tap/tests/cli.rs` runs this one. Without it in the bundle
    # the harness falls back to its compile-time `CARGO_BIN_EXE_tap`, which is
    # a path on the *build* runner and does not exist on the exec runner --
    # `Spawn(NotFound)` on every lane at once.
    "tap",
)
#: Written by `ci.xbuild compile --with-tests`; the parsed `executable` fields
#: from `cargo test --no-run --message-format=json`.
HARNESS_MANIFEST = "test-harnesses.json"

ARCHIVE_NAME = "bundle.tar.gz"
ZSTD_ARCHIVE_NAME = "bundle.tar.zst"

#: Harnesses whose entire file is `#![cfg(windows)]` / `#![cfg(unix)]`. They are
#: still *built* for every target -- a fully cfg'd-out harness compiles to a
#: binary that reports zero tests -- so shipping them is pure transfer cost on a
#: bundle where each harness statically links the whole workspace. Dropping them
#: is a size optimization only: an entry listed here can never contain a test
#: that would have run on the excluded platform.
# stringly-ok: test harness file stems, an open vocabulary
WINDOWS_ONLY = ("ctrlc_windows_events", "utf8_codepage", "shift_enter_dual_reader")
# stringly-ok: test harness file stems, an open vocabulary
UNIX_ONLY = ("ctrlc_signal_kinds",)


class BundleManifest(TypedDict):
    """`manifest.json`: what the exec runner finds in the unpacked bundle."""

    target: str
    profile: str
    profile_dir: str
    sha: str
    binaries: list[str]
    harnesses: list[str]
    wheels: list[str]


def parse_manifest(text: str) -> BundleManifest:
    return json.loads(text)


def parse_harness_list(text: str) -> list[Path]:
    """Parse the `HARNESS_MANIFEST` cargo output list."""
    return [Path(raw) for raw in json.loads(text)]


def _harness_runs_on(stem: str, target: str) -> bool:
    """Whether a harness can contain runnable tests for `target`.

    Cargo appends a hash to harness filenames (`symbols-1a2b3c`), so match on
    the leading stem rather than the whole name.
    """
    name = stem.rsplit("-", 1)[0]
    if is_windows_target(target):
        return name not in UNIX_ONLY
    return name not in WINDOWS_ONLY


#: Cargo profiles whose output directory is not named after the profile.
_PROFILE_DIRS = {"dev": "debug"}


def profile_dir(profile: str) -> str:
    """Cargo writes the `dev` profile into `target/<triple>/debug`."""
    return _PROFILE_DIRS.get(profile, profile)


def target_dir(target: str, profile: str) -> Path:
    return ROOT / "target" / target / profile_dir(profile)


def _exe(name: str, target: str) -> str:
    return f"{name}.exe" if is_windows_target(target) else name


# Linux ioctl number: _IOW(0x94, 9, int) == 0x40049409 (CoW extent clone on btrfs/xfs).
_FICLONE = 0x40049409
_MAX_STRIP_WORKERS = 16
_ZSTD_COMPRESS_CMD = "zstd -q -9 --long=27 -T0"
_PIGZ_COMPRESS_CMD = "pigz -q -6"


def _try_reflink(src: Path, dst: Path) -> bool:
    """Clone `src` into `dst` copy-on-write on Linux filesystems that support FICLONE."""
    if not host_platform.is_linux():
        return False
    import fcntl

    dst.unlink(missing_ok=True)
    try:
        with src.open("rb") as src_handle, dst.open("wb") as dst_handle:
            fcntl.ioctl(dst_handle.fileno(), _FICLONE, src_handle.fileno())
    except OSError:
        dst.unlink(missing_ok=True)
        return False
    shutil.copystat(src, dst)
    return True


def _copy(src: Path, dst: Path) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    if not _try_reflink(src, dst):
        shutil.copy2(src, dst)
    if host_platform.is_posix():
        dst.chmod(dst.stat().st_mode | 0o111)


def _staged_binaries(staging: Path) -> list[Path]:
    candidates = [
        *sorted((staging / "target").rglob("*")),
        *sorted((staging / "tests").rglob("*")),
    ]
    return [path for path in candidates if path.is_file()]


def _strip_workers(count: int) -> int:
    return max(1, min(count, os.cpu_count() or 1, _MAX_STRIP_WORKERS))


def _strip_in_parallel(binaries: list[Path], target: str) -> None:
    from ci.build_wheel import strip_elf_debug

    workers = _strip_workers(len(binaries))
    with ThreadPoolExecutor(max_workers=workers) as pool:
        futures = [pool.submit(strip_elf_debug, path, target) for path in binaries]
        try:
            for future in futures:
                future.result()
        except BaseException:
            for pending in futures:
                pending.cancel()
            raise


def _strip_debug(staging: Path, target: str) -> None:
    """Drop DWARF from the staged Linux binaries (#2066).

    Even at `debug = "line-tables-only"` about two thirds of each ELF is
    `.debug_*`: stripping took the measured bundle from 273 MB to 125 MB, and
    the exec runner downloads it on the build -> unit critical path. Panic
    messages keep `file:line` (from `Location`, not DWARF); only symbolized
    backtrace lines are lost. Windows and macOS keep debug info in sidecars,
    so only Linux is stripped. Resolve a target-capable ELF editor, as wheel
    staging does: host GNU strip cannot read ARM binaries and leaves them
    above the installer's bounded executable size. Failed stripping is fatal.
    """
    if parse_target_os(target) is not OsFamily.LINUX:
        return
    binaries = _staged_binaries(staging)
    if binaries:
        _strip_in_parallel(binaries, target)


def stage(target: str, profile: str, dest: Path) -> int:  # noqa: C901
    """Stage a ready-to-run bundle directory without compressing or uploading it."""
    built = target_dir(target, profile)
    if not built.is_dir():
        print(f"no build output at {built}", file=sys.stderr)
        return 1

    if dest.exists():
        shutil.rmtree(dest)
    out_bin = dest / "target" / profile_dir(profile)
    out_bin.mkdir(parents=True)

    missing: list[str] = []
    for name in WORKSPACE_BINARIES:
        src = built / _exe(name, target)
        if src.is_file():
            _copy(src, out_bin / src.name)
        else:
            missing.append(name)
    if missing:
        # Hard failure, not a warning: a missing binary degrades into the exec
        # runner's poisoned-cargo error much later, in a job that is expensive
        # to reach and confusing to read.
        print(f"missing workspace binaries in {built}: {', '.join(missing)}", file=sys.stderr)
        return 1

    harness_list = built.parent / HARNESS_MANIFEST
    harnesses: list[str] = []
    skipped: list[str] = []
    if harness_list.is_file():
        for src in parse_harness_list(harness_list.read_text(encoding="utf-8")):
            if not src.is_file():
                continue
            if not _harness_runs_on(src.stem, target):
                skipped.append(src.name)
                continue
            _copy(src, dest / "tests" / src.name)
            harnesses.append(src.name)
    if skipped:
        # Never silent: a bundle that quietly omits a harness reads as "all
        # tests passed" when they were not shipped.
        print(f"skipped {len(skipped)} platform-excluded harnesses: {', '.join(sorted(skipped))}")

    wheels = sorted(DIST.glob("clud-*.whl"))
    for wheel in wheels:
        _copy(wheel, dest / "dist" / wheel.name)

    manifest: BundleManifest = {
        "target": target,
        "profile": profile,
        "profile_dir": profile_dir(profile),
        "sha": os.environ.get("GITHUB_SHA", ""),
        "binaries": [_exe(name, target) for name in WORKSPACE_BINARIES],
        "harnesses": sorted(harnesses),
        "wheels": [wheel.name for wheel in wheels],
    }
    (dest / "manifest.json").write_text(json.dumps(manifest, indent=2), encoding="utf-8")
    _strip_debug(dest, target)
    print(f"staged {dest} for {target} ({len(harnesses)} harnesses)")
    return 0


def pack(target: str, profile: str, dest: Path, *, prefer_zstd: bool = True) -> int:
    staging = CI_SCRATCH / f"bundle-{target}"
    rc = stage(target, profile, staging)
    if rc != 0:
        return rc

    dest.mkdir(parents=True, exist_ok=True)
    archive = _write_archive(staging, dest, prefer_zstd=prefer_zstd)

    manifest = parse_manifest((staging / "manifest.json").read_text(encoding="utf-8"))
    size_mb = archive.stat().st_size / (1024 * 1024)
    print(f"packed {archive} ({size_mb:.1f} MiB, {len(manifest['harnesses'])} harnesses)")
    return 0


def _gnu_tar() -> str | None:
    """Return the `tar` binary on POSIX when it is GNU tar (supports `-I`)."""
    if not host_platform.is_posix():
        return None
    tar_bin = shutil.which("tar")
    if not tar_bin:
        return None
    result = process.run(
        [tar_bin, "--version"], capture_output=True, text=True, check=False, timeout=30
    )
    return tar_bin if result.returncode == 0 and "GNU tar" in (result.stdout or "") else None


def _write_zstd_archive(staging: Path, dest: Path) -> Path:
    archive = dest / ZSTD_ARCHIVE_NAME
    with TemporaryDirectory(dir=dest) as scratch:
        compressed = Path(scratch) / ZSTD_ARCHIVE_NAME
        tar_bin = _gnu_tar()
        if tar_bin:
            process.run(
                [
                    tar_bin,
                    "-C",
                    str(staging),
                    "-I",
                    _ZSTD_COMPRESS_CMD,
                    "-cf",
                    str(compressed),
                    ".",
                ],
                check=True,
                timeout=600,
            )
        else:
            raw = Path(scratch) / "bundle.tar"
            with tarfile.open(raw, "w:") as tar:
                tar.add(staging, arcname=".")
            process.run(
                ["zstd", "-q", "-9", "--long=27", "-T0", str(raw), "-o", str(compressed)],
                check=True,
                timeout=600,
            )
        compressed.replace(archive)
    (dest / ARCHIVE_NAME).unlink(missing_ok=True)
    return archive


def _write_gzip_archive(staging: Path, dest: Path) -> Path:
    archive = dest / ARCHIVE_NAME
    if shutil.which("pigz"):
        with TemporaryDirectory(dir=dest) as scratch:
            compressed = Path(scratch) / ARCHIVE_NAME
            tar_bin = _gnu_tar()
            if tar_bin:
                process.run(
                    [
                        tar_bin,
                        "-C",
                        str(staging),
                        "-I",
                        _PIGZ_COMPRESS_CMD,
                        "-cf",
                        str(compressed),
                        ".",
                    ],
                    check=True,
                    timeout=600,
                )
            else:
                raw = Path(scratch) / "bundle.tar"
                with tarfile.open(raw, "w:") as tar:
                    tar.add(staging, arcname=".")
                process.run(["pigz", "-q", "-6", str(raw)], check=True, timeout=600)
                Path(f"{raw}.gz").replace(compressed)
            compressed.replace(archive)
    else:
        # Level 6 shrinks cross-target bundles substantially on bandwidth-bound uplinks.
        with tarfile.open(archive, "w:gz", compresslevel=6) as tar:
            tar.add(staging, arcname=".")
    (dest / ZSTD_ARCHIVE_NAME).unlink(missing_ok=True)
    return archive


def _write_archive(staging: Path, dest: Path, *, prefer_zstd: bool) -> Path:
    """Keep long-distance matches across related binaries on slow uplinks."""
    if prefer_zstd and shutil.which("zstd"):
        return _write_zstd_archive(staging, dest)
    return _write_gzip_archive(staging, dest)


def _extract_archive(archive: Path, dest: Path) -> None:
    with tarfile.open(archive, "r:*") as tar:
        # Keep the same safe extraction filter for both encodings.
        tar.extractall(dest, filter="data")  # wheel-write-lint: allow (tar bundle, not a wheel)


def unpack(archive_dir: Path, dest: Path) -> int:
    archive = archive_dir / ZSTD_ARCHIVE_NAME
    if not archive.is_file():
        archive = archive_dir / ARCHIVE_NAME
    if not archive.is_file():
        print(f"no bundle archive at {archive}", file=sys.stderr)
        return 1
    dest.mkdir(parents=True, exist_ok=True)
    if archive.name == ZSTD_ARCHIVE_NAME:
        if not shutil.which("zstd"):
            print(f"cannot unpack {archive}: zstd is required on the test runner", file=sys.stderr)
            return 1
        with TemporaryDirectory(dir=dest.parent) as scratch:
            raw = Path(scratch) / "bundle.tar"
            process.run(["zstd", "-dq", str(archive), "-o", str(raw)], check=True, timeout=600)
            _extract_archive(raw, dest)
    else:
        _extract_archive(archive, dest)
    manifest = parse_manifest((dest / "manifest.json").read_text(encoding="utf-8"))
    print(f"unpacked bundle for {manifest['target']} ({len(manifest['harnesses'])} harnesses)")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Pack/unpack a CI test bundle")
    sub = parser.add_subparsers(dest="command", required=True)

    stage_parser = sub.add_parser("stage")
    stage_parser.add_argument("--target", required=True)
    stage_parser.add_argument("--profile", default="dev")
    stage_parser.add_argument("--dest", type=Path, required=True)

    pack_parser = sub.add_parser("pack")
    pack_parser.add_argument("--target", required=True)
    pack_parser.add_argument("--profile", default="dev")
    pack_parser.add_argument("--dest", type=Path, required=True)
    pack_parser.add_argument("--prefer-zstd", action="store_true", default=True)

    unpack_parser = sub.add_parser("unpack")
    unpack_parser.add_argument("--archive-dir", type=Path, required=True)
    unpack_parser.add_argument("--dest", type=Path, required=True)

    args = parser.parse_args(argv)
    if args.command == "stage":
        return stage(args.target, args.profile, args.dest)
    if args.command == "pack":
        return pack(args.target, args.profile, args.dest, prefer_zstd=args.prefer_zstd)
    return unpack(args.archive_dir, args.dest)


if __name__ == "__main__":
    sys.exit(main())
