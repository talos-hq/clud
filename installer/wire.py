"""Typed GitHub release input and self-installer catalog output."""

from __future__ import annotations

import json
import re
from dataclasses import dataclass
from enum import Enum
from typing import Literal, NotRequired, TypedDict

_HEX64 = re.compile(r"[0-9a-f]{64}")


class ReleaseOs(Enum):
    WINDOWS = "windows"
    DARWIN = "darwin"
    LINUX = "linux"
    OTHER = "other"

    def to_wire(self) -> str:
        return self.value

    # Site verification errors print the parsed page links.
    def __repr__(self) -> str:
        return repr(self.value)


def parse_release_os(text: str) -> ReleaseOs:
    try:
        return ReleaseOs(text)
    except ValueError:
        return ReleaseOs.OTHER


class DownloadFlavor(Enum):
    STATIC_MUSL = "static-musl"
    GNU = "gnu"
    NATIVE = "native"
    INSTALLER = "installer"
    OTHER = "other"

    def to_wire(self) -> str:
        return self.value

    # Site verification errors print the parsed page links.
    def __repr__(self) -> str:
        return repr(self.value)


def parse_download_flavor(text: str) -> DownloadFlavor:
    try:
        return DownloadFlavor(text)
    except ValueError:
        return DownloadFlavor.OTHER


@dataclass(frozen=True)
class GithubAsset:
    name: str
    url: str | None
    size: int | None
    digest: str | None


@dataclass(frozen=True)
class GithubRelease:
    """The fields the site generator reads from a GitHub release."""

    tag: str
    draft: bool
    prerelease: bool
    published_at: str | None
    html_url: str | None
    assets: tuple[GithubAsset, ...]

    @property
    def version(self) -> str:
        return self.tag.removeprefix("v")


def parse_github_asset(raw: object) -> GithubAsset | None:
    """One release asset; ``None`` when it is not an object with a name."""
    if not isinstance(raw, dict):
        return None
    name, url = raw.get("name"), raw.get("browser_download_url")
    size, digest = raw.get("size"), raw.get("digest")
    if not isinstance(name, str):
        return None
    return GithubAsset(
        name=name,
        url=url if isinstance(url, str) else None,
        size=size if isinstance(size, int) and not isinstance(size, bool) else None,
        digest=digest if isinstance(digest, str) else None,
    )


def parse_github_release(raw: object) -> GithubRelease:
    if not isinstance(raw, dict) or not isinstance(raw.get("tag_name"), str):
        raise ValueError("GitHub release has no tag_name")
    published_at, html_url = raw.get("published_at"), raw.get("html_url")
    assets = raw.get("assets")
    parsed = map(parse_github_asset, assets if isinstance(assets, list) else [])
    return GithubRelease(
        tag=raw["tag_name"],
        draft=bool(raw.get("draft")),
        prerelease=bool(raw.get("prerelease")),
        published_at=published_at if isinstance(published_at, str) else None,
        html_url=html_url if isinstance(html_url, str) else None,
        assets=tuple(asset for asset in parsed if asset is not None),
    )


def parse_github_release_document(raw: str | bytes) -> GithubRelease:
    return parse_github_release(json.loads(raw))


def parse_github_releases(raw: str | bytes) -> list[GithubRelease]:
    """Decode one page of the GitHub releases listing."""
    page = json.loads(raw)
    if not isinstance(page, list):
        raise ValueError("GitHub releases listing is not an array")
    return [parse_github_release(item) for item in page]


class PlatformWire(TypedDict):
    os: str
    arch: str
    libc: NotRequired[str]


class VariantWire(TypedDict):
    flavor: NotRequired[str]


class CatalogAssetWire(TypedDict):
    filename: str
    media_type: str
    size_bytes: int
    sha256: str
    urls: list[str]
    provides: list[str]


class PlatformRowWire(TypedDict):
    platform: PlatformWire
    asset: NotRequired[CatalogAssetWire]
    variant: NotRequired[VariantWire]


class CatalogReleaseWire(TypedDict):
    version: str
    published_at: str | None
    platforms: list[PlatformRowWire]


