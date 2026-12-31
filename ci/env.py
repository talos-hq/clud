"""Build environment setup for clud CI."""

from __future__ import annotations

import os
import shutil
import tempfile
from collections.abc import Mapping, Sequence
from pathlib import Path

import tomllib

from ci import platforms as host_platform
from ci import process
from ci.ci_types import EnvDict
from ci.platforms import OsFamily
from src.clud import _env as clud_env
from src.clud._env import EnvKey


def cargo_home() -> Path:
    configured = clud_env.get(EnvKey.CARGO_HOME)
    if configured:
        return Path(configured).expanduser()
    return Path.home() / ".cargo"


def cargo_bin() -> Path:
    return cargo_home() / "bin"


def rustup_home() -> Path:
    configured = clud_env.get(EnvKey.RUSTUP_HOME)
    if configured:
        return Path(configured).expanduser()
    return Path.home() / ".rustup"


def repo_root() -> Path:
    return Path(__file__).resolve().parent.parent


def toolchain_file() -> Path:
    return repo_root() / "rust-toolchain.toml"


def parse_toolchain_channel(text: str) -> str:
    toolchain = tomllib.loads(text).get("toolchain")
    if not isinstance(toolchain, dict):
        raise RuntimeError(f"missing [toolchain] in {toolchain_file()}")
    channel = toolchain.get("channel")
    if not isinstance(channel, str) or not channel:
        raise RuntimeError(f"missing toolchain.channel in {toolchain_file()}")
    return channel


def load_toolchain_channel() -> str:
    return parse_toolchain_channel(toolchain_file().read_text(encoding="utf-8"))


def host_target_triple() -> str:
    host = host_platform.host_os()
    machine = host_platform.host_machine().lower()
    arch = {
        "amd64": "x86_64",
        "x86_64": "x86_64",
        "arm64": "aarch64",
        "aarch64": "aarch64",
    }.get(machine)
    if arch is None:
        raise RuntimeError(f"unsupported architecture: {machine}")
    if host is OsFamily.WINDOWS:
        # This repo builds Windows artifacts with the rust-toolchain override,
        # which points at MSVC. `cargo -Vv` can still report the ambient GNU
        # rustup proxy host, and using that value here causes wheel builds to
        # pick the wrong target triple.
        return f"{arch}-pc-windows-msvc"
    detected = _cargo_host_triple()
    if detected:
        return detected
    if host is OsFamily.LINUX:
        return f"{arch}-unknown-linux-gnu"
    if host is OsFamily.MACOS:
        return f"{arch}-apple-darwin"
    raise RuntimeError(f"unsupported platform: {host_platform.host_system()}")


def _cargo_host_triple() -> str | None:
    soldr = soldr_path()
    cargo = shutil.which("cargo") if not soldr else None
    if not soldr and not cargo:
        return None
    argv = [soldr, "cargo", "-Vv"] if soldr else [cargo, "-Vv"]
    result = process.run(
        argv,
        check=False,
        capture_output=True,
        text=True,
        timeout=30,
    )
    if result.returncode != 0:
        return None
    for line in result.stdout.splitlines():
        if line.startswith("host: "):
            return line.removeprefix("host: ").strip() or None
    return None


def toolchain_name() -> str:
    return f"{load_toolchain_channel()}-{host_target_triple()}"


def toolchain_bin() -> Path:
    return rustup_home() / "toolchains" / toolchain_name() / "bin"


def _env_flag_enabled(value: str | None) -> bool:
    return value is not None and clud_env.flag_value(value)


def _path_is_within(path: str | Path, directory: str | Path) -> bool:
    try:
        path_norm = os.path.normcase(os.path.abspath(str(path)))
        directory_norm = os.path.normcase(os.path.abspath(str(directory)))
        return os.path.commonpath([path_norm, directory_norm]) == directory_norm
    except ValueError:
        return False


_SHIMS_DIR_NAME = "shims"


def _soldr_shims_requested(env: dict[str, str] | None = None) -> bool:
    source = clud_env.snapshot() if env is None else env
    if clud_env.flag(EnvKey.CLUD_USE_SOLDR_SHIMS, source):
        return True

    path = source.get("PATH")
    if path is None:
        return False
    cargo = shutil.which("cargo", path=path)
    shims_dir = source.get("SOLDR_SHIMS_DIR")
    if cargo and shims_dir and _path_is_within(cargo, shims_dir):
        return True

    soldr = shutil.which("soldr", path=path)
    return bool(cargo and soldr and Path(cargo).parent.name.lower() == _SHIMS_DIR_NAME)


def _find_vswhere() -> Path | None:
    candidates = [
        Path(r"C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe"),
        Path(r"C:\Program Files\Microsoft Visual Studio\Installer\vswhere.exe"),
    ]
    for candidate in candidates:
        if candidate.is_file():
            return candidate
    return None


