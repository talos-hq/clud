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


@dataclass(frozen=True)
class HostSpec:
    os_name: str
    arch: str
    target: str
    binary_rel: str


@dataclass(frozen=True)
class LegacyInstall:
    binary: Path
    version: str


@dataclass(frozen=True)
class ResolvedDriver:
    path: Path
    source: str
    version: str


class DriverEnv(dict[str, str]):
    """Sanitized environment mapping for cua-driver."""


def host_spec() -> HostSpec:
    """Return host platform specification for the computer-use manifest."""
    sys_name = platform.system().lower()
    machine = platform.machine().lower()
    is_arm = machine in {"arm64", "aarch64"}
    arch = "aarch64" if is_arm else "x86_64"
    short_arch = "arm64" if is_arm else "x64"
    if sys_name == "linux":
        return HostSpec("linux", arch, f"linux-{short_arch}", "cua-driver")
    if sys_name == "darwin":
        return HostSpec(
            "darwin", arch, f"darwin-{short_arch}", "ComputerUse.app/Contents/MacOS/cua-driver"
        )
    if sys_name == "windows":
        return HostSpec("windows", arch, f"win32-{short_arch}", "cua-driver.exe")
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


def read_active_record(home: Path, target: str) -> dict | None:
    try:
        data = json.loads(active_state_path(home).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if not isinstance(data, dict) or data.get("target") != target:
        return None
    sha = data.get("sha256", "")
    version = data.get("version", "")
    binary = data.get("binary", "")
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
    ):
        return None
    return data


def write_active_record(home: Path, version: str, target: str, sha256: str, binary: str) -> None:
    path = active_state_path(home)
    path.parent.mkdir(parents=True, exist_ok=True)
    record = {"version": version, "target": target, "sha256": sha256, "binary": binary}
    payload = json.dumps(record, indent=2) + "\n"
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
        return ResolvedDriver(path, "override", "override")
    record = read_active_record(home, target)
    if record:
        directory = managed_dir(home, record["version"], record["sha256"])
        binary = verified_managed(directory, record["sha256"], record["binary"])
        if binary is not None:
            return ResolvedDriver(binary, "managed", record["version"])
    if binary_rel:
        legacy = _scan_legacy_managed(home, binary_rel)
        if legacy is not None:
            return ResolvedDriver(legacy.binary, "managed", legacy.version)
    return None


