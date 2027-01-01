"""Build the public clud catalog from published GitHub release assets.

The generator deliberately does not infer an installable target from a wheel
name alone.  It opens each wheel and checks that the one clud executable that
the installer would extract is present and has executable bytes.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import struct
import sys
import time
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, replace
from enum import Enum
from email.message import Message
from pathlib import Path
from typing import Literal
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import Request, urlopen
from zipfile import ZipFile

from installer.wire import (
    CatalogAssetWire,
    CatalogReleaseWire,
    CatalogWire,
    DownloadFlavor,
    GithubAsset,
    GithubRelease,
    PlatformRowWire,
    PlatformWire,
    ReleaseOs,
    VariantWire,
    VerifiedAssetKey,
    VerifiedCatalogAsset,
    parse_github_releases,
    parse_download_flavor,
    parse_release_os,
)

FetchBytes = Callable[[str], bytes]


@dataclass(frozen=True)
class PlatformKey:
    """A catalog row's ``platform.os`` / ``platform.arch`` pair."""

    os: str
    arch: str


@dataclass(frozen=True)
class TargetSpec:
    os: ReleaseOs
    arch: str
    executable: str


def parse_target(row: tuple[str, ...]) -> TargetSpec:
    """Read one ``TARGETS`` / ``DIRECT_TARGETS`` row."""
    os_name, arch, executable = row
    return TargetSpec(parse_release_os(os_name), arch, executable)


@dataclass(frozen=True)
class LinuxVariant:
    """Linux host requirement and executable flavor; empty on other systems."""

    libc: str | None = None
    flavor: DownloadFlavor | None = None

    def platform(self, target: TargetSpec) -> PlatformWire:
        wire: PlatformWire = {"os": target.os.to_wire(), "arch": target.arch}
        if self.libc:
            wire["libc"] = self.libc
        return wire

    def variant(self) -> VariantWire:
        return {"flavor": self.flavor.to_wire()} if self.flavor else {}


SCHEMA = "https://zackees.github.io/manifest.json/v1/manifest.schema.json"
CATALOG_KIND: Literal["Catalog"] = "Catalog"
CATALOG_TOOL: Literal["clud"] = "clud"
ONLINE_URL = "https://talos-hq.github.io/clud/install/manifest.json"
ACCEPTED_ONLINE_URLS = (ONLINE_URL,)
# Fetch order: GitHub Pages, then the newest release's catalog on GitHub.
# Mirrors published_urls.rs.
INSTALL_CATALOG_URLS = (
    "https://talos-hq.github.io/clud/install/manifest.json",
    "https://github.com/talos-hq/clud/releases/latest/download/installer-candidate-manifest.json",
)
REPO_API = "https://api.github.com/repos/talos-hq/clud/releases"
TARGETS = {
    "win_amd64": ("windows", "x86_64", "clud.exe"),
    "win_arm64": ("windows", "aarch64", "clud.exe"),
    "macosx_10_15_x86_64": ("darwin", "x86_64", "clud"),
    "macosx_11_0_arm64": ("darwin", "aarch64", "clud"),
    "manylinux_2_17_x86_64.manylinux2014_x86_64": ("linux", "x86_64", "clud"),
    "manylinux_2_17_aarch64.manylinux2014_aarch64": ("linux", "aarch64", "clud"),
}
DIRECT_TARGETS = {
    "x86_64-pc-windows-msvc.exe": ("windows", "x86_64", "clud.exe"),
    "aarch64-pc-windows-msvc.exe": ("windows", "aarch64", "clud.exe"),
    "x86_64-apple-darwin": ("darwin", "x86_64", "clud"),
    "aarch64-apple-darwin": ("darwin", "aarch64", "clud"),
    "x86_64-unknown-linux-gnu": ("linux", "x86_64", "clud"),
    "aarch64-unknown-linux-gnu": ("linux", "aarch64", "clud"),
    "x86_64-unknown-linux-musl": ("linux", "x86_64", "clud"),
    "aarch64-unknown-linux-musl": ("linux", "aarch64", "clud"),
}
VERSION = re.compile(r"^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.+-]+)?$")


