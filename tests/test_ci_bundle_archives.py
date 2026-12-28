"""Exercise the actual archive formats that cross CI runner boundaries."""

import shutil
import stat
import threading
from dataclasses import dataclass
from pathlib import Path

import pytest

from ci import build_wheel, bundle
from ci.platforms import IS_LINUX, IS_WINDOWS


@pytest.mark.parametrize("mode", ["gzip", "zstd", "fallback"])
def test_bundle_archive_round_trip(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, mode: str
) -> None:
    if mode == "zstd" and not shutil.which("zstd"):
        pytest.skip("zstd is not installed")
    if mode == "fallback":
        monkeypatch.setattr(bundle.shutil, "which", lambda _cmd: None)
    staging = tmp_path / "staging"
    staging.mkdir()
    (staging / "manifest.json").write_text(
        '{"target":"x86_64-unknown-linux-gnu","harnesses":[]}', encoding="utf-8"
    )
    executable = staging / "clud"
    executable.write_bytes(b"some executable bytes")
    executable.chmod(0o755)
    archives = tmp_path / "archives"
    archives.mkdir()
    archive = bundle._write_archive(staging, archives, prefer_zstd=mode != "gzip")
    expected_name = bundle.ZSTD_ARCHIVE_NAME if mode == "zstd" else bundle.ARCHIVE_NAME
    assert archive.name == expected_name

    extracted = tmp_path / "extracted"
    assert bundle.unpack(archives, extracted) == 0
    result = extracted / executable.name
    assert result.read_bytes() == executable.read_bytes()
    assert stat.S_IMODE(result.stat().st_mode) == stat.S_IMODE(executable.stat().st_mode)