def _find_vsdevcmd() -> Path | None:
    vswhere = _find_vswhere()
    if vswhere is None:
        return None
    result = process.run(
        [
            str(vswhere),
            "-latest",
            "-products",
            "*",
            "-requires",
            "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
            "-property",
            "installationPath",
        ],
        check=False,
        capture_output=True,
        text=True,
        timeout=30,
    )
    installation_path = result.stdout.strip()
    if not installation_path:
        return None
    candidate = Path(installation_path) / "Common7" / "Tools" / "VsDevCmd.bat"
    if candidate.is_file():
        return candidate
    return None


def _windows_build_env() -> EnvDict:
    env = EnvDict(clud_env.snapshot())
    toolchain_bin_dir = toolchain_bin()
    use_soldr_shims = _soldr_shims_requested(env)
    if toolchain_bin_dir.is_dir():
        if not use_soldr_shims:
            env["PATH"] = str(toolchain_bin_dir) + os.pathsep + env.get("PATH", "")
            cargo_exe = toolchain_bin_dir / "cargo.exe"
            rustc_exe = toolchain_bin_dir / "rustc.exe"
            if cargo_exe.is_file():
                env["CARGO"] = str(cargo_exe)
            if rustc_exe.is_file():
                env["RUSTC"] = str(rustc_exe)
        env["RUSTUP_TOOLCHAIN"] = toolchain_name()
        env["CARGO_BUILD_TARGET"] = host_target_triple()

    gnu_runtime = _find_windows_gnu_runtime_bin()
    if gnu_runtime is not None and env.get("CARGO_BUILD_TARGET", "").endswith("-gnu"):
        env["PATH"] = str(gnu_runtime) + os.pathsep + env.get("PATH", "")

    vsdevcmd = _find_vsdevcmd()
    if vsdevcmd is None:
        return env

    command = f'"{vsdevcmd}" -arch=x64 -host_arch=x64 >nul && set'
    result = process.run(
        ["cmd", "/d", "/s", "/c", command],
        check=False,
        capture_output=True,
        text=True,
        env=env,
        timeout=60,
    )
    if result.returncode != 0:
        return env
    for line in result.stdout.splitlines():
        if "=" not in line:
            continue
        key, value = line.split("=", 1)
        env[key] = value
    return env


def _find_windows_gnu_runtime_bin() -> Path | None:
    candidates = [
        Path(r"C:\msys64\ucrt64\bin"),
        Path(r"C:\msys64\mingw64\bin"),
        Path(r"C:\Qt\Tools\mingw1120_64\bin"),
        Path(r"C:\MinGW\bin"),
    ]
    for candidate in candidates:
        if (candidate / "libstdc++-6.dll").is_file():
            return candidate
    return None


def activate() -> None:
    bin_dir = cargo_bin()
    if not bin_dir.is_dir():
        return

    current_path = clud_env.get(EnvKey.PATH, "")
    path_parts = current_path.split(os.pathsep) if current_path else []
    normalized_cargo_bin = os.path.normcase(os.path.normpath(str(bin_dir)))
    normalized_parts = {os.path.normcase(os.path.normpath(part)) for part in path_parts if part}
    if _soldr_shims_requested(clud_env.snapshot()):
        filtered_parts = [
            part
            for part in path_parts
            if os.path.normcase(os.path.normpath(part)) != normalized_cargo_bin
        ]
        filtered_parts.append(str(bin_dir))
        clud_env.set_value(EnvKey.PATH, os.pathsep.join(filtered_parts))
        return
    if normalized_cargo_bin in normalized_parts:
        return
    clud_env.set_value(
        EnvKey.PATH,
        str(bin_dir) if not current_path else str(bin_dir) + os.pathsep + current_path,
    )


# `CLUD_*` variables the test harness itself owns. Every other `CLUD_*`
# variable is clud *session* state (e.g. `CLUD_SKIP_RM_IDENTITY`, which clud
# auto-enables in its own repo, or `CLUD_ROUTE_CONTEXT`) that leaks into
# `bash test` when it runs from inside a clud session and flips hook
# behavior under test (#1423).
_TEST_HARNESS_CLUD_PREFIXES = (
    "CLUD_TEST_",
    "CLUD_HARNESS_",
    "CLUD_REAL_CLAUDE",
    "CLUD_CANDIDATE_",
    "CLUD_INSTALLER_CI_",
)
# stringly-ok: environment variable names, an open vocabulary
_TEST_HARNESS_CLUD_NAMES = frozenset(
    {
        "CLUD_INTEGRATION_TESTS",
        "CLUD_NO_UNLOCK",
        "CLUD_USE_RUNTIME_CACHE",
        "CLUD_USE_SOLDR_SHIMS",
        "CLUD_XBUILD_SKIP_PREPARE",
        "CLUD_REQUIRE_PTY",
        "CLUD_PTY_PUMP_TRACE",
        "CLUD_PUBLIC_MODE",
        "CLUD_PUBLIC_RELEASE_TAG",
        "CLUD_PUBLIC_EVIDENCE",
        # Plumbing, not behavior: a clud session puts its `python` shim on
        # PATH (#1423). Without its target and ABI stamp the shim now passes
        # through to the next real python (#1546), so this is belt and braces.
        "CLUD_PYTHON_SHIM_TARGET",
    }
)


