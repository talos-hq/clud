"""Cross-compile driver for CI builds.

Every cargo/maturin invocation in `.github/workflows/_build-target.yml` goes
through here, so the per-strategy environment lives in one testable place
instead of being smeared across YAML `if:` conditions.

One strategy now: `soldr`. Since soldr#2299 every target -- Apple, Windows-MSVC,
and Linux (via the catalogue GNU toolchain gcc-13.3.0-glibc-2.17-1, soldr#2238)
-- crosses through soldr's blessed surface. The `native`/`zigbuild` enum values
remain inert pending removal; zig is banned for every target by
`ci/banned_cross_tools.py`.

`soldr` is the blessed surface (soldr docs/CROSS_COMPILE.md): `soldr prepare`
provisions the sysroot in .github/actions/setup-build and exports the
target-scoped Cargo/cc-rs/linker env, then `soldr build --target <triple>`
links against it.

The link-producing `build` verb goes through `soldr build`, wheels go through
`soldr wheel` (#2139), and `cargo test --no-run` and doc tests go through
`soldr cargo <verb> --target <triple>`, the target hooks setup-soldr
advertises for every canonical triple (setup-soldr#443, #648). Clippy is not
run here: every linter goes through `soldr lint`. Neither path
reconstructs compiler, SDK or linker state: `soldr prepare` exported it, and
`crates/clud-bin/build.rs` links `advapi32` on Windows without mutating global
RUSTFLAGS.

Design: docs/architecture/ci.md
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import os
import shlex
import shutil
import sys
import tempfile
from collections.abc import Generator, Mapping, MutableMapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import TextIO, TypedDict


def _reject_by_path_invocation() -> None:
    r"""Refuse `python ci/xbuild.py ...` before its imports can mislead (#1017).

    Running this file *by path* puts `ci/` on `sys.path[0]` rather than the
    repo root, so `from ci import process` below resolves against whatever
    `ci` distribution happens to sit in site-packages. The traceback then
    points at an unrelated package:

        ImportError: cannot import name 'process' from 'ci'
            (C:\tools\python13\Lib\site-packages\ci\__init__.py)

    which sends a reader hunting through this repo for a missing symbol that
    is not missing. CI is unaffected because it uses the module form
    (`python -m ci.xbuild`), but the by-path form is the one a person types,
    and it is why a release wheel could not be reproduced locally.

    Rejecting rather than repairing `sys.path`: one canonical invocation is
    what keeps a local build and a CI build the same build, which is the whole
    point of being able to reproduce the wheel. A silently-repaired second
    entry point would drift.
    """
    if __package__:
        # Imported as `ci.xbuild`, or run with `-m`. Correct either way.
        return
    entry = Path(sys.path[0]).resolve() if sys.path and sys.path[0] else None
    if entry != Path(__file__).resolve().parent:
        return
    argv = " ".join(shlex.quote(arg) for arg in sys.argv[1:])
    print(
        "ci/xbuild.py cannot be run by path: that puts ci/ on sys.path and "
        "`from ci import process` resolves to an unrelated installed `ci` "
        "package instead of this repo's.\n"
        f"Run it as a module from the repo root instead:\n"
        f"    python -m ci.xbuild {argv}".rstrip(),
        file=sys.stderr,
    )
    raise SystemExit(2)


_reject_by_path_invocation()

from ci import (  # noqa: E402 - must follow the guard above
    build_target_plan,
    cargo_messages,
    platforms,
    process,
)
from ci.ci_types import EnvDict  # noqa: E402 - must follow the guard above

ROOT = Path(__file__).resolve().parent.parent

PACKAGE_MANAGER = "cargo"

BuildProfile = build_target_plan.BuildProfile

#: Outranks RUSTFLAGS and `target.<triple>.rustflags`; `soldr prepare` exports it.
_ENCODED_RUSTFLAGS = "CARGO_ENCODED_RUSTFLAGS"
_BUILD_VERB = "build"
_ARM64_MUSL_TARGET = "aarch64-unknown-linux-musl"


class CrossStrategy(Enum):
    NATIVE = "native"
    ZIGBUILD = "zigbuild"
    SOLDR = "soldr"


@dataclass(frozen=True)
class XbuildArgs:
    target: str
    strategy: CrossStrategy
    profile: BuildProfile
    with_tests: bool = False
    defer_native_version_check: bool = False


class CandidateProvenance(TypedDict):
    source_sha: str
    target: str
    version: str
    profile: str
    filename: str
    size_bytes: int
    sha256: str


def profile_dir(profile: BuildProfile) -> str:
    """The directory under `target/<triple>/` that Cargo builds this profile into."""
    return "release" if profile is BuildProfile.RELEASE else "debug"


def _is_windows(target: str) -> bool:
    return platforms.is_windows_target(target)


LINUX_BUILD_AS_LIMIT_BYTES = 13_000_000 * 1024


def _run_argv(argv: list[str]) -> list[str]:
    """Return direct argv without a shell wrapper; Linux memory caps use RLIMIT_AS."""
    return list(argv)


@contextlib.contextmanager
def _linux_memory_limit(
    limit_bytes: int = LINUX_BUILD_AS_LIMIT_BYTES,
) -> Generator[None, None, None]:
    """Apply Linux's 13 GB virtual-memory cap via ``resource.setrlimit`` without a shell."""
    if platforms.host_os() is not platforms.OsFamily.LINUX:
        yield
        return
    try:
        import resource
    except ImportError:
        yield
        return
    soft, hard = resource.getrlimit(resource.RLIMIT_AS)
    new_soft = min(limit_bytes, hard) if hard != resource.RLIM_INFINITY else limit_bytes
    if soft != resource.RLIM_INFINITY:
        new_soft = min(new_soft, soft)
    try:
        resource.setrlimit(resource.RLIMIT_AS, (new_soft, hard))
    except (OSError, ValueError):
        yield
        return
    try:
        yield
    finally:
        with contextlib.suppress(OSError, ValueError):
            resource.setrlimit(resource.RLIMIT_AS, (soft, hard))


def target_env(target: str, env: dict[str, str]) -> EnvDict:
    """Preserve `soldr prepare`'s target-scoped MSVC link config cleanly.

    Setting generic RUSTFLAGS would override the target-scoped /LIBPATH
    arguments `soldr prepare` exports, leaving lld-link unable to find even
    kernel32.lib. Migrate any pre-existing generic RUSTFLAGS into the active
    target/encoded variable without mutating `soldr prepare`'s value when no
    extra generic flags are present (so Cargo reuses 100% of `soldr cook`'s
    dependency fingerprints, #3175; `advapi32` is linked in `clud-bin/build.rs`).
    """
    env = EnvDict(env)
    if not _is_windows(target):
        return env
    rustflags_key = f"CARGO_TARGET_{target.upper().replace('-', '_')}_RUSTFLAGS"
    generic_rustflags = env.pop("RUSTFLAGS", "").strip()
    target_rustflags = env.get(rustflags_key, "").strip()
    if _ENCODED_RUSTFLAGS in env:
        # soldr >= 0.8.30 exports the prepared MSVC link configuration --
        # `-Clinker-flavor=lld-link` plus the SDK /LIBPATH arguments -- through
        # CARGO_ENCODED_RUSTFLAGS, which outranks both RUSTFLAGS and
        # target.<triple>.rustflags. Fold the target-scoped value in rather
        # than dropping it, so a toolchain that sets the encoded variable
        # without the SDK paths still keeps them.
        encoded = [part for part in env["CARGO_ENCODED_RUSTFLAGS"].split("\x1f") if part]
        encoded += shlex.split(target_rustflags)
        encoded += shlex.split(generic_rustflags)
        joined = "\x1f".join(encoded)
        env["CARGO_ENCODED_RUSTFLAGS"] = joined  # ci-lint: allow RUST-042 folds soldr MSVC flags
        # Drop the now-shadowed variable so nothing reads a stale value.
        env.pop(rustflags_key, None)
    elif generic_rustflags:
        env[rustflags_key] = " ".join(filter(None, (target_rustflags, generic_rustflags)))
    return env


def _dedupe_soldr_build_env(target: str, strategy: CrossStrategy, env: dict[str, str]) -> EnvDict:
    """Avoid doubling `soldr prepare`'s MSVC RUSTFLAGS under `soldr build`.

    `setup-build` runs `soldr prepare --github-env` so plain `cargo` verbs
    (`soldr cargo test --no-run`, `maturin`) inherit the xwin linker flags.
    `soldr build --target <msvc>` injects that exact same xwin flag block
    itself; leaving the prepared copy in env causes `soldr build` to emit two
    copies of every flag, invalidating all cooked dependency fingerprints and
    doubling `target/` on the shared 48 GiB Dell tmpfs (#3175).
    """
    if strategy is not CrossStrategy.SOLDR or not _is_windows(target):
        return EnvDict(env)
    cleaned = EnvDict(env)
    rustflags_key = f"CARGO_TARGET_{target.upper().replace('-', '_')}_RUSTFLAGS"
    prepared = cleaned.get(rustflags_key, "")
    if "linker-flavor=lld-link" in prepared and "/LIBPATH:" in prepared:
        cleaned.pop(rustflags_key, None)
    encoded = cleaned.get("CARGO_ENCODED_RUSTFLAGS", "")
    if "linker-flavor=lld-link" in encoded and "/LIBPATH:" in encoded:
        cleaned.pop("CARGO_ENCODED_RUSTFLAGS", None)
    return cleaned


def build_env(target: str, strategy: CrossStrategy) -> EnvDict:
    from ci.env import build_env as base_env
    from ci.workflow_plan_dsl import BuildTarget

    env = target_env(target, base_env())
    env["CARGO_BUILD_TARGET"] = target
    # Fresh-checkout CI has no prior incremental state to reuse; incremental
    # only costs compile time and target/ size here.
    env.setdefault("CARGO_INCREMENTAL", "0")
    if BuildTarget.from_wire(target) is BuildTarget.LINUX_X64:
        # Keep the binary and wheel builds on the same release profile.
        # The stripped wheel exceeded the 20 MiB limit at opt-level 3.
        from src.clud._env import EnvKey, child_env

        env = EnvDict(child_env(env, values={EnvKey.CARGO_PROFILE_RELEASE_OPT_LEVEL: "s"}))
    if target.endswith("-apple-darwin"):
        # REL-009: Apple ships a `.dSYM` sidecar. `[profile.release]` says
        # `off` for ELF's sake and a profile key cannot differ per target.
        env.setdefault("CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO", "packed")
    return env


def is_soldr_owned(target: str) -> bool:
    """Does soldr own this triple's cross toolchain end to end? (#637, soldr#2299)

    Apple, Windows-MSVC, and now GNU/Linux all do. soldr 0.8.39's catalogue GNU
    toolchain (gcc-13.3.0-glibc-2.17-1, soldr#2238) replaced zig for
    *-unknown-linux-gnu preparation and the manylinux wheel, so zig is no longer
    the supported Linux cross -- routing a linux-gnu build through zigbuild is
    now refused in cargo_argv, exactly as for Apple/MSVC.
    """
    return (
        target.endswith("-apple-darwin")
        or target.endswith("-pc-windows-msvc")
        or target.endswith("-unknown-linux-gnu")
        or target.endswith("-unknown-linux-musl")
    )


def cargo_argv(subcommand: list[str], target: str, strategy: CrossStrategy) -> list[str]:
    """Return the cargo argv for this strategy.

    Under `soldr`, `build` is `soldr build` and every other verb is setup-
    soldr's target hook `soldr cargo <verb> --target <triple>` (#648), so no
    cross operation falls through to a bare `cargo`. `native` (local
    development only) stays on plain cargo.
    """
    verb = subcommand[0]
    if strategy is CrossStrategy.ZIGBUILD and is_soldr_owned(target):
        # Every clud triple is soldr-owned (Apple, MSVC, and Linux since
        # soldr#2299), so this covers every real target -- the strategy is not
        # what runs the compiler, this function is, so refuse structurally here
        # rather than relying on the matrix value alone. zig is not used for any
        # target; `ci/banned_cross_tools.py` bans it everywhere.
        raise ValueError(
            f"{target} must cross through soldr's blessed surface "
            "(`soldr prepare` / `soldr build`), not the zig cross wrapper, "
            "which is banned for every target. See docs/architecture/ci.md."
        )
    if strategy is CrossStrategy.SOLDR and verb == _BUILD_VERB:
        # The blessed cross surface. Everything else under this strategy rides
        # on the env `soldr prepare` exported -- see the module docstring.
        return ["soldr", "build", *subcommand[1:], "--target", target]
    if strategy is CrossStrategy.SOLDR:
        return ["soldr", "cargo", *subcommand, "--target", target]
    return ["cargo", *subcommand, "--target", target]


def run(argv: list[str], env: dict[str, str]) -> int:
    command = _run_argv(argv)
    print(f"+ {shlex.join(command)}", flush=True)
    with _linux_memory_limit():
        return process.run(command, cwd=ROOT, env=env, timeout=3600).returncode


def cargo_target_dir(env: dict[str, str], default: Path) -> Path:
    """Resolve Cargo's output root against the build process working directory."""
    configured = env.get("CARGO_TARGET_DIR")
    if not configured:
        return default
    path = Path(configured)
    return path if path.is_absolute() else ROOT / path


def _write_terminated(stream: TextIO, text: str) -> None:
    """Write `text` ending in a newline, so the next line cannot swallow it.

    soldr's refusals end without one, and act dropped such a final line.
    """
    if text:
        stream.write(text if text.endswith("\n") else f"{text}\n")
        stream.flush()


def cmd_compile(args: XbuildArgs) -> int:
    """Build the workspace binaries and, optionally, the test harnesses.

    Both happen in one job against one `target/` directory, so the dependency
    graph is compiled exactly once. The old layout spread these across three
    machines.
    """
    env = build_env(args.target, args.strategy)
    profile_args = ["--release"] if args.profile is BuildProfile.RELEASE else []

    build = cargo_argv(
        ["build", "--workspace", "--bins", *profile_args], args.target, args.strategy
    )
    if run(build, _dedupe_soldr_build_env(args.target, args.strategy, env)) != 0:
        return 1

    if not args.with_tests:
        return 0

    # `--message-format=json` is how we learn where cargo put each harness
    # binary; there is no stable path convention (they carry a hash suffix).
    harness = cargo_argv(
        ["test", "--workspace", "--no-run", "--message-format=json", *profile_args],
        args.target,
        args.strategy,
    )
    print(f"+ {' '.join(harness)}", flush=True)
    proc = process.run(harness, cwd=ROOT, env=env, capture_output=True, text=True, timeout=3600)
    messages = cargo_messages.parse(proc.stdout or "")
    _write_terminated(sys.stderr, proc.stderr or "")
    if proc.returncode != 0:
        # #1726: with --message-format=json the compiler errors are records on
        # the captured stdout; without rendering them back out a failed build
        # said nothing at all.
        for rendered in messages.errors:
            _write_terminated(sys.stderr, rendered)
        print(f"cargo test --no-run failed (exit {proc.returncode})", file=sys.stderr, flush=True)
        return 1

    executables = messages.harnesses
    out = ROOT / "target" / args.target / "test-harnesses.json"
    _write_text_atomic(out, json.dumps(sorted(executables), indent=2))
    print(f"recorded {len(executables)} test harnesses -> {out}")
    return 0


def _write_text_atomic(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=path.parent)
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(text)
        os.replace(tmp_path, path)
    except BaseException:
        tmp_path.unlink(missing_ok=True)
        raise


def cmd_standalone(args: XbuildArgs) -> int:
    """Build one static Linux clud binary without creating a Python wheel."""
    from ci import build_ids, symbols
    from installer.catalog import verify_static_musl_elf

    targets = {"x86_64-unknown-linux-musl": "x86_64", "aarch64-unknown-linux-musl": "aarch64"}
    if args.target not in targets or args.strategy is not CrossStrategy.SOLDR:
        raise ValueError("standalone build requires a soldr static-musl target")
    defer_native_check = args.defer_native_version_check
    if defer_native_check and args.target != _ARM64_MUSL_TARGET:
        raise ValueError("only the ARM64 cross-build can defer native execution")
    env = build_env(args.target, args.strategy)
    profile_args = ["--release"] if args.profile is BuildProfile.RELEASE else []
    command = cargo_argv(
        ["build", "-p", "clud", "--bin", "clud", *profile_args], args.target, args.strategy
    )
    if run(command, env) != 0:
        return 1
    profile = profile_dir(args.profile)
    source = cargo_target_dir(env, ROOT / "target") / args.target / profile / "clud"
    version = _project_version()
    destination = ROOT / "standalone" / f"clud-{version}-{args.target}"
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="clud-standalone-", dir=destination.parent) as scratch:
        staged = Path(scratch) / destination.name
        shutil.copyfile(source, staged)
        # Release Cargo output retains DWARF for post-link packaging (REL-009).
        # Split into dist-debuginfo/clud-<target>.debug before hashing/staging.
        if args.profile is BuildProfile.RELEASE:
            symbols.split_binary(staged, args.target, DEBUGINFO_DIR)
        payload = staged.read_bytes()
        verify_static_musl_elf(payload, targets[args.target])
        if args.profile is BuildProfile.RELEASE:
            build_ids.record_binary(args.target, payload, DEBUGINFO_DIR)
        staged.chmod(0o755)
        if not defer_native_check:
            result = process.run(
                [str(staged), "--version"],
                cwd=ROOT,
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
            )
            if result.returncode != 0 or result.stdout.strip() != f"clud {version}":
                raise ValueError(
                    f"standalone clud version check failed: {result.stdout!r} {result.stderr!r}"
                )
        staged.replace(destination)
    print(
        f"staged {destination.name}: {len(payload)} bytes "
        f"sha256={hashlib.sha256(payload).hexdigest()}"
    )
    return 0


