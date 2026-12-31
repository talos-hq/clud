"""Build and render the full-package GitHub Pages release manifest and archive.

Unlike ``install/manifest.json`` (which must stay a strict v1 self-installer
Catalog with only the six legacy installer targets), ``releases/manifest.json``
publishes every verified package type for the latest stable release and all
historical stable releases on GitHub Pages (CDN, no GitHub API rate limit).
"""

from __future__ import annotations

import hashlib
import html
import json
import re
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Literal, NewType, NotRequired, TypedDict
from urllib.parse import urlsplit

from installer.catalog import (
    ONLINE_URL as INSTALL_CATALOG_URL,
    VERSION,
    FetchBytes,
    direct_target,
    linux_variant,
    version_key,
    wheel_target,
)
from installer.verify_native_assets import verify_universal_macho
from installer.wire import GithubAsset, GithubRelease

#: A :class:`PackageKind` as published; readers tolerate unknown kinds.
PackageKindText = NewType("PackageKindText", str)


class PackageKind(Enum):
    NATIVE_BINARY = "native_binary"
    INSTALLER = "installer"
    WHEEL = "wheel"
    SDIST = "sdist"
    CHECKSUMS = "checksums"
    METADATA = "metadata"
    CATALOG = "catalog"
    SYMBOLS = "symbols"
    OTHER = "other"

    # stringly: edge
    def to_wire(self) -> PackageKindText:
        return PackageKindText(self.value)

    # stringly: edge
    @classmethod
    def from_wire(cls, value: str) -> PackageKind:
        try:
            return cls(value)
        except ValueError:
            return cls.OTHER


@dataclass(frozen=True)
class AssetClassification:
    kind: PackageKind
    os: str | None
    arch: str | None
    variant: str
    media_type: str


@dataclass(frozen=True)
class _PackageCacheKey:
    version: str
    name: str


@dataclass(frozen=True)
class _CachedPackage:
    name: str
    sha256: str | None
    size_bytes: int | None
    url: str | None


@dataclass(frozen=True, order=True)
class _PackageSortKey:
    kind_rank: int
    os: str
    arch: str
    name: str


class PackageEntryWire(TypedDict):
    name: str
    kind: PackageKindText
    os: str | None
    arch: str | None
    variant: str | None
    media_type: str
    size_bytes: int
    sha256: str
    url: str
    pages_url: NotRequired[str]


class ReleaseEntryWire(TypedDict):
    version: str
    tag: str
    published_at: str
    release_url: str
    packages: list[PackageEntryWire]


StableChannelWire = TypedDict("StableChannelWire", {"latest-stable": str})


class ReleasesManifestWire(TypedDict):
    kind: Literal["ReleaseCatalog"]
    schema_version: int
    tool: Literal["clud"]
    online_url: str
    install_catalog_url: str
    channels: StableChannelWire
    releases: list[ReleaseEntryWire]


@dataclass(frozen=True)
class PackageEntry:
    name: str
    kind: PackageKind
    os: str | None
    arch: str | None
    variant: str | None
    media_type: str
    size_bytes: int
    sha256: str
    url: str
    pages_url: str | None = None

    def to_wire(self) -> PackageEntryWire:
        entry: PackageEntryWire = {
            "name": self.name,
            "kind": self.kind.to_wire(),
            "os": self.os,
            "arch": self.arch,
            "variant": self.variant,
            "media_type": self.media_type,
            "size_bytes": self.size_bytes,
            "sha256": self.sha256,
            "url": self.url,
        }
        if self.pages_url is not None:
            entry["pages_url"] = self.pages_url
        return entry

    @classmethod
    def from_wire(cls, raw: PackageEntryWire) -> PackageEntry:
        return cls(
            name=raw["name"],
            kind=PackageKind.from_wire(raw["kind"]),
            os=raw.get("os"),
            arch=raw.get("arch"),
            variant=raw.get("variant"),
            media_type=raw.get("media_type", ""),
            size_bytes=raw["size_bytes"],
            sha256=raw["sha256"],
            url=raw["url"],
            pages_url=raw.get("pages_url"),
        )


