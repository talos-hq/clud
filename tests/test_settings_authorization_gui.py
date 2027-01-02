"""Real Linux settings approval windows, driven by synthetic desktop input."""

from __future__ import annotations

import json
import shutil
import sys
from pathlib import Path

import pytest

from ci.platforms import IS_LINUX
from tests import process
from tests.test_settings_authorization import _world

# Tier 1 (#2356): drives the built clud through test_settings_authorization.
pytestmark = pytest.mark.daemon


@pytest.mark.skipif(not IS_LINUX, reason="X11 native approval acceptance")
@pytest.mark.parametrize("action", ["approve", "cancel", "enter", "roots", "changed", "target"])
def test_settings_authorization_native_window(tmp_path: Path, action: str) -> None:
    world = _world(tmp_path)
    binary, env, repo, settings = world.binary, world.env, world.repo, world.settings
    assert shutil.which("xvfb-run"), "settings approval acceptance requires Xvfb"
    assert shutil.which("xdotool"), "settings approval acceptance requires xdotool"
    document = json.loads(settings.read_bytes())
    if action == "approve":
        existing_root = tmp_path / "existing-user-root"
        existing_root.mkdir()
        document["safe_rm"]["extra_roots"] = [
            {
                "path": str(existing_root.resolve()),
                "reason": "Existing user decision",
            }
        ]
        settings.write_text(json.dumps(document), encoding="utf-8")
    original = settings.read_bytes()
    expected = json.loads(original)
    mutation = ["set", "/web_term/enabled", "false", "--reason", "Test-owned preference"]
    if action == "roots":
        root = tmp_path / "approved-data"
        root.mkdir()
        roots = [{"path": str(root.resolve()), "reason": "Owned test data"}]
        mutation = ["roots", json.dumps(roots), "--reason", "Test-owned deletion root"]
        expected["safe_rm"]["extra_roots"] = roots
    else:
        expected["web_term"] = {"enabled": False}
    env.pop("WAYLAND_DISPLAY", None)
    # This Xvfb acceptance test intentionally opens the real native approval
    # window on a private display; clear PYTEST_CURRENT_TEST so clud's
    # real_ui_disabled() headless/test guard (#3545) does not suppress it.
    env.pop("PYTEST_CURRENT_TEST", None)
    # The driver inherits only this test-owned HOME and talks to a fresh X server.
    result = process.run(
        [
            "xvfb-run",
            "-a",
            "-s",
            "-screen 0 1024x768x24",
            sys.executable,
            "-m",
            "tests.settings_approval_driver",
            binary,
            str(repo),
            str(settings),
            action,
            json.dumps(mutation),
        ],
        env=env,
        capture_output=True,
        text=True,
        timeout=70,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    outcome = json.loads(result.stdout.strip().splitlines()[-1])
    if action in {"cancel", "enter"}:
        assert outcome["returncode"] == 3, outcome
        assert settings.read_bytes() == original
        assert not (settings.parent / "settings-audit.jsonl").exists()
    elif action == "changed":
        assert outcome["returncode"] != 0, outcome
        assert json.loads(settings.read_bytes()) == {"concurrent": True}
        assert not (settings.parent / "settings-audit.jsonl").exists()
    elif action == "target":
        assert outcome["returncode"] != 0, outcome
        assert settings.read_bytes() == original
        assert not (settings.parent / "settings-audit.jsonl").exists()
    else:
        assert outcome["returncode"] == 0, outcome
        assert json.loads(settings.read_bytes()) == expected
        audit = (settings.parent / "settings-audit.jsonl").read_text(encoding="utf-8")
        assert '"saved"' in audit
        assert "preserved" not in audit