def version_key(version: str) -> tuple:
    match = re.match(r"^(\d+)\.(\d+)\.(\d+)(.*)$", version)
    if not match:
        raise ValueError(f"invalid version: {version}")
    major, minor, patch, suffix = match.groups()
    prerelease = suffix.split("+", 1)[0].removeprefix("-") if suffix.startswith("-") else ""
    identifiers = tuple(
        (0, int(part)) if part.isdecimal() else (1, part) for part in prerelease.split(".") if part
    )
    return int(major), int(minor), int(patch), int(not prerelease), identifiers


def wheel_target(name: str, version: str) -> TargetSpec | None:
    prefix = f"clud-{version}-py3-none-"
    if not name.startswith(prefix) or not name.endswith(".whl"):
        return None
    found = TARGETS.get(name[len(prefix) : -4])
    return parse_target(found) if found is not None else None


def direct_target(name: str, version: str) -> TargetSpec | None:
    prefix = f"clud-{version}-"
    if not name.startswith(prefix):
        return None
    found = DIRECT_TARGETS.get(name[len(prefix) :])
    return parse_target(found) if found is not None else None


def linux_variant(filename: str, os: ReleaseOs) -> LinuxVariant:
    """Describe the host requirement separately from the executable flavor."""
    if os is not ReleaseOs.LINUX:
        return LinuxVariant()
    if filename.endswith("-unknown-linux-musl"):
        return LinuxVariant(flavor=DownloadFlavor.STATIC_MUSL)
    if filename.endswith("-unknown-linux-gnu") or filename.endswith(".whl"):
        return LinuxVariant(libc="glibc", flavor=DownloadFlavor.GNU)
    raise ValueError(f"unclassified Linux release asset: {filename}")


def is_executable(data: bytes, executable: str) -> bool:
    return (
        data.startswith(b"MZ")
        if executable.endswith(".exe")
        else (data.startswith(b"\x7fELF") or data.startswith(b"\xcf\xfa\xed\xfe"))
    )


def verify_static_musl_elf(data: bytes, arch: str) -> None:  # noqa: C901
    """Reject truncated, wrong-architecture, or dynamically linked Linux assets."""
    if len(data) < 64 or data[:6] != b"\x7fELF\x02\x01":
        raise ValueError("static musl asset must be a little-endian ELF64 executable")
    if struct.unpack_from("<H", data, 16)[0] not in (2, 3):
        raise ValueError("static musl asset is not an ELF executable")
    machine = struct.unpack_from("<H", data, 18)[0]
    if machine != {"x86_64": 62, "aarch64": 183}[arch]:
        raise ValueError("static musl asset architecture mismatch")
    phoff = struct.unpack_from("<Q", data, 32)[0]
    phentsize, phnum = struct.unpack_from("<HH", data, 54)
    if not phnum or phentsize < 56 or phoff + phentsize * phnum > len(data):
        raise ValueError("static musl asset has an invalid program header table")
    for index in range(phnum):
        header = phoff + index * phentsize
        kind = struct.unpack_from("<I", data, header)[0]
        if kind == 3:  # PT_INTERP
            raise ValueError("static musl asset has a PT_INTERP loader")
        if kind != 2:  # PT_DYNAMIC
            continue
        offset = struct.unpack_from("<Q", data, header + 8)[0]
        size = struct.unpack_from("<Q", data, header + 32)[0]
        if offset + size > len(data) or size % 16:
            raise ValueError("static musl asset has an invalid dynamic table")
        for position in range(offset, offset + size, 16):
            if struct.unpack_from("<q", data, position)[0] == 1:  # DT_NEEDED
                raise ValueError("static musl asset has a DT_NEEDED dependency")