def cmd_candidate(args: XbuildArgs) -> int:
    """Build one dev-profile direct executable with exact-source provenance."""
    from ci.installer_candidate import TARGETS, candidate_filename
    from installer.verify_native_assets import verify_format

    if (
        args.target not in TARGETS
        or args.strategy is not CrossStrategy.SOLDR
        or args.profile is not BuildProfile.DEV
    ):
        raise ValueError("candidate build requires a supported soldr dev target")
    env = build_env(args.target, args.strategy)
    command = cargo_argv(
        ["build", "-p", "clud", "--bin", "clud", "--features", "installer-ci-fixture"],
        args.target,
        args.strategy,
    )
    if run(command, _dedupe_soldr_build_env(args.target, args.strategy, env)) != 0:
        return 1
    _os_name, arch, kind, suffix = TARGETS[args.target]
    source = cargo_target_dir(env, ROOT / "target") / args.target / "debug" / f"clud{suffix}"
    payload = source.read_bytes()
    verify_format(payload, kind, arch)
    version = _project_version()
    filename = candidate_filename(version, args.target)
    destination_dir = ROOT / "candidate"
    destination_dir.mkdir(parents=True, exist_ok=True)
    destination = destination_dir / filename
    destination.write_bytes(payload)
    if platforms.parse_target_os(args.target) is platforms.OsFamily.LINUX:
        from ci.build_wheel import strip_elf_debug

        strip_elf_debug(destination, args.target)
        payload = destination.read_bytes()
        verify_format(payload, kind, arch)
    if not _is_windows(args.target):
        destination.chmod(0o755)
    source_sha = str(
        process.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, timeout=30)
    ).strip()
    sha256 = hashlib.sha256(payload).hexdigest()
    metadata: CandidateProvenance = {
        "source_sha": source_sha,
        "target": args.target,
        "version": version,
        "profile": "dev",
        "filename": filename,
        "size_bytes": len(payload),
        "sha256": sha256,
    }
    _write_text_atomic(
        destination_dir / "provenance.json",
        json.dumps(metadata, sort_keys=True, indent=2) + "\n",
    )
    print(f"staged candidate {filename}: source={source_sha} sha256={sha256}")
    return 0