@dataclass(frozen=True)
class ReleaseEntry:
    version: str
    tag: str
    published_at: str
    release_url: str
    packages: tuple[PackageEntry, ...]

    def to_wire(self) -> ReleaseEntryWire:
        return {
            "version": self.version,
            "tag": self.tag,
            "published_at": self.published_at,
            "release_url": self.release_url,
            "packages": [pkg.to_wire() for pkg in self.packages],
        }

    @classmethod
    def from_wire(cls, raw: ReleaseEntryWire) -> ReleaseEntry:
        return cls(
            version=raw["version"],
            tag=raw["tag"],
            published_at=raw.get("published_at") or "",
            release_url=raw["release_url"],
            packages=tuple(map(PackageEntry.from_wire, raw["packages"])),
        )


PAGES_ORIGIN = "https://talos-hq.github.io"
RELEASES_MANIFEST_URL = f"{PAGES_ORIGIN}/clud/releases/manifest.json"
RELEASES_HREF = "/clud/releases/"
RELEASES_MANIFEST_HREF = "/clud/releases/manifest.json"
INSTALL_HREF = "/clud/"
INSTALL_CATALOG_HREF = "/clud/install/manifest.json"

_HEX64 = re.compile(r"^[0-9a-f]{64}$")
_SYMBOLS = re.compile(
    r"^clud-v?(?P<version>\d+\.\d+\.\d+)-(?P<arch>x86_64|aarch64)-"
    r"(?P<target>pc-windows-msvc|apple-darwin|unknown-linux-(?:gnu|musl))-symbols\.tar\.zst$"
)
_KIND_ORDER = {
    PackageKind.NATIVE_BINARY: 0,
    PackageKind.INSTALLER: 1,
    PackageKind.WHEEL: 2,
    PackageKind.SDIST: 3,
    PackageKind.CHECKSUMS: 4,
    PackageKind.METADATA: 5,
    PackageKind.CATALOG: 6,
    PackageKind.SYMBOLS: 7,
    PackageKind.OTHER: 8,
}
_KIND_TITLES = {
    PackageKind.NATIVE_BINARY: "Native executables",
    PackageKind.INSTALLER: "Native installers",
    PackageKind.WHEEL: "Python wheels",
    PackageKind.SDIST: "Source archive",
    PackageKind.CHECKSUMS: "Checksums",
    PackageKind.METADATA: "Build metadata",
    PackageKind.CATALOG: "Release catalogs",
    PackageKind.SYMBOLS: "Debug symbols",
    PackageKind.OTHER: "Other release files",
}
_STYLE = """
:root{color-scheme:dark;--bg:#0b0e14;--panel:#121722;--line:#232b3a;--text:#e6edf3;--muted:#9aa7b8;
--accent:#3ddc97;--accent-ink:#04120b;--focus:#7cc4ff;
--mono:ui-monospace,SFMono-Regular,Menlo,Consolas,"Liberation Mono",monospace}
*{box-sizing:border-box}
html{-webkit-text-size-adjust:100%}
body{margin:0;background:radial-gradient(60rem 30rem at 50% -10rem,#14301f 0,var(--bg) 70%)
var(--bg);color:var(--text);font:16px/1.6 system-ui,-apple-system,"Segoe UI",Roboto,sans-serif}
main{max-width:60rem;margin:0 auto;padding:clamp(1.25rem,4vw,3.5rem) clamp(1rem,4vw,2rem) 3rem}
a{color:var(--focus)}
code,.mono{font-family:var(--mono);font-size:.88em;overflow-wrap:anywhere}
.brand{display:flex;align-items:center;gap:.75rem;flex-wrap:wrap;font-family:var(--mono);
font-weight:700;font-size:1.1rem}
.brand .prompt{color:var(--accent)}
.nav{margin-left:auto;display:flex;gap:.9rem;font-size:.86rem;font-weight:500}
.hero h1{font-size:clamp(1.8rem,5vw,2.75rem);line-height:1.15;margin:2rem 0 .6rem;
letter-spacing:-.02em}
.hero p{color:var(--muted);max-width:46rem;margin:0}
.card{background:var(--panel);border:1px solid var(--line);border-radius:14px;
padding:clamp(1.1rem,3vw,1.6rem);margin:1.5rem 0}
.card h2{font-size:1.1rem;margin:0 0 .35rem}
.card h3{font-size:.95rem;color:var(--accent);margin:1.25rem 0 .5rem;font-family:var(--mono)}
.meta{color:var(--muted);font-size:.9rem;margin:0 0 1rem}
.pkg-list{list-style:none;padding:0;margin:0;display:grid;gap:.55rem}
.pkg{background:#0e131c;border:1px solid var(--line);border-radius:10px;padding:.65rem .9rem}
.pkg-head{display:flex;align-items:baseline;justify-content:space-between;gap:.75rem;flex-wrap:wrap}
.pkg-head a{font-family:var(--mono);font-weight:600;font-size:.92rem}
.badge{color:var(--muted);font-size:.82rem;font-family:var(--mono)}
.sha{display:block;color:var(--muted);font-size:.78rem;margin-top:.2rem}
details{border-top:1px solid var(--line);padding:.65rem 0}
details:first-of-type{border-top:0}
summary{cursor:pointer;min-height:40px;display:flex;align-items:center;gap:.6rem;
color:var(--text);font-family:var(--mono);font-size:.92rem;list-style:none}
summary::-webkit-details-marker{display:none}
summary::before{content:"\\25B8";color:var(--accent)}
details[open] summary::before{transform:rotate(90deg)}
.muted{color:var(--muted)}
footer{color:var(--muted);font-size:.85rem;margin-top:2rem;display:flex;gap:1rem;flex-wrap:wrap}
:focus-visible{outline:3px solid var(--focus);outline-offset:3px;border-radius:6px}
"""


