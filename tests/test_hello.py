"""Verify core clud CLI behavior: --help, --version, --dry-run, pipe mode."""

from __future__ import annotations

import functools
import json
import os
import re
import shutil
import socket
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path

import pytest

from ci.ci_types import EnvDict
from ci.platforms import IS_LINUX, IS_WINDOWS
from tests import process
from tests._timeouts import scaled
from tests.metered_consent import consent_for

ROOT = Path(__file__).resolve().parent.parent

# Don't use tomllib: it's py311-only and `requires-python = ">=3.10"` promises
# py310 works. A regex is sufficient for the trivial `version = "x.y.z"` line
# in [project] and avoids the tomli backport dep.
_VERSION_RE = re.compile(r'^version\s*=\s*"([^"]+)"', re.MULTILINE)


def _project_version() -> str:
    text = (ROOT / "pyproject.toml").read_text(encoding="utf-8")
    match = _VERSION_RE.search(text)
    if match is None:
        raise RuntimeError("project.version missing from pyproject.toml")
    return match.group(1)


def _cargo_argv(subcommand: list[str]) -> list[str]:
    """Return the cargo argv, pinning the MSVC toolchain on Windows.

    Windows rustc installations from chocolatey ship a GNU-host rustc which
    links C/C++ deps against MinGW runtime DLLs (libstdc++-6.dll,
    libgcc_s_seh-1.dll, libwinpthread-1.dll). Those DLLs aren't on stock
    Windows, so a test that launches the resulting binary fails with
    STATUS_ENTRYPOINT_NOT_FOUND (0xC0000139). `ci.env.build_env()` forces the
    MSVC target via the rustup-managed toolchain. Mirrors
    `tests/integration/conftest.py::_cargo_argv`.
    """
    if IS_WINDOWS:
        try:
            from ci.env import build_env, cargo_argv

            return cargo_argv(subcommand, env=build_env())
        except Exception:
            pass
        soldr = shutil.which("soldr")
        if soldr:
            return [soldr, "cargo", *subcommand]
    return ["cargo", *subcommand]


def _clud_binary() -> str:
    """Build the current repo's clud binary and return its path."""
    env_binary = os.environ.get("CLUD_TEST_BINARY")
    if env_binary and Path(env_binary).is_file():
        return env_binary

    result = process.run(
        _cargo_argv(["build", "-p", "clud", "--message-format=json"]),
        cwd=ROOT,
        capture_output=True,
        text=True,
        timeout=120,
    )
    if result.returncode != 0:
        raise RuntimeError(f"Failed to build clud:\n{result.stderr}")

    for line in result.stdout.splitlines():
        msg = json.loads(line)
        if (
            msg.get("reason") == "compiler-artifact"
            and msg.get("target", {}).get("name") == "clud"
            and msg.get("executable")
        ):
            return msg["executable"]

    ext = ".exe" if IS_WINDOWS else ""
    # The MSVC-pinned env lands artifacts in a triple-qualified subdir; bare
    # cargo lands in target/debug. Check both.
    for fallback in (
        ROOT / "target" / "x86_64-pc-windows-msvc" / "debug" / f"clud{ext}",
        ROOT / "target" / "aarch64-pc-windows-msvc" / "debug" / f"clud{ext}",
        ROOT / "target" / "debug" / f"clud{ext}",
    ):
        if fallback.is_file():
            return str(fallback)
    raise RuntimeError("clud binary not found after build")


CLUD = _clud_binary()
PROJECT_VERSION = _project_version()


@dataclass(frozen=True)
class _SessionCludCopy:
    holder: tempfile.TemporaryDirectory[str]
    copy: Path


@dataclass(frozen=True)
class _TreeEntry:
    is_dir: bool
    mtime_ns: int
    size: int | None
    content: bytes | None


@dataclass(frozen=True)
class _CodexDefault:
    wire_model: str
    effort: str


@dataclass(frozen=True)
class _TtyRunResult:
    returncode: int
    output: str


def copied_clud_env(_source: Path) -> EnvDict:
    """Return an environment that can launch a copied clud binary."""
    env = EnvDict(os.environ)
    # Suppress unlock_exe()'s in-place rename trampoline when the
    # launched binary lives in a tmpdir (every _run() invocation).
    # Without this, the trampoline renames `<tmpdir>/clud.exe` to
    # `<tmpdir>/clud.exe.old.<rand>` and races against
    # `TemporaryDirectory.__exit__`'s shutil.rmtree on Windows —
    # SECTION release on process exit is async, so the tmpdir cleanup
    # gets WinError 32 on the still-locked `.old.<rand>` file. The
    # trampoline brings zero benefit here (the tmpdir binary is
    # never `pip install`'d at this path). See issues #331, #333.
    env["CLUD_NO_UNLOCK"] = "1"
    # Pin the built-in server settings so a launch never
    # fetches the served copy from GitHub during a test (#1192).
    env["CLUD_SERVER_SETTINGS"] = "0"
    return env


def _copied_clud_tempdir() -> tempfile.TemporaryDirectory:
    """Return a tempdir safe for copied Windows executable launches."""
    return tempfile.TemporaryDirectory(ignore_cleanup_errors=IS_WINDOWS)


@functools.lru_cache(maxsize=1)
def _session_clud_copy() -> _SessionCludCopy:
    """One copy per session, on the temp volume so launches can hardlink to it.

    The build output can be on another volume (Windows runners), where a link
    from it fails. Caching the directory keeps it alive until interpreter exit.
    """
    holder = _copied_clud_tempdir()
    source = Path(CLUD)
    copy = Path(holder.name) / source.name
    shutil.copy2(source, copy)
    return _SessionCludCopy(holder=holder, copy=copy)


def _copy_clud_for_test(temp_dir: str) -> Path:
    """Place clud in `temp_dir` under its own name: hardlink, else a real copy.

    Copying per launch cost 99-291 s on a Windows lane. Nothing writes to the
    launched file, and a rename only moves that one name, so the shared inode
    is not observable; argv[0] and `current_exe` still name `temp_dir`.
    """
    copy = _session_clud_copy().copy
    launch = Path(temp_dir) / copy.name
    try:
        os.link(copy, launch)
    except OSError:
        shutil.copy2(copy, launch)
    return launch


