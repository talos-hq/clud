#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "running-process==4.10.1",
# ]
# ///
# managed-by: clud
"""computer_use/ensure.py — lazily download, verify, and run Talos HQ Computer Use.

Resolves the host archive from the published zackees/manifest.json v1 Catalog
(GitHub Pages primary, latest GitHub Release asset fallback), verifies exact
byte size and SHA-256 before unpacking into ~/.clud/libexec/cua-driver/, and
writes .clud-pin + ~/.clud/state/computer-use/active.json so both this uv
script and `clud computer-use` share the exact same verified installation.

Usage:
  "$CLUD_EXE" tool run computer_use/ensure.py -- status [--json]
  "$CLUD_EXE" tool run computer_use/ensure.py -- path
  "$CLUD_EXE" tool run computer_use/ensure.py -- install [--channel latest-stable]
  "$CLUD_EXE" tool run computer_use/ensure.py -- run -- doctor
"""

from __future__ import annotations

import argparse
import enum
import hashlib
import io
import json
import os
import platform
import shutil
import stat
import sys
import tarfile
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import TypedDict
from urllib.parse import urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener
from zipfile import ZipFile

from running_process import RunningProcess

ONLINE_URL = "https://talos-hq.github.io/computer-use/install/manifest.json"
# Ordered fetch list: GitHub Pages primary, GitHub Release fallback.
CATALOG_URLS = (
    "https://talos-hq.github.io/computer-use/install/manifest.json",
    "https://github.com/talos-hq/computer-use/releases/latest/download/computer-use-manifest.json",
)
ALLOWED_CATALOG_HOSTS = frozenset(
    {
        "talos-hq.github.io",
        "github.com",
        "release-assets.githubusercontent.com",
        "objects.githubusercontent.com",
    }
)
ALLOWED_CDN_HOSTS = frozenset(
    {"release-assets.githubusercontent.com", "objects.githubusercontent.com"}
)
MAX_CATALOG_BYTES = 2 * 1024 * 1024
MARKER = ".clud-pin"
OVERRIDE_ENV = "CLUD_CUA_DRIVER"
CREDENTIAL_TOKENS = ("API_KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL", "PRIVATE_KEY")


HTTPS_SCHEME = "https"


class OsName(enum.Enum):
    LINUX = "linux"
    DARWIN = "darwin"
    WINDOWS = "windows"

    def to_wire(self) -> str:
        return self.value


class Arch(enum.Enum):
    AARCH64 = "aarch64"
    X86_64 = "x86_64"
    UNIVERSAL = "universal"

    def to_wire(self) -> str:
        return self.value


# Any machine not listed here is treated as x86_64.
MACHINE_ARCH: dict[str, Arch] = {"arm64": Arch.AARCH64, "aarch64": Arch.AARCH64}


class MediaType(enum.Enum):
    TAR_GZ = "application/gzip"
    ZIP = "application/zip"


class DriverSource(enum.Enum):
    OVERRIDE = "override"
    MANAGED = "managed"

    def to_wire(self) -> str:
        return self.value


@dataclass(frozen=True)
class HostSpec:
    os_name: OsName
    arch: Arch
    target: str
    binary_rel: str


@dataclass(frozen=True)
class LegacyInstall:
    binary: Path
    version: str


@dataclass(frozen=True)
class ResolvedDriver:
    path: Path
    source: DriverSource
    version: str


class ActiveRecordWire(TypedDict):
    version: str
    target: str
    sha256: str
    binary: str


@dataclass(frozen=True)
class ActiveRecord:
    """The managed install that active.json points at."""

    version: str
    target: str
    sha256: str
    binary: str

    def to_wire(self) -> ActiveRecordWire:
        return {
            "version": self.version,
            "target": self.target,
            "sha256": self.sha256,
            "binary": self.binary,
        }


@dataclass(frozen=True)
class CatalogAsset:
    url: str
    filename: str
    sha256: str
    size_bytes: int
    media_type: MediaType