#: Symbol archives for every other target are Linux.
_SYMBOLS_OS = {"pc-windows-msvc": "windows", "apple-darwin": "darwin"}


def classify_asset(name: str, version: str) -> AssetClassification:
    """Classify one GitHub release asset into its package type and platform."""
    if direct := direct_target(name, version):
        lv = linux_variant(name, direct.os)
        return AssetClassification(
            kind=PackageKind.NATIVE_BINARY,
            os=direct.os.to_wire(),
            arch=direct.arch,
            variant=lv.flavor.to_wire() if lv.flavor else "native",
            media_type="application/octet-stream",
        )
    if name == f"clud-{version}-universal-apple-darwin":
        return AssetClassification(
            kind=PackageKind.NATIVE_BINARY,
            os="darwin",
            arch="universal",
            variant="universal",
            media_type="application/octet-stream",
        )
    if name == f"clud-{version}-macos.dmg":
        return AssetClassification(
            kind=PackageKind.INSTALLER,
            os="darwin",
            arch="universal",
            variant="dmg",
            media_type="application/x-apple-diskimage",
        )
    if wheel := wheel_target(name, version):
        return AssetClassification(
            kind=PackageKind.WHEEL,
            os=wheel.os.to_wire(),
            arch=wheel.arch,
            variant="wheel",
            media_type="application/zip",
        )
    return _classify_aux_asset(name, version)


_RELEASE_CATALOG = AssetClassification(
    kind=PackageKind.CATALOG,
    os=None,
    arch=None,
    variant="json",
    media_type="application/json",
)
#: Release files whose name carries no version.
_FIXED_NAME_ASSETS = {
    "SHA256SUMS": AssetClassification(
        kind=PackageKind.CHECKSUMS,
        os=None,
        arch=None,
        variant="sha256sums",
        media_type="text/plain",
    ),
    "BUILD-IDS.txt": AssetClassification(
        kind=PackageKind.METADATA,
        os=None,
        arch=None,
        variant="build-ids",
        media_type="text/plain",
    ),
    "installer-candidate-manifest.json": _RELEASE_CATALOG,
    "models-manifest.json": _RELEASE_CATALOG,
}


def _classify_aux_asset(name: str, version: str) -> AssetClassification:
    if name == f"clud-{version}.tar.gz":
        return AssetClassification(
            kind=PackageKind.SDIST,
            os=None,
            arch=None,
            variant="sdist",
            media_type="application/gzip",
        )
    if known := _FIXED_NAME_ASSETS.get(name):
        return known
    if match := _SYMBOLS.fullmatch(name):
        return AssetClassification(
            kind=PackageKind.SYMBOLS,
            os=_SYMBOLS_OS.get(match["target"], "linux"),
            arch=match["arch"],
            variant="symbols",
            media_type="application/zstd",
        )
    media = "application/json" if name.endswith(".json") else "application/octet-stream"
    if name.endswith(".txt"):
        media = "text/plain"
    return AssetClassification(
        kind=PackageKind.OTHER, os=None, arch=None, variant="other", media_type=media
    )


def is_valid_https_url(url: str | None) -> bool:
    """True when ``url`` is an HTTPS URL with a host and no whitespace/control chars."""
    if not url:
        return False
    if any(ch.isspace() or ord(ch) < 32 or ord(ch) == 127 for ch in url):
        return False
    try:
        parsed = urlsplit(url)
    except ValueError:
        return False
    return url.lower().startswith("https://") and bool(parsed.hostname)


