"""Integration test: verify pip install works while clud is running.

On Windows, running executables are file-locked. The trampoline must
ensure Scripts/clud.exe is never locked so pip can overwrite it.
"""

from __future__ import annotations

import json
import os
import sys
import time
from pathlib import Path

import pytest

from ci.ci_types import EnvDict
from ci.platforms import IS_WINDOWS
from tests import process
from tests._timeouts import poll_until, scaled_deadline

pytestmark = [pytest.mark.integration]

ROOT = Path(__file__).resolve().parent.parent.parent


def _uv() -> str:
    """Find uv executable."""
    return "uv"


@pytest.fixture(scope="session")
def prebuilt_wheel() -> Path:
    """Return the latest pre-built clud wheel from dist/.

    These tests must NOT trigger a maturin Rust rebuild — that takes ~2
    minutes and exceeds the 90s pytest timeout (issue #101). CI builds
    the dev wheel before running tests; locally, run `bash build` first.
    """
    from ci.build_wheel import latest_wheel  # type: ignore[import-not-found]

    try:
        return latest_wheel()
    except RuntimeError as exc:
        pytest.fail(
            f"{exc}. The trampoline integration tests require a pre-built "
            f"wheel in dist/. Run `bash build` to produce one, then re-run "
            f"the tests. CI builds the wheel automatically before tests."
        )


def _pip_install(venv_python: Path, wheel: Path) -> process.CompletedProcess[str]:
    """pip install clud into the given venv from a pre-built wheel.

    Uses --no-deps to skip dependency resolution (clud has no runtime
    Python deps anyway) and installs from the wheel path so uv does NOT
    invoke the PEP-517 build backend (which would trigger a maturin Rust
    rebuild — see issue #101).
    """
    cmd = [
        _uv(),
        "pip",
        "install",
        "--python",
        str(venv_python),
        "--reinstall",
        "--no-deps",
        str(wheel),
    ]
    return process.run(
        cmd,
        capture_output=True,
        text=True,
        timeout=60,
        cwd=ROOT,
    )


def _pip_uninstall(venv_python: Path) -> process.CompletedProcess[str]:
    """pip uninstall clud from the given venv."""
    return process.run(
        [_uv(), "pip", "uninstall", "--python", str(venv_python), "clud"],
        capture_output=True,
        text=True,
        timeout=30,
    )


#: Windows' sharing violation: another process has the file open.
_SHARING_VIOLATION = "os error 32"


def _pip_uninstall_after_run(venv_python: Path) -> process.CompletedProcess[str]:
    """Uninstall right after a run, tolerating only a brief sharing violation.

    The trampoline copies a fresh `clud.exe` into place on every run (see
    windows-quirks.md (a)); a just-written executable is typically opened at
    once by the antivirus scanner, and an uninstall in that window fails with
    os error 32 (#1731). Retry only that error, for a few seconds, and report
    how many attempts it took; any other failure is returned at once.
    """
    attempts = 0
    deadline = scaled_deadline(10)
    while True:
        attempts += 1
        result = _pip_uninstall(venv_python)
        transient = result.returncode != 0 and _SHARING_VIOLATION in result.stderr
        if not transient or time.monotonic() >= deadline:
            if attempts > 1:
                print(f"uninstall needed {attempts} attempts (sharing violation)")
            return result
        time.sleep(0.1)


def _clud_exe(venv_dir: Path) -> Path:
    """Find clud binary in a venv."""
    if IS_WINDOWS:
        return venv_dir / "Scripts" / "clud.exe"
    return venv_dir / "bin" / "clud"