def is_clud_session_var(name: str) -> bool:
    """True for a `CLUD_*` variable that is session state, not test config."""
    upper = name.upper()
    if not upper.startswith("CLUD_"):
        return False
    if upper in _TEST_HARNESS_CLUD_NAMES:
        return False
    return not upper.startswith(_TEST_HARNESS_CLUD_PREFIXES)


def scrub_clud_session_env(env: dict[str, str] | os._Environ[str]) -> list[str]:
    """Remove inherited clud session variables in place; return what was removed."""
    removed = [name for name in list(env) if is_clud_session_var(name)]
    for name in removed:
        del env[name]
    return removed


# The directories a clud session prepends to PATH: its `rm` shim, which routes
# deletions to the trash, and its `python`/tool shims (#1817).
_CLUD_SESSION_PATH_DIRS = ((".clud", "state", "rm-shim"), (".clud", "state", "shims"))
_CLUD_SESSION_SHIM_DIRS = frozenset({"rm-shim", _SHIMS_DIR_NAME})


def is_clud_session_path_dir(entry: str) -> bool:
    """True for a PATH entry that is one of a clud session's shim directories."""
    parts = tuple(part.lower() for part in Path(entry).parts)
    if any(parts[-len(tail) :] == tail for tail in _CLUD_SESSION_PATH_DIRS):
        return True
    # A build's own directories, `.clud/state/versions/<build>/<leaf>` (DD-203).
    return parts[-5:-2] == (".clud", "state", "versions") and parts[-1] in _CLUD_SESSION_SHIM_DIRS


def scrub_clud_session_path(env: dict[str, str] | os._Environ[str]) -> list[str]:
    """Drop a clud session's shim directories from PATH in place (#1817).

    Inherited by the suite, the session's `rm` shim answers the installers and
    shims under test instead of the real `rm`. Returns the removed entries.
    """
    path = env.get("PATH")
    if not path:
        return []
    entries = path.split(os.pathsep)
    removed = [entry for entry in entries if entry and is_clud_session_path_dir(entry)]
    if removed:
        env["PATH"] = os.pathsep.join(e for e in entries if e not in removed)
    return removed


_TEMP_ENV_KEYS = ("TMPDIR", "TEMP", "TMP")


def _has_git_ancestor(path: Path) -> bool:
    """True when `path` or any ancestor contains a `.git` file, dir, or symlink."""
    resolved = path.resolve(strict=False)
    for ancestor in (resolved, *resolved.parents):
        marker = ancestor / ".git"
        if marker.exists() or marker.is_symlink():
            return True
    return False


def _default_temp_candidates() -> tuple[Path, ...]:
    candidates: list[Path] = []
    if host_platform.host_os() is not OsFamily.WINDOWS:
        candidates.extend([Path("/var/tmp"), Path("/dev/shm")])
    candidates.append(Path(tempfile.gettempdir()))
    return tuple(candidates)


def _clean_tmpdir_name() -> str:
    getuid = getattr(os, "getuid", None)
    return f"clud-test-tmp-{getuid()}" if callable(getuid) else "clud-test-tmp"


def _is_owned_private_dir(target: Path) -> bool:
    if target.is_symlink() or not target.is_dir():
        return False
    getuid = getattr(os, "getuid", None)
    if callable(getuid):
        try:
            st = target.lstat()
        except OSError:
            return False
        if st.st_uid != getuid():
            return False
    return not _has_git_ancestor(target) and os.access(target, os.W_OK | os.X_OK)


def _provision_clean_tmpdir(candidates: Sequence[Path]) -> Path | None:
    dirname = _clean_tmpdir_name()
    for base in candidates:
        if base.is_symlink() or not base.is_dir() or _has_git_ancestor(base):
            continue
        target = base / dirname
        if target.is_symlink():
            continue
        try:
            target.mkdir(mode=0o700, parents=True, exist_ok=True)
        except OSError:
            continue
        if _is_owned_private_dir(target):
            return target
    return None


