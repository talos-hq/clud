from __future__ import annotations

import json
from dataclasses import dataclass

import pytest

from installer import verify_site
from installer.catalog import TARGETS
from installer.releases_manifest import (
    RELEASES_MANIFEST_URL,
    PackageKind,
    ReleasesManifestWire,
    render_releases_page,
)
from installer.site import NativeDownload, render_page
from installer.wire import DownloadFlavor, ReleaseOs, parse_catalog


@dataclass(frozen=True, order=True)
class _SiteTarget:
    os_name: str
    arch: str


def write_site(destination, targets: set[_SiteTarget]) -> None:
    (destination / "install").mkdir(parents=True)
    (destination / "releases").mkdir(parents=True)
    (destination / "index.html").write_text("Latest stable release: 2.10.0", encoding="utf-8")
    (destination / "install" / "index.html").write_text(
        "Latest stable release: 2.10.0", encoding="utf-8"
    )
    catalog = {
        "channels": {"latest-stable": "2.10.0"},
        "releases": [
            {
                "version": "2.10.0",
                "platforms": [
                    {"platform": {"os": target.os_name, "arch": target.arch}}
                    for target in sorted(targets)
                ],
            }
        ],
    }
    (destination / "install" / "manifest.json").write_text(json.dumps(catalog), encoding="utf-8")
    releases_manifest: ReleasesManifestWire = {
        "kind": "ReleaseCatalog",
        "schema_version": 1,
        "tool": "clud",
        "online_url": RELEASES_MANIFEST_URL,
        "install_catalog_url": "https://talos-hq.github.io/clud/install/manifest.json",
        "channels": {"latest-stable": "2.10.0"},
        "releases": [
            {
                "version": "2.10.0",
                "tag": "2.10.0",
                "published_at": "2026-09-01T00:00:00Z",
                "release_url": "https://github.com/talos-hq/clud/releases/tag/2.10.0",
                "packages": [
                    {
                        "name": "clud-2.10.0-x86_64-pc-windows-msvc.exe",
                        "kind": PackageKind.NATIVE_BINARY.to_wire(),
                        "os": "windows",
                        "arch": "x86_64",
                        "variant": "native",
                        "media_type": "application/octet-stream",
                        "size_bytes": 123,
                        "sha256": "a" * 64,
                        "url": "https://github.com/talos-hq/clud/releases/download/2.10.0/clud-2.10.0-x86_64-pc-windows-msvc.exe",
                    }
                ],
            }
        ],
    }
    (destination / "releases" / "manifest.json").write_text(
        json.dumps(releases_manifest), encoding="utf-8"
    )
    (destination / "releases" / "index.html").write_text(
        render_releases_page(releases_manifest), encoding="utf-8"
    )


def test_verify_site_accepts_six_targets(tmp_path) -> None:
    targets = {_SiteTarget(os_name, arch) for os_name, arch, _ in TARGETS.values()}
    write_site(tmp_path, targets)

    assert verify_site.verify(tmp_path) == "2.10.0"


def test_verify_site_accepts_both_linux_static_variants(tmp_path) -> None:
    targets = {_SiteTarget(os_name, arch) for os_name, arch, _ in TARGETS.values()}
    write_site(tmp_path, targets)
    manifest = tmp_path / "install" / "manifest.json"
    catalog = json.loads(manifest.read_text(encoding="utf-8"))
    platforms = catalog["releases"][0]["platforms"]
    for arch in ("x86_64", "aarch64"):
        platforms.append(
            {
                "platform": {"os": "linux", "arch": arch},
                "variant": {"flavor": "static-musl"},
            }
        )
    manifest.write_text(json.dumps(catalog), encoding="utf-8")
    assert verify_site.verify(tmp_path) == "2.10.0"
    platforms.pop()
    manifest.write_text(json.dumps(catalog), encoding="utf-8")
    with pytest.raises(ValueError, match="incomplete static musl"):
        verify_site.verify(tmp_path)


def test_verify_site_rejects_unexpected_target(tmp_path) -> None:
    targets = {_SiteTarget(os_name, arch) for os_name, arch, _ in TARGETS.values()}
    targets.add(_SiteTarget("unknown", "x86_64"))
    write_site(tmp_path, targets)

    with pytest.raises(ValueError, match="incomplete"):
        verify_site.verify(tmp_path)