def _verify_elf_machine(data: bytes, arch: str) -> None:
    if len(data) < 20 or data[:6] != b"\x7fELF\x02\x01":
        raise ValueError("GNU asset is not a little-endian ELF64 executable")
    if struct.unpack_from("<H", data, 18)[0] != {"x86_64": 62, "aarch64": 183}[arch]:
        raise ValueError("GNU asset architecture mismatch")


def _verify_pe_machine(data: bytes, arch: str) -> None:
    if len(data) < 64 or data[:2] != b"MZ":
        raise ValueError("invalid PE executable")
    offset = struct.unpack_from("<I", data, 0x3C)[0]
    if offset + 6 > len(data) or data[offset : offset + 4] != b"PE\0\0":
        raise ValueError("invalid PE header")
    machine = struct.unpack_from("<H", data, offset + 4)[0]
    if machine != {"x86_64": 0x8664, "aarch64": 0xAA64}[arch]:
        raise ValueError("PE architecture mismatch")


def _verify_macho_cpu(data: bytes, arch: str) -> None:
    if len(data) < 32 or data[:4] != b"\xcf\xfa\xed\xfe":
        raise ValueError("invalid Mach-O executable")
    cpu = struct.unpack_from("<I", data, 4)[0]
    if cpu != {"x86_64": 0x01000007, "aarch64": 0x0100000C}[arch]:
        raise ValueError("Mach-O architecture mismatch")


def verify_native_executable(
    data: bytes, os: ReleaseOs, arch: str, flavor: DownloadFlavor | None
) -> None:
    """Check the advertised native format and machine before cataloging it."""
    if os is ReleaseOs.LINUX and flavor is DownloadFlavor.STATIC_MUSL:
        verify_static_musl_elf(data, arch)
    elif os is ReleaseOs.LINUX:
        _verify_elf_machine(data, arch)
    elif os is ReleaseOs.WINDOWS:
        _verify_pe_machine(data, arch)
    elif os is ReleaseOs.DARWIN:
        _verify_macho_cpu(data, arch)
    else:
        raise ValueError(f"unsupported release OS: {os.to_wire()}")


def verify_direct_executable(data: bytes, os_name: str, arch: str, flavor: str | None) -> None:
    """:func:`verify_native_executable` for callers that hold the catalog's wire names."""
    os = parse_release_os(os_name)
    if os is ReleaseOs.OTHER:
        raise ValueError(f"unsupported release OS: {os_name}")
    verify_native_executable(data, os, arch, parse_download_flavor(flavor) if flavor else None)


def executable_member(wheel_bytes: bytes, executable: str) -> str:
    from io import BytesIO

    with ZipFile(BytesIO(wheel_bytes)) as wheel:
        members = [
            name for name in wheel.namelist() if name.endswith(f".data/scripts/{executable}")
        ]
        if len(members) != 1:
            raise ValueError(f"wheel must contain exactly one {executable}: {members}")
        data = wheel.read(members[0])
        if not is_executable(data, executable):
            raise ValueError("clud is not a PE, ELF or Mach-O executable")
        return members[0]


def _direct_or_wheel_target(name: str, version: str) -> TargetSpec | None:
    return direct_target(name, version) or wheel_target(name, version)


def _asset_wire(
    asset: GithubAsset, media_type: str, size: int, sha256: str, url: str
) -> CatalogAssetWire:
    return {
        "filename": asset.name,
        "media_type": media_type,
        "size_bytes": size,
        "sha256": sha256,
        "urls": [url],
        "provides": ["clud"],
    }


def _reusable_asset(
    cached: VerifiedCatalogAsset | None,
    asset: GithubAsset,
    platform: PlatformWire,
    variant: VariantWire,
    media_type: str,
) -> CatalogAssetWire | None:
    """The cached row's asset when GitHub still advertises exactly those bytes."""
    if cached is None or asset.size is None or asset.url is None:
        return None
    digest = cached.asset["sha256"]
    current = _asset_wire(asset, media_type, asset.size, digest, asset.url)
    unchanged = (
        cached.platform == platform
        and cached.variant == variant
        and cached.asset == current
        and asset.digest == f"sha256:{digest}"
    )
    return current if unchanged else None


