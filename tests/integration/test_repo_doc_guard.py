"""Integration tests for default-launch repo doc truncation warnings (#3521).

Verifies that launching `clud` WITHOUT `--verbose` emits the oversized
instruction-doc warning and one-line GEN-044 fix prompt to stderr once per
launch (outside iteration loops), and stays silent when `repo_docs.warn_bytes`
is set to 0 or when the docs are under threshold.
"""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from tests import process

pytestmark = pytest.mark.integration

_TIMEOUT = 60


def test_default_launch_warns_without_verbose_and_once_across_iterations(
    clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
) -> None:
    repo = tmp_path / "repo"
    (repo / ".git").mkdir(parents=True)
    (repo / "CLAUDE.md").write_bytes((("z" * 63 + "\n") * 400).encode("utf-8"))

    # Single default launch without --verbose.
    single = process.run(
        [str(clud_binary), "-p", "hello"],
        cwd=str(repo),
        env=mock_env,
        capture_output=True,
        text=True,
        timeout=_TIMEOUT,
    )
    assert single.returncode == 0, f"stderr:\n{single.stderr}\nstdout:\n{single.stdout}"
    assert "CLAUDE.md is 25.0 KiB (25600 bytes, 400 lines)" in single.stderr, single.stderr
    assert single.stderr.count("[clud]   Fix prompt:") == 1, single.stderr
    assert "GEN-044" in single.stderr, single.stderr

    # Multi-iteration loop still warns only ONCE per launch (outside iteration loop).
    loop_res = process.run(
        [str(clud_binary), "loop", "--loop-count", "2", "check once"],
        cwd=str(repo),
        env=mock_env,
        capture_output=True,
        text=True,
        timeout=_TIMEOUT,
    )
    # Exhausting 2 iterations without writing DONE exits with code 2; verify both
    # iterations ran while the repo-doc warning fired only once at launch.
    assert loop_res.returncode == 2, f"stderr:\n{loop_res.stderr}\nstdout:\n{loop_res.stdout}"
    assert "[clud] iteration 2/2" in loop_res.stderr, loop_res.stderr
    assert loop_res.stderr.count("CLAUDE.md is 25.0 KiB") == 1, loop_res.stderr
    assert loop_res.stderr.count("[clud]   Fix prompt:") == 1, loop_res.stderr


def test_default_launch_respects_warn_bytes_zero_opt_out(
    clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
) -> None:
    repo = tmp_path / "repo"
    (repo / ".git").mkdir(parents=True)
    (repo / "AGENTS.md").write_text("a" * 30_000, encoding="utf-8")

    home = Path(mock_env["HOME"])
    (home / ".clud").mkdir(parents=True, exist_ok=True)
    (home / ".clud" / "settings.json").write_text(
        json.dumps({"repo_docs": {"warn_bytes": 0}}),
        encoding="utf-8",
    )

    res = process.run(
        [str(clud_binary), "-p", "hello"],
        cwd=str(repo),
        env=mock_env,
        capture_output=True,
        text=True,
        timeout=_TIMEOUT,
    )
    assert res.returncode == 0, f"stderr:\n{res.stderr}\nstdout:\n{res.stdout}"
    assert "[clud]   Fix prompt:" not in res.stderr, res.stderr
    assert "AGENTS.md is" not in res.stderr, res.stderr
