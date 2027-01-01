"""The native clud installer entry must gate writes and restore its terminal."""

from __future__ import annotations

import errno
import functools
import hashlib
import http.server
import json
import os
import re
import select
import shutil
import threading
import time
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path

import pytest
from running_process import PseudoTerminalProcess
from running_process.compat import TimeoutExpired

from ci.ci_types import EnvDict
from ci.platforms import IS_MACOS, IS_WINDOWS, host_machine
from tests._timeouts import scaled
from tests.json_types import JsonValue
from tests.process import run as run_process

if not IS_WINDOWS:
    import fcntl
    import pty
    import termios


def clud_binary() -> Path:
    candidate = os.environ.get("CLUD_TEST_BINARY")
    if not candidate:
        pytest.skip("compiled clud bundle is required")
    path = Path(candidate)
    if not path.is_file():
        pytest.skip("compiled clud bundle is unavailable")
    return path


def _file_sha256_digest(path: Path) -> bytes:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while chunk := handle.read(256 * 1024):
            digest.update(chunk)
    return digest.digest()


@functools.lru_cache(maxsize=4)
def _cached_sha256_digest(path_str: str, size: int, mtime_ns: int) -> bytes:
    del size, mtime_ns
    return _file_sha256_digest(Path(path_str))


def _clud_binary_sha256() -> bytes:
    binary = clud_binary()
    stat = binary.stat()
    return _cached_sha256_digest(str(binary), stat.st_size, stat.st_mtime_ns)


def required_shell(name: str) -> str:
    shell = shutil.which(name)
    if shell is not None:
        return shell
    if os.environ.get("CLUD_TEST_REQUIRE_INSTALLER_SHELLS") == "1":
        pytest.fail(f"required installer acceptance shell is unavailable: {name}")
    pytest.skip(f"{name} is unavailable")


def assert_fresh_shell_lookup(shell: str, env: dict[str, str], installed: Path) -> None:
    version = run_process(
        [str(clud_binary()), "--version"],
        env=env,
        capture_output=True,
        timeout=15,
        check=True,
    ).stdout.strip()
    for mode in ("-lc", "-ic", "-lic"):
        fresh = run_process(
            [shell, mode, "command -v clud; clud --version"],
            env=env,
            capture_output=True,
            timeout=15,
            check=False,
        )
        assert fresh.returncode == 0, fresh.stderr.decode(errors="replace")
        assert fresh.stdout.splitlines() == [os.fsencode(installed), version]


def isolated_env(home: Path) -> EnvDict:
    env = EnvDict(os.environ)
    env["HOME"] = str(home)
    # A loaded runner can take longer than the 15 s default to start a login shell.
    env["CLUD_INSTALLER_SHELL_PROBE_SECS"] = "120"
    if IS_WINDOWS:
        env["USERPROFILE"] = str(home)
        env.pop("LOCALAPPDATA", None)
    return env


def installer_json(result, status: str, code: int, committed: bool) -> dict:
    assert result.returncode == code, result.stderr.decode(errors="replace")
    report = json.loads(result.stdout)
    assert len(result.stdout.splitlines()) == 1, result.stdout
    assert report["schema"] == "clud-installer-result/v1"
    assert report["status"] == status
    assert report["exit_code"] == code
    assert report["binary_committed"] is committed
    return report


@pytest.fixture
def installer_target(tmp_path: Path):
    yield from installer_target_scope(tmp_path)


def installer_target_scope(tmp_path: Path):  # noqa: C901
    """Set up one install target; a fixture of any scope may delegate here."""
    if not IS_WINDOWS:
        home = tmp_path / "home"
        home.mkdir(mode=0o700)
        env = isolated_env(home)
        env["SHELL"] = shutil.which("bash") or "/bin/bash"
        yield env, home / ".local" / "bin" / "clud"
        return

    if not (
        os.environ.get("GITHUB_ACTIONS") == "true"
        and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"
    ):
        pytest.skip("Windows User environment test requires a GitHub-hosted runner")
    import winreg

    local = os.environ.get("LOCALAPPDATA")
    if not local:
        pytest.skip("Windows User environment lacks LOCALAPPDATA")
    destination = Path(local) / "Programs" / "clud" / "bin" / "clud.exe"
    install_tree = destination.parents[1]
    if install_tree.exists():
        pytest.skip("Windows User profile already has a clud install tree")
    key = winreg.OpenKey(
        winreg.HKEY_CURRENT_USER,
        "Environment",
        0,
        winreg.KEY_READ | winreg.KEY_WRITE,
    )
    try:
        prior = winreg.QueryValueEx(key, "Path")
    except FileNotFoundError:
        prior = None
    try:
        yield os.environ.copy(), destination
    finally:
        if prior is None:
            try:
                winreg.DeleteValue(key, "Path")
            except FileNotFoundError:
                pass
        else:
            winreg.SetValueEx(key, "Path", 0, prior[1], prior[0])
        key.Close()
        if install_tree.exists():
            quarantine = tmp_path / "installed-clud-tree"
            for attempt in range(20):
                try:
                    install_tree.replace(quarantine)
                    break
                except PermissionError:
                    if attempt == 19:
                        raise
                    time.sleep(0.25)