def _verify_asset_bytes(
    asset: GithubAsset,
    target: TargetSpec,
    flavor: DownloadFlavor | None,
    *,
    direct: bool,
    media_type: str,
    fetch_bytes: FetchBytes,
) -> CatalogAssetWire:
    if asset.url is None:
        raise ValueError(f"published asset has no download URL: {asset.name}")
    data = fetch_bytes(asset.url)
    digest = hashlib.sha256(data).hexdigest()
    if asset.digest != f"sha256:{digest}" or asset.size != len(data):
        raise ValueError(f"published asset digest/size mismatch: {asset.name}")
    if direct:
        verify_native_executable(data, target.os, target.arch, flavor)
    else:
        executable_member(data, target.executable)
    print(f"verified release asset: {asset.name} ({len(data)} bytes)", flush=True)
    return _asset_wire(asset, media_type, len(data), digest, asset.url)


def _platform_rows(
    release: GithubRelease,
    fetch_bytes: FetchBytes,
    verified_assets: Mapping[VerifiedAssetKey, VerifiedCatalogAsset],
) -> list[PlatformRowWire]:
    version = release.version
    rows: list[PlatformRowWire] = []
    seen = set()
    for asset in sorted(release.assets, key=lambda a: direct_target(a.name, version) is None):
        target = _direct_or_wheel_target(asset.name, version)
        if target is None:
            continue
        direct = direct_target(asset.name, version) is not None
        lv = linux_variant(asset.name, target.os)
        platform, variant = lv.platform(target), lv.variant()
        key = (
            target.os.to_wire(),
            target.arch,
            (("libc", lv.libc),) if lv.libc else (),
            tuple(sorted(variant.items())),
        )
        if key in seen:
            if direct:
                raise ValueError(f"duplicate platform variant in {version}: {key}")
            continue
        seen.add(key)
        media_type = "application/octet-stream" if direct else "application/zip"
        cached = verified_assets.get(VerifiedAssetKey(version, asset.name))
        wire = _reusable_asset(cached, asset, platform, variant, media_type)
        if wire is not None:
            print(f"reused verified release asset: {asset.name} ({asset.size} bytes)", flush=True)
        else:
            wire = _verify_asset_bytes(
                asset,
                target,
                lv.flavor,
                direct=direct,
                media_type=media_type,
                fetch_bytes=fetch_bytes,
            )
        row: PlatformRowWire = {"platform": platform, "asset": wire}
        if variant:
            row["variant"] = variant
        rows.append(row)
    rows.sort(
        key=lambda item: (
            item["platform"]["os"],
            item["platform"]["arch"],
            item.get("variant", {}).get("flavor", ""),
        )
    )
    return rows


def required_targets() -> set[PlatformKey]:
    return {PlatformKey(os_name, arch) for os_name, arch, _ in TARGETS.values()}


def release_targets(release: CatalogReleaseWire) -> set[PlatformKey]:
    platforms = [row["platform"] for row in release["platforms"]]
    return {PlatformKey(platform["os"], platform["arch"]) for platform in platforms}


def catalog_from_releases(
    releases: Sequence[GithubRelease],
    fetch_bytes: FetchBytes,
    verified_assets: Mapping[VerifiedAssetKey, VerifiedCatalogAsset] | None = None,
) -> CatalogWire:
    entries: list[CatalogReleaseWire] = []
    for release in releases:
        version = release.version
        if (
            release.draft
            or release.prerelease
            or not VERSION.fullmatch(version)
            or "-" in version
        ):
            continue
        rows = _platform_rows(release, fetch_bytes, verified_assets or {})
        if rows:
            entries.append(
                {"version": version, "published_at": release.published_at, "platforms": rows}
            )
    entries.sort(key=lambda entry: version_key(entry["version"]), reverse=True)
    prereleases = {release.version for release in releases if release.prerelease}
    stable = next(
        (
            entry["version"]
            for entry in entries
            if entry["version"] not in prereleases and release_targets(entry) == required_targets()
        ),
        None,
    )
    if not stable:
        raise ValueError("no complete installable stable release")
    return {
        "$schema": SCHEMA,
        "kind": CATALOG_KIND,
        "schema_version": 1,
        "tool": CATALOG_TOOL,
        "online_url": ONLINE_URL,
        "channels": {"latest-stable": stable},
        "releases": entries,
    }