@dataclass(frozen=True)
class CatalogBuild:
    os_name: OsName | None
    arch: Arch | None
    asset: CatalogAsset | None  # None when the entry is malformed


@dataclass(frozen=True)
class CatalogRelease:
    version: str
    builds: tuple[CatalogBuild, ...]


@dataclass(frozen=True)
class CatalogChannel:
    name: str
    version: str


@dataclass(frozen=True)
class Catalog:
    header_ok: bool
    channels: tuple[CatalogChannel, ...]
    releases: tuple[CatalogRelease, ...]


@dataclass(frozen=True)
class AssetSpec:
    """The one archive to install, and where its driver binary lives inside."""

    record: ActiveRecord
    asset: CatalogAsset


class StatusWire(TypedDict):
    os: str
    arch: str
    target: str
    manifest_url: str
    installed: bool
    driver: str | None
    source: str | None
    version: str | None


class DriverEnv(dict[str, str]):
    """Sanitized environment mapping for cua-driver."""


def parse_os_name(text: object) -> OsName | None:
    try:
        return OsName(text)
    except ValueError:
        return None


def host_spec() -> HostSpec:
    """Return host platform specification for the computer-use manifest."""
    sys_name = platform.system().lower()
    os_name = parse_os_name(sys_name)
    arch = MACHINE_ARCH.get(platform.machine().lower(), Arch.X86_64)
    short_arch = "arm64" if arch is Arch.AARCH64 else "x64"
    if os_name is OsName.LINUX:
        return HostSpec(os_name, arch, f"linux-{short_arch}", "cua-driver")
    if os_name is OsName.DARWIN:
        return HostSpec(
            os_name, arch, f"darwin-{short_arch}", "ComputerUse.app/Contents/MacOS/cua-driver"
        )
    if os_name is OsName.WINDOWS:
        return HostSpec(os_name, arch, f"win32-{short_arch}", "cua-driver.exe")
    raise RuntimeError(f"unsupported OS for computer-use: {sys_name}")


def home_dir() -> Path:
    return Path.home()


def active_state_path(home: Path) -> Path:
    return home / ".clud" / "state" / "computer-use" / "active.json"


def managed_dir(home: Path, version: str, sha256: str) -> Path:
    return home / ".clud" / "libexec" / "cua-driver" / f"{version}-{sha256[:16]}"


def file_sha256(path: Path) -> str | None:
    try:
        digest = hashlib.sha256()
        with path.open("rb") as fh:
            for chunk in iter(lambda: fh.read(1 << 16), b""):
                digest.update(chunk)
        return digest.hexdigest()
    except OSError:
        return None


def verified_managed(directory: Path, archive_sha: str, binary_rel: str) -> Path | None:
    marker = directory / MARKER
    try:
        lines = marker.read_text(encoding="utf-8").splitlines()
    except OSError:
        return None
    if len(lines) < 2 or lines[0] != archive_sha:
        return None
    binary = directory / binary_rel
    if not binary.is_file():
        return None
    return binary if file_sha256(binary) == lines[1] else None


def parse_active_record(text: str) -> ActiveRecord | None:
    """The recorded install, or None when any field is missing or unsafe as a path."""
    data = json.loads(text)
    if not isinstance(data, dict):
        return None
    sha = data.get("sha256", "")
    version = data.get("version", "")
    binary = data.get("binary", "")
    target = data.get("target")
    if not (
        isinstance(sha, str)
        and len(sha) == 64
        and all(c in "0123456789abcdef" for c in sha)
        and isinstance(version, str)
        and version
        and "/" not in version
        and "\\" not in version
        and ".." not in version
        and isinstance(binary, str)
        and binary
        and ".." not in binary
        and isinstance(target, str)
    ):
        return None
    return ActiveRecord(version=version, target=target, sha256=sha, binary=binary)


