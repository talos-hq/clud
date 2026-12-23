"""Stage and verify post-link release debug-symbol sidecars (REL-009).

Invoked by `.github/workflows/_build-target.yml` before uploading release
artifacts so every release target (GNU Linux, static musl Linux, Windows MSVC,
and macOS Darwin) fails fast when its debug-symbol sidecar is absent.
"""

from __future__ import annotations

import argparse
import os
import shutil
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from ci import symbols  # noqa: E402


def _stage_elf_from_target(
    target: str, target_dir: Path, profile: str, symbols_dir: Path
) -> Path | None:
    """Extract an ELF `.debug` sidecar via `objcopy --only-keep-debug`."""
    source = target_dir / target / profile / symbols.BINARY
    if not source.is_file():
        return None
    tools = symbols.elf_tools(target)
    symbols_dir.mkdir(parents=True, exist_ok=True)
    staged = symbols_dir / f"{symbols.BINARY}-{target}.debug"
    with tempfile.TemporaryDirectory(prefix="clud-stage-symbols-") as temp_dir:
        work = Path(temp_dir) / symbols.BINARY
        shutil.copyfile(source, work)
        debug = work.with_name(symbols.ELF_DEBUG_NAME)
        symbols._run([tools.objcopy, "--only-keep-debug", str(work), str(debug)])
        shutil.copyfile(debug, staged)
    return staged


def ensure_symbols_staged(
    *,
    target: str,
    profile: str,
    symbols_dir: Path,
    target_dir: Path,
) -> Path:
    """Ensure `target`'s REL-009 debug-symbol sidecar exists in `symbols_dir`."""
    expected = symbols.expected_staged_path(target, symbols_dir)
    if expected.exists():
        print(f"debug symbols ready: {expected}", flush=True)
        return expected

    if "-windows-msvc" in target or target.endswith("-apple-darwin"):
        staged = symbols.collect_native(target, target_dir, profile, symbols_dir)
        if staged is not None and staged.exists():
            return staged
        kind = ".pdb" if "-windows-msvc" in target else ".dSYM"
        raise RuntimeError(
            f"missing {kind} debug-symbol sidecar for {target} under "
            f"{target_dir / target / profile} (REL-009)"
        )

    staged = _stage_elf_from_target(target, target_dir, profile, symbols_dir)
    if staged is not None and staged.exists():
        return staged
    raise RuntimeError(
        f"missing .debug sidecar for {target} in {symbols_dir} and no ELF binary at "
        f"{target_dir / target / profile / symbols.BINARY} (REL-009)"
    )


def _resolve_target_dir(explicit: Path | None) -> Path:
    if explicit is not None:
        return explicit
    configured = os.environ.get("CARGO_TARGET_DIR")
    if not configured:
        return ROOT / "target"
    path = Path(configured)
    return path if path.is_absolute() else ROOT / path


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, help="Rust target triple")
    parser.add_argument("--profile", default="release", choices=("dev", "release"))
    parser.add_argument("--symbols-dir", type=Path, required=True)
    parser.add_argument("--target-dir", type=Path, default=None)
    args = parser.parse_args(argv)
    if args.profile != "release":
        return 0
    try:
        ensure_symbols_staged(
            target=args.target,
            profile=args.profile,
            symbols_dir=args.symbols_dir,
            target_dir=_resolve_target_dir(args.target_dir),
        )
    except RuntimeError as error:
        print(f"error: {error}", file=sys.stderr, flush=True)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
