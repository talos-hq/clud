"""Observe the files from the backend, not just after the launcher exits."""

from __future__ import annotations

from pathlib import Path

import pytest

from ci.platforms import IS_WINDOWS
from tests import process
from tests.integration._daemon_helpers import daemon_env, wait_for_file

pytestmark = pytest.mark.integration


@pytest.mark.skipif(IS_WINDOWS, reason="POSIX recording harness")
@pytest.mark.parametrize(
    ("argv", "stdin"),
    [
        ([], ""),
        (["--claude"], ""),
        (["grind", "https://github.com/example/example/issues"], ""),
        (["do", "check files"], ""),
        (["loop", "--loop-count", "1", "check files"], ""),
        (["-p", "check files"], ""),
        ([], "check files\n"),
        (["--resume", "01234567-1234-4321-8123-123456789abc"], ""),
        (["-c"], ""),
        (["--detach", "-p", "check files"], ""),
        (["-m", "check files"], ""),
    ],
)
def test_backend_sees_assets_at_entry(
    clud_binary: Path, mock_env: dict[str, str], tmp_path: Path, argv: list[str], stdin: str
) -> None:
    home = Path(mock_env["HOME"])
    root = home / ".claude"
    owned = root / "skills/clud-git/SKILL.md"
    fresh = not argv and not stdin
    if not fresh:
        owned.parent.mkdir(parents=True)
        owned.write_text("mine", encoding="utf-8")
    stub = tmp_path / "probe"
    stub.mkdir()
    backend = stub / "claude"
    backend.write_text(
        """#!/bin/sh
if [ "$1" = --version ]; then printf '9.9.9 (Claude Code)\\n'; exit 0; fi
cd "$HOME/.claude" || exit 1
for asset in skills/*/SKILL.md agents/*.md workflows/*.js; do
    if [ -s "$asset" ]; then printf '%s\\n' "$asset"; fi
done > "$HOME/seen.tmp"
mv "$HOME/seen.tmp" "$HOME/seen"
""",
        encoding="utf-8",
    )
    backend.chmod(0o755)
    mock_env["PATH"] = f"{stub}:{mock_env['PATH']}"
    detached = "--detach" in argv
    # do and grind claim the checkout through the daemon before spawning.
    claim = argv[:1] in (["do"], ["grind"])
    if claim:
        process.run(["git", "init", "-q"], cwd=tmp_path, env=mock_env, check=True, timeout=15)
    if detached or claim:
        mock_env = daemon_env(mock_env, tmp_path / "daemon-state")
    else:
        argv = ["--no-daemon", *argv]
    result = process.run(
        [str(clud_binary), *argv],
        env=mock_env,
        cwd=tmp_path,
        input=stdin,
        capture_output=True,
        text=True,
        timeout=45,
    )
    seen = home / "seen"
    if detached:
        assert result.returncode == 0, result.stderr
        wait_for_file(seen, timeout=30)
    assert seen.exists(), (result.returncode, result.stderr, result.stdout)
    files = set(seen.read_text(encoding="utf-8").splitlines())
    assets = Path(__file__).resolve().parents[2] / "crates/clud-bin/assets"
    remote_only = {"skills/clud-hermes-install/SKILL.md"}
    expected = {
        path.relative_to(assets).as_posix()
        for pattern in ("skills/*/SKILL.md", "agents/*.md", "workflows/*.js")
        for path in assets.glob(pattern)
    } - remote_only
    assert "skills/grind/SKILL.md" in expected
    assert expected <= files
    assert "skills/clud-hermes-install/SKILL.md" not in files
    if fresh:
        assert not (home / ".codex").exists()
        assert not (home / ".gemini").exists()
    else:
        assert owned.read_text(encoding="utf-8") == "mine"


def test_install_assets_requires_a_detected_target(
    clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
) -> None:
    empty = tmp_path / "empty"
    empty.mkdir()
    result = process.run(
        [str(clud_binary), "install-assets", "--home", str(empty)],
        capture_output=True,
        text=True,
        env=mock_env,
        timeout=30,
    )
    assert result.returncode != 0
    assert "no supported harness" in result.stderr
    assert not list(empty.iterdir())


def test_setup_and_doctor_explain_asset_installation(
    clud_binary: Path, mock_env: dict[str, str], tmp_path: Path
) -> None:
    def cli(*args: str) -> str:
        result = process.run(
            [str(clud_binary), *args],
            capture_output=True,
            text=True,
            env=mock_env,
            cwd=tmp_path,
            timeout=45,
        )
        if args[0] != "doctor":
            assert result.returncode == 0, result.stderr
        return result.stdout

    home = Path(mock_env["HOME"])
    root = home / ".claude"
    mock_env["HERMES_HOME"] = str(home / ".hermes")
    args = ("setup", "--provider", "claude", "-y")
    assert "would install bundled skills" in cli(*args, "--dry-run")
    assert not (root / "skills").exists()
    assert "install-assets" in cli("--help")
    assert "bundled skills" in cli("doctor")
    assert "bundled skills" in cli(*args)
    for name in ("skills/grind/SKILL.md", "agents/grind-editor.md", "workflows/grind-run.js"):
        assert (root / name).is_file()