def _is_clean_https(url: str) -> bool:
    parsed = urlsplit(url)
    return (
        parsed.scheme == "https"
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


def resolve_catalog_asset(
    catalog: dict,
    os_name: str,
    arch: str,
    target: str,
    binary_rel: str,
    channel: str = "latest-stable",
) -> dict:
    if (
        catalog.get("kind") != "Catalog"
        or catalog.get("schema_version") != 1
        or catalog.get("tool") != "computer-use"
        or catalog.get("online_url") != ONLINE_URL
    ):
        raise RuntimeError("invalid computer-use manifest.json Catalog header")
    version = (catalog.get("channels") or {}).get(channel)
    if not isinstance(version, str) or not version or "/" in version or ".." in version:
        raise RuntimeError(f"channel {channel!r} not found in computer-use manifest")
    release = next(
        (item for item in catalog.get("releases") or [] if item.get("version") == version),
        None,
    )
    if release is None:
        raise RuntimeError(f"release {version!r} missing from computer-use manifest")
    platforms = release.get("platforms") or []
    entry = next(
        (
            item
            for item in platforms
            if (item.get("platform") or {}).get("os") == os_name
            and (item.get("platform") or {}).get("arch") == arch
        ),
        None,
    )
    if entry is None and os_name == "darwin":
        entry = next(
            (
                item
                for item in platforms
                if (item.get("platform") or {}).get("os") == "darwin"
                and (item.get("platform") or {}).get("arch") == "universal"
            ),
            None,
        )
    if entry is None:
        raise RuntimeError(f"no computer-use build for {os_name}/{arch} in {version}")
    asset = entry.get("asset") or {}
    url = (asset.get("urls") or [None])[0]
    filename = asset.get("filename")
    sha256 = asset.get("sha256")
    size_bytes = asset.get("size_bytes")
    media_type = asset.get("media_type")
    if not (
        isinstance(url, str)
        and isinstance(filename, str)
        and isinstance(sha256, str)
        and len(sha256) == 64
        and isinstance(size_bytes, int)
        and size_bytes > 0
        and media_type in {"application/gzip", "application/zip"}
    ):
        raise RuntimeError("malformed computer-use asset in manifest")
    validate_release_url(url, version, initial=True)
    if not url.endswith(f"/{filename}"):
        raise RuntimeError("computer-use asset URL does not match filename")
    return {
        "version": version,
        "target": target,
        "filename": filename,
        "url": url,
        "sha256": sha256,
        "size_bytes": size_bytes,
        "media_type": media_type,
        "binary": binary_rel,
    }


def fetch_catalog() -> dict:
    last_error: Exception | None = None
    for url in CATALOG_URLS:
        try:
            _validate_catalog_url(url)
            raw = fetch_bytes(
                url,
                max_bytes=MAX_CATALOG_BYTES,
                check_redirect=_validate_catalog_url,
            )
            return json.loads(raw.decode("utf-8"))
        except Exception as exc:
            last_error = exc
    raise RuntimeError(f"failed to fetch computer-use manifest.json: {last_error}")


def _unpack(payload: bytes, media_type: str, into: Path) -> None:
    if media_type == "application/gzip":
        with tarfile.open(fileobj=io.BytesIO(payload), mode="r:gz") as tar:
            tar.extractall(into, filter="data")
    elif media_type == "application/zip":
        with ZipFile(io.BytesIO(payload)) as zf:
            zf.extractall(into)
    else:
        raise RuntimeError(f"unsupported archive media_type: {media_type}")


def _unpacked_root(stage: Path, binary_rel: str) -> Path:
    if (stage / binary_rel).is_file():
        return stage
    children = list(stage.iterdir())
    if len(children) == 1 and children[0].is_dir() and (children[0] / binary_rel).is_file():
        return children[0]
    raise RuntimeError(f"unpacked archive missing {binary_rel}")


def _download_and_verify_payload(spec: dict, fetch_archive=None) -> bytes:
    if fetch_archive is None:
        payload = fetch_bytes(
            spec["url"],
            max_bytes=spec["size_bytes"],
            check_redirect=lambda next_url: validate_release_url(
                next_url, spec["version"], initial=False
            ),
        )
    else:
        payload = fetch_archive(spec)

    if len(payload) != spec["size_bytes"]:
        raise RuntimeError(
            f"archive size mismatch: got {len(payload)}, expected {spec['size_bytes']}"
        )
    if hashlib.sha256(payload).hexdigest() != spec["sha256"]:
        raise RuntimeError("archive SHA-256 mismatch; refusing to unpack")
    return payload


def _publish_staged(dest: Path, root: Path, spec: dict) -> None:
    try:
        root.rename(dest)
    except OSError:
        if verified_managed(dest, spec["sha256"], spec["binary"]) is None:
            raise


def install_from_spec(home: Path, spec: dict, fetch_archive=None) -> Path:
    dest = managed_dir(home, spec["version"], spec["sha256"])
    existing = verified_managed(dest, spec["sha256"], spec["binary"])
    if existing is not None:
        write_active_record(home, spec["version"], spec["target"], spec["sha256"], spec["binary"])
        return existing

    payload = _download_and_verify_payload(spec, fetch_archive=fetch_archive)
    dest.parent.mkdir(parents=True, exist_ok=True)
    if dest.exists():
        shutil.rmtree(dest)
    stage_dir = Path(tempfile.mkdtemp(prefix=".cua-driver-", dir=dest.parent))
    try:
        _unpack(payload, spec["media_type"], stage_dir)
        root = _unpacked_root(stage_dir, spec["binary"])
        binary = root / spec["binary"]
        binary.chmod(binary.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        bin_sha = file_sha256(binary)
        if not bin_sha:
            raise RuntimeError("failed to hash unpacked cua-driver binary")
        (root / MARKER).write_text(f"{spec['sha256']}\n{bin_sha}\n", encoding="utf-8")
        _publish_staged(dest, root, spec)
    finally:
        if stage_dir.exists():
            shutil.rmtree(stage_dir, ignore_errors=True)

    verified = verified_managed(dest, spec["sha256"], spec["binary"])
    if verified is None:
        raise RuntimeError("installed cua-driver failed post-install verification")
    write_active_record(home, spec["version"], spec["target"], spec["sha256"], spec["binary"])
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
    catalog = fetch_catalog()
    spec = resolve_catalog_asset(
        catalog, host.os_name, host.arch, host.target, host.binary_rel, channel=channel
    )
    print(
        f"[clud] computer-use: downloading {spec['filename']} "
        f"({spec['size_bytes'] / 1_000_000:.1f} MB, SHA-256 verified)",
        file=sys.stderr,
    )
    binary = install_from_spec(home, spec)
    return ResolvedDriver(binary, "managed", spec["version"])


def _env_is_off(value: str | None) -> bool:
    if value is None:
        return False
    try:
        from clud._env import is_off_value
    except ImportError:
        return value.strip().lower() in {"0", "false", "no", "off"}  # env-flag-ok: standalone PEP 723 tool fallback mirroring clud._env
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
    if platform.system().lower() == "linux" and env.get("WAYLAND_DISPLAY"):
        if not _env_is_off(env.get("CLUD_CUA_NATIVE_WAYLAND")):
            env.setdefault("CUA_DRIVER_RS_ENABLE_WAYLAND", "1")
    return env


def cmd_status(home: Path, as_json: bool) -> int:
    host = host_spec()
    found = resolve_existing(home, host.target, host.binary_rel)
    payload = {
        "os": host.os_name,
        "arch": host.arch,
        "target": host.target,
        "manifest_url": ONLINE_URL,
        "installed": found is not None,
        "driver": str(found.path) if found else None,
        "source": found.source if found else None,
        "version": found.version if found else None,
    }
    if as_json:
        print(json.dumps(payload, indent=2))
    elif found:
        print(f"cua-driver {found.version} ready at {found.path} ({found.source})")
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
        print(f"cua-driver {resolved.version} ready at {resolved.path} ({resolved.source})")
        return 0
    if ns.command == "run":
        return cmd_run(home, ns.driver_args, ns.channel)
    return 64


if __name__ == "__main__":
    raise SystemExit(main())