def read_active_record(home: Path, target: str) -> ActiveRecord | None:
    try:
        record = parse_active_record(active_state_path(home).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    return record if record is not None and record.target == target else None


def write_active_record(home: Path, record: ActiveRecord) -> None:
    path = active_state_path(home)
    path.parent.mkdir(parents=True, exist_ok=True)
    payload = json.dumps(record.to_wire(), indent=2) + "\n"
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=path.parent)
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(payload)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp_path, path)
    except BaseException:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def _scan_legacy_managed(home: Path, binary_rel: str) -> LegacyInstall | None:
    """Find a verified managed install written before active.json existed."""
    root = home / ".clud" / "libexec" / "cua-driver"
    if not root.is_dir():
        return None
    for entry in sorted(root.iterdir(), reverse=True):
        if not entry.is_dir() or "-" not in entry.name:
            continue
        version, sha_prefix = entry.name.rsplit("-", 1)
        try:
            lines = (entry / MARKER).read_text(encoding="utf-8").splitlines()
        except OSError:
            continue
        if len(lines) < 2 or not lines[0].startswith(sha_prefix):
            continue
        binary = verified_managed(entry, lines[0], binary_rel)
        if binary is not None:
            return LegacyInstall(binary, version)
    return None


def resolve_existing(home: Path, target: str, binary_rel: str = "") -> ResolvedDriver | None:
    """Return the resolved driver if an override or verified install exists."""
    override = os.environ.get(OVERRIDE_ENV, "").strip()
    if override:
        path = Path(override)
        if not path.is_file():
            raise RuntimeError(f"{OVERRIDE_ENV}={override} is not an executable file")
        return ResolvedDriver(path, DriverSource.OVERRIDE, "override")
    record = read_active_record(home, target)
    if record is not None:
        directory = managed_dir(home, record.version, record.sha256)
        binary = verified_managed(directory, record.sha256, record.binary)
        if binary is not None:
            return ResolvedDriver(binary, DriverSource.MANAGED, record.version)
    if binary_rel:
        legacy = _scan_legacy_managed(home, binary_rel)
        if legacy is not None:
            return ResolvedDriver(legacy.binary, DriverSource.MANAGED, legacy.version)
    return None


def _is_clean_https(url: str) -> bool:
    parsed = urlsplit(url)
    return (
        parsed.scheme == HTTPS_SCHEME
        and bool(parsed.hostname)
        and parsed.username is None
        and parsed.password is None
        and parsed.port is None
        and not parsed.fragment
    )


def validate_release_url(url: str, version: str, *, initial: bool) -> None:
    parsed = urlsplit(url)
    is_release = parsed.hostname == "github.com" and parsed.path.startswith(
        f"/talos-hq/computer-use/releases/download/computer-use-v{version}/"
    )
    is_cdn = parsed.hostname in ALLOWED_CDN_HOSTS
    allowed = (is_release and not parsed.query) if initial else (is_release or is_cdn)
    if not (_is_clean_https(url) and allowed):
        raise RuntimeError(f"unapproved computer-use download URL: {url}")


def _validate_catalog_url(url: str) -> None:
    parsed = urlsplit(url)
    if not (_is_clean_https(url) and parsed.hostname in ALLOWED_CATALOG_HOSTS):
        raise RuntimeError(f"unapproved computer-use catalog URL: {url}")


class _ValidatedRedirect(HTTPRedirectHandler):
    def __init__(self, check) -> None:
        self._check = check

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        self._check(newurl)
        return super().redirect_request(req, fp, code, msg, headers, newurl)


def fetch_bytes(url: str, *, max_bytes: int, check_redirect) -> bytes:
    opener = build_opener(_ValidatedRedirect(check_redirect))
    req = Request(url, headers={"User-Agent": "clud-computer-use-ensure"})
    with opener.open(req, timeout=60) as resp:
        data = resp.read(max_bytes + 1)
    if len(data) > max_bytes:
        raise RuntimeError(f"download exceeded size bound ({max_bytes} bytes): {url}")
    return data


