"""Tests for full-package releases/manifest.json and releases/index.html generation."""

from __future__ import annotations

import hashlib
import json
import struct
from dataclasses import dataclass
from io import BytesIO
from pathlib import Path
from zipfile import ZipFile

import pytest

from ci.ci_types import StrBytesMap
from installer import verify_site
from installer.catalog import TARGETS
from installer.releases_manifest import (
    RELEASES_MANIFEST_URL,
    PackageKind,
    ReleasesManifestWire,
    classify_asset,
    parse_verified_packages,
    releases_manifest_from_releases,
    render_releases_page,
)
from installer.site import build_site, download_path, published_paths, select_native_downloads
from installer.wire import CatalogWire, GithubRelease, parse_github_release


def _wheel(executable: str, data: bytes) -> bytes:
    output = BytesIO()
    with ZipFile(output, "w") as archive:
        archive.writestr(f"clud-2.8.77.data/scripts/{executable}", data)
    return output.getvalue()


def _pe(machine: int) -> bytes:
    payload = bytearray(160)
    payload[:2] = b"MZ"
    struct.pack_into("<I", payload, 0x3C, 128)
    payload[128:132] = b"PE\0\0"
    struct.pack_into("<H", payload, 132, machine)
    return bytes(payload)


def _elf_static(machine: int) -> bytes:
    payload = bytearray(128)
    payload[:6] = b"\x7fELF\x02\x01"
    struct.pack_into("<H", payload, 16, 2)
    struct.pack_into("<H", payload, 18, machine)
    struct.pack_into("<Q", payload, 32, 64)
    struct.pack_into("<HH", payload, 54, 56, 1)
    struct.pack_into("<I", payload, 64, 1)  # PT_LOAD
    return bytes(payload)


def _fat_macho() -> bytes:
    header = bytearray(8 + 20 * 2)
    header[:4] = b"\xca\xfe\xba\xbe"
    struct.pack_into(">I", header, 4, 2)
    slice_x64 = b"\xcf\xfa\xed\xfe" + struct.pack("<I", 0x01000007) + b"\0" * 24
    slice_arm = b"\xcf\xfa\xed\xfe" + struct.pack("<I", 0x0100000C) + b"\0" * 24
    off1 = len(header)
    off2 = off1 + len(slice_x64)
    struct.pack_into(">iiIII", header, 8, 0x01000007, 0, off1, len(slice_x64), 12)
    struct.pack_into(">iiIII", header, 28, 0x0100000C, 0, off2, len(slice_arm), 12)
    return bytes(header) + slice_x64 + slice_arm


def _udif_dmg() -> bytes:
    return b"dmg-body" + b"koly" + b"\0" * 508


def _asset(tag: str, name: str, payload: bytes) -> dict:
    return {
        "name": name,
        "browser_download_url": f"https://github.com/talos-hq/clud/releases/download/{tag}/{name}",
        "digest": "sha256:" + hashlib.sha256(payload).hexdigest(),
        "size": len(payload),
    }


@dataclass(frozen=True)
class _FullRelease:
    release: dict
    url_map: StrBytesMap


def _parsed(*releases: dict) -> list[GithubRelease]:
    return [parse_github_release(release) for release in releases]


def _full_release(tag: str) -> _FullRelease:
    ver = tag.removeprefix("v")
    blobs: dict[str, bytes] = {
        f"clud-{ver}-x86_64-pc-windows-msvc.exe": _pe(0x8664),
        f"clud-{ver}-aarch64-pc-windows-msvc.exe": _pe(0xAA64),
        f"clud-{ver}-universal-apple-darwin": _fat_macho(),
        f"clud-{ver}-macos.dmg": _udif_dmg(),
        f"clud-{ver}-x86_64-unknown-linux-musl": _elf_static(62),
        f"clud-{ver}-aarch64-unknown-linux-musl": _elf_static(183),
        f"clud-{ver}.tar.gz": b"sdist-tarball",
        "SHA256SUMS": b"0" * 64 + b"  clud\n",
        "BUILD-IDS.txt": b"abc123\n",
        f"clud-v{ver}-x86_64-pc-windows-msvc-symbols.tar.zst": b"symbols-bytes",
        "installer-candidate-manifest.json": b"{}",
    }
    for wheel_platform, (_os, _arch, exe) in TARGETS.items():
        data = b"MZstub" if exe.endswith(".exe") else b"\xcf\xfa\xed\xfestub"
        if _os == "linux":
            data = b"\x7fELFstub"
        blobs[f"clud-{ver}-py3-none-{wheel_platform}.whl"] = _wheel(exe, data)
    assets = [_asset(tag, name, payload) for name, payload in blobs.items()]
    url_map = StrBytesMap({a["browser_download_url"]: blobs[a["name"]] for a in assets})
    rel = {
        "tag_name": tag,
        "published_at": "2026-12-02T16:02:07Z",
        "html_url": f"https://github.com/talos-hq/clud/releases/tag/{tag}",
        "draft": False,
        "prerelease": False,
        "assets": assets,
    }
    return _FullRelease(rel, url_map)