def parse_project_version(text: str) -> str:
    import tomllib

    return tomllib.loads(text)["project"]["version"]


def _project_version() -> str:
    return parse_project_version((ROOT / "pyproject.toml").read_text(encoding="utf-8"))


#: Where `cmd_wheel` stages sidecar debug info. Deliberately NOT `dist/`:
#: `_build-target.yml` uploads `dist/*` as the `wheels-*` artifact, which
#: `publish-pypi` feeds straight to twine as `packages-dir`. A non-package file
#: there fails the upload, which is the exact blocker split-debuginfo fixes.
DEBUGINFO_DIR = ROOT / "dist-debuginfo"

#: Deflate level for dev (CI-only) wheels: speed over size. Release wheels
#: keep maturin's and zipfile's defaults.
DEV_WHEEL_COMPRESSLEVEL = 1


def collect_debuginfo(
    target: str,
    profile: str,
    wheels: list[Path] | None = None,
    env: Mapping[str, str] | None = None,
) -> list[Path]:
    """Stage this triple's debug-symbol sidecar for the release job (REL-009).

    ELF: `ci.symbols.split_wheel` splits the final wheel's `clud` post-link
    and stages `clud-<triple>.debug`. MSVC / Apple: the linker's `clud.pdb` /
    `clud.dSYM` is staged as-is. The release job packs each into
    `clud-v<version>-<triple>-symbols.tar.zst` and fails when a required
    target staged nothing (`ci.symbols.REQUIRED_TARGETS`).
    """
    from ci import symbols

    if target.endswith("-linux-gnu"):
        return [symbols.split_wheel(wheel, target, DEBUGINFO_DIR) for wheel in wheels or []]
    env_map = dict(env) if env is not None else dict(os.environ)
    target_dir = cargo_target_dir(env_map, ROOT / "target")
    staged = symbols.collect_native(target, target_dir, profile, DEBUGINFO_DIR)
    return [staged] if staged else []


