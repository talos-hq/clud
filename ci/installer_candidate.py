"""Bind native PR candidate artifacts and host evidence to one source commit."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import TypedDict
from urllib.request import urlopen

from ci.installer_public_catalog import HostOs, parse_host_os
from ci.public_release import REPO
from ci.release_wire import parse_int, parse_str
from installer.catalog import ONLINE_URL, SCHEMA, verify_static_musl_elf, version_key
from installer.verify_native_assets import verify_format

TARGETS = {
    "x86_64-pc-windows-msvc": ("windows", "x86_64", "pe", ".exe"),
    "aarch64-pc-windows-msvc": ("windows", "aarch64", "pe", ".exe"),
    "x86_64-apple-darwin": ("darwin", "x86_64", "macho", ""),
    "aarch64-apple-darwin": ("darwin", "aarch64", "macho", ""),
    "x86_64-unknown-linux-musl": ("linux", "x86_64", "elf", ""),
    "aarch64-unknown-linux-musl": ("linux", "aarch64", "elf", ""),
}
REQUIRED_TARGETS = tuple(TARGETS)
HEX_SHA256 = re.compile(r"[0-9a-f]{64}\Z")
HEX_SHA = re.compile(r"[0-9a-f]{40}\Z")
PROVENANCE_FIELDS = {
    "source_sha",
    "target",
    "version",
    "profile",
    "filename",
    "size_bytes",
    "sha256",
}


class BuildProfile(Enum):
    DEV = "dev"
    OTHER = "other"


class EvidenceResult(Enum):
    SUCCESS = "success"
    OTHER = "other"


class ProvenanceDict(TypedDict):
    """`provenance.json`; installer-check.yml also indexes the verified copy."""

    source_sha: str
    target: str
    version: str
    profile: str
    filename: str
    size_bytes: int
    sha256: str


class PlatformDict(TypedDict):
    os: str
    arch: str


class VariantDict(TypedDict):
    flavor: str


class AssetDict(TypedDict):
    filename: str
    media_type: str
    size_bytes: int
    sha256: str
    urls: list[str]
    provides: list[str]


class _PlatformRowBase(TypedDict):
    platform: PlatformDict
    asset: AssetDict


class PlatformRowDict(_PlatformRowBase, total=False):
    variant: VariantDict


class CandidateReleaseDict(TypedDict):
    version: str
    published_at: str
    platforms: list[PlatformRowDict]


@dataclass(frozen=True)
class Provenance:
    """Decoded `provenance.json`; None marks a mistyped field that never matches."""

    source_sha: str | None
    target: str | None
    version: str | None
    profile: BuildProfile
    filename: str | None
    size_bytes: int | None
    sha256: str | None


@dataclass(frozen=True)
class CandidateHostEvidence:
    """One native host's candidate installation record."""

    target: str | None
    result: EvidenceResult
    source_sha: str | None
    version: str | None
    version_output: str | None
    host_os: str | None
    host_arch: str | None
    resolved_path: str | None
    sha256: str | None


def parse_provenance(raw: str) -> Provenance:
    """Decode build provenance, requiring exactly the known fields."""
    doc: object = json.loads(raw)
    if not isinstance(doc, Mapping) or set(doc) != PROVENANCE_FIELDS:
        raise ValueError("candidate provenance fields are incomplete")
    is_dev = doc.get("profile") == BuildProfile.DEV.value
    return Provenance(
        source_sha=parse_str(doc.get("source_sha")),
        target=parse_str(doc.get("target")),
        version=parse_str(doc.get("version")),
        profile=BuildProfile.DEV if is_dev else BuildProfile.OTHER,
        filename=parse_str(doc.get("filename")),
        size_bytes=parse_int(doc.get("size_bytes")),
        sha256=parse_str(doc.get("sha256")),
    )