class CatalogScope(Enum):
    """Whether a catalog is the one this site publishes for stable releases."""

    STABLE = "stable"
    UNRECOGNIZED = "unrecognized"


def parse_catalog_scope(catalog: CatalogWire) -> CatalogScope:
    if (
        catalog.get("kind") == CATALOG_KIND
        and catalog.get("schema_version") == 1
        and catalog.get("tool") == CATALOG_TOOL
        and catalog.get("online_url") in ACCEPTED_ONLINE_URLS
        and set(catalog["channels"]) == {"latest-stable"}
    ):
        return CatalogScope.STABLE
    return CatalogScope.UNRECOGNIZED


def candidate_catalog_from_release(
    candidate: GithubRelease, stable_catalog: CatalogWire, fetch_bytes: FetchBytes | None = None
) -> CatalogWire:
    """Bind one public prerelease to the previously published stable catalog."""
    version = candidate.version
    if candidate.draft or not candidate.prerelease:
        raise ValueError("candidate must be a public prerelease")
    if not VERSION.fullmatch(version) or "-" in version:
        raise ValueError("candidate requires a stable-form version")
    if parse_catalog_scope(stable_catalog) is not CatalogScope.STABLE:
        raise ValueError("previous stable catalog is invalid")
    previous = stable_catalog["channels"]["latest-stable"]
    if version_key(version) <= version_key(previous):
        raise ValueError("candidate must be newer than previous stable")
    previous_rows = stable_catalog["releases"]
    if not any(row["version"] == previous for row in previous_rows):
        raise ValueError("previous stable release is missing")
    if any(row["version"] == version for row in previous_rows):
        raise ValueError("candidate is already in the stable catalog")
    built = catalog_from_releases([replace(candidate, prerelease=False)], fetch_bytes or fetch)
    if built["channels"]["latest-stable"] != version:
        raise ValueError("candidate release is incomplete")
    return {
        **built,
        "channels": {"latest-stable": previous, "candidate": version},
        "releases": built["releases"] + previous_rows,
    }


GITHUB_API_HOST = "api.github.com"
_RETRYABLE_HTTP_STATUSES = frozenset({429, 500, 502, 503, 504})
_RATE_LIMIT_BODY_MARKERS = ("rate limit", "secondary rate limit", "abuse detection")


def github_token() -> str | None:
    """The workflow's token, if any: GH_TOKEN, then GITHUB_TOKEN."""
    for name in ("GH_TOKEN", "GITHUB_TOKEN"):
        value = os.environ.get(name, "").strip()
        if value:
            return value
    return None


def _rate_limit_remaining(headers: Message) -> int | None:
    try:
        return int(headers.get("X-RateLimit-Remaining", ""))
    except ValueError:
        return None


def is_github_rate_limit_error(error: HTTPError, body: str = "") -> bool:
    """True when an HTTP 403 is a transient GitHub API rate limit, not an auth denial."""
    if error.code != 403:
        return False
    headers = error.headers
    if headers is not None:
        if headers.get("Retry-After"):
            return True
        if _rate_limit_remaining(headers) == 0:
            return True
    lower = body.lower()
    return any(marker in lower for marker in _RATE_LIMIT_BODY_MARKERS)


def _read_http_error_body(error: HTTPError) -> str:
    try:
        raw = error.read()
    except Exception:
        return ""
    return raw.decode("utf-8", errors="replace") if isinstance(raw, bytes) else str(raw)