def parse_catalog_asset(raw: object) -> CatalogAsset | None:
    asset = raw if isinstance(raw, dict) else {}
    url = (asset.get("urls") or [None])[0]
    filename = asset.get("filename")
    sha256 = asset.get("sha256")
    size_bytes = asset.get("size_bytes")
    try:
        media_type = MediaType(asset.get("media_type"))
    except ValueError:
        return None
    if not (
        isinstance(url, str)
        and isinstance(filename, str)
        and isinstance(sha256, str)
        and len(sha256) == 64
        and isinstance(size_bytes, int)
        and size_bytes > 0
    ):
        return None
    return CatalogAsset(url, filename, sha256, size_bytes, media_type)


def parse_catalog_build(raw: object) -> CatalogBuild:
    entry = raw if isinstance(raw, dict) else {}
    host = entry.get("platform") or {}
    try:
        arch = Arch(host.get("arch"))
    except ValueError:
        arch = None
    return CatalogBuild(
        os_name=parse_os_name(host.get("os")),
        arch=arch,
        asset=parse_catalog_asset(entry.get("asset")),
    )


def parse_catalog(text: str) -> Catalog:
    """Decode the v1 Catalog; what is wrong with an entry is reported only if it is selected."""
    data = json.loads(text)
    catalog = data if isinstance(data, dict) else {}
    header_ok = (
        catalog.get("kind") == "Catalog"
        and catalog.get("schema_version") == 1
        and catalog.get("tool") == "computer-use"
        and catalog.get("online_url") == ONLINE_URL
    )
    if not header_ok:
        return Catalog(header_ok=False, channels=(), releases=())
    channels = catalog.get("channels") or {}
    return Catalog(
        header_ok=True,
        channels=tuple(
            CatalogChannel(name, version)
            for name, version in channels.items()
            if isinstance(version, str)
        ),
        releases=tuple(
            CatalogRelease(
                version=item["version"],
                builds=tuple(parse_catalog_build(b) for b in item.get("platforms") or []),
            )
            for item in catalog.get("releases") or []
            if isinstance(item.get("version"), str)
        ),
    )


def _find_build(release: CatalogRelease, os_name: OsName, arch: Arch) -> CatalogBuild | None:
    return next((b for b in release.builds if b.os_name is os_name and b.arch is arch), None)


def resolve_catalog_asset(
    catalog: Catalog, host: HostSpec, channel: str = "latest-stable"
) -> AssetSpec:
    if not catalog.header_ok:
        raise RuntimeError("invalid computer-use manifest.json Catalog header")
    version = next((item.version for item in catalog.channels if item.name == channel), None)
    if not version or "/" in version or ".." in version:
        raise RuntimeError(f"channel {channel!r} not found in computer-use manifest")
    release = next((item for item in catalog.releases if item.version == version), None)
    if release is None:
        raise RuntimeError(f"release {version!r} missing from computer-use manifest")
    build = _find_build(release, host.os_name, host.arch)
    if build is None and host.os_name is OsName.DARWIN:
        build = _find_build(release, OsName.DARWIN, Arch.UNIVERSAL)
    if build is None:
        raise RuntimeError(
            f"no computer-use build for {host.os_name.to_wire()}/{host.arch.to_wire()} in {version}"
        )
    asset = build.asset
    if asset is None:
        raise RuntimeError("malformed computer-use asset in manifest")
    validate_release_url(asset.url, version, initial=True)
    if not asset.url.endswith(f"/{asset.filename}"):
        raise RuntimeError("computer-use asset URL does not match filename")
    return AssetSpec(ActiveRecord(version, host.target, asset.sha256, host.binary_rel), asset)