#: Installs take 1.0-1.5 s (60 timed on a hosted Windows runner, PR #2664), but an
#: intermittent stall hits a random install: ~71 s across two tests in run
#: 42235151834, ~62 s across two in run 42252967844, while other tests held normal
#: speed. Its cause is unproven. The budget covers it and stays below pytest's
#: 90 s per-test timeout, so a real hang still fails.
INSTALL_STALL_BUDGET_SECONDS = 85


def run_first_install(argv: list[str], env: dict[str, str], destination: Path):
    """Install under the stall budget; on timeout, report how far the install got."""
    try:
        return run_process(
            argv, env=env, capture_output=True, timeout=INSTALL_STALL_BUDGET_SECONDS, check=False
        )
    except TimeoutExpired:
        parent = destination.parent
        files = {f.name: f.stat().st_size for f in parent.iterdir()} if parent.is_dir() else None
        pytest.fail(f"install exceeded {INSTALL_STALL_BUDGET_SECONDS} s; {parent} held {files}")


def installed_lokr_path(env: dict[str, str], destination: Path) -> Path:
    """Verify the installed clud binary reports the linked in-process lokr (#3103)."""
    sink = destination.parent / "preview-must-not-exist"
    preview = run_process(
        [
            str(destination),
            "secret",
            "--title",
            "GitHub deployment token for example.com",
            "--message",
            "Configure deployment; find the token in GitHub developer settings",
            "--dry-run",
            "--to-file",
            str(sink),
        ],
        env=env,
        capture_output=True,
        timeout=30,
        check=False,
    )
    assert preview.returncode == 0, preview.stderr.decode(errors="replace")
    engine = next(
        (
            line
            for line in preview.stdout.decode().splitlines()
            if line.startswith("Prompt engine: ")
        ),
        "",
    )
    assert engine.startswith("Prompt engine: linked lokr "), engine
    assert "(in-process)" in engine, engine
    assert not sink.exists()
    return destination


def assert_crlf(output: bytes) -> None:
    for index, byte in enumerate(output):
        if byte == 10:
            assert index > 0, "selector emitted a bare LF"
            assert output[index - 1] == 13, "selector emitted a bare LF"


@pytest.mark.parametrize(
    ("flags", "expected"),
    [
        (["--installer"], 2),
        (["--installer", "--install-current"], 2),
        (["--installer", "--install-current", "--no-modify-path"], 2),
        (["--installer", "--install-version", "2.8.14"], 2),
    ],
)
def test_no_tty_never_writes(tmp_path: Path, flags: list[str], expected: int) -> None:
    home = tmp_path / "home"
    result = run_process(
        [str(clud_binary()), *flags],
        env=isolated_env(home),
        input=b"",
        capture_output=True,
        timeout=15,
        check=False,
    )
    assert result.returncode == expected, result.stderr.decode(errors="replace")
    assert not home.exists(), "installer entry wrote to the user home"


def test_no_tty_refusal_preserves_existing_startup_file(tmp_path: Path) -> None:
    home = tmp_path / "home"
    home.mkdir()
    profile = home / ".bashrc"
    profile.write_text("# user settings\n")
    env = isolated_env(home)
    result = run_process(
        [str(clud_binary()), "--installer", "--install-current"],
        env=env,
        capture_output=True,
        timeout=15,
        check=False,
    )
    assert result.returncode == 2, result.stderr.decode(errors="replace")
    assert profile.read_text() == "# user settings\n"
    assert not (home / ".local").exists()


@pytest.mark.skipif(not IS_WINDOWS, reason="requires Windows User registry")
def test_no_tty_refusal_preserves_windows_user_path() -> None:
    import winreg

    with winreg.OpenKey(winreg.HKEY_CURRENT_USER, "Environment") as key:
        try:
            before = winreg.QueryValueEx(key, "Path")
        except FileNotFoundError:
            before = None
        result = run_process(
            [str(clud_binary()), "--installer", "--install-current"],
            env=os.environ.copy(),
            capture_output=True,
            timeout=15,
            check=False,
        )
        assert result.returncode == 2, result.stderr.decode(errors="replace")
        try:
            after = winreg.QueryValueEx(key, "Path")
        except FileNotFoundError:
            after = None
        assert after == before


