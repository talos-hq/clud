#!/usr/bin/env python
"""Host driver for the L4 real-sudo / sudo-rs container test matrix (#3307)."""

from __future__ import annotations

import argparse
import shutil
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from ci.process import run  # noqa: E402

MATRIX_DIR = Path(__file__).resolve().parent
DISTROS: tuple[str, ...] = ("debian12", "fedora", "arch", "ubuntu2510", "opensuse")


def resolve_clud_binary(explicit: str | None) -> Path:
    if explicit:
        path = Path(explicit).expanduser().resolve()
        if not path.is_file():
            raise SystemExit(f"clud binary not found: {path}")
        return path
    for candidate in (
        ROOT / "target" / "release" / "clud",
        ROOT / "target" / "debug" / "clud",
        Path.home() / ".local" / "bin" / "clud",
    ):
        if candidate.is_file():
            return candidate.resolve()
    found = shutil.which("clud")
    if found:
        return Path(found).resolve()
    raise SystemExit("could not locate a Linux clud binary; pass --clud-bin")


def run_distro(distro: str, clud_bin: Path) -> None:
    dockerfile = MATRIX_DIR / f"Dockerfile.{distro}"
    if not dockerfile.is_file():
        raise SystemExit(f"missing Dockerfile for {distro}: {dockerfile}")
    tag = f"clud-l4-sudo-{distro}:local"
    print(f"=== [L4] building {distro} ({dockerfile.name}) ===", flush=True)
    build = run(
        ["docker", "build", "-f", str(dockerfile), "-t", tag, str(MATRIX_DIR)],
        capture_output=False,
        check=False,
        timeout=900,
    )
    if build.returncode != 0:
        raise SystemExit(f"docker build failed for {distro} (exit {build.returncode})")
    print(f"=== [L4] running {distro} ===", flush=True)
    proc = run(
        [
            "docker",
            "run",
            "--rm",
            "-v",
            f"{clud_bin}:/usr/local/bin/clud:ro",
            tag,
        ],
        capture_output=False,
        check=False,
        timeout=600,
    )
    if proc.returncode != 0:
        raise SystemExit(f"L4 suite failed for {distro} (exit {proc.returncode})")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--distros",
        default=",".join(DISTROS),
        help=f"Comma-separated distros to run (default: {','.join(DISTROS)})",
    )
    parser.add_argument("--clud-bin", default=None, help="Path to Linux clud binary")
    args = parser.parse_args(argv)
    selected = [item.strip() for item in args.distros.split(",") if item.strip()]
    unknown = [item for item in selected if item not in DISTROS]
    if unknown:
        raise SystemExit(f"unknown distro(s): {', '.join(unknown)}; valid: {', '.join(DISTROS)}")
    clud_bin = resolve_clud_binary(args.clud_bin)
    print(f"=== [L4] using clud binary: {clud_bin} ===", flush=True)
    for distro in selected:
        run_distro(distro, clud_bin)
    print(f"=== [L4] PASS: all {len(selected)} distros green ===", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