def _tmpdir_is_polluted(env: Mapping[str, str]) -> bool:
    """True when any active temp-dir setting (or the OS default) sits under `.git`."""
    configured = [Path(env[key]) for key in _TEMP_ENV_KEYS if env.get(key)]
    if not configured:
        return _has_git_ancestor(Path(tempfile.gettempdir()))
    if host_platform.host_os() is not OsFamily.WINDOWS and not env.get("TMPDIR"):
        configured.append(Path("/tmp"))
    return any(_has_git_ancestor(path) for path in configured)


def ensure_clean_tmpdir(
    env: dict[str, str] | os._Environ[str],
    *,
    candidates: Sequence[Path] | None = None,
) -> Path | None:
    """Redirect temp-dir env vars away from a `.git`-polluted tree (#3638).

    A stray `/tmp/.git` (or any `.git` ancestor of `TMPDIR`/`TEMP`/`TMP`) makes
    `git` and repo discovery treat every temporary test directory as inside a
    repository. When detected, provision a `.git`-free `clud-test-tmp` directory
    and point `TMPDIR`, `TEMP`, and `TMP` at it.
    """
    if not _tmpdir_is_polluted(env):
        return None
    search = _default_temp_candidates() if candidates is None else candidates
    clean = _provision_clean_tmpdir(search)
    if clean is None:
        return None
    clean_str = str(clean)
    for key in _TEMP_ENV_KEYS:
        env[key] = clean_str
    return clean


def suite_env() -> EnvDict:
    """`clean_env()` minus inherited clud session variables (#1423) and shims (#1817)."""
    env = EnvDict(clean_env())
    scrub_clud_session_env(env)
    scrub_clud_session_path(env)
    ensure_clean_tmpdir(env)
    return env


def clean_env() -> EnvDict:
    activate()
    env = EnvDict(clud_env.snapshot())
    env.pop("VIRTUAL_ENV", None)
    env.setdefault("PYTHONUTF8", "1")
    if host_platform.host_os() is OsFamily.WINDOWS:
        env = EnvDict(env | _windows_build_env())
        env.pop("VIRTUAL_ENV", None)
        env.setdefault("PYTHONUTF8", "1")
    env.setdefault("RUSTUP_TOOLCHAIN", toolchain_name())
    if _soldr_shims_requested(env):
        env.pop("CARGO", None)
        env.pop("RUSTC", None)
        env.pop("RUSTC_WRAPPER", None)
    return env


def build_env() -> EnvDict:
    return clean_env()


def soldr_path(env: dict[str, str] | None = None) -> str | None:
    """Return the path to the soldr binary, or None if not available."""
    path = None if env is None else env.get("PATH")
    found = shutil.which("soldr") if path is None else shutil.which("soldr", path=path)
    if found:
        return found
    # `./install` (the documented default) puts soldr in the repo's .venv,
    # which is not on PATH for `.venv/bin/python -m ci.xbuild ...` run without
    # activating the venv. Probe it so the local path does not silently miss
    # the repo's own recommended install (#1017).
    scripts = host_platform.venv_scripts_dirname()
    binary = host_platform.exe_name("soldr")
    candidate = repo_root() / ".venv" / scripts / binary
    if candidate.is_file():
        return str(candidate)
    return None


def cargo_argv(subcommand: list[str], env: dict[str, str] | None = None) -> list[str]:
    """Prefer the explicit Soldr driver when available, including under shims.

    Keep existing fallback behavior for environments without the driver.
    """
    soldr = soldr_path(env)
    if soldr:
        return [soldr, "cargo", *subcommand]

    if _soldr_shims_requested(env):
        return ["cargo", *subcommand]

    cargo = None if env is None else env.get("CARGO")
    if cargo:
        return [cargo, *subcommand]

    return ["cargo", *subcommand]


def soldr_wheel_argv(
    *,
    target: str | None = None,
    release: bool = False,
    host_glibc: bool = False,
    maturin_args: Sequence[str] = (),
    env: Mapping[str, str] | None = None,
) -> list[str]:
    """Return the `soldr wheel` argv for building a wheel (talos-hq/clud#2139).

    `soldr wheel` provisions its own pinned maturin, prepares the target
    sysroot (including the catalogue glibc-2.17 toolchain for release
    `*-unknown-linux-gnu` wheels), and stamps `Generator: soldr <version>` into
    the wheel metadata.
    """
    env_dict = dict(env) if env is not None else None
    soldr = (env or {}).get("SOLDR_BINARY") or soldr_path(env_dict) or "soldr"
    argv = [soldr, "wheel"]
    if release:
        argv.append("--release")
    if host_glibc:
        argv.append("--host-glibc")
    if target:
        argv.extend(["--target", target])
    if maturin_args:
        argv.append("--")
        argv.extend(maturin_args)
    return argv