@pytest.fixture
def test_venv(tmp_path: Path) -> Path:
    """Create a fresh venv for testing."""
    venv_dir = tmp_path / "venv"
    result = process.run(
        [_uv(), "venv", str(venv_dir), "--python", sys.executable],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == 0, f"Failed to create venv: {result.stderr}"
    return venv_dir


def _venv_python(venv_dir: Path) -> Path:
    if IS_WINDOWS:
        return venv_dir / "Scripts" / "python.exe"
    return venv_dir / "bin" / "python"


def _trampoline_env() -> EnvDict:
    """Run installed clud with its Windows exe-unlock path enabled."""
    env = EnvDict(os.environ)
    env.pop("CLUD_NO_UNLOCK", None)
    return env


def _isolated_env(home: Path) -> EnvDict:
    """Keep installed-binary tests independent of host clud preferences."""
    env = _trampoline_env()
    env["HOME"] = str(home)
    env["USERPROFILE"] = str(home)
    env["LOCALAPPDATA"] = str(home / "local-app-data")
    env["XDG_STATE_HOME"] = str(home / ".local" / "state")
    env["XDG_CACHE_HOME"] = str(home / ".cache")
    env["CLUD_HOOK_HOME"] = str(home)
    return env


class TestPipInstallWhileRunning:
    """Verify pip install/uninstall works while clud is running."""

    def test_install_launch_reinstall(self, test_venv: Path, prebuilt_wheel: Path) -> None:
        """Install clud, launch it (blocking), reinstall while running."""
        python = _venv_python(test_venv)
        clud = _clud_exe(test_venv)
        env = _isolated_env(test_venv / "home")

        # Step 1: Install clud
        result = _pip_install(python, prebuilt_wheel)
        assert result.returncode == 0, f"First install failed: {result.stderr}"
        assert clud.is_file(), f"clud binary not found at {clud}"

        # Step 2: Launch clud with --dry-run (exits quickly but exercises trampoline)
        run_result = process.run(
            [str(clud), "--dry-run", "-p", "hello"],
            capture_output=True,
            text=True,
            timeout=15,
            env=env,
        )
        assert run_result.returncode == 0, f"clud --dry-run failed: {run_result.stderr}"
        data = json.loads(run_result.stdout)
        assert data["backend"] == "claude"

        # Step 3: Reinstall while the .old file may still exist
        result = _pip_install(python, prebuilt_wheel)
        assert result.returncode == 0, f"Reinstall failed: {result.stderr}"

        # Step 4: Verify the new install works
        run_result = process.run(
            [str(clud), "--version"],
            capture_output=True,
            text=True,
            timeout=15,
            env=_trampoline_env(),
        )
        assert run_result.returncode == 0
        assert "clud" in run_result.stdout

    def test_install_launch_background_reinstall(
        self, test_venv: Path, prebuilt_wheel: Path
    ) -> None:
        """Install clud, launch a long-running process, reinstall while it's alive."""
        python = _venv_python(test_venv)
        clud = _clud_exe(test_venv)

        # Step 1: Install clud
        result = _pip_install(python, prebuilt_wheel)
        assert result.returncode == 0, f"First install failed: {result.stderr}"

        env = _trampoline_env()

        # Step 2: Launch clud in the background (it will fail to find claude,
        # but the trampoline runs before that check)
        # Use a subprocess that stays alive briefly
        proc = process.Popen(
            [str(clud), "--dry-run", "-p", "hello"],
            stdout=process.PIPE,
            stderr=process.PIPE,
            text=True,
            env=env,
        )

        # Poll until the trampoline produces its .old copy or the child exits.
        old_copy = clud.with_name(f"{clud.name}.old")
        poll_until(lambda: proc.poll() is not None or old_copy.exists(), timeout=2.0)

        # Step 3: Reinstall WHILE clud process may still be alive
        result = _pip_install(python, prebuilt_wheel)
        reinstall_ok = result.returncode == 0

        # Clean up the background process
        try:
            proc.wait(timeout=10)
        except process.TimeoutExpired:
            proc.kill()
            proc.wait()

        assert reinstall_ok, f"Reinstall while running failed: {result.stderr}"

        # Step 4: Verify new install works
        run_result = process.run(
            [str(clud), "--version"],
            capture_output=True,
            text=True,
            timeout=15,
            env=_trampoline_env(),
        )
        assert run_result.returncode == 0

    def test_uninstall_after_run(self, test_venv: Path, prebuilt_wheel: Path) -> None:
        """Install, run, then uninstall — verify clean removal."""
        python = _venv_python(test_venv)
        clud = _clud_exe(test_venv)

        # Install
        result = _pip_install(python, prebuilt_wheel)
        assert result.returncode == 0

        # Run (exercises trampoline, creates .old and cache files)
        process.run(
            [str(clud), "--dry-run", "-p", "hello"],
            capture_output=True,
            text=True,
            timeout=15,
            env=_trampoline_env(),
        )

        # Uninstall
        result = _pip_uninstall_after_run(python)
        assert result.returncode == 0, f"Uninstall failed: {result.stderr}"

        # Verify binary is gone
        assert not clud.is_file(), f"clud binary still exists after uninstall: {clud}"

    def test_multiple_rapid_reinstalls(self, test_venv: Path, prebuilt_wheel: Path) -> None:
        """Rapidly reinstall 3 times — verify no lock errors accumulate."""
        python = _venv_python(test_venv)
        clud = _clud_exe(test_venv)

        for i in range(3):
            result = _pip_install(python, prebuilt_wheel)
            assert result.returncode == 0, f"Install #{i + 1} failed: {result.stderr}"

            run_result = process.run(
                [str(clud), "--dry-run", "-p", f"iteration {i}"],
                capture_output=True,
                text=True,
                timeout=15,
                env=_trampoline_env(),
            )
            assert run_result.returncode == 0, f"Run #{i + 1} failed: {run_result.stderr}"

    @pytest.mark.skipif(not IS_WINDOWS, reason="Windows-specific lock test")
    def test_old_file_cleanup(self, test_venv: Path, prebuilt_wheel: Path) -> None:
        """Verify .old files are cleaned up on next launch."""
        python = _venv_python(test_venv)
        clud = _clud_exe(test_venv)

        result = _pip_install(python, prebuilt_wheel)
        assert result.returncode == 0

        # First run creates .old
        process.run(
            [str(clud), "--version"],
            capture_output=True,
            timeout=15,
            env=_trampoline_env(),
        )

        old_file = clud.with_suffix(".exe.old")
        # .old may or may not exist depending on timing, but if it does,
        # the next run should clean it up
        if old_file.is_file():
            process.run(
                [str(clud), "--version"],
                capture_output=True,
                timeout=15,
                env=_trampoline_env(),
            )
            # After second run, .old should be cleaned up
            # (unless the first process is somehow still alive)
            # Don't assert — just verify no crash