def verify_wheel_modes(wheel: Path) -> int:
    """#1545: fail a local or CI wheel build whose scripts lost their exec bits."""
    from ci.check_wheel_modes import check_wheel

    errors = check_wheel(wheel)
    for error in errors:
        print(f"error: {error}", file=sys.stderr, flush=True)
    if not errors:
        print(f"script modes ok: {wheel.name}", flush=True)
    return 1 if errors else 0


def _package_prebuilt_wheel(
    *,
    target: str,
    profile: str,
    is_release: bool,
    build_env_map: Mapping[str, str],
    companion: Path,
) -> int:
    """Package an already-compiled binary directly without invoking `soldr wheel` (#3571)."""
    from ci.build_wheel import build_wheel_from_binaries, verify_wheel_scripts
    from ci.webterm_wheel import add_companion, desktop_target

    target_dir = cargo_target_dir(dict(build_env_map), ROOT / "target")
    compresslevel = None if is_release else DEV_WHEEL_COMPRESSLEVEL
    try:
        wheel = build_wheel_from_binaries(
            target=target,
            profile=profile,
            target_dir=target_dir,
            dist_dir=ROOT / "dist",
            version=_project_version(),
            compresslevel=compresslevel,
        )
    except RuntimeError as error:
        print(error, file=sys.stderr)
        return 1
    if desktop_target(target):
        add_companion(wheel, companion, target, compresslevel=compresslevel)
    if verify_wheel_scripts(wheel) != 0 or verify_wheel_modes(wheel) != 0:
        return 1
    print(f"packaged soldr-built wheel: {wheel}")
    if is_release:
        collect_debuginfo(target, profile, env=build_env_map)
    return 0


