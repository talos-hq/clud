"""Exercise the PR watcher with a fake ghd on PATH."""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path

import pytest

from ci.platforms import IS_WINDOWS
from tests import process

SCRIPT = (
    Path(__file__).resolve().parents[1] / "crates/clud-bin/assets/tools/github/pr_merge_watch.py"
)
pytestmark = pytest.mark.skipif(IS_WINDOWS, reason="POSIX launcher fixtures")


def _fake(path: Path, body: str) -> None:
    path.write_text(f"#!/bin/sh\n{body}\n", encoding="utf-8")
    path.chmod(0o755)


@pytest.mark.parametrize(
    ("version", "code", "payload", "expected", "reason"),
    [
        ("0.3.0", 0, {"outcome": "checks_passed"}, 0, "checks_passed"),
        ("0.3.0", 0, {"outcome": "merged"}, 0, "merged"),
        ("0.3.1", 3, {"outcome": "queued"}, 11, "queued"),
        ("0.3.0", 4, {"outcome": "timeout"}, 4, "timeout"),
        (
            "0.3.0",
            10,
            {
                "outcome": "check_failed",
                "failing_checks": [
                    {"name": "build", "url": "https://github.com/o/r/actions/runs/1"},
                ],
            },
            1,
            "check_failed",
        ),
        ("0.3.0", 10, {"outcome": "dequeued"}, 13, "dequeued"),
        ("0.3.0", 10, {"outcome": "closed"}, 3, "closed"),
        ("0.3.0", 11, {"reason": "github_not_found"}, 10, None),
        ("0.3.0", 11, {"reason": "unknown"}, 10, "github_unreachable"),
        ("0.3.0", 12, {"reason": "github_auth_required"}, 10, None),
        ("0.3.0", 12, {"reason": "unknown"}, 10, "github_unreachable"),
        ("0.2.9", 0, {"outcome": "checks_passed"}, 10, None),
        ("0.3.0-rc.1", 0, {"outcome": "checks_passed"}, 10, None),
        (None, 0, {"outcome": "checks_passed"}, 10, None),
    ],
)
def test_ghd_outcomes(
    tmp_path: Path,
    version: str | None,
    code: int,
    payload: dict,
    expected: int,
    reason: str | None,
) -> None:
    _fake(tmp_path / "gh", 'printf "%s\\n" "$@" >> "$HOME/legacy"; exit 1')
    if version is not None:
        _fake(
            tmp_path / "ghd",
            f"""
if [ "$1" = --version ]; then
    printf '%s\\n' 'ghd {version} (linux)'
    exit 0
fi
printf '%s\\n' "$@" > "$HOME/ghd-args"
printf '%s\\n' '{json.dumps(payload)}'
exit {code}
""",
        )
    env = os.environ | {
        "HOME": str(tmp_path),
        "PATH": str(tmp_path),
        "CLUD_GH_BACKEND": "ghd",
    }
    result = process.run(
        [sys.executable, str(SCRIPT), "9", "--repo", "o/r", "--timeout", "1", "--interval", "0"],
        env=env,
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert result.returncode == expected, result
    records = next(tmp_path.glob(".clud/logs/pr-merge-watch/*/*.jsonl"))
    exit_event = json.loads(records.read_text(encoding="utf-8").splitlines()[-1])
    assert exit_event["event"] == "EXIT"
    assert exit_event["code"] == expected
    if version in {"0.3.0", "0.3.1"}:
        assert (tmp_path / "ghd-args").read_text().splitlines() == [
            "pr-wait",
            "o/r#9",
            "--timeout",
            "1",
        ]
    else:
        assert not (tmp_path / "ghd-args").exists()
    assert (tmp_path / "legacy").exists() == (reason is None)
    if reason is not None:
        assert exit_event["reason"] == reason
        if payload.get("failing_checks"):
            failure = payload["failing_checks"][0]
            assert failure["name"] in result.stdout
            assert failure["url"] in result.stdout


def test_ghd_child_deadline(tmp_path: Path) -> None:
    _fake(
        tmp_path / "ghd",
        f"""
if [ "$1" = --version ]; then
    echo 'ghd 0.3.0'
    exit 0
fi
exec '{sys.executable}' -c 'from threading import Event; Event().wait(30)'
""",
    )
    env = os.environ | {
        "HOME": str(tmp_path),
        "PATH": str(tmp_path),
        "CLUD_GH_BACKEND": "ghd",
    }
    result = process.run(
        [sys.executable, str(SCRIPT), "9", "--repo", "o/r", "--timeout", "1"],
        env=env,
        capture_output=True,
        text=True,
        timeout=8,
    )
    assert result.returncode == 4, result
    assert "GHD  TIMEOUT" in result.stdout
