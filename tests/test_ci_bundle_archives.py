"""Exercise the actual archive formats that cross CI runner boundaries."""

import shutil
import stat
from pathlib import Path

import pytest

from ci import bundle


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