def cmd_wheel(args: XbuildArgs) -> int:  # noqa: C901
    """Build the wheel into dist/ for this triple.

    Windows builds and all `--profile dev` soldr builds package the
    already-compiled `target/<triple>/<profile>/clud` binary directly (#3571).
    Non-Windows `--profile release` wheels go through `soldr wheel --release`
    so shipped PyPI artifacts keep manylinux_2_17 verification, Generator
    stamping, and post-link DWARF splitting.
    """
    from ci.build_wheel import SOLDR_PORCELAIN_KEY
    from ci.env import soldr_wheel_argv
    from ci.webterm_wheel import (
        add_companion,
        companion_name,
        desktop_target,
        restore_cached_companion,
        store_cached_companion,
        webterm_input_digest,
    )

    env = build_env(args.target, args.strategy)
    profile = profile_dir(args.profile)
    webterm_target_dir = (
        cargo_target_dir(env, ROOT / "clud-webterm" / "target")
        if env.get("CARGO_TARGET_DIR")
        else _webterm_target_dir(env)
    )
    companion = webterm_target_dir / args.target / profile / companion_name(args.target)
    if desktop_target(args.target):
        webterm_cache_dir = _webterm_cache_dir(env)
        webterm_digest: str | None = None
        reused_companion = False
        if webterm_cache_dir is not None and (ROOT / "clud-webterm").is_dir():
            rustc_fp = _rustc_version_fingerprint(env)
            if rustc_fp:
                webterm_digest = webterm_input_digest(
                    ROOT / "clud-webterm", args.target, profile, rustc_fp
                )
                reused_companion = restore_cached_companion(
                    webterm_cache_dir,
                    companion,
                    target=args.target,
                    profile=profile,
                    digest=webterm_digest,
                )
                if reused_companion:
                    print(
                        f"reused cached clud-webterm companion ({webterm_digest}) -> {companion}",
                        flush=True,
                    )
        if not reused_companion:
            command = [
                "soldr",
                "build",
                "--manifest-path",
                str(ROOT / "clud-webterm" / "Cargo.toml"),
                "--target",
                args.target,
            ]
            if args.profile is BuildProfile.RELEASE:
                command.append("--release")
            webterm_env = _dedupe_soldr_build_env(args.target, CrossStrategy.SOLDR, env)
            if not env.get("CARGO_TARGET_DIR") and env.get("CLUD_WEBTERM_TARGET_DIR"):
                webterm_env = webterm_env | {"CARGO_TARGET_DIR": str(webterm_target_dir)}
            if run(command, webterm_env) != 0:
                return 1
            if webterm_cache_dir is not None and webterm_digest is not None:
                stored = store_cached_companion(
                    webterm_cache_dir,
                    companion,
                    target=args.target,
                    profile=profile,
                    digest=webterm_digest,
                )
                if stored is not None:
                    print(
                        f"stored clud-webterm companion ({webterm_digest}) -> {stored}",
                        flush=True,
                    )
    is_release = args.profile is BuildProfile.RELEASE
    if args.strategy is CrossStrategy.SOLDR and (_is_windows(args.target) or not is_release):
        return _package_prebuilt_wheel(
            target=args.target,
            profile=profile,
            is_release=is_release,
            build_env_map=env,
            companion=companion,
        )
    extra_args = ["--out", str(ROOT / "dist")]
    if not is_release:
        # Dev wheels are CI artifacts that ci.bundle re-compresses anyway;
        # deflate level 1 packs the ~hundreds-of-MB debug binaries far faster.
        # Same entries and modes, only the zip compression level differs.
        extra_args += ["--compression-level", str(DEV_WHEEL_COMPRESSLEVEL)]
        if args.target.endswith("-unknown-linux-gnu"):
            # Dev wheels are CI artifacts, not distributables, and must not be
            # audited for manylinux compliance. --compatibility linux opts out.
            extra_args += ["--compatibility", "linux"]
    elif not args.target.endswith("-unknown-linux-gnu"):
        # Release *-unknown-linux-gnu wheels are automatically linked against
        # soldr's catalogue glibc-2.17 sysroot and tagged manylinux_2_17
        # (soldr#3432). Non-GNU targets use PyPI platform tags.
        extra_args += ["--compatibility", "pypi"]

    # soldr wheel invokes maturin's `cargo metadata` internally; ensure agent
    # SOLDR_PORCELAIN=1 mode cannot corrupt cargo metadata JSON stdout.
    wheel_env = {k: v for k, v in env.items() if k != SOLDR_PORCELAIN_KEY}
    wheel_cmd = soldr_wheel_argv(
        target=args.target,
        release=is_release,
        maturin_args=extra_args,
        env=wheel_env,
    )
    if run(wheel_cmd, wheel_env) != 0:
        return 1

    from ci.build_wheel import (
        built_wheels,
        prune_nonproduction_scripts,
        remove_elf_debug_metadata,
        verify_no_elf_debug_sections,
        verify_wheel_scripts,
    )
    from ci.wheel_repair import repair_windows_gnu_wheel

    wheels = built_wheels()
    if not wheels:
        print("build completed but produced no wheel", file=sys.stderr)
        return 1
    staged: list[Path] = []
    for wheel in wheels:
        prune_nonproduction_scripts(
            wheel, compresslevel=None if is_release else DEV_WHEEL_COMPRESSLEVEL
        )
        if is_release and args.target.endswith("-linux-gnu"):
            # REL-009: split the DWARF into the symbols sidecar post-link
            # (ci/symbols.py), then assert the shipped ELF kept none of it.
            staged.extend(collect_debuginfo(args.target, profile, [wheel]))
            remove_elf_debug_metadata(wheel, target=args.target)
            verify_no_elf_debug_sections(wheel)
        if desktop_target(args.target):
            add_companion(wheel, companion, args.target)
        repair_windows_gnu_wheel(wheel)
        if verify_wheel_scripts(wheel) != 0 or verify_wheel_modes(wheel) != 0:
            return 1
    if is_release and not args.target.endswith("-linux-gnu"):
        staged.extend(collect_debuginfo(args.target, profile, env=env))
    if is_release and args.target.endswith("-apple-darwin"):
        from ci.symbols import strip_macos_wheel

        if not staged:
            raise RuntimeError(f"missing dSYM for {args.target}")
        for wheel in wheels:
            strip_macos_wheel(wheel, staged[0])
    if staged and args.target.endswith("-linux-gnu"):
        # #1016: publish which binary this sidecar belongs to. Read from the
        # final wheel -- the shipped bytes -- in the same job that staged the
        # sidecar; the release job folds the fragments into BUILD-IDS.txt.
        from ci.build_ids import record

        record(args.target, wheels, DEBUGINFO_DIR)
    return 0