def _site_manifest(
    catalog: CatalogWire, releases: list[GithubRelease], blobs: dict[str, bytes]
) -> ReleasesManifestWire:
    """The releases manifest `build_site` publishes next to `catalog`."""
    return releases_manifest_from_releases(
        releases,
        catalog["channels"]["latest-stable"],
        lambda url: blobs[url],
        same_origin_downloads={
            row.filename: download_path(row) for row in select_native_downloads(catalog)
        },
    )


def test_classify_asset_covers_all_package_types() -> None:
    ver = "2.8.77"
    assert (
        classify_asset(f"clud-{ver}-x86_64-pc-windows-msvc.exe", ver).kind
        is PackageKind.NATIVE_BINARY
    )
    uni = classify_asset(f"clud-{ver}-universal-apple-darwin", ver)
    assert (uni.kind, uni.os, uni.arch, uni.variant) == (
        PackageKind.NATIVE_BINARY,
        "darwin",
        "universal",
        "universal",
    )
    dmg = classify_asset(f"clud-{ver}-macos.dmg", ver)
    assert (dmg.kind, dmg.os, dmg.arch) == (PackageKind.INSTALLER, "darwin", "universal")
    whl = classify_asset(f"clud-{ver}-py3-none-win_amd64.whl", ver)
    assert (whl.kind, whl.os, whl.arch) == (PackageKind.WHEEL, "windows", "x86_64")
    assert classify_asset(f"clud-{ver}.tar.gz", ver).kind is PackageKind.SDIST
    assert classify_asset("SHA256SUMS", ver).kind is PackageKind.CHECKSUMS
    assert classify_asset("BUILD-IDS.txt", ver).kind is PackageKind.METADATA
    assert classify_asset("installer-candidate-manifest.json", ver).kind is PackageKind.CATALOG
    sym = classify_asset(f"clud-v{ver}-aarch64-apple-darwin-symbols.tar.zst", ver)
    assert (sym.kind, sym.os, sym.arch) == (PackageKind.SYMBOLS, "darwin", "aarch64")


def test_build_site_publishes_full_releases_manifest_and_history(tmp_path: Path) -> None:
    new = _full_release("2.8.77")
    old = _full_release("v2.8.65")
    pre = _full_release("2.8.78")
    pre.release["prerelease"] = True
    blobs = {**old.url_map, **new.url_map, **pre.url_map}

    build_site(tmp_path, _parsed(pre.release, new.release, old.release), lambda url: blobs[url])

    assert verify_site.verify(tmp_path) == "2.8.77"
    assert "releases/manifest.json" in published_paths()
    assert "releases/index.html" in published_paths()

    manifest = json.loads((tmp_path / "releases" / "manifest.json").read_text(encoding="utf-8"))
    assert manifest["kind"] == "ReleaseCatalog"
    assert manifest["schema_version"] == 1
    assert manifest["online_url"] == RELEASES_MANIFEST_URL
    assert manifest["channels"] == {"latest-stable": "2.8.77"}
    assert [r["version"] for r in manifest["releases"]] == ["2.8.77", "2.8.65"]
    assert [r["tag"] for r in manifest["releases"]] == ["2.8.77", "v2.8.65"]

    latest_pkgs = {pkg["name"]: pkg for pkg in manifest["releases"][0]["packages"]}
    assert "clud-2.8.77-universal-apple-darwin" in latest_pkgs
    assert latest_pkgs["clud-2.8.77-universal-apple-darwin"]["arch"] == "universal"
    assert "clud-2.8.77-macos.dmg" in latest_pkgs
    assert "clud-2.8.77-py3-none-win_amd64.whl" in latest_pkgs
    assert "clud-2.8.77.tar.gz" in latest_pkgs
    assert "SHA256SUMS" in latest_pkgs
    assert (
        latest_pkgs["clud-2.8.77-x86_64-pc-windows-msvc.exe"]["pages_url"]
        == "https://talos-hq.github.io/clud/downloads/windows/x86_64/clud-2.8.77-x86_64-pc-windows-msvc.exe"
    )

    page = (tmp_path / "releases" / "index.html").read_text(encoding="utf-8")
    assert "Latest stable release: v2.8.77" in page
    assert "clud-2.8.77-universal-apple-darwin" in page
    assert "clud-2.8.77-macos.dmg" in page
    assert "clud-2.8.77-py3-none-win_amd64.whl" in page
    assert "clud-2.8.77.tar.gz" in page
    assert "Historical releases (1)" in page
    assert "v2.8.65" in page


