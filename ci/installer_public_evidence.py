"""Require exact public host installation records for one release mode."""

from __future__ import annotations

import argparse
import json
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import TypedDict

from ci.installer_candidate import TARGETS
from ci.installer_public_catalog import resolve


class ReleaseEvidenceMode(Enum):
    CANDIDATE = "candidate"
    RELEASED = "released"


class GuestEvidenceDict(TypedDict, total=False):
    mode: str | ReleaseEvidenceMode
    tag: str
    version: str
    sha256: str
    resolved_path: str
    host_arch: str
    nix_ld: str
    distro: str


# stringly: edge
def parse_evidence_mode(raw: str) -> ReleaseEvidenceMode | None:
    for member in ReleaseEvidenceMode:
        if member.value == raw:
            return member
    return None


@dataclass(frozen=True)
class HostEvidenceRow:
    """Typed public host installation evidence record (DCT)."""

    release_mode: ReleaseEvidenceMode | None
    tag: str
    os_name: str
    arch: str
    version: str
    sha256: str
    size_bytes: int | None
    asset_url: str
    resolved_path: str


@dataclass(frozen=True)
class ExpectedAssetInfo:
    """Typed expected published asset metadata (DCT)."""

    version: str
    sha256: str
    size_bytes: int | None
    url: str


@dataclass(frozen=True)
class GuestEvidenceRow:
    """Typed NixOS or distro guest evidence record (DCT)."""

    release_mode: ReleaseEvidenceMode | None
    tag: str
    version: str
    sha256: str
    resolved_path: str
    host_arch: str
    nix_ld: str = ""
    distro: str = ""


def parse_host_evidence(raw: object) -> HostEvidenceRow:
    if isinstance(raw, HostEvidenceRow):
        return raw
    if not isinstance(raw, Mapping):
        raise ValueError("host evidence row must be a mapping")
    size = raw.get("size_bytes")
    return HostEvidenceRow(
        release_mode=parse_evidence_mode(str(raw.get("mode") or "")),
        tag=str(raw.get("tag") or ""),
        os_name=str(raw.get("os") or ""),
        arch=str(raw.get("arch") or ""),
        version=str(raw.get("version") or ""),
        sha256=str(raw.get("sha256") or ""),
        size_bytes=size if isinstance(size, int) else None,
        asset_url=str(raw.get("asset_url") or ""),
        resolved_path=str(raw.get("resolved_path") or ""),
    )


def parse_expected_asset(raw: object) -> ExpectedAssetInfo:
    if isinstance(raw, ExpectedAssetInfo):
        return raw
    if not isinstance(raw, Mapping):
        raise ValueError("expected asset entry must be a mapping")
    size = raw.get("size_bytes")
    return ExpectedAssetInfo(
        version=str(raw.get("version") or ""),
        sha256=str(raw.get("sha256") or ""),
        size_bytes=size if isinstance(size, int) else None,
        url=str(raw.get("url") or ""),
    )


def parse_guest_evidence(raw: object) -> GuestEvidenceRow:
    if isinstance(raw, GuestEvidenceRow):
        return raw
    if not isinstance(raw, Mapping):
        raise ValueError("guest evidence row must be a mapping")
    return GuestEvidenceRow(
        release_mode=parse_evidence_mode(str(raw.get("mode") or "")),
        tag=str(raw.get("tag") or ""),
        version=str(raw.get("version") or ""),
        sha256=str(raw.get("sha256") or ""),
        resolved_path=str(raw.get("resolved_path") or ""),
        host_arch=str(raw.get("host_arch") or ""),
        nix_ld=str(raw.get("nix_ld") or ""),
        distro=str(raw.get("distro") or ""),
    )


def parse_expected_asset_map(raw: object) -> dict[str, ExpectedAssetInfo]:
    if not isinstance(raw, Mapping):
        raise ValueError("expected asset map must be a mapping")
    return {str(target): parse_expected_asset(entry) for target, entry in raw.items()}


def parse_host_evidence_file(path: Path) -> HostEvidenceRow:
    return parse_host_evidence(json.loads(path.read_text(encoding="utf-8")))


def parse_kv_guest_row(line: str) -> GuestEvidenceRow:
    pairs: GuestEvidenceDict = {}
    for part in line.split():
        key, value = part.split("=", 1)
        if key == "mode":
            pairs["mode"] = value
        elif key == "tag":
            pairs["tag"] = value
        elif key == "version":
            pairs["version"] = value
        elif key == "sha256":
            pairs["sha256"] = value
        elif key == "resolved_path":
            pairs["resolved_path"] = value
        elif key == "host_arch":
            pairs["host_arch"] = value
        elif key == "nix_ld":
            pairs["nix_ld"] = value
        elif key == "distro":
            pairs["distro"] = value
    return parse_guest_evidence(pairs)


def parse_log_rows(directory: Path, marker: str) -> list[GuestEvidenceRow]:
    rows: list[GuestEvidenceRow] = []
    for path in directory.rglob("*.txt"):
        lines = [
            line.split(marker, 1)[1].strip()
            for line in path.read_text(encoding="utf-8").splitlines()
            if marker in line
        ]
        if len(lines) != 1:
            raise ValueError(f"missing or duplicated guest evidence in {path}")
        if marker == "PUBLIC_NIXOS_EVIDENCE ":
            rows.append(parse_guest_evidence(json.loads(lines[0])))
        else:
            rows.append(parse_kv_guest_row(lines[0]))
    return rows