@pytest.mark.skipif(IS_WINDOWS, reason="requires POSIX launcher symlinks")
def test_upgrade_replaces_uv_launcher_and_preserves_package_target(tmp_path: Path) -> None:
    home = tmp_path / "home"
    target = home / ".local/share/uv/tools/clud/bin/clud"
    target.parent.mkdir(parents=True, mode=0o700)
    shutil.copy2(clud_binary(), target)
    # uv/debug installs may exceed the published-asset limit due to symbols.
    with target.open("r+b") as executable:
        executable.truncate(max(target.stat().st_size, 256 * 1024 * 1024 + 1))
    original = _file_sha256_digest(target)
    cached = target.with_name("cached-clud")
    os.link(target, cached)
    destination = home / ".local/bin/clud"
    destination.parent.mkdir(parents=True, mode=0o700)
    destination.symlink_to(target)
    result = run_process(
        [str(clud_binary()), "--installer", "--install-current", "--yes", "--no-modify-path"],
        env=isolated_env(home),
        capture_output=True,
        timeout=INSTALL_STALL_BUDGET_SECONDS,
        check=False,
    )
    assert result.returncode == 0, result.stderr.decode(errors="replace")
    assert not destination.is_symlink()
    assert _file_sha256_digest(destination) == _clud_binary_sha256()
    assert _file_sha256_digest(target) == original
    assert cached.samefile(target)
    assert not destination.with_suffix(".clud-backup").exists()


@pytest.mark.skipif(IS_WINDOWS, reason="requires POSIX startup files")
def test_install_only_preserves_profiles_and_reports_activation(tmp_path: Path) -> None:
    home = tmp_path / "home"
    home.mkdir(mode=0o700)
    profiles = {
        home / ".bash_profile": b"# preserve login configuration\n",
        home / ".bashrc": b"# preserve non-UTF8 configuration: \xff\n",
    }
    for path, content in profiles.items():
        path.write_bytes(content)
        path.chmod(0o400)
    env = isolated_env(home)
    env["SHELL"] = required_shell("bash")
    result = run_process(
        [str(clud_binary()), "--installer", "--install-current", "--yes", "--no-modify-path"],
        env=env,
        capture_output=True,
        timeout=INSTALL_STALL_BUDGET_SECONDS,
        check=False,
    )
    assert result.returncode == 0, result.stderr.decode(errors="replace")
    destination = home / ".local" / "bin" / "clud"
    assert destination.is_file()
    assert _file_sha256_digest(destination) == _clud_binary_sha256()
    for path, content in profiles.items():
        assert path.read_bytes() == content
        assert path.stat().st_mode & 0o777 == 0o400
    assert b"activation required" in result.stderr.lower()
    assert b"verified fresh name-based lookup" not in result.stderr


@pytest.mark.skipif(not IS_WINDOWS, reason="requires Windows User registry")
def test_install_only_preserves_windows_user_path(installer_target) -> None:
    import winreg

    env, destination = installer_target
    with winreg.OpenKey(winreg.HKEY_CURRENT_USER, "Environment") as key:
        try:
            before = winreg.QueryValueEx(key, "Path")
        except FileNotFoundError:
            before = None
        result = run_first_install(
            [str(clud_binary()), "--installer", "--install-current", "--yes", "--no-modify-path"],
            env,
            destination,
        )
        assert result.returncode == 0, result.stderr.decode(errors="replace")
        assert destination.is_file()
        try:
            after = winreg.QueryValueEx(key, "Path")
        except FileNotFoundError:
            after = None
        assert after == before
    assert _file_sha256_digest(destination) == _clud_binary_sha256()
    assert b"activation required" in result.stderr.lower()
    assert b"verified fresh name-based lookup" not in result.stderr


@pytest.mark.parametrize(
    ("flags", "status", "verified"),
    [
        ([], "complete", True),
        (["--no-modify-path"], "activation_required", False),
    ],
)
def test_installer_json_reports_committed_state(installer_target, flags, status, verified) -> None:
    env, destination = installer_target
    result = run_first_install(
        [
            str(clud_binary()),
            "--installer",
            "--install-current",
            "--yes",
            "--installer-json",
            *flags,
        ],
        env,
        destination,
    )
    report = installer_json(result, status, 0, True)
    assert report["activation_verified"] is verified
    assert Path(report["destination"]).resolve() == destination.resolve()
    assert _file_sha256_digest(destination) == _clud_binary_sha256()
    version = run_process([str(clud_binary()), "--version"], capture_output=True, check=True)
    assert report["version"] == version.stdout.decode().strip().split()[-1]


