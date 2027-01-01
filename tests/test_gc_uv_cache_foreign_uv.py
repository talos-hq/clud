"""A `uv` that works on another cache does not stop clud's uv-cache prune."""

from __future__ import annotations

import os
import sys
import time
from pathlib import Path

import pytest

from ci.ci_types import EnvDict
from ci.platforms import IS_WINDOWS
from src.clud import _env as clud_env
from tests import process
from tests._timeouts import scaled


def _clud() -> str:
    candidate = clud_env.snapshot().get("CLUD_TEST_BINARY")
    if not candidate or not Path(candidate).is_file():
        pytest.skip("compiled clud bundle is required")
    return candidate


def _env(home: Path, state: Path) -> EnvDict:
    env = EnvDict(clud_env.snapshot())
    env.pop("UV_CACHE_DIR", None)
    env.update(
        HOME=str(home),
        XDG_CACHE_HOME=str(home / ".cache"),
        XDG_STATE_HOME=str(home / ".local" / "state"),
        CLUD_HOOK_HOME=str(home),
        CLUD_DAEMON_STATE_DIR=str(state),
        CLUD_DATA_DB=str(state / "data.redb"),
        CLUD_NO_UNLOCK="1",
        CLUD_SERVER_SETTINGS="0",
    )
    return env


@pytest.mark.skipif(IS_WINDOWS, reason="the stand-in uv is a symlink named `uv`")
def test_a_foreign_uv_running_meanwhile_does_not_stop_the_prune(tmp_path: Path) -> None:
    clud = _clud()
    home = tmp_path / "home"
    stale = home / ".clud" / "cache" / "uv" / "environments-v2" / "stale-env"
    stale.mkdir(parents=True)
    (stale / "pyvenv.cfg").write_text("stale\n", encoding="utf-8")
    old = time.time() - 8 * 24 * 60 * 60
    os.utime(stale, (old, old))

    # A new, childless process named `uv` with its own default cache.
    neighbour = tmp_path / "neighbour"
    (neighbour / ".cache" / "uv").mkdir(parents=True)
    fake_uv = neighbour / "uv"
    fake_uv.symlink_to(Path(sys.executable).resolve())
    ready = neighbour / "ready"
    child = process.Popen(
        [
            str(fake_uv),
            "-c",
            f"import pathlib, time; pathlib.Path({str(ready)!r}).touch(); time.sleep(600)",
        ],
        env=clud_env.child_env(_env(neighbour, tmp_path / "neighbour-state")),
    )
    try:
        budget = scaled(60)
        assert budget is not None
        deadline = time.monotonic() + budget
        while not ready.exists() and time.monotonic() < deadline:
            time.sleep(0.05)
        assert ready.exists(), "the stand-in uv did not start"

        # Other tests' real uv processes may be starting too, and one whose
        # cache does not exist yet rightly blocks: ask again until it is gone.
        # The stand-in stays, so a prune that counted it would never succeed.
        while True:
            result = process.run(
                [clud, "gc", "prune", "--kind", "uv-cache"],
                capture_output=True,
                text=True,
                timeout=60,
                env=clud_env.child_env(_env(home, tmp_path / "state")),
            )
            assert result.returncode == 0, result.stderr
            if not stale.exists() or time.monotonic() >= deadline:
                break
            time.sleep(0.5)
        assert not stale.exists(), result.stdout
        assert child.poll() is None, "the stand-in uv left during the prune"
    finally:
        child.kill()