def is_valid_pages_download_url(url: str | None) -> bool:
    """True when ``url`` points to a same-origin Pages download path without traversal."""
    if url is None or not is_valid_https_url(url):
        return False
    prefix = f"{PAGES_ORIGIN}/clud/downloads/"
    if not url.startswith(prefix) or len(url) == len(prefix):
        return False
    parsed = urlsplit(url)
    parts = parsed.path.split("/")
    return (
        f"{parsed.scheme}://{parsed.netloc}" == PAGES_ORIGIN
        and not parsed.query
        and not parsed.fragment
        and ".." not in parts
        and "." not in parts
    )


VerifiedPackages = Mapping[_PackageCacheKey, _CachedPackage]


def parse_cached_package(raw: object) -> _CachedPackage | None:
    if not isinstance(raw, dict) or not isinstance(raw.get("name"), str):
        return None
    sha256, size, url = raw.get("sha256"), raw.get("size_bytes"), raw.get("url")
    return _CachedPackage(
        name=raw["name"],
        sha256=sha256 if isinstance(sha256, str) else None,
        size_bytes=size if isinstance(size, int) and not isinstance(size, bool) else None,
        url=url if isinstance(url, str) else None,
    )


def parse_verified_packages(raw: str | bytes) -> dict[_PackageCacheKey, _CachedPackage]:
    """Index the latest-stable packages of a published manifest; empty when unusable."""
    manifest = json.loads(raw)
    if (
        not isinstance(manifest, dict)
        or manifest.get("kind") != "ReleaseCatalog"
        or manifest.get("schema_version") != 1
        or manifest.get("tool") != "clud"
        or manifest.get("online_url") != RELEASES_MANIFEST_URL
    ):
        return {}
    channels = manifest.get("channels")
    releases = manifest.get("releases")
    if not isinstance(channels, dict) or not isinstance(releases, list):
        return {}
    latest = channels.get("latest-stable")
    if not isinstance(latest, str) or not latest:
        return {}
    cached: dict[_PackageCacheKey, _CachedPackage] = {}
    for rel in releases:
        packages = rel.get("packages") if isinstance(rel, dict) else None
        if not isinstance(packages, list) or rel.get("version") != latest:
            continue
        for package in filter(None, map(parse_cached_package, packages)):
            cached[_PackageCacheKey(latest, package.name)] = package
    return cached


def _parse_sha256(digest: str | None) -> str | None:
    if digest is None or not digest.startswith("sha256:"):
        return None
    hex_digest = digest.removeprefix("sha256:").lower()
    return hex_digest if _HEX64.fullmatch(hex_digest) else None


def _build_package(
    asset: GithubAsset,
    version: str,
    *,
    is_latest: bool,
    fetch_bytes: FetchBytes,
    same_origin_downloads: dict[str, str],
    cached: VerifiedPackages,
) -> PackageEntry | None:
    name, url, size = asset.name, asset.url, asset.size
    sha256 = _parse_sha256(asset.digest)
    if (
        not name
        or url is None
        or not is_valid_https_url(url)
        or size is None
        or size <= 0
        or sha256 is None
    ):
        return None
    info = classify_asset(name, version)
    if is_latest and name == f"clud-{version}-universal-apple-darwin":
        prior = cached.get(_PackageCacheKey(version, name))
        reused = (
            prior is not None
            and prior.sha256 == sha256
            and prior.size_bytes == size
            and prior.url == url
        )
        if not reused:
            data = fetch_bytes(url)
            if len(data) != size or hashlib.sha256(data).hexdigest() != sha256:
                raise ValueError(f"published asset digest/size mismatch: {name}")
            verify_universal_macho(data)
    rel_path = same_origin_downloads.get(name) if is_latest else None
    return PackageEntry(
        name=name,
        kind=info.kind,
        os=info.os,
        arch=info.arch,
        variant=info.variant,
        media_type=info.media_type,
        size_bytes=size,
        sha256=sha256,
        url=url,
        pages_url=f"{PAGES_ORIGIN}{rel_path}" if rel_path else None,
    )


def _release_sort_key(pkg: PackageEntry) -> _PackageSortKey:
    return _PackageSortKey(
        kind_rank=_KIND_ORDER.get(pkg.kind, 99),
        os=pkg.os or "",
        arch=pkg.arch or "",
        name=pkg.name,
    )


