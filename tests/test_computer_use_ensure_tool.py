"""Unit tests for the bundled uv Python tool computer_use/ensure.py."""

from __future__ import annotations

import hashlib
import importlib.util
import io
import json
import sys
import tarfile
from pathlib import Path
from zipfile import ZipFile

import pytest

TOOL_PATH = (
    Path(__file__).resolve().parents[1]
    / "crates"
    / "clud-bin"
    / "assets"
    / "tools"
    / "computer_use"
    / "ensure.py"
)


def _load_tool():
    spec = importlib.util.spec_from_file_location("clud_computer_use_ensure", TOOL_PATH)
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def _make_targz(entries: dict[str, bytes]) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tar:
        for name, data in entries.items():
            info = tarfile.TarInfo(name=name)
            info.size = len(data)
            info.mode = 0o755
            tar.addfile(info, io.BytesIO(data))
    return buf.getvalue()


def _make_zip(entries: dict[str, bytes]) -> bytes:
    buf = io.BytesIO()
    with ZipFile(buf, "w") as zf:
        for name, data in entries.items():
            zf.writestr(name, data)
    return buf.getvalue()


def _sample_catalog(tool, version: str, archive_bytes: bytes):
    sha = hashlib.sha256(archive_bytes).hexdigest()
    base = f"https://github.com/talos-hq/computer-use/releases/download/computer-use-v{version}"
    document = {
        "$schema": "https://zackees.github.io/manifest.json/v1/manifest.schema.json",
        "kind": "Catalog",
        "schema_version": 1,
        "tool": "computer-use",
        "online_url": "https://talos-hq.github.io/computer-use/install/manifest.json",
        "channels": {"latest-stable": version},
        "releases": [
            {
                "version": version,
                "published_at": "2026-11-22T23:04:40Z",
                "platforms": [
                    {
                        "platform": {"os": "linux", "arch": "x86_64", "libc": "glibc"},
                        "asset": {
                            "filename": f"computer-use-{version}-linux-x86_64.tar.gz",
                            "media_type": "application/gzip",
                            "size_bytes": len(archive_bytes),
                            "sha256": sha,
                            "urls": [f"{base}/computer-use-{version}-linux-x86_64.tar.gz"],
                        },
                    },
                    {
                        "platform": {"os": "darwin", "arch": "universal"},
                        "asset": {
                            "filename": f"computer-use-{version}-darwin-universal.tar.gz",
                            "media_type": "application/gzip",
                            "size_bytes": len(archive_bytes),
                            "sha256": sha,
                            "urls": [f"{base}/computer-use-{version}-darwin-universal.tar.gz"],
                        },
                    },
                    {
                        "platform": {"os": "windows", "arch": "x86_64"},
                        "asset": {
                            "filename": f"computer-use-{version}-windows-x86_64.zip",
                            "media_type": "application/zip",
                            "size_bytes": len(archive_bytes),
                            "sha256": sha,
                            "urls": [f"{base}/computer-use-{version}-windows-x86_64.zip"],
                        },
                    },
                ],
            }
        ],
    }
    return tool.parse_catalog(json.dumps(document))


def _linux_host(tool):
    return tool.HostSpec(tool.OsName.LINUX, tool.Arch.X86_64, "linux-x64", "cua-driver")


def test_resolve_and_install_tar_and_offline_reuse(tmp_path: Path, monkeypatch) -> None:
    tool = _load_tool()
    monkeypatch.delenv("CLUD_CUA_DRIVER", raising=False)
    archive = _make_targz({"computer-use-0.57.2-linux-x86_64/cua-driver": b"#!/bin/sh\necho ok\n"})
    catalog = _sample_catalog(tool, "0.57.2", archive)

    spec = tool.resolve_catalog_asset(catalog, _linux_host(tool))
    assert spec.record.version == "0.57.2"
    assert spec.asset.filename == "computer-use-0.57.2-linux-x86_64.tar.gz"

    driver = tool.install_from_spec(tmp_path, spec, fetch_archive=lambda _: archive)
    assert driver.is_file()
    assert driver.read_bytes() == b"#!/bin/sh\necho ok\n"
    assert tool.active_state_path(tmp_path).is_file()

    # Offline reuse finds the same verified binary without fetching.
    found = tool.resolve_existing(tmp_path, "linux-x64")
    assert found == tool.ResolvedDriver(driver, tool.DriverSource.MANAGED, "0.57.2")

    # Removing active.json still finds the verified managed copy via .clud-pin scan.
    tool.active_state_path(tmp_path).unlink()
    assert tool.resolve_existing(tmp_path, "linux-x64", "cua-driver") == tool.ResolvedDriver(
        driver,
        tool.DriverSource.MANAGED,
        "0.57.2",
    )

    # Tampering invalidates the managed copy.
    driver.write_bytes(b"tampered")
    assert tool.resolve_existing(tmp_path, "linux-x64", "cua-driver") is None


def test_darwin_universal_fallback_and_zip_unpack(tmp_path: Path) -> None:
    tool = _load_tool()
    win_zip = _make_zip({"cua-driver.exe": b"MZstub"})
    catalog = _sample_catalog(tool, "0.57.2", win_zip)

    mac = tool.resolve_catalog_asset(
        catalog,
        tool.HostSpec(
            tool.OsName.DARWIN,
            tool.Arch.AARCH64,
            "darwin-arm64",
            "ComputerUse.app/Contents/MacOS/cua-driver",
        ),
    )
    assert mac.asset.filename == "computer-use-0.57.2-darwin-universal.tar.gz"

    win = tool.resolve_catalog_asset(
        catalog,
        tool.HostSpec(tool.OsName.WINDOWS, tool.Arch.X86_64, "win32-x64", "cua-driver.exe"),
    )
    exe = tool.install_from_spec(tmp_path, win, fetch_archive=lambda _: win_zip)
    assert exe.read_bytes() == b"MZstub"
    active = json.loads(tool.active_state_path(tmp_path).read_text(encoding="utf-8"))
    assert active["target"] == "win32-x64"
    assert active["version"] == "0.57.2"


def test_digest_mismatch_refuses_unpack(tmp_path: Path) -> None:
    tool = _load_tool()
    archive = _make_targz({"cua-driver": b"good"})
    catalog = _sample_catalog(tool, "0.57.2", archive)
    spec = tool.resolve_catalog_asset(catalog, _linux_host(tool))

    bad = bytearray(archive)
    bad[-1] ^= 0xFF
    with pytest.raises(RuntimeError, match="SHA-256 mismatch"):
        tool.install_from_spec(tmp_path, spec, fetch_archive=lambda _: bytes(bad))
    assert not tool.managed_dir(tmp_path, "0.57.2", spec.record.sha256).exists()