def parse_host_evidence(raw: str) -> CandidateHostEvidence:
    """Decode one candidate host evidence file."""
    doc: object = json.loads(raw)
    if not isinstance(doc, Mapping):
        raise ValueError("candidate host evidence is not an object")
    succeeded = doc.get("result") == EvidenceResult.SUCCESS.value
    return CandidateHostEvidence(
        target=parse_str(doc.get("target")),
        result=EvidenceResult.SUCCESS if succeeded else EvidenceResult.OTHER,
        source_sha=parse_str(doc.get("source_sha")),
        version=parse_str(doc.get("version")),
        version_output=parse_str(doc.get("version_output")),
        host_os=parse_str(doc.get("host_os")),
        host_arch=parse_str(doc.get("host_arch")),
        resolved_path=parse_str(doc.get("resolved_path")),
        sha256=parse_str(doc.get("sha256")),
    )


def parse_fixture_catalog(raw: bytes, candidate: CandidateReleaseDict) -> str:
    """Rebuild the public catalog around ``candidate`` and its 2.8.13 prior release.

    The prior release row is republished verbatim, so it stays opaque here.
    """
    public: object = json.loads(raw)
    if (
        not isinstance(public, Mapping)
        or public.get("$schema") != SCHEMA
        or public.get("online_url") != ONLINE_URL
        or public.get("kind") != "Catalog"
    ):
        raise ValueError("public prior-release catalog has changed identity")
    version = candidate["version"]
    prior = next(
        (
            row
            for row in public["releases"]
            if row["version"] == "2.8.13" and version_key(row["version"]) < version_key(version)
        ),
        None,
    )
    if prior is None or len(prior["platforms"]) != 6:
        raise ValueError("complete 2.8.13 prior release is unavailable")
    catalog = {
        "$schema": SCHEMA,
        "kind": "Catalog",
        "schema_version": 1,
        "tool": "clud",
        "online_url": ONLINE_URL,
        "channels": {"latest-stable": version},
        "releases": [candidate, prior],
    }
    return json.dumps(catalog, sort_keys=True, indent=2) + "\n"


def candidate_filename(version: str, target: str) -> str:
    if target not in TARGETS:
        raise ValueError(f"unsupported candidate target: {target}")
    return f"clud-{version}-{target}{TARGETS[target][3]}"


def verify_artifact(directory: Path, target: str, source_sha: str, version: str) -> ProvenanceDict:  # noqa: C901
    """Require exactly one typed binary and its complete build provenance."""
    filename = candidate_filename(version, target)
    if not HEX_SHA.fullmatch(source_sha):
        raise ValueError("expected source SHA must be a full commit ID")
    metadata_path = directory / "provenance.json"
    binary = directory / filename
    if not metadata_path.is_file() or metadata_path.is_symlink():
        raise ValueError("candidate provenance is missing or not a regular file")
    if not binary.is_file() or binary.is_symlink():
        raise ValueError("candidate binary is missing or not a regular file")
    actual = {item.name for item in directory.iterdir()}
    if actual != {filename, "provenance.json"}:
        raise ValueError(f"candidate artifact contains unexpected files: {actual}")
    metadata = parse_provenance(metadata_path.read_text(encoding="utf-8"))
    if metadata.source_sha != source_sha:
        raise ValueError("candidate source SHA differs from PR head")
    if metadata.target != target or metadata.filename != filename:
        raise ValueError("candidate target or filename differs from requested target")
    if metadata.version != version or metadata.profile is not BuildProfile.DEV:
        raise ValueError("candidate version or build profile differs from PR candidate")
    data = binary.read_bytes()
    if metadata.size_bytes != len(data):
        raise ValueError("candidate size differs from provenance")
    digest = hashlib.sha256(data).hexdigest()
    if metadata.sha256 != digest:
        raise ValueError("candidate digest differs from provenance")
    os_name, arch, kind, _suffix = TARGETS[target]
    verify_format(data, kind, arch)
    if parse_host_os(os_name) is HostOs.LINUX:
        verify_static_musl_elf(data, arch)
    return {
        "source_sha": source_sha,
        "target": target,
        "version": version,
        "profile": "dev",
        "filename": filename,
        "size_bytes": len(data),
        "sha256": digest,
    }


