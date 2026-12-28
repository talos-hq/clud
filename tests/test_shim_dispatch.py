"""Every clud alias fails open outside a valid session (#1546).

The shim list comes from `clud-shim --registry`, so a new registry row is
covered here without editing this file. Fake "real" binaries are the test
interpreter running a recorder script; PATH holds only the shim directory and
the fake's directory, so no test here can reach a system binary by accident.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import sys
from dataclasses import dataclass
from pathlib import Path

import pytest

from ci.ci_types import EnvDict
from ci.platforms import IS_WINDOWS
from tests import process
from tests.shim_env import registry, session_env, session_key_names

pytestmark = pytest.mark.skipif(IS_WINDOWS, reason="POSIX recorder scripts")


def _binary(name: str) -> Path:
    clud = os.environ.get("CLUD_TEST_BINARY")
    candidate = (
        Path(clud).with_name(name)
        if clud
        else Path(__file__).resolve().parents[1] / "target" / "debug" / name
    )
    assert candidate.is_file(), candidate
    return candidate


if IS_WINDOWS:
    SHIM = Path()
    REGISTRY: dict = {"shims": []}
else:
    SHIM = _binary("clud-shim")
    REGISTRY = registry(SHIM)
PASSTHROUGH = [spec["name"] for spec in REGISTRY["shims"] if spec["fallback"] == "Passthrough"]
NATIVE = [spec["name"] for spec in REGISTRY["shims"] if spec["fallback"] == "Native"]


def _recorder(path: Path, exit_code: int = 37) -> Path:
    """A fake real binary: logs argv and stdin, echoes to stdout, exits."""
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        f"#!{sys.executable}\n"
        "import json, os, sys\n"
        "data = sys.stdin.read()\n"
        "with open(os.environ['REAL_LOG'], 'w') as f:\n"
        "    json.dump({'argv0': sys.argv[0], 'argv': sys.argv[1:], 'stdin': data}, f)\n"
        "sys.stdout.write('real:' + data)\n"
        f"sys.exit({exit_code})\n",
        encoding="utf-8",
    )
    path.chmod(0o755)
    return path


@dataclass(frozen=True)
class _ShimWorld:
    shim: Path
    real: Path
    log: Path


@dataclass(frozen=True)
class _StaleSession:
    label: str
    env: EnvDict


def _base_env(tmp_path: Path, *dirs: Path) -> EnvDict:
    """Inherited env minus every session key: an empty clud session."""
    dropped = session_key_names(SHIM) | {"CLUD_RM_ROOTS"}
    env = EnvDict({k: v for k, v in os.environ.items() if k not in dropped})
    home = tmp_path / "home"
    home.mkdir(exist_ok=True)
    env.update(
        HOME=str(home),
        PATH=os.pathsep.join(str(d) for d in dirs),
        REAL_LOG=str(tmp_path / "real.json"),
    )
    return env


def _world(tmp_path: Path, name: str) -> _ShimWorld:
    shim_dir = tmp_path / "shim"
    shim_dir.mkdir(exist_ok=True)
    shim = shim_dir / name
    shutil.copy2(SHIM, shim)
    real = _recorder(tmp_path / "real" / name)
    return _ShimWorld(shim=shim, real=real, log=tmp_path / "real.json")


def _run(argv: list[str], env: dict[str, str], cwd: Path, stdin: str = ""):
    return process.run(
        argv, env=env, cwd=str(cwd), input=stdin, capture_output=True, text=True, timeout=30
    )


def test_registry_lists_every_alias_the_session_installs() -> None:
    names = {spec["name"] for spec in REGISTRY["shims"]}
    assert {"python", "python3", "gh", "git", "rm", "safe-rm"} <= names  # python-name-lint: allow
    assert "gh" in PASSTHROUGH
    assert "git" in PASSTHROUGH
    assert "info" in PASSTHROUGH
    assert "rm" in PASSTHROUGH
    assert "safe-rm" in NATIVE
    assert "safe-mktemp" in NATIVE


def test_info_snapshot_requires_a_session_and_no_arguments(tmp_path: Path) -> None:
    world = _world(tmp_path, "info")
    env = _base_env(tmp_path, world.shim.parent, world.real.parent)
    assert _run(["info"], env, tmp_path).returncode == 37
    env.update(session_env(SHIM, world.shim.parent))
    assert _run(["info", "coreutils"], env, tmp_path).returncode == 37
    result = _run(["info"], env, tmp_path)
    assert result.returncode == 0, result
    assert re.search(r"CPU: .+ \(\d+ logical CPUs\), [\d.]+% load", result.stdout)
    assert re.search(
        r"Memory: [\d.]+ GiB total, [\d.]+ GiB allocated, [\d.]+ GiB available",
        result.stdout,
    )
    assert "Overcommitted:" in result.stdout
    assert "GPU: unavailable (VRAM unavailable)" in result.stdout
    assert "Disk /:" in result.stdout
    for session in _stale_sessions(tmp_path, world.shim):
        stale = _base_env(tmp_path, world.shim.parent, world.real.parent) | session.env
        assert _run(["info"], stale, tmp_path).returncode == 37


@pytest.mark.parametrize("name", PASSTHROUGH)
def test_empty_session_passes_through_with_argv_stdio_and_exit(tmp_path: Path, name: str) -> None:
    world = _world(tmp_path, name)
    env = _base_env(tmp_path, world.shim.parent, world.real.parent)
    args = ["-f", "a b", str(tmp_path / "operand")]
    result = _run([str(world.shim), *args], env, tmp_path, stdin="piped input")
    assert result.returncode == 37, result
    assert result.stdout == "real:piped input"
    assert len(result.stderr.splitlines()) <= 1, result.stderr
    record = json.loads(world.log.read_text(encoding="utf-8"))
    assert record["argv"] == args, "argv reaches the real binary unmodified"
    assert record["stdin"] == "piped input"
    assert Path(record["argv0"]).name == name


def _stale_sessions(tmp_path: Path, shim: Path) -> list[_StaleSession]:
    valid = session_env(SHIM, shim.parent)
    abi_key = REGISTRY["abi_key"]
    copy = tmp_path / "copy" / shim.name
    copy.parent.mkdir(exist_ok=True)
    shutil.copy2(SHIM, copy)
    stale: list[_StaleSession] = [
        _StaleSession(
            "older clud (no stamp)", EnvDict({k: v for k, v in valid.items() if k != abi_key})
        ),
        _StaleSession("other ABI", EnvDict({**valid, abi_key: "0"})),
    ]
    targets = {
        "target deleted": str(tmp_path / "deleted"),
        "target in shim dir": str(shim),
        "target is a shim copy": str(copy),
    }
    for spec in REGISTRY["shims"]:
        if spec["name"] != shim.name:
            continue
        for key in spec["session_keys"]:
            if key.endswith("_TARGET"):
                for label, target in targets.items():
                    stale.append(_StaleSession(label, EnvDict({**valid, key: target})))
    if shim.name in {"rm", "info"}:
        stale.append(
            _StaleSession(
                "alias dir gone",
                EnvDict({**valid, REGISTRY["session_dir_key"]: str(tmp_path / "gone")}),
            )
        )
    return stale


@pytest.mark.parametrize("name", PASSTHROUGH)
def test_stale_session_passes_through(tmp_path: Path, name: str) -> None:
    world = _world(tmp_path, name)
    assert world.real.is_file()
    for session in _stale_sessions(tmp_path, world.shim):
        if world.log.exists():
            world.log.unlink()
        env = _base_env(tmp_path, world.shim.parent, world.real.parent) | session.env
        result = _run([str(world.shim), "x"], env, tmp_path)
        assert result.returncode == 37, (session.label, result)
        assert json.loads(world.log.read_text(encoding="utf-8"))["argv"] == ["x"], session.label


@pytest.mark.parametrize("name", PASSTHROUGH)
def test_shim_alone_on_path_is_command_not_found_not_recursion(tmp_path: Path, name: str) -> None:
    world = _world(tmp_path, name)
    second = tmp_path / "second"
    second.mkdir()
    shutil.copy2(SHIM, second / name)
    env = _base_env(tmp_path, world.shim.parent, second)
    result = _run([str(world.shim), "x"], env, tmp_path)
    assert result.returncode == 127, result
    assert len(result.stderr.splitlines()) == 1, result.stderr
    assert "command not found" in result.stderr


@pytest.mark.parametrize("name", NATIVE)
def test_native_shim_runs_its_native_mode_outside_a_session(tmp_path: Path, name: str) -> None:
    world = _world(tmp_path, name)
    work = tmp_path / "work"
    work.mkdir()
    victim = work / "victim.txt"
    victim.write_text("keep", encoding="utf-8")
    env = _base_env(tmp_path, world.shim.parent)
    env.pop("CLUD_SESSION_ID", None)
    env.pop("CLAUDE_CODE_SESSION_ID", None)
    if name == "safe-mktemp":
        # No session id: the ledger is per session, so nothing is created.
        result = _run([str(world.shim), str(work / "scratch")], env, work)
        assert result.returncode == 2, result
        assert "session id" in result.stderr
        assert not (work / "scratch").exists()
    else:
        result = _run([str(world.shim), "--dry-run", str(victim)], env, work)
        assert result.returncode == 0, result
    assert victim.exists()
    assert not world.log.exists(), "a native shim never relays"


def test_version_skew_session_resolves_real_binaries_after_new_aliases_land(
    tmp_path: Path,
) -> None:
    """A 2.8.14-style session env meets aliases installed by a newer clud."""
    shim_dir = tmp_path / "shim"
    shim_dir.mkdir()
    real_dir = tmp_path / "real"
    for name in PASSTHROUGH:
        _recorder(real_dir / name)
    old_session = _base_env(tmp_path, shim_dir, real_dir) | {
        REGISTRY["session_dir_key"]: str(shim_dir)
    }
    for name in PASSTHROUGH:  # the newer clud installs its aliases
        shutil.copy2(SHIM, shim_dir / name)
    log = tmp_path / "real.json"
    for name in PASSTHROUGH:
        result = _run([str(shim_dir / name), "--version"], old_session, tmp_path)
        assert result.returncode == 37, (name, result)
        assert json.loads(log.read_text(encoding="utf-8"))["argv"] == ["--version"], name


def test_git_credential_helper_reaches_real_gh_without_askpass(tmp_path: Path) -> None:
    """#1546's repro: `!gh auth git-credential` with gh's session keys removed."""
    git = shutil.which("git")
    if git is None:
        pytest.skip("git is not installed")
    shim_dir = tmp_path / "shim"
    shim_dir.mkdir()
    shutil.copy2(SHIM, shim_dir / "gh")
    real_gh = tmp_path / "real" / "gh"
    real_gh.parent.mkdir()
    real_gh.write_text(
        f"#!{sys.executable}\n"
        "import sys\n"
        "if sys.argv[1:] == ['auth', 'git-credential', 'get']:\n"
        "    sys.stdin.read()\n"
        "    print('protocol=https\\nhost=github.com')\n"
        "    print('username=x-access-token\\npassword=fixture-token')\n"
        "    sys.exit(0)\n"
        "sys.exit(1)\n",
        encoding="utf-8",
    )
    real_gh.chmod(0o755)
    askpass_log = tmp_path / "askpass.log"
    askpass = tmp_path / "askpass"
    askpass.write_text(
        f"#!{sys.executable}\nopen({str(askpass_log)!r}, 'a').write('called\\n')\nprint('bad')\n",
        encoding="utf-8",
    )
    askpass.chmod(0o755)
    env = _base_env(tmp_path, shim_dir, real_gh.parent, Path(git).parent)
    # A session from before the gh alias existed: the dir is on PATH, no gh keys.
    env[REGISTRY["session_dir_key"]] = str(shim_dir)
    env.update(
        GIT_CONFIG_NOSYSTEM="1",
        GIT_CONFIG_GLOBAL=str(tmp_path / "gitconfig"),
        GIT_ASKPASS=str(askpass),
        SSH_ASKPASS=str(askpass),
        GIT_TERMINAL_PROMPT="0",
    )
    result = _run(
        [
            git,
            "-c",
            "credential.helper=",
            "-c",
            "credential.helper=!gh auth git-credential",
            "credential",
            "fill",
        ],
        env,
        tmp_path,
        stdin="protocol=https\nhost=github.com\n\n",
    )
    assert result.returncode == 0, result
    assert "password=fixture-token" in result.stdout
    assert not askpass_log.exists(), "the credential helper answered; askpass never ran"
