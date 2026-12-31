"""Verify that generated Pages match the catalog's selected stable release."""

from __future__ import annotations

import json
import re
import sys
from dataclasses import dataclass, replace
from enum import Enum
from html.parser import HTMLParser
from pathlib import Path

from installer.catalog import (
    ONLINE_URL as INSTALL_CATALOG_URL,
    release_targets,
    required_targets,
)
from installer.releases_manifest import (
    INSTALL_CATALOG_HREF,
    INSTALL_HREF,
    RELEASES_HREF,
    RELEASES_MANIFEST_HREF,
    RELEASES_MANIFEST_URL,
    is_valid_https_url,
    is_valid_pages_download_url,
)
from installer.site import (
    CATALOG_HREF,
    DETECT_SCRIPT,
    NativeDownload,
    download_path,
    select_native_downloads,
)
from installer.wire import (
    CatalogWire,
    DownloadFlavor,
    ReleaseOs,
    parse_catalog,
    parse_download_flavor,
    parse_release_os,
)

_HEX64 = re.compile(r"^[0-9a-f]{64}$")


@dataclass(frozen=True)
class OptionLink:
    value: str
    download_url: str


@dataclass(frozen=True)
class _VerifiedReleasePackages:
    download_urls: set[str]
    urls: set[str]


@dataclass(frozen=True)
class _VerifiedReleaseEntry:
    version: str
    release_url: str
    packages: _VerifiedReleasePackages


@dataclass(frozen=True)
class _VerifiedReleasesManifest:
    allowed_hrefs: set[str]
    required_hrefs: set[str]


class _LinkTag(Enum):
    ANCHOR = "a"
    OPTION = "option"
    OTHER = ""


def parse_link_tag(tag: str) -> _LinkTag:
    try:
        return _LinkTag(tag)
    except ValueError:
        return _LinkTag.OTHER


def parse_native_link(values: dict[str, str | None]) -> NativeDownload | None:
    """The download an anchor's attributes advertise; its text is the filename."""
    if "native-download" not in (values.get("class") or "").split():
        return None
    return NativeDownload(
        url=values.get("href") or "",
        os=parse_release_os(values.get("data-os") or ""),
        arch=values.get("data-arch") or "",
        flavor=parse_download_flavor(values.get("data-flavor") or ""),
        filename="",
    )


class Links(HTMLParser):
    def __init__(self) -> None:
        super().__init__()
        self.hrefs: list[str] = []
        self.native: list[NativeDownload] = []
        self.options: list[OptionLink] = []
        self._current: NativeDownload | None = None

    def handle_starttag(self, tag: str, attrs) -> None:
        kind = parse_link_tag(tag)
        if kind is _LinkTag.OPTION:
            values = dict(attrs)
            if value := values.get("value"):
                self.options.append(OptionLink(value, values.get("data-download-url") or ""))
        if kind is _LinkTag.ANCHOR:
            values = dict(attrs)
            href = values.get("href")
            if href:
                self.hrefs.append(href)
            self._current = parse_native_link(values) or self._current

    def handle_data(self, data: str) -> None:
        if self._current is not None:
            self._current = replace(self._current, filename=self._current.filename + data)

    def handle_endtag(self, tag: str) -> None:
        if parse_link_tag(tag) is _LinkTag.ANCHOR and self._current is not None:
            self.native.append(self._current)
            self._current = None


