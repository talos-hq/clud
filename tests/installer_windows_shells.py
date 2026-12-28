"""Verify persisted installer activation through each supported Windows shell."""

from __future__ import annotations

import json
import shutil
from dataclasses import dataclass
from pathlib import Path, PureWindowsPath

from ci.ci_types import EnvDict, StrMap
from tests.process import CREATE_NEW_CONSOLE, TimeoutExpired
from tests.process import run as run_process


@dataclass(frozen=True)
class WindowsShellCommand:
    shell: str
    argv: list[str]


def git_bash_executable(git: Path) -> Path:
    """Resolve Bash within the Git installation, including bundled toolchains."""
    root = git.parent.parent
    bash = root / "bin" / "bash.exe"
    if not bash.is_file() and git.parent.name.casefold() == "bin":
        if root.name.casefold() in {"mingw32", "mingw64", "ucrt64", "clangarm64", "usr"}:
            bash = root.parent / "bin" / "bash.exe"
    assert bash.is_file(), f"Git Bash is missing beside {git}: {bash}"
    return bash


def windows_shell_commands() -> list[WindowsShellCommand]:
    """Resolve shell executables before replacing the inherited runner PATH."""
    resolved: dict[str, str] = {}
    for name in ("powershell.exe", "pwsh.exe", "cmd.exe"):
        executable = shutil.which(name)
        assert executable, f"required installer acceptance shell is missing: {name}"
        resolved[name] = executable
    git = shutil.which("git.exe")
    assert git, "Git for Windows is required for Git Bash installer acceptance"
    bash = git_bash_executable(Path(git))
    powershell_lookup = (
        "$ErrorActionPreference='Stop'; "
        "[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); "
        "[Console]::Error.WriteLine('installer shell probe: PowerShell started'); "
        "$c=Get-Command clud -CommandType Application -ErrorAction Stop; "
        "[Console]::Error.WriteLine('installer shell probe: clud resolved'); "
        "Write-Output $c.Source; & $c.Source --version; exit $LASTEXITCODE"
    )
    return [
        WindowsShellCommand(
            "powershell-5.1",
            [
                resolved["powershell.exe"],
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                powershell_lookup,
            ],
        ),
        WindowsShellCommand(
            "powershell-7",
            [
                resolved["pwsh.exe"],
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                powershell_lookup,
            ],
        ),
        WindowsShellCommand(
            "cmd",
            [
                resolved["cmd.exe"],
                "/d",
                "/c",
                "chcp 65001 >nul && where.exe clud && clud --version",
            ],
        ),
        WindowsShellCommand(
            "git-bash",
            [
                str(bash),
                "--login",
                "-c",
                'cygpath -w "$(command -v clud)"; clud --version',
            ],
        ),
    ]


def persisted_windows_environment(env: dict[str, str]) -> EnvDict:
    """Read registry PATH once, without nesting one tested shell inside another."""
    launcher = shutil.which("pwsh.exe")
    assert launcher, "PowerShell 7 is required for installer acceptance"
    script = (
        "$ErrorActionPreference='Stop'; "
        "[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); "
        '$m=[Environment]::GetEnvironmentVariable("Path","Machine"); '
        '$u=[Environment]::GetEnvironmentVariable("Path","User"); '
        '[Environment]::ExpandEnvironmentVariables("$m;$u") | ConvertTo-Json -Compress'
    )
    result = run_process(
        [launcher, "-NoProfile", "-NonInteractive", "-Command", script],
        env=env,
        capture_output=True,
        timeout=30,
        check=False,
    )
    assert result.returncode == 0, result.stderr.decode(errors="replace")
    path = json.loads(result.stdout.decode("utf-8-sig"))
    assert isinstance(path, str), path
    assert path, path
    fresh = EnvDict({key: value for key, value in env.items() if key.upper() != "PATH"})
    fresh["PATH"] = path
    return fresh


def assert_windows_shell_activation(env: dict[str, str], destination: Path, version: str) -> StrMap:
    """Launch each shell directly with independently reconstructed registry PATH."""
    commands = windows_shell_commands()
    fresh = persisted_windows_environment(env)
    evidence = StrMap()
    for item in commands:
        shell = item.shell
        command = item.argv
        # Fresh Windows PowerShell 5.1 intermittently exceeds 30 seconds on
        # the native ARM runner. Keep a bounded cold-start allowance without
        # retries or relaxing the exact path/version assertions below.
        timeout = 90 if shell == "powershell-5.1" else 30
        try:
            result = run_process(
                command,
                env=fresh,
                capture_output=True,
                timeout=timeout,
                check=False,
                # Keep cmd's explicit UTF-8 code page local to its own console.
                creationflags=CREATE_NEW_CONSOLE if shell == "cmd" else 0,
            )
        except TimeoutExpired as exc:
            raise AssertionError(
                f"{shell} activation exceeded {timeout}s; "
                f"stdout={exc.stdout!r}; stderr={exc.stderr!r}"
            ) from exc
        assert result.returncode == 0, (shell, result.stderr.decode(errors="replace"))
        lines = result.stdout.decode("utf-8-sig").strip().splitlines()
        assert len(lines) >= 2, (shell, lines)
        if shell != "cmd":
            assert len(lines) == 2, (shell, lines)
        assert PureWindowsPath(lines[0]) == PureWindowsPath(destination), (shell, lines)
        assert lines[-1] == f"clud {version}", (shell, lines)
        evidence[shell] = lines[0]
    return evidence