ChannelsWire = TypedDict("ChannelsWire", {"latest-stable": str, "candidate": NotRequired[str]})
CatalogWire = TypedDict(
    "CatalogWire",
    {
        "$schema": str,
        "kind": Literal["Catalog"],
        "schema_version": int,
        "tool": Literal["clud"],
        "online_url": str,
        "channels": ChannelsWire,
        "releases": list[CatalogReleaseWire],
    },
)


def parse_catalog(raw: str | bytes) -> CatalogWire:
    """Decode a published catalog, checking the shape its readers rely on.

    The rows stay the decoded objects: a candidate catalog republishes them.
    """
    doc = json.loads(raw)
    try:
        well_formed = isinstance(doc["channels"], dict) and all(
            isinstance(release["version"], str)
            and all(
                isinstance(row["platform"]["os"], str) and isinstance(row["platform"]["arch"], str)
                for row in release["platforms"]
            )
            for release in doc["releases"]
        )
    except (KeyError, TypeError) as error:
        raise ValueError("installer catalog is malformed") from error
    if not well_formed:
        raise ValueError("installer catalog is malformed")
    return doc


@dataclass(frozen=True)
class VerifiedAssetKey:
    version: str
    filename: str


@dataclass(frozen=True)
class VerifiedCatalogAsset:
    platform: PlatformWire
    variant: VariantWire
    asset: CatalogAssetWire


def parse_platform(raw: object) -> PlatformWire | None:
    if not isinstance(raw, dict) or not set(raw) <= {"os", "arch", "libc"}:
        return None
    os_name, arch, libc = raw.get("os"), raw.get("arch"), raw.get("libc")
    if not isinstance(os_name, str) or not isinstance(arch, str):
        return None
    if "libc" not in raw:
        return {"os": os_name, "arch": arch}
    return {"os": os_name, "arch": arch, "libc": libc} if isinstance(libc, str) else None


def parse_variant(raw: object) -> VariantWire | None:
    if not isinstance(raw, dict) or not raw:
        return {}
    flavor = raw.get("flavor")
    return {"flavor": flavor} if set(raw) == {"flavor"} and isinstance(flavor, str) else None


def parse_catalog_asset(raw: object) -> CatalogAssetWire | None:
    if not isinstance(raw, dict):
        return None
    filename, media_type, sha256 = raw.get("filename"), raw.get("media_type"), raw.get("sha256")
    size, urls, provides = raw.get("size_bytes"), raw.get("urls"), raw.get("provides")
    if (
        not isinstance(filename, str)
        or not isinstance(media_type, str)
        or not isinstance(sha256, str)
        or not _HEX64.fullmatch(sha256)
        or not isinstance(size, int)
        or not isinstance(urls, list)
        or not isinstance(provides, list)
    ):
        return None
    return {
        "filename": filename,
        "media_type": media_type,
        "size_bytes": size,
        "sha256": sha256,
        "urls": urls,
        "provides": provides,
    }


def parse_verified_row(raw: object) -> VerifiedCatalogAsset | None:
    if not isinstance(raw, dict):
        return None
    platform = parse_platform(raw.get("platform"))
    variant = parse_variant(raw.get("variant"))
    asset = parse_catalog_asset(raw.get("asset"))
    if platform is None or variant is None or asset is None:
        return None
    return VerifiedCatalogAsset(platform, variant, asset)


def parse_verified_assets(
    raw: str | bytes, accepted_urls: tuple[str, ...]
) -> dict[VerifiedAssetKey, VerifiedCatalogAsset]:
    """Index a published catalog's assets; malformed parts are simply not reusable."""
    catalog = json.loads(raw)
    if (
        not isinstance(catalog, dict)
        or catalog.get("kind") != "Catalog"
        or catalog.get("schema_version") != 1
        or catalog.get("tool") != "clud"
        or catalog.get("online_url") not in accepted_urls
        or not isinstance(catalog.get("releases"), list)
    ):
        return {}
    verified: dict[VerifiedAssetKey, VerifiedCatalogAsset] = {}
    for release in catalog["releases"]:
        version = release.get("version") if isinstance(release, dict) else None
        platforms = release.get("platforms") if isinstance(release, dict) else None
        if not isinstance(version, str) or not isinstance(platforms, list):
            continue
        for row in filter(None, map(parse_verified_row, platforms)):
            verified[VerifiedAssetKey(version, row.asset["filename"])] = row
    return verified