def verify_download_links(page_links: Links, catalog: CatalogWire, version: str) -> None:
    downloads = select_native_downloads(catalog)
    local = [row.with_url(download_path(row)) for row in downloads]
    # The optional universal disk image is verified by site.macos_installer.
    # It is served by GitHub Releases and is absent from the v1 catalog.
    if page_links.native and page_links.native[0].flavor is DownloadFlavor.INSTALLER:
        installer = page_links.native[0]
        filename = f"clud-{version}-macos.dmg"
        base = "https://github.com/talos-hq/clud/releases/download"
        urls = {f"{base}/{tag}/{filename}" for tag in (version, f"v{version}")}
        if installer.url not in urls or installer != NativeDownload(
            os=ReleaseOs.DARWIN,
            arch="universal",
            flavor=DownloadFlavor.INSTALLER,
            filename=filename,
            url=installer.url,
        ):
            raise ValueError(f"invalid macOS installer download link: {installer}")
        local.insert(0, installer)
        downloads.insert(0, installer)
    if page_links.native != local:
        raise ValueError(f"native download links differ from catalog: {page_links.native}")
    options = [OptionLink(row.url, link.url) for row, link in zip(downloads, local, strict=True)]
    if page_links.options != options:
        raise ValueError(f"platform dropdown differs from catalog: {page_links.options}")
    allowed_links = {row.url for row in local}
    allowed_links.update(
        (
            CATALOG_HREF,
            RELEASES_HREF,
            RELEASES_MANIFEST_HREF,
            "https://support.apple.com/en-us/102445",
        )
    )
    for href in page_links.hrefs:
        if href not in allowed_links:
            raise ValueError(f"page link is absent from catalog or site guidance: {href}")


def parse_release_packages(version: str, packages: object) -> _VerifiedReleasePackages:
    if not isinstance(packages, list) or not packages:
        raise ValueError(f"releases manifest entry {version} has no packages")
    seen_names: set[str] = set()
    download_urls: set[str] = set()
    urls: set[str] = set()
    for pkg in packages:
        if not isinstance(pkg, dict):
            raise ValueError(f"invalid package entry in {version}")
        name, url = pkg.get("name"), pkg.get("url")
        size, sha = pkg.get("size_bytes"), pkg.get("sha256")
        if (
            not isinstance(name, str)
            or not name
            or name in seen_names
            or not isinstance(url, str)
            or not is_valid_https_url(url)
            or not isinstance(size, int)
            or isinstance(size, bool)
            or size <= 0
            or not isinstance(sha, str)
            or not _HEX64.fullmatch(sha)
        ):
            raise ValueError(f"invalid package metadata in {version}: {name}")
        seen_names.add(name)
        download_urls.add(url)
        urls.add(url)
        if (pages_url := pkg.get("pages_url")) is not None:
            if not isinstance(pages_url, str) or not is_valid_pages_download_url(pages_url):
                raise ValueError(f"invalid pages_url in {version}: {name}")
            urls.add(pages_url)
    return _VerifiedReleasePackages(download_urls=download_urls, urls=urls)


def parse_release_entry(rel: object, seen_versions: set[str]) -> _VerifiedReleaseEntry:
    if not isinstance(rel, dict):
        raise ValueError("invalid release entry in releases manifest")
    version = rel.get("version")
    tag = rel.get("tag")
    published_at = rel.get("published_at")
    release_url = rel.get("release_url")
    if (
        not isinstance(version, str)
        or not version
        or version in seen_versions
        or not isinstance(tag, str)
        or not tag
        or not isinstance(published_at, str)
        or len(published_at) < 20
        or not published_at.endswith("Z")
        or not isinstance(release_url, str)
        or not is_valid_https_url(release_url)
    ):
        raise ValueError(f"invalid or duplicate release entry in releases manifest: {version}")
    seen_versions.add(version)
    return _VerifiedReleaseEntry(
        version=version,
        release_url=release_url,
        packages=parse_release_packages(version, rel.get("packages")),
    )