def fetch_catalog() -> Catalog:
    last_error: Exception | None = None
    for url in CATALOG_URLS:
        try:
            _validate_catalog_url(url)
            raw = fetch_bytes(
                url,
                max_bytes=MAX_CATALOG_BYTES,
                check_redirect=_validate_catalog_url,
            )
            return parse_catalog(raw.decode("utf-8"))
        except Exception as exc:
            last_error = exc
    raise RuntimeError(f"failed to fetch computer-use manifest.json: {last_error}")


def _unpack(payload: bytes, media_type: MediaType, into: Path) -> None:
    if media_type is MediaType.TAR_GZ:
        with tarfile.open(fileobj=io.BytesIO(payload), mode="r:gz") as tar:
            tar.extractall(into, filter="data")
    else:
        with ZipFile(io.BytesIO(payload)) as zf:
            zf.extractall(into)


def _unpacked_root(stage: Path, binary_rel: str) -> Path:
    if (stage / binary_rel).is_file():
        return stage
    children = list(stage.iterdir())
    if len(children) == 1 and children[0].is_dir() and (children[0] / binary_rel).is_file():
        return children[0]
    raise RuntimeError(f"unpacked archive missing {binary_rel}")


def _download_and_verify_payload(spec: AssetSpec, fetch_archive=None) -> bytes:
    if fetch_archive is None:
        payload = fetch_bytes(
            spec.asset.url,
            max_bytes=spec.asset.size_bytes,
            check_redirect=lambda next_url: validate_release_url(
                next_url, spec.record.version, initial=False
            ),
        )
    else:
        payload = fetch_archive(spec)

    if len(payload) != spec.asset.size_bytes:
        raise RuntimeError(
            f"archive size mismatch: got {len(payload)}, expected {spec.asset.size_bytes}"
        )
    if hashlib.sha256(payload).hexdigest() != spec.asset.sha256:
        raise RuntimeError("archive SHA-256 mismatch; refusing to unpack")
    return payload


def _publish_staged(dest: Path, root: Path, record: ActiveRecord) -> None:
    try:
        root.rename(dest)
    except OSError:
        if verified_managed(dest, record.sha256, record.binary) is None:
            raise