def _build_release_entry(
    release: GithubRelease,
    *,
    latest_stable: str,
    fetch_bytes: FetchBytes,
    same_origin_downloads: dict[str, str],
    cached: VerifiedPackages,
) -> ReleaseEntry | None:
    version, published_at = release.version, release.published_at
    if published_at is None or len(published_at) < 20 or not published_at.endswith("Z"):
        return None
    if release.draft or release.prerelease or not VERSION.fullmatch(version) or "-" in version:
        return None
    is_latest = version == latest_stable
    packages: list[PackageEntry] = []
    seen_names: set[str] = set()
    for asset in release.assets:
        pkg = _build_package(
            asset,
            version,
            is_latest=is_latest,
            fetch_bytes=fetch_bytes,
            same_origin_downloads=same_origin_downloads,
            cached=cached,
        )
        if pkg is None:
            continue
        if pkg.name in seen_names:
            raise ValueError(f"duplicate release asset in {version}: {pkg.name}")
        seen_names.add(pkg.name)
        packages.append(pkg)
    if not packages:
        return None
    packages.sort(key=_release_sort_key)
    html_url = release.html_url
    release_url = (
        html_url
        if html_url is not None and is_valid_https_url(html_url)
        else f"https://github.com/talos-hq/clud/releases/tag/{release.tag}"
    )
    return ReleaseEntry(
        version=version,
        tag=release.tag,
        published_at=published_at,
        release_url=release_url,
        packages=tuple(packages),
    )


def releases_manifest_from_releases(
    releases: Sequence[GithubRelease],
    latest_stable: str,
    fetch_bytes: FetchBytes,
    *,
    same_origin_downloads: dict[str, str] | None = None,
    verified_packages: VerifiedPackages | None = None,
) -> ReleasesManifestWire:
    """Build the full-package ``releases/manifest.json`` for stable releases."""
    downloads = same_origin_downloads or {}
    cached = verified_packages or {}
    entries: list[ReleaseEntry] = []
    seen_versions: set[str] = set()
    for release in releases:
        entry = _build_release_entry(
            release,
            latest_stable=latest_stable,
            fetch_bytes=fetch_bytes,
            same_origin_downloads=downloads,
            cached=cached,
        )
        if entry is None or entry.version in seen_versions:
            continue
        seen_versions.add(entry.version)
        entries.append(entry)
    entries.sort(key=lambda item: version_key(item.version), reverse=True)
    if not any(item.version == latest_stable for item in entries):
        raise ValueError(f"latest-stable release {latest_stable} is absent from releases manifest")
    return {
        "kind": "ReleaseCatalog",
        "schema_version": 1,
        "tool": "clud",
        "online_url": RELEASES_MANIFEST_URL,
        "install_catalog_url": INSTALL_CATALOG_URL,
        "channels": {"latest-stable": latest_stable},
        "releases": [entry.to_wire() for entry in entries],
    }


def write_releases_manifest(
    destination: Path,
    releases: Sequence[GithubRelease],
    latest_stable: str,
    fetch_bytes: FetchBytes,
    *,
    same_origin_downloads: dict[str, str] | None = None,
    verified_packages: VerifiedPackages | None = None,
) -> ReleasesManifestWire:
    manifest = releases_manifest_from_releases(
        releases,
        latest_stable,
        fetch_bytes,
        same_origin_downloads=same_origin_downloads,
        verified_packages=verified_packages,
    )
    destination.parent.mkdir(parents=True, exist_ok=True)
    destination.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    return manifest


def _format_size(size_bytes: int) -> str:
    if size_bytes >= 1024 * 1024:
        return f"{size_bytes / (1024 * 1024):.1f} MB"
    if size_bytes >= 1024:
        return f"{size_bytes / 1024:.1f} KB"
    return f"{size_bytes} B"


def _package_badge(pkg: PackageEntry) -> str:
    parts = [part for part in (pkg.os, pkg.arch, pkg.variant) if part]
    parts.append(_format_size(pkg.size_bytes))
    return " · ".join(parts)


