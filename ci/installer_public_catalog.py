"""Resolve one exact native asset from an anonymous public release catalog."""

from __future__ import annotations

import json
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from io import BytesIO
from typing import TypedDict
from urllib.request import Request, urlopen
from zipfile import ZipFile

from ci.public_release import REPO
from ci.release_wire import parse_int, parse_str
from installer.catalog import ONLINE_URL, VERSION, executable_member


class ReleaseEvidenceMode(Enum):
    """Whether the gate checks an unpromoted candidate or the live release."""

    CANDIDATE = "candidate"
    RELEASED = "released"


class HostOs(Enum):
    LINUX = "linux"
    DARWIN = "darwin"
    WINDOWS = "windows"
    OTHER = "other"


class AssetMedia(Enum):
    DIRECT = "application/octet-stream"
    WHEEL = "application/zip"
    OTHER = "other"


class PublicAssetDict(TypedDict):
    """Asset fields that installer-check.yml copies into its job environment."""

    version: str
    sha256: str
    size_bytes: int
    url: str
    filename: str


@dataclass(frozen=True)
class NativeAsset:
    """Catalog asset; empty fields were missing and fail the final checks."""

    filename: str
    media: AssetMedia
    sha256: str
    size_bytes: int
    urls: tuple[str, ...]


@dataclass(frozen=True)
class PlatformRow:
    os_name: str
    arch: str
    flavor: str | None
    static_musl: bool
    asset: NativeAsset


@dataclass(frozen=True)
class PublicInstallerCatalog:
    """Channel pointers and the rows of one release; None rows mean no release."""

    latest_stable: str | None
    candidate: str | None
    has_candidate: bool
    platforms: tuple[PlatformRow, ...] | None


def parse_evidence_mode(raw: str) -> ReleaseEvidenceMode | None:
    return next((item for item in ReleaseEvidenceMode if item.value == raw), None)


def parse_host_os(raw: str) -> HostOs:
    return next((item for item in HostOs if item.value == raw), HostOs.OTHER)


def parse_platform_row(raw: object) -> PlatformRow:
    """Decode one `platforms` entry of a catalog release."""
    row = raw if isinstance(raw, Mapping) else {}
    host, asset, variant = row.get("platform"), row.get("asset"), row.get("variant")
    host = host if isinstance(host, Mapping) else {}
    asset = asset if isinstance(asset, Mapping) else {}
    urls, media = asset.get("urls"), asset.get("media_type")
    return PlatformRow(
        os_name=parse_str(host.get("os")) or "",
        arch=parse_str(host.get("arch")) or "",
        flavor=parse_str(variant.get("flavor")) if isinstance(variant, Mapping) else None,
        static_musl=variant == {"flavor": "static-musl"},
        asset=NativeAsset(
            filename=parse_str(asset.get("filename")) or "",
            media=next((item for item in AssetMedia if item.value == media), AssetMedia.OTHER),
            sha256=parse_str(asset.get("sha256")) or "",
            size_bytes=parse_int(asset.get("size_bytes")) or 0,
            urls=tuple(map(str, urls)) if isinstance(urls, list) else (),
        ),
    )


def parse_platform_rows(raw: object) -> tuple[PlatformRow, ...]:
    """Decode the `platforms` list of one catalog release."""
    return tuple(map(parse_platform_row, raw)) if isinstance(raw, list) else ()


def parse_public_catalog(raw: bytes, version: str) -> PublicInstallerCatalog:
    """Decode the channels and ``version``'s rows of a published catalog."""
    doc: object = json.loads(raw)
    channels = doc.get("channels") if isinstance(doc, Mapping) else None
    releases = doc.get("releases") if isinstance(doc, Mapping) else None
    if not isinstance(channels, Mapping) or not isinstance(releases, list):
        raise ValueError("public catalog lacks channels or releases")
    release = next(
        (row for row in releases if isinstance(row, Mapping) and row.get("version") == version),
        None,
    )
    return PublicInstallerCatalog(
        latest_stable=parse_str(channels.get("latest-stable")),
        candidate=parse_str(channels.get("candidate")),
        has_candidate="candidate" in channels,
        platforms=None if release is None else parse_platform_rows(release.get("platforms")),
    )