def retry_backoff_seconds(
    error: HTTPError,
    attempt: int,
    *,
    base_delay: float = 2.0,
    max_delay: float = 60.0,
    now_fn: Callable[[], float] = time.time,
) -> float:
    """Compute bounded backoff seconds, honoring Retry-After and X-RateLimit-Reset."""
    headers = error.headers
    if headers is not None:
        retry_after = headers.get("Retry-After")
        if retry_after:
            try:
                return min(max(float(retry_after), 0.0), max_delay)
            except ValueError:
                pass
        if _rate_limit_remaining(headers) == 0:
            reset = headers.get("X-RateLimit-Reset")
            if reset:
                try:
                    wait = float(reset) - now_fn() + 1.0
                    return min(max(wait, base_delay), max_delay)
                except ValueError:
                    pass
    return min(base_delay * (2**attempt), max_delay)


def _should_retry_http(error: HTTPError, body: str) -> bool:
    return error.code in _RETRYABLE_HTTP_STATUSES or is_github_rate_limit_error(error, body)


def fetch(
    url: str,
    *,
    max_attempts: int = 5,
    base_delay: float = 2.0,
    max_delay: float = 60.0,
    sleep_fn: Callable[[float], None] = time.sleep,
    now_fn: Callable[[], float] = time.time,
) -> bytes:
    token = github_token()
    is_github_api = urlsplit(url).hostname == GITHUB_API_HOST
    attempts = max(1, max_attempts)
    for attempt in range(attempts):
        request = Request(
            url,
            headers={"Accept": "application/vnd.github+json", "User-Agent": "clud-catalog"},
        )
        # Anonymous REST calls share a 60/hour limit per runner IP, and a 403 there
        # failed 2.8.63's post-promotion check and rolled the release back. Only
        # the metadata API gets the token; release asset bytes stay anonymous so
        # the checks still prove what the public downloads. Unredirected: the
        # token never follows a redirect to another host.
        if token and is_github_api:
            request.add_unredirected_header("Authorization", f"Bearer {token}")
        try:
            with urlopen(request, timeout=60) as response:
                return response.read()
        except HTTPError as error:
            body = _read_http_error_body(error)
            if attempt + 1 >= attempts or not _should_retry_http(error, body):
                raise
            delay = retry_backoff_seconds(
                error, attempt, base_delay=base_delay, max_delay=max_delay, now_fn=now_fn
            )
            print(
                f"catalog fetch HTTP {error.code} for {url} "
                f"(attempt {attempt + 1}/{attempts}); retrying in {delay:.1f}s",
                file=sys.stderr,
                flush=True,
            )
            sleep_fn(delay)
    raise AssertionError("unreachable")


def fetch_first(urls: tuple[str, ...], fetch_bytes: FetchBytes = fetch) -> bytes:
    """The first of `urls` that answers; raises the last error otherwise."""
    error: Exception | None = None
    for url in urls:
        try:
            return fetch_bytes(url)
        except OSError as exc:
            error = exc
    raise OSError(f"every published URL failed: {urls}") from error


def published_releases(fetch_bytes: FetchBytes = fetch) -> list[GithubRelease]:
    releases: list[GithubRelease] = []
    page = 1
    while True:
        batch = parse_github_releases(fetch_bytes(f"{REPO_API}?per_page=100&page={page}"))
        # An authenticated listing can include drafts the public never sees.
        releases.extend(release for release in batch if not release.draft)
        if len(batch) < 100:
            return releases
        page += 1


def write_catalog(
    destination: Path,
    releases: Sequence[GithubRelease],
    fetch_bytes: FetchBytes = fetch,
    verified_assets: Mapping[VerifiedAssetKey, VerifiedCatalogAsset] | None = None,
) -> CatalogWire:
    catalog = catalog_from_releases(releases, fetch_bytes, verified_assets)
    destination.parent.mkdir(parents=True, exist_ok=True)
    destination.write_text(json.dumps(catalog, indent=2) + "\n", encoding="utf-8")
    return catalog