def _webterm_target_dir(env: Mapping[str, str]) -> Path:
    raw = env.get("CLUD_WEBTERM_TARGET_DIR", "").strip()
    if not raw:
        return ROOT / "clud-webterm" / "target"
    path = Path(raw)
    return path if path.is_absolute() else ROOT / path


def _webterm_cache_dir(env: Mapping[str, str]) -> Path | None:
    raw = env.get("CLUD_WEBTERM_CACHE_DIR", "").strip()
    if not raw:
        return None
    path = Path(raw)
    return path if path.is_absolute() else ROOT / path


def _rustc_version_fingerprint(env: dict[str, str]) -> str | None:
    """Return full `rustc -vV` output for content-hashed companion caching."""
    try:
        from ci.env import soldr_path

        soldr = env.get("SOLDR_BINARY") or soldr_path(env)
        argv = [soldr, "rustc", "-vV"] if soldr else ["rustc", "-vV"]
        result = process.run(
            argv, cwd=ROOT, env=env, capture_output=True, text=True, check=False, timeout=30
        )
    except OSError:
        return None
    if result.returncode != 0:
        return None
    text = (result.stdout or "").strip()
    return text or None


def _host_triple() -> str | None:
    """This machine's Rust target triple, via rustc. `None` if unavailable."""
    try:
        from ci.env import soldr_path

        soldr = soldr_path()
        argv = [soldr, "rustc", "-vV"] if soldr else ["rustc", "-vV"]
        result = process.run(argv, capture_output=True, text=True, check=False, timeout=30)
    except OSError:
        return None
    for line in (result.stdout or "").splitlines():
        if line.startswith("host: "):
            return line.removeprefix("host: ").strip()
    return None