def test_verify_site_keeps_catalog_stable_when_newer_release_is_incomplete(tmp_path) -> None:
    targets = {_SiteTarget(os_name, arch) for os_name, arch, _ in TARGETS.values()}
    write_site(tmp_path, targets)
    manifest = tmp_path / "install" / "manifest.json"
    catalog = json.loads(manifest.read_text(encoding="utf-8"))
    catalog["releases"].append({"version": "2.11.0", "platforms": []})
    manifest.write_text(json.dumps(catalog), encoding="utf-8")
    assert verify_site.verify(tmp_path) == "2.10.0"


def test_verify_site_rejects_download_url_not_in_catalog(tmp_path) -> None:
    targets = {_SiteTarget(os_name, arch) for os_name, arch, _ in TARGETS.values()}
    write_site(tmp_path, targets)
    manifest = tmp_path / "install" / "manifest.json"
    catalog = json.loads(manifest.read_text(encoding="utf-8"))
    native = next(
        item
        for item in catalog["releases"][0]["platforms"]
        if item["platform"] == {"os": "windows", "arch": "x86_64"}
    )
    native["asset"] = {
        "filename": "clud-2.10.0-x86_64-pc-windows-msvc.exe",
        "media_type": "application/octet-stream",
        "urls": ["https://example.com/verified.exe"],
    }
    manifest.write_text(json.dumps(catalog), encoding="utf-8")
    (tmp_path / "install" / "index.html").write_text(
        'Latest stable release: 2.10.0 <a href="https://example.com/wrong.exe">Windows x64</a>',
        encoding="utf-8",
    )
    with pytest.raises(ValueError, match=r"download|link|catalog"):
        verify_site.verify(tmp_path)


@pytest.mark.parametrize("tag", ["2.10.0", "v2.10.0"])
def test_verify_site_accepts_the_latest_macos_installer(tmp_path, tag) -> None:
    targets = {_SiteTarget(os_name, arch) for os_name, arch, _ in TARGETS.values()}
    write_site(tmp_path, targets)
    catalog = json.loads((tmp_path / "install" / "manifest.json").read_text(encoding="utf-8"))
    filename = "clud-2.10.0-macos.dmg"
    url = f"https://github.com/talos-hq/clud/releases/download/{tag}/{filename}"
    installer = NativeDownload(
        os=ReleaseOs.DARWIN,
        arch="universal",
        flavor=DownloadFlavor.INSTALLER,
        filename=filename,
        url=url,
    )
    for path in (tmp_path / "index.html", tmp_path / "install" / "index.html"):
        path.write_text(
            render_page(parse_catalog(json.dumps(catalog)), installer), encoding="utf-8"
        )

    assert verify_site.verify(tmp_path) == "2.10.0"


@pytest.mark.parametrize(
    "tamper", ["wrong-origin", "wrong-tag", "wrong-dropdown", "wrong-button-target"]
)
def test_verify_site_rejects_unverified_macos_installer_links(tmp_path, tamper) -> None:
    targets = {_SiteTarget(os_name, arch) for os_name, arch, _ in TARGETS.values()}
    write_site(tmp_path, targets)
    catalog = json.loads((tmp_path / "install" / "manifest.json").read_text(encoding="utf-8"))
    filename = "clud-2.10.0-macos.dmg"
    url = f"https://github.com/talos-hq/clud/releases/download/2.10.0/{filename}"
    tampered_url = url
    if tamper == "wrong-origin":
        tampered_url = url.replace("github.com", "example.com")
    elif tamper == "wrong-tag":
        tampered_url = url.replace("/2.10.0/", "/2.9.0/")
    installer = NativeDownload(
        os=ReleaseOs.DARWIN,
        arch="universal",
        flavor=DownloadFlavor.INSTALLER,
        filename=filename,
        url=tampered_url,
    )
    page = render_page(parse_catalog(json.dumps(catalog)), installer)
    if tamper == "wrong-dropdown":
        page = page.replace(f'value="{url}"', 'value="https://example.com/wrong.dmg"')
    if tamper == "wrong-button-target":
        page = page.replace(
            f'data-download-url="{url}"', 'data-download-url="https://example.com/wrong.dmg"'
        )
    for path in (tmp_path / "index.html", tmp_path / "install" / "index.html"):
        path.write_text(page, encoding="utf-8")

    with pytest.raises(ValueError, match=r"installer download link|platform dropdown"):
        verify_site.verify(tmp_path)