@pytest.mark.parametrize(
    ("flags", "status"),
    [
        (["--install-current"], "refused"),
        (["--install-version", "not-a-version", "--yes"], "failed"),
    ],
)
def test_installer_json_distinguishes_refusal_and_failure(tmp_path, flags, status) -> None:
    home = tmp_path / "home"
    result = run_process(
        [str(clud_binary()), "--installer", "--installer-json", *flags],
        env=isolated_env(home),
        input=b"",
        capture_output=True,
        timeout=15,
        check=False,
    )
    report = installer_json(result, status, 2, False)
    assert report["activation_verified"] is False
    assert not home.exists(), "structured reporting must not add pre-consent writes"


def test_explicit_current_installs_verified_copy_offline(installer_target) -> None:
    env, destination = installer_target
    env["HTTPS_PROXY"] = "http://127.0.0.1:1"
    env["HTTP_PROXY"] = "http://127.0.0.1:1"
    result = run_process(
        [str(clud_binary()), "--installer", "--install-current", "--yes"],
        env=env,
        capture_output=True,
        timeout=INSTALL_STALL_BUDGET_SECONDS,
        check=False,
    )
    assert result.returncode == 0, result.stderr.decode(errors="replace")
    assert destination.is_file(), result.stderr.decode(errors="replace")
    assert _file_sha256_digest(destination) == _clud_binary_sha256()
    repeat = run_process(
        [str(clud_binary()), "--installer", "--install-current", "--yes"],
        env=env,
        capture_output=True,
        timeout=INSTALL_STALL_BUDGET_SECONDS,
        check=False,
    )
    assert repeat.returncode == 0, repeat.stderr.decode(errors="replace")
    assert _file_sha256_digest(destination) == _clud_binary_sha256()
    assert not list(destination.parent.glob(".clud-install-*"))
    assert not destination.with_suffix(".clud-backup").exists()
    installed_lokr_path(env, destination)
    if not IS_WINDOWS:
        for profile in (
            destination.parents[2] / ".bash_profile",
            destination.parents[2] / ".bashrc",
        ):
            assert profile.read_text().count("# >>> clud installer PATH >>>") == 1


@pytest.mark.skipif(
    os.environ.get("GITHUB_ACTIONS") != "true",
    reason="executes the published lokr dry run on native candidate hosts",
)
def test_installed_lokr_release_accepts_headless_probe(installer_target) -> None:
    env, destination = installer_target
    env = env | {"LOKR_TEST_MODE": "1"}
    for name in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"):
        env.pop(name, None)
    installed = run_process(
        [str(clud_binary()), "--installer", "--install-current", "--yes", "--no-modify-path"],
        env=env,
        capture_output=True,
        timeout=INSTALL_STALL_BUDGET_SECONDS,
        check=False,
    )
    assert installed.returncode == 0, installed.stderr.decode(errors="replace")
    companion = installed_lokr_path(env, destination)
    probe = run_process(
        [str(companion), "secrets-lokr", "--dry-run"],
        env=env,
        capture_output=True,
        timeout=30,
        check=False,
    )
    assert probe.returncode == 0, probe.stderr.decode(errors="replace")
    report = json.loads(probe.stdout)
    assert report["status"] == "ok"
    assert report["interactive"] is False
    assert report["version"]


def test_interrupted_commit_restores_backup_before_reinstall(installer_target) -> None:
    env, destination = installer_target
    command = [str(clud_binary()), "--installer", "--install-current", "--yes"]
    first = run_process(
        command, env=env, capture_output=True, timeout=INSTALL_STALL_BUDGET_SECONDS, check=False
    )
    assert first.returncode == 0, first.stderr.decode(errors="replace")
    backup = destination.with_suffix(".clud-backup")
    backup.write_bytes(destination.read_bytes())
    backup.chmod(destination.stat().st_mode)
    destination.write_bytes(b"interrupted commit")
    recovered = run_process(
        command, env=env, capture_output=True, timeout=INSTALL_STALL_BUDGET_SECONDS, check=False
    )
    assert recovered.returncode == 0, recovered.stderr.decode(errors="replace")
    assert _file_sha256_digest(destination) == _clud_binary_sha256()
    assert not backup.exists()