def install_from_spec(home: Path, spec: AssetSpec, fetch_archive=None) -> Path:
    record = spec.record
    dest = managed_dir(home, record.version, record.sha256)
    existing = verified_managed(dest, record.sha256, record.binary)
    if existing is not None:
        write_active_record(home, record)
        return existing

    payload = _download_and_verify_payload(spec, fetch_archive=fetch_archive)
    dest.parent.mkdir(parents=True, exist_ok=True)
    if dest.exists():
        shutil.rmtree(dest)
    stage_dir = Path(tempfile.mkdtemp(prefix=".cua-driver-", dir=dest.parent))
    try:
        _unpack(payload, spec.asset.media_type, stage_dir)
        root = _unpacked_root(stage_dir, record.binary)
        binary = root / record.binary
        binary.chmod(binary.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        bin_sha = file_sha256(binary)
        if not bin_sha:
            raise RuntimeError("failed to hash unpacked cua-driver binary")
        (root / MARKER).write_text(f"{record.sha256}\n{bin_sha}\n", encoding="utf-8")
        _publish_staged(dest, root, record)
    finally:
        if stage_dir.exists():
            shutil.rmtree(stage_dir, ignore_errors=True)

    verified = verified_managed(dest, record.sha256, record.binary)
    if verified is None:
        raise RuntimeError("installed cua-driver failed post-install verification")
    write_active_record(home, record)
    return verified


def ensure_driver(
    home: Path,
    *,
    channel: str = "latest-stable",
    force_check: bool = False,
) -> ResolvedDriver:
    host = host_spec()
    if not force_check:
        found = resolve_existing(home, host.target, host.binary_rel)
        if found is not None:
            return found
    spec = resolve_catalog_asset(fetch_catalog(), host, channel=channel)
    print(
        f"[clud] computer-use: downloading {spec.asset.filename} "
        f"({spec.asset.size_bytes / 1_000_000:.1f} MB, SHA-256 verified)",
        file=sys.stderr,
    )
    binary = install_from_spec(home, spec)
    return ResolvedDriver(binary, DriverSource.MANAGED, spec.record.version)


def _env_is_off(value: str | None) -> bool:
    if value is None:
        return False
    try:
        from clud._env import is_off_value
    except ImportError:
        off = {"0", "false", "no", "off"}  # env-flag-ok: standalone PEP 723 tool fallback mirroring clud._env
        return value.strip().lower() in off  # env-flag-ok: standalone PEP 723 tool fallback mirroring clud._env
    return is_off_value(value)


def driver_env() -> DriverEnv:
    env = DriverEnv(
        {
            key: value
            for key, value in os.environ.items()
            if not any(token in key.upper() for token in CREDENTIAL_TOKENS)
        }
    )
    env.setdefault("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
    env["CUA_DRIVER_RS_UPDATE_CHECK"] = "0"
    if parse_os_name(platform.system().lower()) is OsName.LINUX and env.get("WAYLAND_DISPLAY"):
        if not _env_is_off(env.get("CLUD_CUA_NATIVE_WAYLAND")):
            env.setdefault("CUA_DRIVER_RS_ENABLE_WAYLAND", "1")
    return env


def cmd_status(home: Path, as_json: bool) -> int:
    host = host_spec()
    found = resolve_existing(home, host.target, host.binary_rel)
    payload: StatusWire = {
        "os": host.os_name.to_wire(),
        "arch": host.arch.to_wire(),
        "target": host.target,
        "manifest_url": ONLINE_URL,
        "installed": found is not None,
        "driver": str(found.path) if found else None,
        "source": found.source.to_wire() if found else None,
        "version": found.version if found else None,
    }
    if as_json:
        print(json.dumps(payload, indent=2))
    elif found:
        print(f"cua-driver {found.version} ready at {found.path} ({found.source.to_wire()})")
    else:
        print(f"cua-driver not installed yet; first use downloads from {ONLINE_URL}")
    return 0


def cmd_run(home: Path, args: list[str], channel: str) -> int:
    if args and args[0] == "--":
        args = args[1:]
    if not args:
        print("usage: ensure.py run -- <cua-driver args...>", file=sys.stderr)
        return 64
    resolved = ensure_driver(home, channel=channel)
    res = RunningProcess.run(
        [str(resolved.path), *args],
        env=driver_env(),
        capture_output=False,
        timeout=None,  # timeout-ok: long-lived cua-driver MCP server; caller owns lifetime
    )
    return int(res.returncode)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Lazily install and run Talos HQ Computer Use.")
    sub = parser.add_subparsers(dest="command", required=True)

    p_status = sub.add_parser("status", help="Show local installation and manifest status")
    p_status.add_argument("--json", action="store_true", help="Emit JSON")

    p_path = sub.add_parser("path", help="Lazily install if needed and print binary path")
    p_path.add_argument("--channel", default="latest-stable")

    p_install = sub.add_parser("install", help="Resolve manifest.json and install latest release")
    p_install.add_argument("--channel", default="latest-stable")

    p_run = sub.add_parser("run", help="Lazily install if needed and invoke cua-driver")
    p_run.add_argument("--channel", default="latest-stable")
    p_run.add_argument("driver_args", nargs=argparse.REMAINDER)

    ns = parser.parse_args(argv)
    home = home_dir()
    if ns.command == "status":
        return cmd_status(home, ns.json)
    if ns.command == "path":
        resolved = ensure_driver(home, channel=ns.channel)
        print(resolved.path)
        return 0
    if ns.command == "install":
        resolved = ensure_driver(home, channel=ns.channel, force_check=True)
        print(f"cua-driver {resolved.version} ready at {resolved.path} ({resolved.source.to_wire()})")
        return 0
    if ns.command == "run":
        return cmd_run(home, ns.driver_args, ns.channel)
    return 64


if __name__ == "__main__":
    raise SystemExit(main())