def parse_github_env(text: str) -> EnvDict:
    """Parse a `$GITHUB_ENV`-format file into a mapping.

    GitHub's format is `KEY=VALUE` per line, plus the heredoc shape
    `KEY<<DELIM` ... `DELIM` for multi-line values. `soldr prepare
    --github-env` writes the former today; the latter is accepted so a future
    multi-line export does not silently corrupt the environment.
    """
    env = EnvDict()
    lines = text.splitlines()
    i = 0
    while i < len(lines):
        line = lines[i]
        i += 1
        if not line.strip():
            continue
        if "<<" in line and "=" not in line.split("<<", 1)[0]:
            key, delim = line.split("<<", 1)
            if not delim:
                raise ValueError(f"heredoc with an empty delimiter: {line!r}")
            body: list[str] = []
            while i < len(lines) and lines[i] != delim:
                body.append(lines[i])
                i += 1
            if i >= len(lines):
                raise ValueError(f"unterminated heredoc for {key.strip()!r}")
            i += 1  # skip the closing delimiter
            env[key.strip()] = "\n".join(body)
            continue
        key, sep, value = line.partition("=")
        if not sep:
            raise ValueError(f"unparseable $GITHUB_ENV line: {line!r}")
        env[key.strip()] = value
    return env


def prepare_toolchain_locally(
    target: str, env: MutableMapping[str, str] | None = None
) -> list[str] | None:
    """Run `soldr prepare` and apply its exported env in-process (#1017).

    CI's `.github/actions/setup-build` runs `soldr prepare --target <t>
    --github-env "$GITHUB_ENV"`, which persists the target toolchain env for
    every later step. That mechanism has no local counterpart, which is why a
    release wheel could not be reproduced on a developer machine: the build
    proceeded as if the variables were present and died inside `ring`.

    This is the local counterpart. Outside GitHub Actions it runs the same
    `prepare` into a temporary file and applies every `KEY=VALUE` it wrote to
    this process's environment, which every child (cargo, soldr build,
    maturin) inherits -- the same env, by the same command, as CI.

    Returns the list of keys applied, or `None` when nothing ran: in CI (the
    env is already there), when `CLUD_XBUILD_SKIP_PREPARE` is set, or when no
    soldr is on PATH or in the repo `.venv` (the preflight then explains
    what is missing).
    """
    from src.clud import _env as clud_env
    from src.clud._env import EnvKey

    if env is None:
        env = os.environ
    if clud_env.foreign_flag(EnvKey.GITHUB_ACTIONS, env) or clud_env.flag(
        EnvKey.CLUD_XBUILD_SKIP_PREPARE, env
    ):
        return None
    from ci.env import soldr_path

    soldr = env.get("SOLDR_BINARY") or soldr_path(dict(env))
    if soldr is None:
        return None

    with tempfile.TemporaryDirectory(prefix="clud-xbuild-prepare-") as tmp:
        env_file = Path(tmp) / "github.env"
        command = [soldr, "prepare", "--target", target, "--github-env", str(env_file)]
        print(f"+ {shlex.join(command)}", flush=True)
        result = process.run(command, cwd=ROOT, env=dict(env), check=False, timeout=1800)
        if result.returncode != 0:
            raise SystemExit(
                f"error: `soldr prepare --target {target}` exited {result.returncode}; "
                "the target toolchain is not prepared, so the build would fail "
                "later inside a dependency. Fix the prepare failure above first."
            )
        exported = parse_github_env(env_file.read_text(encoding="utf-8"))

    for key, value in exported.items():
        env[key] = value
    print(
        f"soldr prepare: applied {len(exported)} exported variable(s) for {target}",
        flush=True,
    )
    return list(exported)