@pytest.mark.skipif(IS_WINDOWS, reason="requires POSIX bash startup files")
def test_bash_fresh_login_and_interactive_lookup(tmp_path: Path) -> None:
    shell = required_shell("bash")
    home = tmp_path / "home with spaces and 'quotes' $dollars"
    home.mkdir(mode=0o700)
    env = isolated_env(home)
    env["SHELL"] = shell
    env["PATH"] = "/usr/bin:/bin"
    installed = home / ".local" / "bin" / "clud"
    source_version = run_process(
        [str(clud_binary()), "--version"],
        env=env,
        capture_output=True,
        timeout=15,
        check=True,
    ).stdout.strip()
    result = run_process(
        [str(clud_binary()), "--installer", "--install-current", "--yes"],
        env=env,
        capture_output=True,
        timeout=INSTALL_STALL_BUDGET_SECONDS,
        check=False,
    )
    assert result.returncode == 0, result.stderr.decode(errors="replace")
    for mode in ("-lc", "-ic", "-lic"):
        fresh = run_process(
            [shell, mode, "command -v clud; clud --version"],
            env=env,
            capture_output=True,
            timeout=15,
            check=False,
        )
        assert fresh.returncode == 0, fresh.stderr.decode(errors="replace")
        assert fresh.stdout.splitlines() == [
            os.fsencode(installed),
            source_version,
        ]


@pytest.mark.skipif(IS_WINDOWS, reason="requires POSIX bash startup files")
def test_existing_user_bin_and_first_bash_login_file(tmp_path: Path) -> None:
    shell = required_shell("bash")
    home = tmp_path / "home"
    home.mkdir(mode=0o700)
    bin_dir = home / "bin"
    bin_dir.mkdir(mode=0o700)
    login = home / ".bash_login"
    login.write_text("# existing login settings\n")
    login.chmod(0o600)
    env = isolated_env(home)
    env["SHELL"] = shell
    env["PATH"] = f"{bin_dir}:/usr/bin:/bin"
    result = run_process(
        [str(clud_binary()), "--installer", "--install-current", "--yes"],
        env=env,
        capture_output=True,
        timeout=INSTALL_STALL_BUDGET_SECONDS,
        check=False,
    )
    assert result.returncode == 0, result.stderr.decode(errors="replace")
    assert (bin_dir / "clud").is_file()
    assert login.read_text().startswith("# existing login settings\n")
    assert login.read_text().count("# >>> clud installer PATH >>>") == 1
    assert not (home / ".bash_profile").exists()


@pytest.mark.skipif(IS_WINDOWS, reason="requires POSIX fish startup files")
def test_fish_custom_xdg_uses_nonuniversal_snippet(tmp_path: Path) -> None:
    shell = required_shell("fish")
    home = tmp_path / "home"
    home.mkdir(mode=0o700)
    config = home / "custom config"
    env = isolated_env(home)
    env["SHELL"] = shell
    env["XDG_CONFIG_HOME"] = str(config)
    env["PATH"] = "/usr/bin:/bin"
    result = run_process(
        [str(clud_binary()), "--installer", "--install-current", "--yes"],
        env=env,
        capture_output=True,
        timeout=INSTALL_STALL_BUDGET_SECONDS,
        check=False,
    )
    assert result.returncode == 0, result.stderr.decode(errors="replace")
    snippet = config / "fish" / "conf.d" / "clud-path.fish"
    assert snippet.is_file()
    assert "fish_add_path --path --move --" in snippet.read_text()
    assert not (config / "fish" / "fish_variables").exists()
    assert_fresh_shell_lookup(shell, env, home / ".local" / "bin" / "clud")


@pytest.mark.skipif(IS_WINDOWS, reason="requires POSIX zsh startup files")
def test_zsh_custom_zdotdir_activation(tmp_path: Path) -> None:
    shell = required_shell("zsh")
    home = tmp_path / "home"
    home.mkdir(mode=0o700)
    dotdir = home / "custom zsh"
    env = isolated_env(home)
    env["SHELL"] = shell
    env["ZDOTDIR"] = str(dotdir)
    env["PATH"] = "/usr/bin:/bin"
    result = run_process(
        [str(clud_binary()), "--installer", "--install-current", "--yes"],
        env=env,
        capture_output=True,
        timeout=INSTALL_STALL_BUDGET_SECONDS,
        check=False,
    )
    assert result.returncode == 0, result.stderr.decode(errors="replace")
    assert (dotdir / ".zprofile").is_file()
    assert (dotdir / ".zshrc").is_file()
    assert_fresh_shell_lookup(shell, env, home / ".local" / "bin" / "clud")


@dataclass(frozen=True)
class _HostPlatform:
    os_name: str
    arch: str


@dataclass(frozen=True)
class _FileDigest:
    sha256: str
    size_bytes: int


@dataclass(frozen=True)
class _CatalogRow:
    filename: str
    row: dict[str, JsonValue]


@dataclass(frozen=True)
class _LoopbackCatalog:
    manifest_bytes: bytes
    filename: str


def _host_os_arch() -> _HostPlatform:
    os_name = "windows" if IS_WINDOWS else "darwin" if IS_MACOS else "linux"
    arch_raw = host_machine().lower()
    arch = {"amd64": "x86_64", "x86_64": "x86_64", "arm64": "aarch64", "aarch64": "aarch64"}.get(
        arch_raw, arch_raw
    )
    return _HostPlatform(os_name=os_name, arch=arch)