def parse_releases_manifest(raw: str, expected_version: str) -> _VerifiedReleasesManifest:
    """Validate a published manifest and collect the links its page must show."""
    manifest = json.loads(raw)
    if not isinstance(manifest, dict):
        raise ValueError("releases manifest header or latest-stable pointer is invalid")
    channels = manifest.get("channels")
    if (
        not isinstance(channels, dict)
        or manifest.get("kind") != "ReleaseCatalog"
        or manifest.get("schema_version") != 1
        or manifest.get("tool") != "clud"
        or manifest.get("online_url") != RELEASES_MANIFEST_URL
        or manifest.get("install_catalog_url") != INSTALL_CATALOG_URL
        or channels.get("latest-stable") != expected_version
    ):
        raise ValueError("releases manifest header or latest-stable pointer is invalid")
    releases = manifest.get("releases")
    if not isinstance(releases, list) or not releases:
        raise ValueError("releases manifest has no releases")
    allowed_hrefs = {INSTALL_HREF, RELEASES_MANIFEST_HREF, INSTALL_CATALOG_HREF}
    required_hrefs: set[str] = set()
    seen_versions: set[str] = set()
    for rel in releases:
        entry = parse_release_entry(rel, seen_versions)
        allowed_hrefs.add(entry.release_url)
        allowed_hrefs.update(entry.packages.urls)
        required_hrefs.add(entry.release_url)
        required_hrefs.update(entry.packages.download_urls)
    if expected_version not in seen_versions:
        raise ValueError("latest-stable release is absent from releases manifest")
    return _VerifiedReleasesManifest(allowed_hrefs=allowed_hrefs, required_hrefs=required_hrefs)


def verify_releases_site(site: Path, expected_version: str) -> None:
    """Verify ``releases/manifest.json`` and ``releases/index.html`` against latest stable."""
    manifest = (site / "releases" / "manifest.json").read_text(encoding="utf-8")
    verified = parse_releases_manifest(manifest, expected_version)
    allowed_hrefs, required_hrefs = verified.allowed_hrefs, verified.required_hrefs
    page = (site / "releases" / "index.html").read_text(encoding="utf-8")
    if expected_version not in page:
        raise ValueError("releases page does not show latest-stable version")
    page_links = Links()
    page_links.feed(page)
    for href in page_links.hrefs:
        if href not in allowed_hrefs:
            raise ValueError(f"releases page link is absent from releases manifest: {href}")
    missing = required_hrefs - set(page_links.hrefs)
    if missing:
        raise ValueError(f"releases page omits release or package links: {sorted(missing)}")


def verify(site: Path) -> str:
    root = (site / "index.html").read_text(encoding="utf-8")
    page = (site / "install" / "index.html").read_text(encoding="utf-8")
    catalog = parse_catalog((site / "install" / "manifest.json").read_text(encoding="utf-8"))
    if root != page:
        raise ValueError("root must serve the same download page as install/index.html")
    expected = catalog["channels"]["latest-stable"]
    entry = next((item for item in catalog["releases"] if item["version"] == expected), None)
    if entry is None:
        raise ValueError("latest stable release is absent from the catalog")
    if release_targets(entry) != required_targets():
        actual_targets = {(target.os, target.arch) for target in release_targets(entry)}
        raise ValueError(f"latest stable release is incomplete: {actual_targets}")
    variants = {
        (row["platform"]["os"], row["platform"]["arch"], row["platform"].get("libc"))
        + (row.get("variant", {}).get("flavor"),)
        for row in entry["platforms"]
    }
    if len(variants) != len(entry["platforms"]):
        raise ValueError("latest stable release has duplicate platform variants")
    static_arches = {
        row["platform"]["arch"]
        for row in entry["platforms"]
        if parse_release_os(row["platform"]["os"]) is ReleaseOs.LINUX
        and parse_download_flavor(row.get("variant", {}).get("flavor", ""))
        is DownloadFlavor.STATIC_MUSL
    }
    if static_arches and static_arches != {"x86_64", "aarch64"}:
        raise ValueError(
            f"latest stable release has incomplete static musl assets: {static_arches}"
        )
    if expected not in page:
        raise ValueError("landing page does not show catalog latest")
    page_links = Links()
    page_links.feed(page)
    verify_download_links(page_links, catalog, expected)
    if page_links.native and DETECT_SCRIPT not in page:
        raise ValueError("download page lacks the platform detection script")
    verify_releases_site(site, expected)
    return expected


if __name__ == "__main__":
    print(verify(Path(sys.argv[1])))