def cross_toolchain_preflight(target: str) -> str | None:
    """Explain a missing cross C toolchain before cargo fails obscurely.

    #1017 blocker 2: a local `wheel` for a non-host GNU triple dies minutes in
    with

        error: failed to run custom build command for `ring v0.17.14`
          error occurred in cc-rs: failed to find tool
          "x86_64-linux-gnu-gcc": program not found

    The issue asks whether that is a soldr bug or clud failing to export
    `CC_<target>` / `TARGET_CC`. It is neither. CI's
    `.github/actions/setup-build` runs `soldr prepare --target <t>
    --github-env "$GITHUB_ENV"`, which persists the toolchain env for every
    later step. Nothing does that locally: `ci/xbuild.py` never invokes
    `prepare`, and only documents that those variables "are exported by"
    it -- so the build proceeds as if they were.

    `prepare_toolchain_locally` closes that gap when soldr is installed; this
    preflight is what remains for a machine without it, making the gap legible
    at the point of entry rather than as a cc-rs error inside a dependency,
    which is what sent the issue looking in two wrong places.

    Returns an explanation, or `None` when there is nothing to warn about.
    """
    # CI prepares the toolchain in a prior step, so its env is already right.
    from src.clud import _env as clud_env
    from src.clud._env import EnvKey

    if clud_env.foreign_flag(EnvKey.GITHUB_ACTIONS):
        return None
    # Only GNU/Linux cross builds hit this. Apple and MSVC fail earlier and
    # more clearly on their own SDK checks.
    if not target.endswith("-unknown-linux-gnu"):
        return None
    host = _host_triple()
    if host is None or host == target:
        return None

    arch = target.split("-", 1)[0]
    gcc = f"{arch}-linux-gnu-gcc"
    env_key = "CC_" + target.replace("-", "_")
    if os.environ.get(env_key) or os.environ.get("TARGET_CC"):
        return None
    if shutil.which(gcc):
        return None

    return (
        f"error: no C cross toolchain for {target}.\n"
        f"  `{gcc}` is not on PATH and neither {env_key} nor TARGET_CC is set,\n"
        f"  so cc-rs will fail inside a dependency (ring) rather than here.\n"
        f"\n"
        f'  CI gets this from `soldr prepare --target {target} --github-env "$GITHUB_ENV"`\n'
        f"  in .github/actions/setup-build. This driver runs the same `soldr prepare`\n"
        f"  locally when `soldr` is on PATH (#1017 blocker 2), and it did not run\n"
        f"  or did not export a compiler for this target.\n"
        f"\n"
        f"  Either install soldr (`./install --global`) and re-run, install {gcc},\n"
        f"  or export {env_key} to a working cross compiler."
    )


def parse_xbuild_args(args: argparse.Namespace) -> XbuildArgs:
    return XbuildArgs(
        target=args.target,
        strategy=CrossStrategy(args.strategy),
        profile=BuildProfile(args.profile),
        with_tests=getattr(args, "with_tests", False),
        defer_native_version_check=getattr(args, "defer_native_version_check", False),
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Cross-compile driver for clud CI")
    sub = parser.add_subparsers(dest="command", required=True)

    def add_common(p: argparse.ArgumentParser) -> None:
        p.add_argument("--target", required=True)
        p.add_argument("--strategy", default="native", choices=("native", "zigbuild", "soldr"))
        p.add_argument("--profile", default="dev", choices=("dev", "release"))

    compile_parser = sub.add_parser("compile")
    add_common(compile_parser)
    compile_parser.add_argument("--with-tests", action="store_true")
    compile_parser.set_defaults(func=cmd_compile)

    wheel = sub.add_parser("wheel")
    add_common(wheel)
    wheel.set_defaults(func=cmd_wheel)

    standalone = sub.add_parser("standalone")
    add_common(standalone)
    standalone.add_argument("--defer-native-version-check", action="store_true")
    standalone.set_defaults(func=cmd_standalone)

    candidate = sub.add_parser("candidate")
    add_common(candidate)
    candidate.set_defaults(func=cmd_candidate)

    raw_args = parser.parse_args(argv)
    args = parse_xbuild_args(raw_args)

    if args.strategy is CrossStrategy.SOLDR:
        prepare_toolchain_locally(args.target)
    problem = cross_toolchain_preflight(args.target)
    if problem is not None:
        print(problem, file=sys.stderr)
        return 1

    return raw_args.func(args)


if __name__ == "__main__":
    sys.exit(main())
