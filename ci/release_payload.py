"""Build and verify a committed Linux x64 release wheel locally without publication."""

from __future__ import annotations

import sys
import tempfile
from pathlib import Path

from ci import (
    build_ids,
    check_dist_symbols,
    check_wheel_glibc,
    check_wheel_modes,
    check_wheel_size,
    process,
    symbols,
)

TARGET = "x86_64-unknown-linux-gnu"
ROOT = Path(__file__).resolve().parents[1]


def check_split(wheel: Path, sidecar: Path) -> None:
    if not sidecar.is_file():
        raise ValueError(f"missing debug sidecar: {sidecar}")
    build_id = build_ids.wheel_binary_build_id(wheel)
    data = sidecar.read_bytes()
    if not build_id or build_ids.read_gnu_build_id(data) != build_id:
        raise ValueError("wheel and debug sidecar need matching GNU build IDs")
    sections = check_dist_symbols.elf_debug_sections(data)
    if ".symtab" not in sections or ".debug_info" not in sections:
        raise ValueError(f"incomplete debug sidecar: {sections}")
    print(f"Verified matching debug sidecar {sidecar.name} ({build_id})")


def verify(root: Path) -> int:
    dist = root / "dist"
    wheels = list(dist.glob("*.whl"))
    if len(wheels) != 1:
        raise ValueError(f"expected one fresh wheel in {dist}, found {len(wheels)}")
    wheel = wheels[0]
    args = ["--dist-dir", str(dist)]
    limit = check_wheel_size.LINUX_X64_MAX_MB
    status = check_wheel_size.main([*args, "--max-mb", str(limit)])
    check_wheel_size.report_largest_members(wheel)
    status |= check_dist_symbols.main(args)
    status |= check_wheel_modes.main(args)
    status |= check_wheel_glibc.main([*args, "--max-glibc", "2.17"])
    check_split(wheel, symbols.expected_staged_path(TARGET, root / "dist-debuginfo"))
    return status


def main() -> int:
    """Use a fresh source snapshot so stale dist files cannot satisfy the gates."""
    revision = process.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, timeout=30)
    assert isinstance(revision, str)
    sha = revision.strip()
    print(f"Testing committed tree {sha} for {TARGET}", flush=True)
    with tempfile.TemporaryDirectory(prefix="clud-release-") as tmp:
        root = Path(tmp)
        archive = root / "source.tar"
        process.run(
            ["git", "archive", "--output", str(archive), sha], cwd=ROOT, timeout=120, check=True
        )
        process.run(["tar", "-xf", str(archive)], cwd=root, timeout=120, check=True)
        process.run(
            [
                sys.executable,
                "-m",
                "ci.xbuild",
                "wheel",
                "--target",
                TARGET,
                "--strategy",
                "soldr",
                "--profile",
                "release",
            ],
            cwd=root,
            timeout=3600,
            check=True,
        )
        return verify(root)


if __name__ == "__main__":
    raise SystemExit(main())
