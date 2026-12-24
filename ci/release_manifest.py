"""Schema-1 `release-manifest.json` writer and frozen-byte verifier (REL-004).

Produces and verifies the exact schema-1 `release-manifest.json` format defined
by `forge-ci/ci.yml` (`ci_lint.release` / `ci_lint.release_resume.verify_frozen_dist`):

    {
      "schema_version": 1,
      "candidate_sha": "<40-char commit sha>",
      "artifacts": [
        {"path": "clud-2.8.86-py3-none-manylinux_2_17_x86_64.whl", "sha256": "<hex>"}
      ]
    }
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from dataclasses import dataclass
from pathlib import Path

from ci.ci_types import JsonValue

SCHEMA_VERSION = 1
_SHA_RE = re.compile(r"^[0-9a-fA-F]{40}$")


@dataclass(frozen=True)
class EntryCheck:
    name: str | None
    error: str | None


@dataclass(frozen=True)
class LoadedManifest:
    manifest: dict[str, JsonValue] | None
    error: str | None


def _sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _dist_files(dist_dir: Path) -> list[Path]:
    return sorted(
        path
        for path in dist_dir.iterdir()
        if path.is_file() and (path.suffix == ".whl" or path.name.endswith(".tar.gz"))
    )


def write_manifest(dist_dir: Path, candidate_sha: str, output: Path) -> dict[str, JsonValue]:
    """Hash every `.whl` and `.tar.gz` in `dist_dir` and write `release-manifest.json`."""
    if not _SHA_RE.fullmatch(candidate_sha):
        raise ValueError(f"candidate_sha must be a 40-char hex SHA, got {candidate_sha!r}")
    if not dist_dir.is_dir():
        raise ValueError(f"{dist_dir} is not a directory")
    files = _dist_files(dist_dir)
    if not files:
        raise ValueError(f"no .whl or .tar.gz artifacts found in {dist_dir}")
    manifest: dict[str, JsonValue] = {
        "schema_version": SCHEMA_VERSION,
        "candidate_sha": candidate_sha.lower(),
        "artifacts": [{"path": path.name, "sha256": _sha256_file(path)} for path in files],
    }
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    return manifest


def _verify_entry(dist_dir: Path, entry: object) -> EntryCheck:
    if not isinstance(entry, dict):
        return EntryCheck(None, f"malformed artifact entry {entry!r}")
    name, expected = entry.get("path"), entry.get("sha256")
    if (
        not isinstance(name, str)
        or not isinstance(expected, str)
        or "/" in name
        or "\\" in name
        or name in ("", ".", "..")
    ):
        return EntryCheck(None, f"malformed artifact entry {entry!r}")
    target = dist_dir / name
    if not target.is_file():
        return EntryCheck(
            name, f"'{name}' is frozen in release-manifest.json but missing from {dist_dir}"
        )
    actual = _sha256_file(target)
    if actual != expected:
        return EntryCheck(
            name,
            f"'{name}' hashes to {actual[:16]}..., expected frozen {expected[:16]}... (REL-004)",
        )
    return EntryCheck(name, None)


def _load_manifest(manifest_path: Path) -> LoadedManifest:
    try:
        raw = json.loads(manifest_path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        return LoadedManifest(None, f"cannot read {manifest_path}: {exc}")
    if not isinstance(raw, dict) or raw.get("schema_version") != SCHEMA_VERSION:
        return LoadedManifest(None, f"{manifest_path}: expected schema_version {SCHEMA_VERSION}")
    return LoadedManifest(raw, None)


def verify_manifest(dist_dir: Path, manifest_path: Path, candidate_sha: str) -> list[str]:
    """Verify every staged file in `dist_dir` matches its frozen schema-1 manifest."""
    if not dist_dir.is_dir():
        return [f"{dist_dir} is not a directory"]
    loaded = _load_manifest(manifest_path)
    if loaded.error is not None or loaded.manifest is None:
        return [loaded.error or f"cannot load {manifest_path}"]
    raw = loaded.manifest
    errors: list[str] = []
    if raw.get("candidate_sha") != candidate_sha.lower():
        errors.append(
            f"{manifest_path}: candidate_sha {raw.get('candidate_sha')!r} != {candidate_sha!r}"
        )
    entries = raw.get("artifacts")
    if not isinstance(entries, list) or not entries:
        return [*errors, f"{manifest_path}: frozen manifest lists no artifacts"]
    listed: set[str] = set()
    for entry in entries:
        check = _verify_entry(dist_dir, entry)
        if check.name is not None:
            listed.add(check.name)
        if check.error is not None:
            errors.append(check.error)
    extra_errors = [
        f"'{extra.name}' is in {dist_dir} but absent from release-manifest.json (REL-004)"
        for extra in _dist_files(dist_dir)
        if extra.name not in listed
    ]
    return [*errors, *extra_errors]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    w = sub.add_parser("write", help="Write schema-1 release-manifest.json")
    w.add_argument("--dist-dir", type=Path, required=True)
    w.add_argument("--sha", required=True)
    w.add_argument("--output", type=Path, required=True)

    v = sub.add_parser("verify", help="Verify dist-dir bytes against release-manifest.json")
    v.add_argument("--dist-dir", type=Path, required=True)
    v.add_argument("--manifest", type=Path, required=True)
    v.add_argument("--sha", required=True)

    args = parser.parse_args(argv)
    if args.command == "write":
        manifest = write_manifest(args.dist_dir, args.sha, args.output)
        count = len(manifest["artifacts"])  # type: ignore[arg-type]
        print(f"wrote {args.output} ({count} frozen artifact(s))", flush=True)
        return 0
    errors = verify_manifest(args.dist_dir, args.manifest, args.sha)
    if errors:
        print("FAIL: frozen release-manifest verification failed (REL-004):", file=sys.stderr)
        for error in errors:
            print(f"  {error}", file=sys.stderr)
        return 1
    print(f"OK: {args.dist_dir} matches frozen {args.manifest}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