def _render_package_items(packages: Sequence[PackageEntry], version: str) -> str:
    items = []
    esc_ver = html.escape(version, quote=True)
    for pkg in packages:
        href = html.escape(pkg.url, quote=True)
        name = html.escape(pkg.name)
        kind = html.escape(pkg.kind.to_wire(), quote=True)
        badge = html.escape(_package_badge(pkg))
        sha = html.escape(pkg.sha256)
        items.append(
            '<li class="pkg">'
            '<div class="pkg-head">'
            f'<a class="release-download" data-version="{esc_ver}" data-kind="{kind}" '
            f'href="{href}">{name}</a>'
            f'<span class="badge">{badge}</span>'
            "</div>"
            f'<code class="sha">sha256:{sha}</code>'
            "</li>"
        )
    return '<ul class="pkg-list">' + "".join(items) + "</ul>"


def _render_grouped_packages(packages: Sequence[PackageEntry], version: str) -> str:
    grouped: dict[PackageKind, list[PackageEntry]] = {}
    for pkg in packages:
        grouped.setdefault(pkg.kind, []).append(pkg)
    sections = []
    for kind in sorted(grouped, key=lambda item: _KIND_ORDER.get(item, 99)):
        title = html.escape(_KIND_TITLES.get(kind, kind.to_wire()))
        sections.append(f"<h3>{title}</h3>" + _render_package_items(grouped[kind], version))
    return "".join(sections)


def _render_history(releases: Sequence[ReleaseEntry], latest_version: str) -> str:
    older = [rel for rel in releases if rel.version != latest_version]
    if not older:
        return ""
    blocks = []
    for rel in older:
        ver = html.escape(rel.version)
        date = html.escape(rel.published_at[:10])
        count = len(rel.packages)
        tag_url = html.escape(rel.release_url, quote=True)
        blocks.append(
            "<details>"
            f"<summary>v{ver} · {date} · {count} packages</summary>"
            f'<p class="meta"><a href="{tag_url}">GitHub release {html.escape(rel.tag)}</a></p>'
            + _render_package_items(rel.packages, rel.version)
            + "</details>"
        )
    return (
        '<section class="card" aria-labelledby="history-title">'
        f'<h2 id="history-title">Historical releases ({len(older)})</h2>'
        '<p class="meta">Every published stable version with verified SHA-256 digests.</p>'
        + "".join(blocks)
        + "</section>"
    )


def render_releases_page(manifest: ReleasesManifestWire) -> str:
    """Render the complete all-packages & historical releases HTML page."""
    latest_version = manifest["channels"]["latest-stable"]
    releases = [ReleaseEntry.from_wire(rel) for rel in manifest["releases"]]
    latest = next((rel for rel in releases if rel.version == latest_version), None)
    if latest is None:
        raise ValueError("latest-stable release is absent from releases manifest")
    esc_ver = html.escape(latest_version)
    esc_tag = html.escape(latest.tag)
    esc_date = html.escape(latest.published_at[:10])
    esc_rel_url = html.escape(latest.release_url, quote=True)
    latest_html = _render_grouped_packages(latest.packages, latest_version)
    history_html = _render_history(releases, latest_version)
    return f"""<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="dark">
<title>clud releases — all packages (v{esc_ver})</title><style>{_STYLE}</style></head>
<body><main>
<header class="brand"><span class="prompt">&gt;_</span> clud releases
<nav class="nav"><a href="{INSTALL_HREF}">Install page</a>
<a href="{RELEASES_MANIFEST_HREF}">releases/manifest.json</a>
<a href="{INSTALL_CATALOG_HREF}">install/manifest.json</a></nav></header>
<section class="hero"><h1>All clud packages &amp; releases</h1>
<p>Direct verified download links for every package type in the latest stable release
(<strong>v{esc_ver}</strong>) plus full historical releases. Machine-readable catalog:
<a href="{RELEASES_MANIFEST_HREF}"><code>releases/manifest.json</code></a> (GitHub Pages CDN,
no API rate limit).</p></section>
<section class="card" aria-labelledby="latest-title">
<h2 id="latest-title">Latest stable release: v{esc_ver}</h2>
<p class="meta">Published {esc_date} · <a href="{esc_rel_url}">GitHub release {esc_tag}</a> ·
{len(latest.packages)} verified packages</p>
{latest_html}
</section>
{history_html}
<footer><a href="{INSTALL_HREF}">Recommended installer page</a>
<a href="{RELEASES_MANIFEST_HREF}">Full release manifest JSON</a>
<a href="{INSTALL_CATALOG_HREF}">Self-installer v1 catalog JSON</a></footer>
</main></body></html>
"""