def test_launch_copy_falls_back_when_it_cannot_link(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    linked = _copy_clud_for_test(str(tmp_path))
    assert linked.name == Path(CLUD).name
    assert linked.stat().st_size == Path(CLUD).stat().st_size

    def refuse(*_args: object, **_kwargs: object) -> None:
        raise OSError("cross-device link")

    monkeypatch.setattr(os, "link", refuse)
    copied_dir = tmp_path / "copied"
    copied_dir.mkdir()
    copied = _copy_clud_for_test(str(copied_dir))
    assert copied.stat().st_size == Path(CLUD).stat().st_size
    assert not copied.samefile(_session_clud_copy().copy)


#: Must stay >= MIN_UNIFIED_CLAUDE_CODE_VERSION in
#: crates/clud-bin/src/backend_bootstrap.rs. A fake `claude` that answers
#: nothing to `--version` is rejected by the discovery version gate, and clud
#: exits 2 before announcing anything -- which is not what these tests are about.
_FAKE_CLAUDE_VERSION = "2.1.223 (Claude Code)"


def _fake_claude_on_path(bin_dir: Path) -> None:
    bin_dir.mkdir(parents=True, exist_ok=True)
    if IS_WINDOWS:
        fake = bin_dir / "claude.cmd"
        fake.write_text(
            f'@echo off\r\nif "%1"=="--version" echo {_FAKE_CLAUDE_VERSION}\r\nexit /b 0\r\n',
            encoding="utf-8",
        )
    else:
        fake = bin_dir / "claude"
        fake.write_text(
            "#!/usr/bin/env sh\n"
            f'if [ "$1" = "--version" ]; then echo "{_FAKE_CLAUDE_VERSION}"; fi\n'
            "exit 0\n",
            encoding="utf-8",
        )
        fake.chmod(0o755)


def _offline_gh_on_path(bin_dir: Path) -> EnvDict:
    """Shadow `gh` with a stub that fails at once, so `clud do`'s issue
    preflight never reaches the network from a test (#3092 merge queue)."""
    bin_dir.mkdir(parents=True, exist_ok=True)
    if IS_WINDOWS:
        (bin_dir / "gh.cmd").write_text("@echo off\r\nexit /b 1\r\n", encoding="utf-8")
    else:
        fake = bin_dir / "gh"
        fake.write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
        fake.chmod(0o755)
    return EnvDict({"PATH": f"{bin_dir}{os.pathsep}{os.environ.get('PATH', '')}"})


def _fake_harnesses_on_path(bin_dir: Path) -> None:
    """Install logging Claude/Codex/DeepSeek shims for POSIX picker tests."""
    bin_dir.mkdir(parents=True, exist_ok=True)
    for executable in ("claude", "codex", "dsh"):
        fake = bin_dir / executable
        fake.write_text(
            f'#!/bin/sh\nprintf "%s\\n" "{executable}" >> "$HARNESS_LOG"\n',
            encoding="utf-8",
        )
        fake.chmod(0o755)


def _run(
    *args: str,
    input_data: str | None = None,
    env_overrides: dict[str, str] | None = None,
) -> process.CompletedProcess[str]:
    with _copied_clud_tempdir() as temp_dir:
        source = Path(CLUD)
        launch = _copy_clud_for_test(temp_dir)
        home = Path(temp_dir) / "home"
        state_dir = Path(temp_dir) / "state"
        home.mkdir()
        env = _isolated_clud_env(source, home, state_dir)
        if env_overrides:
            env.update(env_overrides)
        # Existing launch tests opt into metered routes explicitly (#2529).
        env = consent_for(env, args)
        # The assertions exercise CLI behavior. Leave room for copied-binary
        # startup on a loaded runner while still bounding a hung launch.
        return process.run(
            [str(launch), *args],
            capture_output=True,
            text=True,
            timeout=30,
            input=input_data,
            env=env,
        )


def _isolated_clud_env(source: Path, home: Path, state_dir: Path) -> EnvDict:
    env = copied_clud_env(source)
    env["HOME"] = str(home)
    env["USERPROFILE"] = str(home)
    env["LOCALAPPDATA"] = str(home / "local-app-data")
    env["XDG_STATE_HOME"] = str(home / ".local" / "state")
    env["XDG_CACHE_HOME"] = str(home / ".cache")
    env["CLUD_HOOK_HOME"] = str(home)
    env["CLUD_DAEMON_STATE_DIR"] = str(state_dir)
    env["CLUD_DATA_DB"] = str(state_dir / "data.redb")
    # `clud do` asks GitHub whether an issue is a meta issue. Tests stay
    # offline: the override answers instead; the refusal test removes it.
    env["CLUD_DO_KIND"] = "single"
    return env


def _shutdown_daemon(state_dir: Path) -> None:
    info_path = state_dir / "daemon.json"
    if not info_path.exists():
        return
    info = json.loads(info_path.read_text(encoding="utf-8"))
    pid = int(info.get("pid") or 0)
    try:
        with socket.create_connection(("127.0.0.1", int(info["port"])), timeout=scaled(2)) as sock:
            sock.sendall(b'{"op":"shutdown"}\n')
            sock.recv(4096)
    except OSError:
        return
    budget = scaled(10)
    assert budget is not None
    deadline = time.monotonic() + budget
    while (info_path.exists() or _pid_is_alive(pid)) and time.monotonic() < deadline:
        time.sleep(0.05)


def _pid_is_alive(pid: int) -> bool:
    if pid <= 0:
        return False
    if IS_WINDOWS:
        try:
            result = process.run(
                ["tasklist", "/FI", f"PID eq {pid}", "/FO", "CSV", "/NH"],
                capture_output=True,
                text=True,
                timeout=5,
            )
        except process.TimeoutExpired:
            return True
        return result.returncode == 0 and f'"{pid}"' in result.stdout
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def _snapshot_tree(root: Path) -> dict[str, _TreeEntry]:
    snapshot: dict[str, _TreeEntry] = {}
    for path in sorted(root.rglob("*")):
        stat = path.stat()
        rel = path.relative_to(root).as_posix()
        if path.is_file():
            snapshot[rel] = _TreeEntry(False, stat.st_mtime_ns, stat.st_size, path.read_bytes())
        else:
            snapshot[rel] = _TreeEntry(True, stat.st_mtime_ns, None, None)
    return snapshot


def test_help() -> None:
    result = _run("--help")
    assert result.returncode == 0
    assert "YOLO" in result.stdout
    assert "--prompt" in result.stdout
    assert "--safe" in result.stdout
    assert "loop" in result.stdout
    assert "--kitty-term" in result.stdout


def test_kitty_term_rejects_clud_subcommands() -> None:
    result = _run("--kitty-term", "auth", "status")
    assert result.returncode == 2
    assert "--kitty-term only applies to a backend launch" in result.stderr


def test_kitty_term_reports_unavailable_host_or_companion(tmp_path: Path) -> None:
    missing_binary = tmp_path / "missing-wezterm-gui.exe"
    assert not missing_binary.exists()
    result = _run(
        "--kitty-term",
        "--codex",
        "-p",
        "hello",
        env_overrides={"CLUD_KITTY_TERM_BINARY": str(missing_binary)},
    )
    assert result.returncode == 1
    if not IS_WINDOWS:
        assert "supported on Windows only" in result.stderr
    else:
        assert (
            "does not support Windows ARM64" in result.stderr
            or "currently requires x86_64 Windows" in result.stderr
            or f"WezTerm GUI is missing at {missing_binary}" in result.stderr
        )


def test_version() -> None:
    result = _run("--version")
    assert result.returncode == 0
    assert result.stdout.strip() == f"clud {PROJECT_VERSION}"


def test_gc_bare_prints_help_without_touching_clud_dir() -> None:
    with _copied_clud_tempdir() as temp_dir:
        source = Path(CLUD)
        launch = _copy_clud_for_test(temp_dir)
        home = Path(temp_dir) / "home"
        state_dir = Path(temp_dir) / "daemon-state"
        clud_dir = home / ".clud"
        marker = clud_dir / "sentinel.txt"
        marker.parent.mkdir(parents=True)
        marker.write_text("do not touch\n", encoding="utf-8")
        before = _snapshot_tree(clud_dir)

        result = process.run(
            [str(launch), "gc"],
            capture_output=True,
            text=True,
            timeout=10,
            env=_isolated_clud_env(source, home, state_dir),
        )

        assert result.returncode == 0, result.stderr
        assert "Commands:" in result.stdout or "SUBCOMMANDS:" in result.stdout
        assert "KINDS:" in result.stdout
        assert "uv-cache" in result.stdout
        assert "all" in result.stdout
        assert _snapshot_tree(clud_dir) == before


def test_gc_all_prunes_uv_cache_and_registered_trash() -> None:
    with _copied_clud_tempdir() as temp_dir:
        source = Path(CLUD)
        launch = _copy_clud_for_test(temp_dir)
        home = Path(temp_dir) / "home"
        state_dir = Path(temp_dir) / "daemon-state"
        env = _isolated_clud_env(source, home, state_dir)

        uv_env = home / ".clud" / "cache" / "uv" / "environments-v2" / "stale-env"
        uv_env.mkdir(parents=True)
        (uv_env / "pyvenv.cfg").write_text("stale\n", encoding="utf-8")
        old = time.time() - 8 * 24 * 60 * 60
        os.utime(uv_env, (old, old))

        victim = home / "victim.txt"
        victim.parent.mkdir(parents=True, exist_ok=True)
        victim.write_text("trash me\n", encoding="utf-8")
        # This test is about pruning *registered* trash, so a daemon has to be
        # up before the trash happens: `clud trash` is a utility mode and never
        # starts one, so with no daemon the row is skipped and there is nothing
        # to prune later. `gc list` is the non-destructive way to bring one up.
        warmup = process.run(
            [str(launch), "gc", "list"],
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
        )
        assert warmup.returncode == 0, warmup.stderr
        trash = process.run(
            [str(launch), "trash", "--cross-volume", str(victim)],
            capture_output=True,
            text=True,
            timeout=20,
            env=env,
        )
        try:
            assert trash.returncode == 0, trash.stderr
            assert not victim.exists()
            trash_root = home / ".clud" / "trash"
            assert any(trash_root.iterdir())

            # The sweep spares every env while any `uv` on the host is still
            # starting, and says to run again later. Parallel tests start uv,
            # so do that, within a bound.
            retry_budget = scaled(60)
            assert retry_budget is not None
            retry_deadline = time.monotonic() + retry_budget
            while True:
                result = process.run(
                    [str(launch), "gc", "all"],
                    capture_output=True,
                    text=True,
                    timeout=30,
                    env=env,
                )
                assert result.returncode == 0, result.stderr
                spared = "a uv is still preparing" in result.stdout
                if not spared or time.monotonic() >= retry_deadline:
                    break
                time.sleep(0.5)

            budget = scaled(10)
            assert budget is not None
            deadline = time.monotonic() + budget
            while time.monotonic() < deadline:
                trash_empty = not trash_root.exists() or not any(trash_root.iterdir())
                if not uv_env.exists() and trash_empty:
                    break
                time.sleep(0.1)
            assert not uv_env.exists(), result.stdout
            assert not trash_root.exists() or not any(trash_root.iterdir()), result.stdout
        finally:
            _shutdown_daemon(state_dir)


def test_top_once_json_arg_surface() -> None:
    with _copied_clud_tempdir() as temp_dir:
        source = Path(CLUD)
        launch = _copy_clud_for_test(temp_dir)
        home = Path(temp_dir) / "home"
        state_dir = Path(temp_dir) / "daemon-state"
        env = _isolated_clud_env(source, home, state_dir)
        try:
            result = process.run(
                [
                    str(launch),
                    "top",
                    "--once",
                    "--json",
                    "--flat",
                    "--sort",
                    "rss",
                    "--limit",
                    "5",
                    "--since",
                    "5s",
                    "--originator",
                    "CLUD:0",
                ],
                capture_output=True,
                text=True,
                timeout=20,
                env=env,
            )

            assert result.returncode == 0, result.stderr
            data = json.loads(result.stdout)
            assert data["schema_version"] == 1
            assert data["interval_ms"] >= 250
            assert isinstance(data["rows"], list)
            assert "summary" in data
        finally:
            _shutdown_daemon(state_dir)


def test_linux_binary_does_not_require_libasound_at_startup() -> None:
    if not IS_LINUX:
        return
    ldd = shutil.which("ldd")
    if ldd is None:
        return

    result = process.run(
        [ldd, CLUD],
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert result.returncode == 0, result.stderr
    assert "libasound" not in (result.stdout + result.stderr).lower()


def test_dry_run_prompt() -> None:
    result = _run("--dry-run", "-p", "hello")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    assert data["backend"] == "claude"
    assert data["launch_mode"] == "subprocess"
    assert "--dangerously-skip-permissions" in data["command"]
    assert "-p" in data["command"]
    assert "hello" in data["command"]
    assert data["iterations"] == 1
    assert data["model_provider"] == "claude"
    assert data["requested_harness"] == "default"
    assert data["effective_harness"] == "claude"
    assert data["provider_source"] == "built_in_default"
    assert data["harness_source"] == "built_in_default"


def test_unsafe_dry_run_is_explicit_and_does_not_inherit_a_marker() -> None:
    inherited = _run("--dry-run", "-p", "hello", env_overrides={"CLUD_UNSAFE_MODE": "1"})
    assert inherited.returncode == 0, inherited
    assert json.loads(inherited.stdout)["unsafe_mode"] is False

    for provider in ("--claude", "--codex"):
        result = _run("--dry-run", provider, "--unsafe", "-p", "hello")
        assert result.returncode == 0, result
        data = json.loads(result.stdout)
        assert data["unsafe_mode"] is True
        assert "safe-rm" not in json.dumps(data["command"])

    conflicting = _run("--dry-run", "--safe", "--unsafe", "-p", "hello")
    assert conflicting.returncode != 0


def _dry_run_coauthor(*args: str, env_value: str | None = None) -> dict:
    with _copied_clud_tempdir() as temp_dir:
        launch = _copy_clud_for_test(temp_dir)
        home = Path(temp_dir) / "home"
        home.mkdir()
        env = _isolated_clud_env(Path(CLUD), home, Path(temp_dir) / "state")
        env.pop("CLUD_COAUTHOR", None)
        if env_value is not None:
            env["CLUD_COAUTHOR"] = env_value
        result = process.run(
            [str(launch), "--dry-run", *args, "-p", "hello"],
            capture_output=True,
            text=True,
            timeout=10,
            env=env,
        )
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert not any(arg.startswith("--coauthor") for arg in data["command"])
    assert data["command"][-1] == "hello"
    return data["coauthor"]


def test_dry_run_coauthor_is_hidden_by_default() -> None:
    """#1317: Claude attribution is off unless the launch opts in."""
    assert _dry_run_coauthor() == {"mode": "hidden"}


def test_dry_run_coauthor_flag_opts_in() -> None:
    assert _dry_run_coauthor("--coauthor") == {"mode": "harness"}
    assert _dry_run_coauthor("--coauthor=Made with clud") == {
        "mode": "tag",
        "tag": "Made with clud",
    }


def test_dry_run_coauthor_env_var() -> None:
    assert _dry_run_coauthor(env_value="1") == {"mode": "harness"}
    assert _dry_run_coauthor(env_value="0") == {"mode": "hidden"}
    assert _dry_run_coauthor(env_value="Bot <b@x>") == {"mode": "tag", "tag": "Bot <b@x>"}


def test_dry_run_continue_keeps_native_continue_for_scripts() -> None:
    """#922: `-c` without a terminal (scripts, --dry-run) still forwards
    Claude's own `--continue`; only an interactive launch opens the picker."""
    result = _run("--dry-run", "-c")
    assert result.returncode == 0, result.stderr
    command = json.loads(result.stdout)["command"]
    assert "--continue" in command


def test_session_picker_flags_are_clud_options_not_passthrough() -> None:
    for argv in (["--last"], ["-c", "--resume-mode", "portable"], ["-c", "--resume-mode=native"]):
        result = _run("--dry-run", *argv)
        assert result.returncode == 0, (argv, result.stderr)
        command = json.loads(result.stdout)["command"]
        assert not any(arg.startswith(("--last", "--resume-mode")) for arg in command), (
            argv,
            command,
        )


def test_resume_mode_rejects_unknown_values() -> None:
    result = _run("--dry-run", "-c", "--resume-mode", "sideways")
    assert result.returncode != 0
    assert "sideways" in result.stderr


def test_continuation_flags_across_harnesses_and_builtins_3371() -> None:
    """#3371 (#3372-#3375): verify continuation flags across all harnesses."""
    # Claude & Codex-via-Claude --last and built-in subcommands emit --continue.
    for argv in (
        ("--last",),
        ("--codex", "--harness", "claude", "-c"),
        ("--codex", "--harness", "claude", "--last"),
        ("-c", "up"),
        ("--last", "up"),
        ("--codex", "--harness", "claude", "-c", "fix"),
    ):
        result = _run("--dry-run", *argv)
        assert result.returncode == 0, (argv, result.stderr)
        command = json.loads(result.stdout)["command"]
        assert "--continue" in command, (argv, command)

    # Codex native --last and headless exec resume (-c / --last / --resume=<id> + -p).
    codex_last = _run("--dry-run", "--codex", "--last")
    assert codex_last.returncode == 0, codex_last.stderr
    cmd = json.loads(codex_last.stdout)["command"]
    assert "resume" in cmd, cmd
    assert "--last" in cmd, cmd

    for argv in (
        ("--codex", "-c", "-p", "follow up"),
        ("--codex", "--last", "-p", "follow up"),
    ):
        result = _run("--dry-run", *argv)
        assert result.returncode == 0, (argv, result.stderr)
        cmd = json.loads(result.stdout)["command"]
        exec_idx = cmd.index("exec")
        assert cmd[exec_idx + 1] == "resume", (argv, cmd)
        assert "--last" in cmd, (argv, cmd)
        assert cmd[-1] == "follow up", (argv, cmd)

    codex_exec_id = _run("--dry-run", "--codex", "--resume=sess-9", "-p", "follow up")
    assert codex_exec_id.returncode == 0, codex_exec_id.stderr
    cmd = json.loads(codex_exec_id.stdout)["command"]
    assert cmd[cmd.index("exec") + 1] == "resume", cmd
    assert "sess-9" in cmd, cmd
    assert cmd[-1] == "follow up", cmd

    # OpenCode --last emits --continue.
    oc_last = _run("--dry-run", "--claude", "--harness", "opencode", "--last")
    assert oc_last.returncode == 0, oc_last.stderr
    assert "--continue" in json.loads(oc_last.stdout)["command"]

    # Unsupported / conflicting continuation combinations fail fast with exit 2.
    for bad_argv in (
        ("--harness", "deepseek", "--last"),
        ("--harness", "deepseek", "--resume-mode", "portable"),
        ("--codex", "-c", "2"),
        ("--codex", "-c", "--resume-mode", "portable"),
        ("--claude", "--harness", "opencode", "-c", "2"),
        ("--codex", "--resume", "-p", "hi"),
        ("-c", "--last"),
        ("-c", "--resume=sess-1"),
        ("--last", "--resume=sess-1"),
        ("-c", "loop", "task"),
        ("-c", "2", "-p", "hi"),
        ("-c", "2", "up"),
        ("--resume", "-p", "hi"),
        ("--resume", "up"),
        ("--antigravity", "-c", "loop", "task"),
    ):
        result = _run("--dry-run", *bad_argv)
        assert result.returncode == 2, (bad_argv, result.returncode, result.stderr)


def test_cliproxyapi_paren_thinking_suffix_is_accepted_on_the_model_id() -> None:
    """CLIProxyAPI spells a thinking selection ``<model>(<value>)``
    (internal/thinking/suffix.go). clud accepts it beside its own
    ``<model>@<effort>``: a numeric budget resolves onto the same effort ladder
    as a stated ``thinking.budget_tokens`` (16384 -> high)."""
    result = _run("--dry-run", "--codex", "--model", "terra(16384)", "-p", "hello")
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    selection = data["model_selection"]
    assert selection["model"] == "codex-terra"
    assert selection["wire_model"] == "gpt-5.6-terra"
    assert selection["effort"] == "high"
    assert selection["effort_source"] == "legacy_model_suffix"
    assert 'model_reasoning_effort="high"' in data["command"]


def _built_in_codex_default() -> _CodexDefault:
    settings = json.loads(
        (
            Path(__file__).resolve().parents[1] / "crates/clud-bin/assets/server-settings.json"
        ).read_text(encoding="utf-8")
    )
    codex = settings["sections"]["codex"]
    return _CodexDefault(wire_model=codex["default_model"], effort=codex["default_effort"])


def test_dry_run_codex() -> None:
    codex_default = _built_in_codex_default()
    expected_wire, expected_effort = codex_default.wire_model, codex_default.effort
    expected_family = expected_wire.rsplit("-", 1)[-1]
    result = _run("--dry-run", "--codex", "-p", "hello")
    assert result.returncode == 0
    data = json.loads(result.stdout)
    assert data["backend"] == "codex"
    assert data["launch_mode"] == "subprocess"
    assert data["model_provider"] == "codex"
    assert data["requested_harness"] == "default"
    assert data["effective_harness"] == "codex"
    assert data["provider_source"] == "cli"
    assert data["harness_source"] == "built_in_default"
    assert data["model_selection"]["model"] == f"codex-{expected_family}"
    assert data["model_selection"]["wire_model"] == expected_wire
    assert data["codex_model_source"] in {"published", "last_good", "built_in"}
    assert data["model_selection"]["effort"] == expected_effort
    assert data["model_selection"]["model_source"] in {"server_default", "catalog_default"}
    assert data["model_selection"]["effort_source"] in {"server_default", "catalog_default"}
    assert data["command"].count(expected_wire) == 1
    assert f'model_reasoning_effort="{expected_effort}"' in data["command"]
    assert not any("terra" in arg for arg in data["command"])


@pytest.mark.parametrize("enabled", [False, True])
def test_dry_run_codex_computer_use_advertises_skill_when_registered(enabled: bool) -> None:
    flag = "--computer-use" if enabled else "--no-computer-use"
    result = _run("--dry-run", "--codex", "--harness", "codex", flag)
    assert result.returncode == 0, result.stderr
    command = json.loads(result.stdout)["command"]
    assert any(arg.startswith("mcp_servers.cua.command=") for arg in command) is enabled
    instructions = next(arg for arg in command if arg.startswith("developer_instructions="))
    assert ("`clud-computer-use`" in instructions) is enabled


@pytest.mark.parametrize(
    ("verb", "target", "prompt_fragment"),
    [
        ("do", "https://github.com/zackees/clud/issues/1036", "Read the issue and implement it"),
        ("up", None, "codeup"),
        ("rebase", None, "git fetch"),
        ("fix", None, "linting"),
    ],
)
def test_codex_builtins_seed_interactive_dry_run(
    verb: str,
    target: str | None,
    prompt_fragment: str,
    tmp_path: Path,
) -> None:
    argv = ["--dry-run", "--codex", verb]
    if target is not None:
        argv.append(target)
    result = _run(*argv, env_overrides=_offline_gh_on_path(tmp_path / "bin"))
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["backend"] == "codex"
    assert data["launch_mode"] == "subprocess"  # no terminal under pytest (DD-086)
    assert "exec" not in data["command"]
    assert prompt_fragment in data["command"][-1]
    if verb == "do":
        assert "issue readiness was not checked in --dry-run" in data["command"][-1]


def test_grind_seeds_the_native_loop_on_the_claude_harness() -> None:
    """#1173: `grind` is one interactive Claude-harness PTY session whose
    prompt routes to the `/grind` skill; clud adds no loop machinery."""
    result = _run("--dry-run", "grind", "https://github.com/zackees/clud/issues")
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["effective_harness"] == "claude"
    assert data["launch_mode"] == "subprocess"  # no terminal under pytest (DD-086)
    assert data["command"][-1].startswith("/grind https://")
    assert "-p" not in data["command"]
    assert data["iterations"] == 1


def test_grind_is_refused_on_the_codex_harness() -> None:
    """Codex has no native interactive `/loop`; #1173 fails the launch rather
    than falling back to a clud-managed loop."""
    result = _run("--dry-run", "--codex", "grind", "https://github.com/zackees/clud/issues")
    assert result.returncode == 2
    assert result.stdout == ""
    assert "requires the Claude or Antigravity harness" in result.stderr


@pytest.mark.parametrize(
    "args",
    [
        [],
        ["grind", "https://github.com/zackees/clud/issues/1807"],
        ["do", "https://github.com/zackees/clud/issues/1807"],
    ],
)
def test_codex_claude_keeps_grind_tools(args: list[str]) -> None:
    # Interactive launches (bare, seeded /grind, or /do meta handoff) need the
    # native triage Agent/Task tool, Workflow, and bounded worker --agents.
    result = _run("--dry-run", "--codex", "--harness", "claude", *args)
    assert result.returncode == 0, result.stderr
    plan = json.loads(result.stdout)
    assert plan["effective_harness"] == "claude"
    blocked = {
        tool
        for arg in plan["command"]
        if arg.startswith("--disallowedTools=")
        for tool in arg.split("=", 1)[1].split(",")
    }
    assert "EnterPlanMode" in blocked
    assert blocked.isdisjoint({"Task", "Agent", "Workflow", "AskUserQuestion"}), blocked
    assert any(arg.startswith("--agents=") for arg in plan["command"]), plan["command"]


@pytest.mark.parametrize(
    "args",
    [
        ["-p", "hi"],
        ["--unattended", "-p", "hi"],
        ["loop", "fix the build"],
    ],
)
def test_codex_claude_noninteractive_still_blocks_subagents(args: list[str]) -> None:
    # Unattended, loop, and headless Codex-on-Claude runs keep subagents blocked
    # under both legacy Task and current Agent names.
    result = _run("--dry-run", "--codex", "--harness", "claude", *args)
    assert result.returncode == 0, result.stderr
    plan = json.loads(result.stdout)
    assert plan["effective_harness"] == "claude"
    blocked = {
        tool
        for arg in plan["command"]
        if arg.startswith("--disallowedTools=")
        for tool in arg.split("=", 1)[1].split(",")
    }
    assert {"Task", "Agent"}.issubset(blocked), blocked
    assert not any(arg.startswith("--agents") for arg in plan["command"]), plan["command"]


def test_openrouter_grind_dry_run_is_one_credential_free_claude_session() -> None:
    """#1808: `clud --openrouter grind --dry-run` resolves the OpenRouter
    route onto the Claude harness as one interactive `/grind` session, with
    the catalog default model, and never reads the vault or the environment's
    key (this HOME has no stored key, so a vault read would hang or error)."""
    env_key = "sk-or-v1-" + "fedcba9876543210" * 2
    url = "https://github.com/zackees/clud/issues/1807"
    result = _run(
        "--dry-run",
        "--openrouter",
        "grind",
        url,
        env_overrides={"OPENROUTER_API_KEY": env_key},
    )
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["model_provider"] == "openrouter"
    assert data["effective_harness"] == "claude"
    assert data["provider_source"] == "cli"
    selection = data["model_selection"]
    assert selection["provider"] == "openrouter"
    assert selection["wire_model"] == "deepseek/deepseek-v4.1-flash-1214"
    assert selection["model_source"]
    assert selection["wire_model"] in data["allowed_models"]
    assert data["command"][-1] == f"/grind {url}"
    assert "-p" not in data["command"]
    assert data["iterations"] == 1
    assert data["loop_markers"] is None
    assert env_key not in result.stdout
    assert env_key not in result.stderr
    assert "sk-" not in result.stdout


@pytest.mark.parametrize(
    ("argv", "needle"),
    [
        (
            ("--openrouter", "--harness", "codex"),
            "OpenRouter provider cannot use the Codex harness",
        ),
        (("--openrouter", "--subprocess"), "requires an interactive PTY"),
    ],
)
def test_openrouter_grind_refuses_unsupported_sessions(argv: tuple[str, ...], needle: str) -> None:
    """#1808: each refusal exits 2 before any session or vault access.
    (`--detach` conflicts with `--dry-run` in clap, so its grind refusal is
    pinned by the Rust unit test instead.)"""
    result = _run("--dry-run", *argv, "grind", "https://github.com/zackees/clud/issues")
    assert result.returncode == 2, (result.stdout, result.stderr)
    assert result.stdout == ""
    assert needle in result.stderr


def test_a_fresh_openrouter_grind_launch_is_pinned_to_its_resolved_model() -> None:
    """#1809: with no `--model` and nothing saved, the catalog default is the
    launch's pin (DD-077), so a direct OpenRouter `/grind` session has gateway
    discovery off; only an explicit `--model` changes which id is pinned."""
    url = "https://github.com/zackees/clud/issues/1807"
    fresh = _run("--dry-run", "--openrouter", "grind", url)
    assert fresh.returncode == 0, fresh.stderr
    data = json.loads(fresh.stdout)
    assert data["model_selection"]["model_source"] == "server_default"
    assert data["allowed_models"] == ["deepseek/deepseek-v4.1-flash-1214"]
    assert data["pinned_from_previous_selection"] is True
    pinned = _run(
        "--dry-run", "--openrouter", "--model", "~anthropic/claude-haiku-latest", "grind", url
    )
    assert pinned.returncode == 0, pinned.stderr
    data = json.loads(pinned.stdout)
    assert data["allowed_models"] == ["~anthropic/claude-haiku-latest"]
    assert data["pinned_from_previous_selection"] is False
    assert data["command"][-1] == f"/grind {url}"


def test_openrouter_free_ids_are_checked_against_the_offline_catalog() -> None:
    """#1833: a `:free` id is a cost promise. The embedded catalog proves the
    nemotron free row is free; an id it cannot prove free is refused before
    any vault read, request or saved default."""
    free = _run(
        "--dry-run", "--openrouter", "--model", "nvidia/nemotron-3-ultra-550b-a55b:free", "-p", "hi"
    )
    assert free.returncode == 0, free.stderr
    assert json.loads(free.stdout)["free_check"] == "free"
    assert "nvidia/nemotron-3-ultra-550b-a55b:free: free (named on the command line)" in (
        free.stderr
    )
    unknown = _run("--dry-run", "--openrouter", "--model", "acme/not-a-model:free", "-p", "hi")
    assert unknown.returncode == 2, (unknown.stdout, unknown.stderr)
    assert unknown.stdout == ""
    assert "cannot confirm it is free" in unknown.stderr
    paid = _run(
        "--dry-run", "--openrouter", "--model", "nvidia/nemotron-3-ultra-550b-a55b", "-p", "hi"
    )
    assert paid.returncode == 0, paid.stderr
    assert json.loads(paid.stdout)["free_check"] == "not_requested"
    assert "per million input/output tokens (named on the command line)" in paid.stderr


def test_openrouter_privacy_flags_reach_both_routes() -> None:
    policies = [("--zdr",), ("--no-data-collection",), ("--zdr", "--no-data-collection")]
    routes = [("--openrouter",), ("--unified", "--model", "openrouter-claude-sonnet")]
    for flags in policies:
        for route_flags in routes:
            route = _dry_run_route(*route_flags, *flags)["route"]
            routing = route["upstream_routing"]
            assert routing["allow_fallbacks"] is True
            if "--zdr" in flags:
                assert routing["zdr"] is True
            if "--no-data-collection" in flags:
                assert routing["data_collection"] == "deny"
            pinned = _dry_run_route(*route_flags, *flags, "--provider-only", "parasail/fp8")[
                "route"
            ]["upstream_routing"]
            assert pinned["only"] == ["parasail/fp8"]
            assert pinned["allow_fallbacks"] is False
        refused = _run("--dry-run", *flags, "-p", "hi")
        assert refused.returncode == 2, (refused.stdout, refused.stderr)
        assert "OpenRouter" in refused.stderr


def test_provider_only_pins_openrouter_upstream_routing() -> None:
    """`--provider-only` reaches the plan for a direct OpenRouter launch and is
    refused everywhere else, or for a malformed slug, before any session."""
    model = ("--model", "deepseek/deepseek-v4.1-flash")
    pinned = _run(
        "--dry-run", "--openrouter", *model, "--provider-only", "parasail/fp8", "-p", "hi"
    )
    assert pinned.returncode == 0, pinned.stderr
    assert json.loads(pinned.stdout)["provider_only"] == ["parasail/fp8"]
    plain = _run("--dry-run", "--openrouter", *model, "-p", "hi")
    assert plain.returncode == 0, plain.stderr
    assert json.loads(plain.stdout)["provider_only"] == []
    for argv, needle in [
        (("--provider-only", "parasail/fp8"), "only to an OpenRouter launch"),
        (("--openrouter", *model, "--provider-only", "Parasail"), "not an OpenRouter provider"),
    ]:
        refused = _run("--dry-run", *argv, "-p", "hi")
        assert refused.returncode == 2, (refused.stdout, refused.stderr)
        assert refused.stdout == ""
        assert needle in refused.stderr


def test_provider_only_works_on_the_unified_gateway() -> None:
    """#1863: the gateway owns the request path, so it injects the same object
    the direct route hands the harness through CLAUDE_CODE_EXTRA_BODY."""
    unified = _dry_run_route(
        "--unified",
        "--model",
        "openrouter-claude-sonnet",
        "--provider-only",
        "parasail/fp8",
    )["route"]
    assert unified["backend"] == "unified"
    assert unified["upstream_routing"] == {
        "only": ["parasail/fp8"],
        "allow_fallbacks": False,
    }
    # The direct route builds the identical value: one decision, two renderers.
    direct = _dry_run_route("--openrouter", "--provider-only", "parasail/fp8")["route"]
    assert direct["upstream_routing"] == unified["upstream_routing"]
    # And where the object cannot be carried, the check says so.
    bridge = _dry_run_route("--codex")["route"]
    checks = {check["name"]: check for check in bridge["checks"]}
    assert checks["provider_only"]["applicability"]["state"] == "not_applicable"


def _dry_run_route(*args: str) -> dict:
    result = _run("--dry-run", *args, "-p", "hi")
    assert result.returncode == 0, result.stderr
    return json.loads(result.stdout)


def test_dry_run_exposes_the_resolved_route() -> None:
    """#1855: one `route` object carries every routing decision the launch made
    -- backend, slots, allowlist, context, effort, upstream routing and the
    launch checks with their verdicts -- so routing is auditable without a
    paid request."""
    route = _dry_run_route("--openrouter")["route"]
    assert route["backend"] == "direct"
    assert route["provider"] == "openrouter"
    assert route["slots"]["main"]["wire_id"] == "deepseek/deepseek-v4.1-flash-1214"
    # The served datasheet window for the default DeepSeek OpenRouter model (#3252).
    assert route["context"]["max_tokens"] == 1048576
    assert "per_turn_capability" in route["effort"]
    assert route["upstream_routing"] is None
    assert route["timeout_ms"] == 600000
    assert [check["name"] for check in route["checks"]] == [
        "request_path_features",
        "openrouter_free_cost",
        "provider_only",
        "secret_redaction",
    ]
    # D21: the request-path features are named, and the direct route says why
    # they are not offered here.
    request_path = route["checks"][0]
    assert request_path["applicability"] == {
        "state": "not_applicable",
        "reason": "clud is not in the request path on a direct route",
    }
    assert "no clud egress by design" in request_path["verdict"]
    assert all(check["verdict"] for check in route["checks"])
    # The upstream is the descriptor's, and the credential it names is an
    # identifier -- never a key.
    assert route["upstreams"][0]["base_url"] == "https://openrouter.ai/api"
    assert route["upstreams"][0]["credential"] == {
        "source": "vault",
        "value": "openrouter",
    }


def test_dry_run_route_reflects_a_pin_and_provider_only() -> None:
    pinned = _dry_run_route(
        "--openrouter",
        "--allow-model",
        "openrouter-deepseek-flash",
        "--provider-only",
        "parasail/fp8",
    )["route"]
    assert pinned["allowlist"] == ["openrouter-deepseek-flash"]
    # A pin turns discovery off: clud does not advertise rows the boundary
    # would then have to be enforced against (DD-054).
    assert pinned["discovery"]["policy"] == "off"
    slots = ("main", "opus", "sonnet", "haiku", "fable", "subagent")
    assert len({pinned["slots"][slot]["wire_id"] for slot in slots}) == 1
    assert pinned["upstream_routing"] == {"only": ["parasail/fp8"], "allow_fallbacks": False}


def test_a_plain_claude_launch_resolves_to_the_native_backend() -> None:
    """A plain Claude launch has no provider overlay, so it re-derives nothing;
    the route says so instead of inventing slots it never sets."""
    route = _dry_run_route("--claude")["route"]
    assert route["backend"] == "native"
    assert route["upstreams"] == []
    assert all(
        route["slots"][slot] is None
        for slot in ("main", "opus", "sonnet", "haiku", "fable", "subagent")
    )
    assert route["scrub"] == []


def test_do_missing_target_never_consumes_piped_input_or_prompts() -> None:
    for argv in [
        ("--dry-run", "--codex", "do"),
        ("--codex", "do"),
    ]:
        result = _run(*argv, input_data="must remain unread\n")
        assert result.returncode == 2
        assert result.stdout == ""
        assert "requires a URL or goal in non-interactive mode" in result.stderr
        assert "Enter an issue URL or goal" not in result.stderr


def test_codex_builtin_rejects_bare_resume_without_a_session() -> None:
    result = _run(
        "--dry-run",
        "--codex",
        "--resume",
        "do",
        "https://github.com/zackees/clud/issues/1036",
    )
    assert result.returncode == 2
    assert "--resume=<session>" in result.stderr
    assert result.stdout == ""


def test_do_dotted_free_form_goal_is_not_misclassified_as_a_url() -> None:
    result = _run("--dry-run", "--codex", "do", "README.md")
    assert result.returncode == 0, result.stderr
    prompt = json.loads(result.stdout)["command"][-1]
    assert prompt.startswith("/goal ")
    assert "The goal: README.md" in prompt
    assert "Read the issue and implement it" not in prompt


def test_dry_run_deepseek() -> None:
    result = _run("--dry-run", "--deepseek", "-p", "hello")
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["backend"] == "claude"
    assert data["model_provider"] == "deepseek"
    assert data["requested_harness"] == "default"
    assert data["effective_harness"] == "claude"
    assert data["provider_source"] == "cli"
    # #1192: the served DeepSeek model name (built-in copy here, because the
    # harness sets CLUD_SERVER_SETTINGS=0) selects DeepSeek V4.1 Flash.
    assert data["model_selection"]["model"] == "deepseek-flash"
    assert data["model_selection"]["wire_model"] == "deepseek-flash[1m]"
    assert data["model_selection"]["model_source"] == "server_default"
    assert data["model_selection"]["context_window"] == "1m"
    # --dry-run must never touch the native credential vault: this isolated
    # HOME has no stored key, and a vault read/prompt would either hang on
    # stdin (killed by _run's timeout) or surface a vault error instead of a
    # clean dry-run JSON payload.
    assert "sk-" not in result.stdout
    assert "sk-" not in result.stderr


def test_bare_and_explicit_run_dry_runs_remain_credential_free() -> None:
    # Credential-aware routing is a live-launch fallback, never a dry-run
    # vault or external-auth-status probe.
    for argv in (("--dry-run",), ("run", "--dry-run")):
        result = _run(*argv)
        assert result.returncode == 0, result.stderr
        data = json.loads(result.stdout)
        assert data["model_provider"] == "claude"
        assert data["provider_source"] == "built_in_default"


_INLINE_DEEPSEEK_KEY = "sk-" + "0123456789abcdef" * 2


@pytest.mark.parametrize(
    "flag", ["-deepseek", "-\u2013deepseek", "\u2014deepseek", "\u2212deepseek"]
)
def test_near_miss_exact_deepseek_aliases_select_provider(flag: str) -> None:
    result = _run("--dry-run", flag, _INLINE_DEEPSEEK_KEY)
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["model_provider"] == "deepseek"
    assert data["provider_source"] == "cli"
    assert _INLINE_DEEPSEEK_KEY not in result.stdout + result.stderr


@pytest.mark.parametrize("flag", ["-deepseek", "-\u2013deepseek"])
def test_deepseek_alias_equals_form_extracts_key(flag: str) -> None:
    result = _run("--dry-run", f"{flag}={_INLINE_DEEPSEEK_KEY}")
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["model_provider"] == "deepseek"
    assert data["provider_source"] == "cli"
    assert _INLINE_DEEPSEEK_KEY not in result.stdout + result.stderr


@pytest.mark.parametrize("flag", ["--deepskeek", "-\u2013deepskeek"])
def test_provider_flag_typo_with_key_fails_without_echoing_key(flag: str) -> None:
    result = _run("--dry-run", flag, _INLINE_DEEPSEEK_KEY)
    assert result.returncode == 2
    assert flag in result.stderr
    assert "--deepseek" in result.stderr
    assert _INLINE_DEEPSEEK_KEY not in result.stdout + result.stderr


def test_dry_run_masks_explicit_backend_key_argument() -> None:
    result = _run("--dry-run", "--", _INLINE_DEEPSEEK_KEY)
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["command"][-1] == "****cdef"
    assert _INLINE_DEEPSEEK_KEY not in result.stdout


def test_bare_subcommand_near_miss_is_only_a_notice() -> None:
    result = _run("--dry-run", "looop")
    assert result.returncode == 0, result.stderr
    assert "did you mean 'loop'" in result.stderr
    assert "looop" in json.loads(result.stdout)["command"]


def test_dry_run_deepseek_inline_key_is_never_forwarded() -> None:
    """`clud --deepseek <API_KEY>` must not hand the key to the backend as a
    prompt (the 2.8.1 bug: Windows users' keys were never recognized). A dry
    run also never touches the vault, so the key appears nowhere."""
    result = _run("--dry-run", "--deepseek", _INLINE_DEEPSEEK_KEY)
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["model_provider"] == "deepseek"
    assert _INLINE_DEEPSEEK_KEY not in result.stdout
    assert _INLINE_DEEPSEEK_KEY not in result.stderr
    assert all(_INLINE_DEEPSEEK_KEY not in part for part in data["command"])


def test_dry_run_deepseek_inline_key_keeps_the_real_prompt() -> None:
    result = _run("--dry-run", "--deepseek", _INLINE_DEEPSEEK_KEY, "fix the bug")
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["command"][-1] == "fix the bug"
    assert _INLINE_DEEPSEEK_KEY not in result.stdout


@pytest.mark.parametrize(
    ("flag", "key"),
    [
        ("--kimi", "sk-" + "a1b2c3d4" * 4),
        ("--openrouter", "sk-or-v1-" + "0123456789abcdef" * 2),
    ],
)
def test_dry_run_inline_keys_for_other_api_key_providers(flag: str, key: str) -> None:
    result = _run("--dry-run", flag, key)
    assert result.returncode == 0, result.stderr
    assert key not in result.stdout
    assert key not in result.stderr


@pytest.mark.parametrize(
    ("flag", "key", "provider"),
    [
        ("--deepseek", _INLINE_DEEPSEEK_KEY, "deepseek"),
        ("--kimi", "sk-" + "a1b2c3d4" * 4, "kimi"),
        ("--openrouter", "sk-or-v1-" + "0123456789abcdef" * 2, "openrouter"),
    ],
)
def test_dry_run_inline_key_equals_form_matches_the_space_form(
    flag: str, key: str, provider: str
) -> None:
    """#1197: `--deepseek=<key>` launched plain Claude and forwarded the key to
    the harness as an unknown flag."""
    spaced = _run("--dry-run", flag, key, "-p", "hi")
    equals = _run("--dry-run", f"{flag}={key}", "-p", "hi")
    assert spaced.returncode == 0, spaced.stderr
    assert equals.returncode == 0, equals.stderr
    spaced_data = json.loads(spaced.stdout)
    equals_data = json.loads(equals.stdout)
    assert equals_data["model_provider"] == provider
    assert equals_data["model_selection"] == spaced_data["model_selection"]
    assert equals_data["command"][-2:] == ["-p", "hi"]
    assert all(key not in part for part in equals_data["command"])
    assert key not in equals.stdout
    assert key not in equals.stderr


_OPENROUTER_KEY = "sk-or-v1-" + "0123456789abcdef" * 2


def test_dry_run_shows_the_launch_context_record() -> None:
    """#1675: the dry run previews the record the launch would write."""
    result = _run("--dry-run", "--openrouter", _OPENROUTER_KEY, "-p", "hi")
    assert result.returncode == 0, result.stderr
    record = json.loads(result.stdout)["launch_context"]
    assert record["route"] == "direct"
    assert record["provider"] == "openrouter"
    assert record["harness"] == "claude"
    assert record["session"] is None
    assert record["max_context_tokens"]["source"] in {"catalog", "served", "unset"}
    assert _OPENROUTER_KEY not in json.dumps(record)


def test_dry_run_launch_context_reports_an_ambient_max_context() -> None:
    result = _run(
        "--dry-run",
        "--openrouter",
        _OPENROUTER_KEY,
        "-p",
        "hi",
        env_overrides={"CLAUDE_CODE_MAX_CONTEXT_TOKENS": "4242"},
    )
    assert result.returncode == 0, result.stderr
    record = json.loads(result.stdout)["launch_context"]
    assert record["max_context_tokens"] == {"value": 4242, "source": "ambient"}


def test_dry_run_launch_context_native_claude_is_unset() -> None:
    result = _run("--dry-run", "--claude", "-p", "hi")
    assert result.returncode == 0, result.stderr
    record = json.loads(result.stdout)["launch_context"]
    assert record["route"] == "native"
    assert record["max_context_tokens"] == {"value": None, "source": "unset"}


def test_dry_run_inline_key_equals_form_rejects_a_non_key_value() -> None:
    result = _run("--dry-run", "--deepseek=not-a-key", "-p", "hi")
    assert result.returncode == 2, result.stderr
    assert "--deepseek does not take a value" in result.stderr
    assert "not-a-key" not in result.stderr
    assert "not-a-key" not in result.stdout


def test_dry_run_openrouter_is_keyless_and_uses_stable_provider_identity() -> None:
    result = _run("--dry-run", "--openrouter", "-p", "hello")
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["backend"] == "claude"
    assert data["model_provider"] == "openrouter"
    assert data["effective_harness"] == "claude"
    assert data["model_selection"]["provider"] == "openrouter"
    assert data["model_selection"]["model"] == "openrouter-deepseek-flash"
    assert data["model_selection"]["wire_model"] == "deepseek/deepseek-v4.1-flash-1214"
    assert "sk-or-" not in result.stdout
    assert "sk-or-" not in result.stderr


def test_dry_run_exposes_the_failover_ladder() -> None:
    """Routing must be auditable without a paid request, and a ladder is
    routing: it decides which account serves the turn after the first declines.
    """
    result = _run(
        "--dry-run", "--unified", "--failover", "claude-opus-4-1,codex-terra", "-p", "hello"
    )
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["routing_mode"] == "unified"
    assert data["failover"] == "claude-opus-4-1,codex-terra"
    assert data["failover_allow_metered"] is False


def test_dry_run_accepts_a_kimi_rung_now_that_the_gateway_routes_kimi() -> None:
    """#937 Phase 4: Kimi has a unified route, so a `kimi-k3` rung parses.
    Before, it failed the launch as unroutable."""
    result = _run("--dry-run", "--unified", "--failover", "kimi-k3", "-p", "hello")
    assert result.returncode == 0, result.stderr
    assert json.loads(result.stdout)["failover"] == "kimi-k3"


def test_dry_run_kimi() -> None:
    result = _run("--dry-run", "--kimi", "-p", "hello")
    assert result.returncode == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["backend"] == "claude"
    assert data["model_provider"] == "kimi"
    assert data["effective_harness"] == "claude"
    assert data["provider_source"] == "cli"
    assert data["model_selection"]["provider"] == "kimi"
    assert data["model_selection"]["model"] == "kimi-k3"
    assert data["model_selection"]["wire_model"] == "kimi-k3[1m]"
    # #1097: direct-provider launches default to low effort on the session.
    assert data["model_selection"]["effort"] == "low"
    assert data["model_selection"]["context_window"] == "1m"
    # Same vault contract as DeepSeek: this isolated HOME has no Kimi key, so
    # any vault read or login prompt would hang or error instead.
    assert "sk-" not in result.stdout + result.stderr


def test_dry_run_kimi_rejects_codex_harness_and_conflicting_flags() -> None:
    result = _run("--dry-run", "--kimi", "--harness", "codex", "-p", "hello")
    assert result.returncode == 2
    assert "kimi" in result.stderr.lower()
    assert "cannot use the codex harness" in result.stderr.lower()
    for other in ("--claude", "--codex", "--deepseek", "--unified"):
        result = _run("--dry-run", "--kimi", other, "-p", "hello")
        assert result.returncode != 0, other
        assert result.stdout == "", other


def test_failover_on_a_direct_launch_warns_that_it_does_nothing() -> None:
    """A direct launch has no gateway to fail over inside; say so rather than
    silently accepting a flag that cannot take effect."""
    result = _run("--dry-run", "--claude", "--failover", "claude-opus-4-1", "-p", "hello")
    assert result.returncode == 0, result.stderr
    assert "--failover only applies to `--unified`" in result.stderr


def test_dry_run_openrouter_rejects_codex_harness() -> None:
    result = _run("--dry-run", "--openrouter", "--harness", "codex", "-p", "hello")
    assert result.returncode == 2
    output = (result.stdout or "") + (result.stderr or "")
    assert "openrouter" in output.lower()
    assert "cannot use the codex harness" in output.lower()


def test_dry_run_deepseek_rejects_codex_harness() -> None:
    result = _run("--dry-run", "--deepseek", "--harness", "codex", "-p", "hello")
    assert result.returncode == 2
    assert "deepseek" in result.stderr.lower()
    assert "cannot use the codex harness" in result.stderr.lower()


def test_dry_run_deepseek_rejects_model_override() -> None:
    result = _run("--dry-run", "--deepseek", "--model", "opus", "-p", "hello")
    assert result.returncode == 2
    # The provider resolver rejects a cross-provider model before bootstrap and
    # names both the offending model's provider and the requested one (#904).
    # Check the combined streams: running-process versions differ on whether a
    # diagnostic lands on stdout or stderr.
    output = (result.stdout or "") + (result.stderr or "")
    assert "opus" in output
    assert "deepseek" in output


def test_dry_run_deepseek_conflicts_with_claude_and_codex_flags() -> None:
    for other in ("--claude", "--codex"):
        result = _run("--dry-run", "--deepseek", other, "-p", "hello")
        assert result.returncode != 0
        assert result.stdout == ""