def _hash_file_sha256(path: Path) -> _FileDigest:
    stat = path.stat()
    return _FileDigest(
        sha256=_cached_sha256_digest(str(path), stat.st_size, stat.st_mtime_ns).hex(),
        size_bytes=stat.st_size,
    )


def _catalog_row(
    os_name: str,
    arch: str,
    version: str,
    size_bytes: int,
    sha256: str,
) -> _CatalogRow:
    if os_name == "windows":
        filename = f"clud-{version}-{arch}-pc-windows-msvc.exe"
        row: dict[str, JsonValue] = {"platform": {"os": "windows", "arch": arch}}
    elif os_name == "darwin":
        filename = f"clud-{version}-{arch}-apple-darwin"
        row = {"platform": {"os": "darwin", "arch": arch}}
    else:
        filename = f"clud-{version}-{arch}-unknown-linux-gnu"
        row = {
            "platform": {"os": "linux", "arch": arch, "libc": "glibc"},
            "variant": {"flavor": "gnu"},
        }
    row["asset"] = {
        "filename": filename,
        "media_type": "application/octet-stream",
        "size_bytes": size_bytes,
        "sha256": sha256,
        "urls": [f"https://github.com/talos-hq/clud/releases/download/{version}/{filename}"],
        "provides": ["clud"],
    }
    return _CatalogRow(filename=filename, row=row)


def _build_loopback_catalog(
    older_version: str,
    newer_version: str,
    host_os: str,
    host_arch: str,
    size_bytes: int,
    sha256: str,
) -> _LoopbackCatalog:
    targets = [
        ("windows", "x86_64"),
        ("windows", "aarch64"),
        ("darwin", "x86_64"),
        ("darwin", "aarch64"),
        ("linux", "x86_64"),
        ("linux", "aarch64"),
    ]
    selected_filename = ""
    older_rows = []
    newer_rows = []
    for os_name, arch in targets:
        is_host = (os_name, arch) == (host_os, host_arch)
        row_size = size_bytes if is_host else 64
        row_sha = sha256 if is_host else "0" * 64
        older_entry = _catalog_row(os_name, arch, older_version, row_size, row_sha)
        if is_host:
            selected_filename = older_entry.filename
        older_rows.append(older_entry.row)
        newer_rows.append(_catalog_row(os_name, arch, newer_version, 64, "0" * 64).row)
    document = {
        "$schema": "https://zackees.github.io/manifest.json/v1/manifest.schema.json",
        "kind": "Catalog",
        "schema_version": 1,
        "tool": "clud",
        "online_url": "https://talos-hq.github.io/clud/install/manifest.json",
        "channels": {"latest-stable": newer_version},
        "releases": [
            {
                "version": newer_version,
                "published_at": "2026-12-01T00:00:00Z",
                "platforms": newer_rows,
            },
            {
                "version": older_version,
                "published_at": "2026-11-01T00:00:00Z",
                "platforms": older_rows,
            },
        ],
    }
    return _LoopbackCatalog(
        manifest_bytes=json.dumps(document).encode("utf-8"), filename=selected_filename
    )


@contextmanager
def _loopback_installer_fixture(binary: Path, older_version: str):
    host = _host_os_arch()
    digest = _hash_file_sha256(binary)
    size_bytes = digest.size_bytes
    major = int(older_version.split(".", 1)[0])
    newer_version = f"{major + 1}.0.0"
    catalog = _build_loopback_catalog(
        older_version, newer_version, host.os_name, host.arch, size_bytes, digest.sha256
    )
    manifest_bytes, filename = catalog.manifest_bytes, catalog.filename
    asset_path = f"/releases/download/{older_version}/{filename}"
    requested_paths: list[str] = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            requested_paths.append(self.path)
            if self.path == "/install/manifest.json":
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(manifest_bytes)))
                self.end_headers()
                self.wfile.write(manifest_bytes)
            elif self.path == asset_path:
                self.send_response(200)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", str(size_bytes))
                self.end_headers()
                with binary.open("rb") as handle:
                    shutil.copyfileobj(handle, self.wfile, length=256 * 1024)
            else:
                self.send_response(404)
                self.end_headers()

        def log_message(self, _format: str, *_args: object) -> None:
            return

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(
        target=server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True
    )
    thread.start()
    try:
        port = server.server_address[1]
        yield f"http://127.0.0.1:{port}", asset_path, requested_paths
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