def native_row(platforms: tuple[PlatformRow, ...], os_name: str, arch: str) -> PlatformRow:
    """The one catalog row the native installer installs on this host.

    Linux takes the static musl binary. Since #2863 macOS ships one universal
    binary that the catalog cannot name (installed clud versions accept only
    per-architecture rows), so a macOS release resolves to its wheel, whose
    thin executable the installer extracts; older releases keep their direct
    per-architecture binary.
    """
    host = parse_host_os(os_name)
    rows = [
        row
        for row in platforms
        if row.os_name == os_name
        and row.arch == arch
        and (host is not HostOs.LINUX or row.static_musl)
    ]
    direct = [row for row in rows if row.asset.media is AssetMedia.DIRECT]
    if not direct and host is HostOs.DARWIN:
        direct = [row for row in rows if row.asset.media is AssetMedia.WHEEL]
    if len(direct) != 1:
        raise ValueError("public catalog lacks one exact native asset")
    return direct[0]


def executable_bytes(row: PlatformRow, payload: bytes) -> bytes:
    """The executable a row installs: the asset itself, or a wheel's clud."""
    if row.asset.media is AssetMedia.DIRECT:
        return payload
    member = executable_member(payload, "clud")
    with ZipFile(BytesIO(payload)) as wheel:
        return wheel.read(member)


def catalog_url(mode: ReleaseEvidenceMode, tag: str) -> str:
    version = tag.removeprefix("v")
    if not VERSION.fullmatch(version) or "-" in version or "+" in version:
        raise ValueError("public release tag must be a stable-form version")
    if mode is ReleaseEvidenceMode.CANDIDATE:
        return (
            f"https://github.com/{REPO}/releases/download/{tag}/installer-candidate-manifest.json"
        )
    return ONLINE_URL


def _require_channels(
    catalog: PublicInstallerCatalog, mode: ReleaseEvidenceMode, version: str
) -> None:
    is_candidate = mode is ReleaseEvidenceMode.CANDIDATE
    if (catalog.candidate if is_candidate else catalog.latest_stable) != version:
        raise ValueError("public catalog channel points to a different version")
    if is_candidate and catalog.latest_stable == version:
        raise ValueError("candidate incorrectly became latest stable")
    if not is_candidate and catalog.has_candidate:
        raise ValueError("canonical catalog exposes a candidate channel")


# stringly: edge - installer-check.yml passes its `MODE` environment text here
def resolve(mode: str, tag: str, os_name: str, arch: str) -> PublicAssetDict:
    """Parse the workflow's mode, then resolve one asset."""
    parsed = parse_evidence_mode(mode)
    if parsed is None:
        raise ValueError("invalid public installer mode")
    return resolve_asset(parsed, tag, os_name, arch)


def resolve_asset(
    mode: ReleaseEvidenceMode, tag: str, os_name: str, arch: str
) -> PublicAssetDict:
    """Resolve one native asset from the published catalog."""
    url = catalog_url(mode, tag)
    request = Request(url, headers={"User-Agent": "clud-public-installer-gate"})
    with urlopen(request, timeout=120) as response:
        if not response.geturl().startswith("https://"):
            raise ValueError("public catalog redirected away from HTTPS")
        data = response.read(8 * 1024 * 1024 + 1)
    if len(data) > 8 * 1024 * 1024:
        raise ValueError("public catalog exceeds size limit")
    version = tag.removeprefix("v")
    catalog = parse_public_catalog(data, version)
    _require_channels(catalog, mode, version)
    if catalog.platforms is None:
        raise ValueError(f"public catalog has no release {version}")
    asset = native_row(catalog.platforms, os_name, arch).asset
    expected_url = f"https://github.com/{REPO}/releases/download/{tag}/{asset.filename}"
    if asset.urls != (expected_url,):
        raise ValueError("public native asset URL is not fixed to the release tag")
    if len(asset.sha256) != 64 or asset.size_bytes <= 0:
        raise ValueError("public native asset has invalid digest or size")
    return {
        "version": version,
        "sha256": asset.sha256,
        "size_bytes": asset.size_bytes,
        "url": expected_url,
        "filename": asset.filename,
    }