def test_bundle_zstd_streams_via_gnu_tar_without_intermediate_tar(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    if not shutil.which("zstd") or not bundle._gnu_tar():
        pytest.skip("requires GNU tar and zstd")

    staging = tmp_path / "staging"
    staging.mkdir()
    (staging / "manifest.json").write_text(
        '{"target":"x86_64-pc-windows-msvc","harnesses":[]}', encoding="utf-8"
    )
    (staging / "clud.exe").write_bytes(b"MZ" + b"payload" * 1024)
    archives = tmp_path / "archives"
    archives.mkdir()

    seen_commands: list[list[str]] = []
    real_run = bundle.process.run

    def record_run(cmd: list[str], *args, **kwargs):
        seen_commands.append(list(cmd))
        return real_run(cmd, *args, **kwargs)

    def fail_tarfile_open(*_args, **_kwargs):
        raise AssertionError("GNU tar streaming must not write an intermediate bundle.tar")

    monkeypatch.setattr(bundle.process, "run", record_run)
    monkeypatch.setattr(bundle.tarfile, "open", fail_tarfile_open)

    archive = bundle._write_archive(staging, archives, prefer_zstd=True)
    assert archive.name == bundle.ZSTD_ARCHIVE_NAME
    assert any("-I" in cmd and bundle._ZSTD_COMPRESS_CMD in cmd for cmd in seen_commands), (
        f"expected streaming GNU tar command, got {seen_commands!r}"
    )

    monkeypatch.undo()
    extracted = tmp_path / "extracted"
    assert bundle.unpack(archives, extracted) == 0
    assert (extracted / "clud.exe").read_bytes() == (staging / "clud.exe").read_bytes()


def test_bundle_zstd_falls_back_when_gnu_tar_unavailable(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    if not shutil.which("zstd"):
        pytest.skip("zstd is not installed")

    staging = tmp_path / "staging"
    staging.mkdir()
    (staging / "manifest.json").write_text(
        '{"target":"x86_64-unknown-linux-gnu","harnesses":[]}', encoding="utf-8"
    )
    (staging / "clud").write_bytes(b"elf-bytes")
    archives = tmp_path / "archives"
    archives.mkdir()

    seen_commands: list[list[str]] = []
    real_run = bundle.process.run

    def record_run(cmd: list[str], *args, **kwargs):
        seen_commands.append(list(cmd))
        return real_run(cmd, *args, **kwargs)

    monkeypatch.setattr(bundle, "_gnu_tar", lambda: None)
    monkeypatch.setattr(bundle.process, "run", record_run)

    archive = bundle._write_archive(staging, archives, prefer_zstd=True)
    assert archive.name == bundle.ZSTD_ARCHIVE_NAME
    assert any(cmd[:5] == ["zstd", "-q", "-9", "--long=27", "-T0"] for cmd in seen_commands), (
        f"expected zstd -9 --long=27 -T0 fallback, got {seen_commands!r}"
    )

    extracted = tmp_path / "extracted"
    assert bundle.unpack(archives, extracted) == 0
    assert (extracted / "clud").read_bytes() == b"elf-bytes"


def test_copy_prefers_reflink_and_falls_back_to_copy2(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    src = tmp_path / "src-bin"
    src.write_bytes(b"binary-content")
    src.chmod(0o644)

    @dataclass(frozen=True)
    class _CopyCall:
        source: Path
        dest: Path

    real_copy2 = shutil.copy2
    copy2_calls: list[_CopyCall] = []

    def fake_reflink(source: Path, dest: Path) -> bool:
        dest.write_bytes(source.read_bytes())
        return True

    def unexpected_copy2(source: Path, dest: Path) -> None:
        copy2_calls.append(_CopyCall(source, dest))

    monkeypatch.setattr(bundle, "_try_reflink", fake_reflink)
    monkeypatch.setattr(bundle.shutil, "copy2", unexpected_copy2)

    dst_reflink = tmp_path / "out" / "reflinked"
    bundle._copy(src, dst_reflink)
    assert not copy2_calls
    assert dst_reflink.read_bytes() == b"binary-content"
    if not IS_WINDOWS:
        assert dst_reflink.stat().st_mode & 0o111 == 0o111

    monkeypatch.setattr(bundle, "_try_reflink", lambda _src, _dst: False)
    monkeypatch.setattr(bundle.shutil, "copy2", real_copy2)

    dst_fallback = tmp_path / "out" / "copied"
    bundle._copy(src, dst_fallback)
    assert dst_fallback.read_bytes() == b"binary-content"
    if not IS_WINDOWS:
        assert dst_fallback.stat().st_mode & 0o111 == 0o111


def test_try_reflink_cleans_partial_destination_on_ioctl_error(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    if not IS_LINUX:
        pytest.skip("Linux FICLONE ioctl path")
    import errno
    import fcntl

    src = tmp_path / "src"
    src.write_bytes(b"payload")
    dst = tmp_path / "dst"

    def fail_ioctl(*_args, **_kwargs):
        raise OSError(errno.EOPNOTSUPP, "reflink unsupported")

    monkeypatch.setattr(fcntl, "ioctl", fail_ioctl)
    assert bundle._try_reflink(src, dst) is False
    assert not dst.exists()


def test_strip_debug_runs_in_parallel_and_propagates_errors(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    staging = tmp_path / "staging"
    (staging / "target" / "debug").mkdir(parents=True)
    (staging / "tests").mkdir(parents=True)
    paths = [
        staging / "target" / "debug" / "clud",
        staging / "tests" / "harness-a",
        staging / "tests" / "harness-b",
    ]
    for path in paths:
        path.write_bytes(b"elf")

    barrier = threading.Barrier(2, timeout=5.0)
    stripped: list[str] = []
    lock = threading.Lock()

    def parallel_strip(path: Path, target: str) -> None:
        assert target == "x86_64-unknown-linux-gnu"
        if path.name in {"clud", "harness-a"}:
            barrier.wait()
        with lock:
            stripped.append(path.name)

    monkeypatch.setattr(bundle, "_strip_workers", lambda count: min(count, 3))
    monkeypatch.setattr(build_wheel, "strip_elf_debug", parallel_strip)

    bundle._strip_debug(staging, "x86_64-unknown-linux-gnu")
    assert sorted(stripped) == ["clud", "harness-a", "harness-b"]

    # Non-Linux targets skip stripping completely.
    called_for_windows: list[Path] = []
    monkeypatch.setattr(
        build_wheel, "strip_elf_debug", lambda path, _target: called_for_windows.append(path)
    )
    bundle._strip_debug(staging, "x86_64-pc-windows-msvc")
    assert not called_for_windows

    # Errors are propagated deterministically.
    def failing_strip(path: Path, _target: str) -> None:
        if path.name == "harness-a":
            raise RuntimeError("boom harness-a")

    monkeypatch.setattr(build_wheel, "strip_elf_debug", failing_strip)
    with pytest.raises(RuntimeError, match="boom harness-a"):
        bundle._strip_debug(staging, "x86_64-unknown-linux-gnu")


def test_bundle_stage_builds_runnable_layout_without_archiving(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    target = "x86_64-unknown-linux-gnu"
    built = tmp_path / "target" / target / "debug"
    built.mkdir(parents=True)
    for name in bundle.WORKSPACE_BINARIES:
        binary = built / name
        binary.write_bytes(f"bin:{name}".encode())
        binary.chmod(0o644)

    harness = built / "deps" / "clud-123456"
    harness.parent.mkdir(parents=True)
    harness.write_bytes(b"harness")
    (built.parent / bundle.HARNESS_MANIFEST).write_text(
        f'["{harness.as_posix()}"]', encoding="utf-8"
    )

    dist = tmp_path / "dist"
    dist.mkdir()
    wheel = dist / "clud-0.0.0-py3-none-any.whl"
    wheel.write_bytes(b"wheel")

    monkeypatch.setattr(bundle, "ROOT", tmp_path)
    monkeypatch.setattr(bundle, "DIST", dist)
    monkeypatch.setattr(bundle, "_strip_debug", lambda _staging, _target: None)

    dest = tmp_path / "bundle"
    assert bundle.main(["stage", "--target", target, "--profile", "dev", "--dest", str(dest)]) == 0
    assert (dest / "manifest.json").is_file()
    assert (dest / "target" / "debug" / "clud").read_bytes() == b"bin:clud"
    assert (dest / "tests" / harness.name).read_bytes() == b"harness"
    assert (dest / "dist" / wheel.name).read_bytes() == b"wheel"
    assert not (dest / bundle.ARCHIVE_NAME).exists()
    assert not (dest / bundle.ZSTD_ARCHIVE_NAME).exists()