def build_fixture(artifacts: Path, output: Path, source_sha: str, version: str) -> None:
    """Build a strict canonical catalog from all six exact candidate artifacts."""
    platforms: list[PlatformRowDict] = []
    for target in REQUIRED_TARGETS:
        metadata = verify_artifact(artifacts / f"candidate-{target}", target, source_sha, version)
        os_name, arch, _kind, _suffix = TARGETS[target]
        item: PlatformRowDict = {
            "platform": {"os": os_name, "arch": arch},
            "asset": {
                "filename": metadata["filename"],
                "media_type": "application/octet-stream",
                "size_bytes": metadata["size_bytes"],
                "sha256": metadata["sha256"],
                "urls": [
                    f"https://github.com/{REPO}/releases/download/{version}/{metadata['filename']}"
                ],
                "provides": ["clud"],
            },
        }
        if parse_host_os(os_name) is HostOs.LINUX:
            item["variant"] = {"flavor": "static-musl"}
        platforms.append(item)
    with urlopen(ONLINE_URL, timeout=20) as response:
        public = response.read()
    text = parse_fixture_catalog(
        public,
        {"version": version, "published_at": "2026-09-27T00:00:00Z", "platforms": platforms},
    )
    output.mkdir(parents=True, exist_ok=True)
    (output / "catalog.json").write_text(text, encoding="utf-8")


def require_evidence(  # noqa: C901
    rows: list[CandidateHostEvidence], source_sha: str, version: str, artifacts: Path | None = None
) -> None:
    """Reject omitted, duplicate, skipped, cancelled, or mismatched host lanes."""
    if len(rows) != len(REQUIRED_TARGETS):
        raise ValueError("missing required candidate host evidence")
    seen: set[str] = set()
    for row in rows:
        target = row.target
        if target is None or target not in TARGETS or target in seen:
            raise ValueError(f"missing or duplicate candidate host evidence: {target}")
        seen.add(target)
        os_name, arch, _kind, _suffix = TARGETS[target]
        if row.result is not EvidenceResult.SUCCESS:
            raise ValueError(f"candidate host {target} did not succeed")
        if row.source_sha != source_sha:
            raise ValueError(f"candidate host {target} used another source SHA")
        if row.version != version or row.version_output != f"clud {version}":
            raise ValueError(f"candidate host {target} selected another version")
        if row.host_os != os_name or row.host_arch != arch:
            raise ValueError(f"candidate host {target} ran on another architecture")
        if not row.resolved_path:
            raise ValueError(f"candidate host {target} did not resolve clud by name")
        digest = row.sha256
        if digest is None or not HEX_SHA256.fullmatch(digest):
            raise ValueError(f"candidate host {target} lacks a digest")
        if artifacts is not None:
            metadata = verify_artifact(
                artifacts / f"candidate-{target}", target, source_sha, version
            )
            if digest != metadata["sha256"]:
                raise ValueError(f"candidate host {target} executed different bytes")
    if seen != set(REQUIRED_TARGETS):
        raise ValueError("missing required candidate host evidence")


def main() -> None:
    parser = argparse.ArgumentParser()
    subparsers = parser.add_subparsers(dest="command", required=True)
    artifact = subparsers.add_parser("verify-artifact")
    artifact.add_argument("directory", type=Path)
    artifact.add_argument("target")
    artifact.add_argument("source_sha")
    artifact.add_argument("version")
    aggregate = subparsers.add_parser("aggregate")
    aggregate.add_argument("directory", type=Path)
    aggregate.add_argument("source_sha")
    aggregate.add_argument("version")
    aggregate.add_argument("--artifacts", type=Path)
    fixture = subparsers.add_parser("build-fixture")
    fixture.add_argument("artifacts", type=Path)
    fixture.add_argument("output", type=Path)
    fixture.add_argument("source_sha")
    fixture.add_argument("version")
    args = parser.parse_args()
    if args.command == "verify-artifact":
        print(
            json.dumps(verify_artifact(args.directory, args.target, args.source_sha, args.version))
        )
        return
    if args.command == "build-fixture":
        build_fixture(args.artifacts, args.output, args.source_sha, args.version)
        return
    paths = sorted(args.directory.glob("*.json"))
    rows = [parse_host_evidence(path.read_text(encoding="utf-8")) for path in paths]
    require_evidence(rows, args.source_sha, args.version, args.artifacts)
    print(f"verified {len(rows)} native candidate host evidence records")


if __name__ == "__main__":
    main()