def test_exact_older_release_downloads_selected_executable(installer_target) -> None:
    env, destination = installer_target
    if os.environ.get("CLUD_INSTALLER_CI_FIXTURE_DIR"):
        prior_version = os.environ.get("CLUD_TEST_PRIOR_VERSION", "2.8.13")
        result = run_process(
            [str(clud_binary()), "--installer", "--install-version", prior_version, "--yes"],
            env=env,
            capture_output=True,
            timeout=120,
            check=False,
        )
        assert result.returncode == 0, result.stderr.decode(errors="replace")
        assert destination.is_file(), result.stderr.decode(errors="replace")
        selected = run_process(
            [str(destination), "--version"],
            env=env,
            capture_output=True,
            timeout=15,
            check=False,
        )
        assert selected.returncode == 0, selected.stderr.decode(errors="replace")
        assert selected.stdout.strip() == f"clud {prior_version}".encode()
        return

    # Unit lane: exercise the exact-older-release HTTP download path against a
    # local loopback manifest + executable fixture so unit tests make zero live
    # external requests to talos-hq.github.io or github.com (#3411).
    binary = clud_binary()
    version_out = (
        run_process(
            [str(binary), "--version"],
            env=env,
            capture_output=True,
            timeout=15,
            check=True,
        )
        .stdout.decode("utf-8")
        .strip()
    )
    assert version_out.startswith("clud "), version_out
    prior_version = version_out.removeprefix("clud ")

    with _loopback_installer_fixture(binary, prior_version) as (
        base_url,
        asset_path,
        requested_paths,
    ):
        offline_env = {
            **env,
            "CLUD_TEST_INSTALLER_BASE_URL": base_url,
            "NO_PROXY": "127.0.0.1,localhost",
            "HTTPS_PROXY": "http://127.0.0.1:1",
        }
        result = run_process(
            [str(binary), "--installer", "--install-version", prior_version, "--yes"],
            env=offline_env,
            capture_output=True,
            timeout=120,
            check=False,
        )
    assert result.returncode == 0, result.stderr.decode(errors="replace")
    assert "/install/manifest.json" in requested_paths, requested_paths
    assert asset_path in requested_paths, requested_paths
    assert destination.is_file(), result.stderr.decode(errors="replace")
    selected = run_process(
        [str(destination), "--version"],
        env=env,
        capture_output=True,
        timeout=15,
        check=False,
    )
    assert selected.returncode == 0, selected.stderr.decode(errors="replace")
    assert selected.stdout.strip() == f"clud {prior_version}".encode()


@pytest.mark.skipif(not IS_WINDOWS, reason="requires a running Windows executable")
def test_running_windows_target_remains_valid(installer_target) -> None:
    env, destination = installer_target
    first = run_process(
        [str(clud_binary()), "--installer", "--install-current", "--yes"],
        env=env,
        capture_output=True,
        timeout=INSTALL_STALL_BUDGET_SECONDS,
        check=False,
    )
    assert destination.is_file(), first.stderr.decode(errors="replace")
    before = _file_sha256_digest(destination)
    running = run_process(
        [str(destination), "--installer", "--install-current", "--yes"],
        env=env,
        capture_output=True,
        timeout=INSTALL_STALL_BUDGET_SECONDS,
        check=False,
    )
    assert running.returncode == 1, running.stderr.decode(errors="replace")
    assert destination.is_file()
    assert _file_sha256_digest(destination) == before
    assert not destination.with_suffix(".clud-backup").exists()


@dataclass(frozen=True)
class _SpawnedPosixPty:
    pid: int
    master: int
    original: list


def _spawn_posix_pty(argv: list[str], env: dict[str, str]) -> _SpawnedPosixPty:
    """Open a POSIX PTY, snapshot its cooked termios, and fork/exec `argv`."""
    master, slave = pty.openpty()
    # Capture initial cooked termios BEFORE fork so the child cannot enter raw
    # mode before we snapshot `original` (which caused flaky mismatches).
    original = termios.tcgetattr(slave)
    pid = os.fork()
    if pid == 0:
        try:
            os.close(master)
            os.setsid()
            fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
            for fd in (0, 1, 2):
                os.dup2(slave, fd)
            if slave > 2:
                os.close(slave)
            os.execve(argv[0], argv, env)
        except Exception:
            os._exit(127)
    os.close(slave)
    return _SpawnedPosixPty(pid=pid, master=master, original=original)