REQUIRED_DISTRO_HOSTS = {
    ("archlinux", "x86_64"),
    ("alpine", "x86_64"),
    ("ubuntu", "x86_64"),
    ("ubuntu", "aarch64"),
    ("debian", "x86_64"),
    ("debian", "aarch64"),
    ("fedora", "x86_64"),
    ("fedora", "aarch64"),
}
REQUIRED_NIXOS_HOSTS = {
    (arch, state) for arch in ("x86_64", "aarch64") for state in ("disabled", "enabled")
}

#: TEST-006 (#3423): Candidate macOS install/Gatekeeper verification runs inside
#: Auto Release's consolidated Tier 3 `macos-15` job (`macos-release-attest`),
#: and post-promotion runs one native `macos-15` (`aarch64-apple-darwin`) probe.
REQUIRED_PUBLIC_HOST_TARGETS: dict[str, tuple[str, ...]] = {
    "candidate": (
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc",
        "x86_64-unknown-linux-musl",
        "aarch64-unknown-linux-musl",
    ),
    "released": (
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc",
        "aarch64-apple-darwin",
        "x86_64-unknown-linux-musl",
        "aarch64-unknown-linux-musl",
    ),
}


def require_evidence(
    rows: Sequence[object],
    expected: object,
    mode: str,
    tag: str,
    *,
    required_targets: tuple[str, ...] | None = None,
) -> None:
    expected_assets = parse_expected_asset_map(expected)
    expected_mode = parse_evidence_mode(mode)
    expected_targets = set(required_targets or REQUIRED_PUBLIC_HOST_TARGETS.get(mode, TARGETS))
    if len(rows) != len(expected_targets):
        raise ValueError("missing public host evidence")
    seen: set[str] = set()
    for raw_row in rows:
        row = parse_host_evidence(raw_row)
        if expected_mode is None or row.release_mode is not expected_mode or row.tag != tag:
            raise ValueError("public host evidence identifies a different release")
        matching = [
            target
            for target, (os_name, arch, _kind, _suffix) in TARGETS.items()
            if row.os_name == os_name and row.arch == arch
        ]
        if len(matching) != 1 or matching[0] in seen or matching[0] not in expected_targets:
            raise ValueError("duplicate or unknown public host evidence")
        target = matching[0]
        seen.add(target)
        asset = expected_assets[target]
        if (
            row.version != asset.version
            or row.sha256 != asset.sha256
            or row.size_bytes != asset.size_bytes
            or row.asset_url != asset.url
            or not row.resolved_path
        ):
            raise ValueError(f"public host evidence differs from published asset: {target}")
    if seen != expected_targets:
        raise ValueError("missing public host evidence")


def require_guest_evidence(
    nixos: Sequence[object],
    distros: Sequence[object],
    expected: object,
    mode: str,
    tag: str,
) -> None:
    expected_assets = parse_expected_asset_map(expected)
    typed_nixos = [parse_guest_evidence(r) for r in nixos]
    typed_distros = [parse_guest_evidence(r) for r in distros]
    nixos_hosts = {(row.host_arch, row.nix_ld) for row in typed_nixos}
    if len(typed_nixos) != len(REQUIRED_NIXOS_HOSTS) or nixos_hosts != REQUIRED_NIXOS_HOSTS:
        raise ValueError("missing public NixOS guest evidence")
    expected_mode = parse_evidence_mode(mode)
    expected_version = tag.removeprefix("v")
    for row in typed_nixos:
        target = f"{row.host_arch}-unknown-linux-musl"
        asset = expected_assets[target]
        if (
            expected_mode is None
            or row.release_mode is not expected_mode
            or row.tag != tag
            or row.version != expected_version
            or row.sha256 != asset.sha256
            or row.resolved_path != "/home/alice/.local/bin/clud"
        ):
            raise ValueError("public NixOS guest evidence differs from published asset")
    hosts = {(row.distro, row.host_arch) for row in typed_distros}
    if len(typed_distros) != len(REQUIRED_DISTRO_HOSTS) or hosts != REQUIRED_DISTRO_HOSTS:
        raise ValueError("missing public distribution guest evidence")
    for row in typed_distros:
        target = f"{row.host_arch}-unknown-linux-musl"
        asset = expected_assets[target]
        if (
            expected_mode is None
            or row.release_mode is not expected_mode
            or row.tag != tag
            or row.version != expected_version
            or row.sha256 != asset.sha256
            or row.resolved_path != "/home/alice/.local/bin/clud"
        ):
            raise ValueError("public distribution guest evidence differs from published asset")


def log_rows(directory: Path, marker: str) -> list[GuestEvidenceRow]:
    return parse_log_rows(directory, marker)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("mode", choices=("candidate", "released"))
    parser.add_argument("tag")
    parser.add_argument("--nixos", type=Path, required=True)
    parser.add_argument("--distros", type=Path, required=True)
    args = parser.parse_args()
    files = sorted(args.directory.glob("*.json"))
    rows = [parse_host_evidence_file(path) for path in files]
    expected = {
        target: parse_expected_asset(resolve(args.mode, args.tag, os_name, arch))
        for target, (os_name, arch, _kind, _suffix) in TARGETS.items()
    }
    require_evidence(rows, expected, args.mode, args.tag)
    nixos = parse_log_rows(args.nixos, "PUBLIC_NIXOS_EVIDENCE ")
    distros = parse_log_rows(args.distros, "PUBLIC_DISTRO_EVIDENCE ")
    require_guest_evidence(nixos, distros, expected, args.mode, args.tag)
    print(
        f"PUBLIC_AGGREGATE mode={args.mode} tag={args.tag} "
        f"hosts={len(rows)} nixos={len(nixos)} distros={len(distros)}"
    )


if __name__ == "__main__":
    main()