def test_releases_manifest_reuses_verified_universal_darwin() -> None:
    full = _full_release("2.8.77")
    first = releases_manifest_from_releases(
        _parsed(full.release), "2.8.77", lambda url: full.url_map[url]
    )
    second = releases_manifest_from_releases(
        _parsed(full.release),
        "2.8.77",
        lambda _url: pytest.fail("should reuse previously verified universal-apple-darwin"),
        verified_packages=parse_verified_packages(json.dumps(first)),
    )
    assert second == first


def test_releases_manifest_rejects_invalid_universal_darwin_binary() -> None:
    full = _full_release("2.8.77")
    bad = b"not-a-fat-macho"
    for asset in full.release["assets"]:
        if asset["name"] == "clud-2.8.77-universal-apple-darwin":
            asset["size"] = len(bad)
            asset["digest"] = "sha256:" + hashlib.sha256(bad).hexdigest()
            full.url_map[asset["browser_download_url"]] = bad
    with pytest.raises(ValueError, match="fat Mach-O"):
        releases_manifest_from_releases(
            _parsed(full.release), "2.8.77", lambda url: full.url_map[url]
        )


def test_verify_site_rejects_tampered_releases_page_or_manifest(tmp_path: Path) -> None:
    full = _full_release("2.8.77")
    releases = _parsed(full.release)
    catalog = build_site(tmp_path, releases, lambda url: full.url_map[url])
    assert verify_site.verify(tmp_path) == "2.8.77"

    releases_html = tmp_path / "releases" / "index.html"
    original_html = releases_html.read_text(encoding="utf-8")
    releases_html.write_text(
        original_html.replace("</body>", '<a href="https://evil.example/clud">bad</a></body>'),
        encoding="utf-8",
    )
    with pytest.raises(ValueError, match="absent from releases manifest"):
        verify_site.verify(tmp_path)

    releases_html.write_text(original_html, encoding="utf-8")
    manifest_path = tmp_path / "releases" / "manifest.json"
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    manifest["channels"]["latest-stable"] = "2.8.75"
    manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
    with pytest.raises(ValueError, match="header or latest-stable"):
        verify_site.verify(tmp_path)

    # Restore and verify missing package link is rejected.
    manifest["channels"]["latest-stable"] = "2.8.77"
    manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
    built = _site_manifest(catalog, releases, full.url_map)
    assert built == manifest
    latest = built["releases"][0]
    truncated: ReleasesManifestWire = {
        **built,
        "releases": [{**latest, "packages": latest["packages"][:1]}],
    }
    releases_html.write_text(render_releases_page(truncated), encoding="utf-8")
    with pytest.raises(ValueError, match="omits release or package links"):
        verify_site.verify(tmp_path)


def test_rollback_does_not_reuse_unverified_historical_universal_darwin() -> None:
    new = _full_release("2.8.78")
    old = _full_release("2.8.77")
    blobs = {**old.url_map, **new.url_map}
    prior = releases_manifest_from_releases(
        _parsed(new.release, old.release), "2.8.78", lambda url: blobs[url]
    )

    fetched: list[str] = []

    def track_fetch(url: str) -> bytes:
        fetched.append(url)
        return blobs[url]

    rolled_back = releases_manifest_from_releases(
        _parsed(old.release),
        "2.8.77",
        track_fetch,
        verified_packages=parse_verified_packages(json.dumps(prior)),
    )
    assert rolled_back["channels"] == {"latest-stable": "2.8.77"}
    assert any(url.endswith("clud-2.8.77-universal-apple-darwin") for url in fetched)