@pytest.mark.skipif(IS_WINDOWS, reason="requires a POSIX PTY")
def test_explicit_menu_escape_restores_posix_terminal(tmp_path: Path) -> None:
    home = tmp_path / "home"
    binary = str(clud_binary())
    spawned = _spawn_posix_pty([binary, "--installer"], isolated_env(home))
    pid, master, original = spawned.pid, spawned.master, spawned.original
    output = bytearray()
    sent = False
    status = None
    budget = scaled(15)
    assert budget is not None
    deadline = time.monotonic() + budget
    try:
        while time.monotonic() < deadline:
            readable, _, _ = select.select([master], [], [], 0.05)
            if readable:
                try:
                    output.extend(os.read(master, 4096))
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
            if b"Install clud" in output and not sent:
                os.write(master, b"\x1b")
                sent = True
            waited, child_status = os.waitpid(pid, os.WNOHANG)
            if waited:
                status = child_status
                break
        assert sent, output.decode(errors="replace")
        assert status is not None, output.decode(errors="replace")
        assert os.waitstatus_to_exitcode(status) == 130, output.decode(errors="replace")
        assert termios.tcgetattr(master) == original
        assert_crlf(bytes(output))
        assert not home.exists()
    finally:
        if status is None:
            os.kill(pid, 9)
            os.waitpid(pid, 0)
        os.close(master)


@pytest.mark.skipif(not IS_WINDOWS, reason="requires Windows ConPTY")
def test_explicit_menu_escape_through_conpty(tmp_path: Path) -> None:
    from winpty import PtyProcess  # pyright: ignore[reportMissingImports]

    home = tmp_path / "home"
    process = PtyProcess.spawn(
        [str(clud_binary()), "--installer"],
        env=isolated_env(home),
        dimensions=(24, 80),
    )
    output = ""
    sent = False
    budget = scaled(15)
    assert budget is not None
    deadline = time.monotonic() + budget
    try:
        while time.monotonic() < deadline:
            readable, _, _ = select.select([process.fileobj], [], [], 0.05)
            if readable:
                try:
                    output += process.read(4096)
                except EOFError:
                    break
            if "Install clud" in output and not sent:
                process.write("\x1b")
                sent = True
            if not process.isalive():
                break
        assert sent, output
        assert process.exitstatus == 130, output
        assert_crlf(output.encode())
        assert not home.exists()
    finally:
        process.close(force=True)


@pytest.mark.parametrize("cancel", ["\x1b", "\x03"])
def test_first_run_offer_defaults_to_not_now_and_cancels_without_writes(
    tmp_path: Path,
    cancel: str,
) -> None:
    home = tmp_path / "untouched-home"
    env = isolated_env(home)
    env["PATH"] = ""
    before = browser_user_path_snapshot()
    process = PseudoTerminalProcess([str(clud_binary())], env=env, capture=True)
    try:
        # The pointer is ">" or "\u276f" depending on the console's glyphs.
        process.expect(re.compile("[>\u276f] Not now"), timeout=scaled(30))
        assert "Choose another version" in process.output_text
        process.write(cancel)
        # running-process reports a child's interrupt exit as an exception.
        with pytest.raises(KeyboardInterrupt):
            process.wait(timeout=scaled(30))
        assert process.poll() == 130, process.output_text
        assert not home.exists(), process.output_text
        assert browser_user_path_snapshot() == before
    finally:
        if process.poll() is None:
            process.kill()
        process.close()


@pytest.mark.parametrize("opener_fails", [False, True])
def test_browser_menu_uses_canonical_url_without_installing(
    tmp_path: Path,
    opener_fails: bool,
) -> None:
    if not os.environ.get("CLUD_INSTALLER_CI_FIXTURE_DIR"):
        pytest.skip("requires the candidate's compile-time browser fixture")
    home = tmp_path / "untouched-home"
    log = tmp_path / "opened-url"
    if opener_fails:
        log = tmp_path / "missing-parent" / "opened-url"
    env = isolated_env(home)
    env["CLUD_INSTALLER_CI_BROWSER_LOG"] = str(log)
    before = browser_user_path_snapshot()
    process = PseudoTerminalProcess(
        [str(clud_binary()), "--installer"],
        env=env,
        capture=True,
    )
    page = "https://talos-hq.github.io/clud/install/index.html"
    try:
        process.expect("Install clud", timeout=scaled(30))
        process.write("\x1b[B\x1b[B\r")
        assert process.wait(timeout=scaled(30)) == int(opener_fails), process.output_text
        assert page in process.output_text
        if opener_fails:
            assert "could not open browser" in process.output_text
            assert not log.exists()
        else:
            assert log.read_text(encoding="utf-8") == page
        assert not home.exists(), process.output_text
        assert browser_user_path_snapshot() == before
    finally:
        if process.poll() is None:
            process.kill()
        process.close()


def browser_user_path_snapshot():
    """Windows HOME overrides do not isolate the real per-user registry."""
    if not IS_WINDOWS:
        return None
    import winreg

    with winreg.OpenKey(winreg.HKEY_CURRENT_USER, "Environment") as key:
        try:
            return winreg.QueryValueEx(key, "Path")
        except FileNotFoundError:
            return None
