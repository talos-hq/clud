"""Hand the packed test bundle in bundle-archive/ to the Forge artifact cache.

Used by `_build-target.yml`. The inline unit suite and this upload are the two
long tails of the build job and do not depend on each other:

* ``start`` (Linux) uploads in a detached child, beside the unit suite.
* ``finish`` collects that child's log and result, or uploads right here when
  ``STARTED_PID`` is empty. It writes ``uploaded=true|false``; on ``false`` the
  workflow falls back to GitHub Artifacts. No archive at all fails the step.
"""

from __future__ import annotations

import argparse
import os
import sys
import time
import traceback
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

from ci import process
from src.clud import _env as clud_env

ARCHIVE_DIR = Path("bundle-archive")
TRANSFER = Path(".github/scripts/forge_artifact_transfer.py")
LOG_NAME = "bundle-upload.log"
RC_NAME = "bundle-upload.rc"
TRANSFER_TIMEOUT_SECONDS = 3600


def archives() -> list[str]:
    if not ARCHIVE_DIR.is_dir():
        return []
    return sorted(p.name for p in ARCHIVE_DIR.iterdir() if not p.name.startswith("."))


def transfer_argv(env: Mapping[str, str], names: list[str]) -> list[str]:
    key = f"clud/{env['GITHUB_RUN_ID']}/{env['GITHUB_RUN_ATTEMPT']}/bundle-{env['TARGET']}.tar"
    return [
        sys.executable,
        str(TRANSFER),
        "handoff",
        "--oidc",
        "--cache-url",
        "https://artifacts.forge-ci.com",
        "--key",
        key,
        "--base-dir",
        str(ARCHIVE_DIR),
        *[arg for name in names for arg in ("--path", name)],
        "--compress",
        "auto",
        "--ttl-secs",
        "21600",
        "--fallback-direct",
    ]


def upload(env: Mapping[str, str]) -> int:
    names = archives()
    if not names:
        print(f"::error::No bundle archive files found in {ARCHIVE_DIR}/", flush=True)
        return 1
    return process.run(transfer_argv(env, names), timeout=TRANSFER_TIMEOUT_SECONDS).returncode


def _append_output(env: Mapping[str, str], line: str) -> None:
    with open(env["GITHUB_OUTPUT"], "a", encoding="utf-8") as handle:
        handle.write(line + "\n")


def _detached_upload(env: Mapping[str, str], log: Path, rc_file: Path) -> None:
    """Body of the forked child. Never returns."""
    rc = 1
    try:
        os.setsid()
        # The step ends only once nothing holds its stdio, so drop all three.
        stdin = os.open(os.devnull, os.O_RDONLY)
        output = os.open(log, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        os.dup2(stdin, 0)
        os.dup2(output, 1)
        os.dup2(output, 2)
        try:
            rc = upload(env)
        except Exception:
            traceback.print_exc()
        sys.stdout.flush()
        sys.stderr.flush()
    finally:
        # Rename, so `finish` never reads a half-written result.
        partial = rc_file.with_suffix(".tmp")
        partial.write_text(f"{rc}\n", encoding="utf-8")
        partial.replace(rc_file)
        os._exit(0)


def start(env: Mapping[str, str]) -> int:
    temp = Path(env["RUNNER_TEMP"])
    log, rc_file = temp / LOG_NAME, temp / RC_NAME
    rc_file.unlink(missing_ok=True)
    log.write_bytes(b"")
    sys.stdout.flush()
    sys.stderr.flush()
    pid = os.fork()
    if pid == 0:
        _detached_upload(env, log, rc_file)
    _append_output(env, f"pid={pid}")
    return 0


def _alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


def _collect(env: Mapping[str, str], pid: int, poll_seconds: float = 1.0) -> int:
    """Stream the detached upload's log until it finishes; return its result."""
    temp = Path(env["RUNNER_TEMP"])
    log, rc_file = temp / LOG_NAME, temp / RC_NAME
    with open(log, "rb") as handle:
        while True:
            done = rc_file.exists() or not _alive(pid)
            chunk = handle.read()
            if chunk:
                print(chunk.decode("utf-8", errors="replace"), end="", flush=True)
            if done:
                break
            time.sleep(poll_seconds)
    try:
        return int(rc_file.read_text(encoding="utf-8").strip())
    except (OSError, ValueError):
        return 1


def finish(env: Mapping[str, str]) -> int:
    if not archives():
        print(f"::error::No bundle archive files found in {ARCHIVE_DIR}/")
        return 1
    started = env.get("STARTED_PID", "")
    rc = _collect(env, int(started)) if started else upload(env)
    if rc != 0:
        print(
            "::warning::Forge artifact cache upload failed; falling back to actions/upload-artifact"
        )
    _append_output(env, f"uploaded={'true' if rc == 0 else 'false'}")
    return 0


class HandoffStep(Enum):
    START = "start"
    FINISH = "finish"


@dataclass(frozen=True)
class HandoffArgs:
    step: HandoffStep


def parse_handoff_args(argv: list[str] | None) -> HandoffArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=[step.value for step in HandoffStep])
    args = parser.parse_args(argv)
    return HandoffArgs(step=HandoffStep(args.action))


def main(argv: list[str] | None = None) -> int:
    step = parse_handoff_args(argv).step
    env = clud_env.snapshot()
    return start(env) if step is HandoffStep.START else finish(env)


if __name__ == "__main__":
    raise SystemExit(main())