@pytest.mark.parametrize(
    "corrupt",
    [
        {
            "kind": "ReleaseCatalog",
            "schema_version": 1,
            "tool": "clud",
            "online_url": RELEASES_MANIFEST_URL,
            "channels": None,
            "releases": [],
        },
        {
            "kind": "ReleaseCatalog",
            "schema_version": 1,
            "tool": "clud",
            "online_url": RELEASES_MANIFEST_URL,
            "channels": {"latest-stable": "2.8.77"},
            "releases": None,
        },
        {
            "kind": "ReleaseCatalog",
            "schema_version": 1,
            "tool": "clud",
            "online_url": RELEASES_MANIFEST_URL,
            "channels": {"latest-stable": "2.8.77"},
            "releases": [{"version": "2.8.77", "packages": None}],
        },
    ],
)
def test_corrupt_cached_manifest_falls_back_cleanly(corrupt: dict) -> None:
    full = _full_release("2.8.77")
    built = releases_manifest_from_releases(
        _parsed(full.release),
        "2.8.77",
        lambda url: full.url_map[url],
        verified_packages=parse_verified_packages(json.dumps(corrupt)),
    )
    assert built["channels"] == {"latest-stable": "2.8.77"}


def test_releases_manifest_handles_null_assets_and_rejects_duplicates() -> None:
    full = _full_release("2.8.77")
    broken = {"tag_name": "2.8.76", "published_at": "2026-12-01T00:00:00Z", "assets": None}
    built = releases_manifest_from_releases(
        _parsed(broken, full.release), "2.8.77", lambda url: full.url_map[url]
    )
    releases = built["releases"]
    assert isinstance(releases, list)
    assert [entry["version"] for entry in releases if isinstance(entry, dict)] == ["2.8.77"]

    dup = {**full.release, "assets": [*full.release["assets"], full.release["assets"][0]]}
    with pytest.raises(ValueError, match="duplicate release asset"):
        releases_manifest_from_releases(_parsed(dup), "2.8.77", lambda url: full.url_map[url])


def test_verify_site_rejects_foreign_pages_url_bad_header_and_missing_history(
    tmp_path: Path,
) -> None:
    new = _full_release("2.8.77")
    old = _full_release("2.8.75")
    blobs = {**old.url_map, **new.url_map}
    releases = _parsed(new.release, old.release)
    catalog = build_site(tmp_path, releases, lambda url: blobs[url])
    assert verify_site.verify(tmp_path) == "2.8.77"

    manifest_path = tmp_path / "releases" / "manifest.json"
    releases_html = tmp_path / "releases" / "index.html"
    orig_manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    orig_html = releases_html.read_text(encoding="utf-8")

    # Foreign pages_url rejected.
    bad_pages = json.loads(json.dumps(orig_manifest))
    bad_pages["releases"][0]["packages"][0]["pages_url"] = "https://evil.example/clud.exe"
    manifest_path.write_text(json.dumps(bad_pages), encoding="utf-8")
    with pytest.raises(ValueError, match="invalid pages_url"):
        verify_site.verify(tmp_path)

    # Non-dict channels raises ValueError (never AttributeError).
    bad_channels = {**orig_manifest, "channels": ["2.8.77"]}
    manifest_path.write_text(json.dumps(bad_channels), encoding="utf-8")
    with pytest.raises(ValueError, match="header or latest-stable"):
        verify_site.verify(tmp_path)

    # Wrong install_catalog_url rejected.
    bad_install = {**orig_manifest, "install_catalog_url": "https://evil.example/manifest.json"}
    manifest_path.write_text(json.dumps(bad_install), encoding="utf-8")
    with pytest.raises(ValueError, match="header or latest-stable"):
        verify_site.verify(tmp_path)

    # Malformed https:// URL without hostname rejected.
    bad_url = json.loads(json.dumps(orig_manifest))
    bad_url["releases"][0]["packages"][0]["url"] = "https://"
    manifest_path.write_text(json.dumps(bad_url), encoding="utf-8")
    with pytest.raises(ValueError, match="invalid package metadata"):
        verify_site.verify(tmp_path)

    # Omitted historical release links on releases/index.html rejected.
    manifest_path.write_text(json.dumps(orig_manifest), encoding="utf-8")
    built = _site_manifest(catalog, releases, blobs)
    assert built == orig_manifest
    only_latest: ReleasesManifestWire = {**built, "releases": built["releases"][:1]}
    releases_html.write_text(render_releases_page(only_latest), encoding="utf-8")
    with pytest.raises(ValueError, match="omits release or package links"):
        verify_site.verify(tmp_path)

    releases_html.write_text(orig_html, encoding="utf-8")
    assert verify_site.verify(tmp_path) == "2.8.77"
