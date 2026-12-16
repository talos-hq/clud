"""Contract tests for the Stage 5 L4 real-sudo / sudo-rs container matrix (#3307)."""

from __future__ import annotations

from pathlib import Path

from ci.docker.l4_sudo_matrix import run_matrix

ROOT = Path(__file__).resolve().parents[1]
MATRIX_DIR = ROOT / "ci" / "docker" / "l4_sudo_matrix"


def test_l4_matrix_covers_all_five_required_distros() -> None:
    expected = {"debian12", "fedora", "arch", "ubuntu2510", "opensuse"}
    assert set(run_matrix.DISTROS) == expected
    for distro in expected:
        dockerfile = MATRIX_DIR / f"Dockerfile.{distro}"
        assert dockerfile.is_file(), f"missing {dockerfile}"
        content = dockerfile.read_text(encoding="utf-8")
        assert "guest_suite.py" in content
        assert "alice" in content
        if distro == "ubuntu2510":
            assert "sudo-rs" in content


def test_l4_guest_suite_covers_all_stage5_scenarios() -> None:
    guest = (MATRIX_DIR / "guest_suite.py").read_text(encoding="utf-8")
    for required in (
        "timestamp_timeout=0",
        "timestamp_type=global",
        "targetpw",
        "requiretty",
        "faillock",
        "--forget",
        "--status",
        "CLUD_SESSION_PID",
        "CLUD_SUDO_REMEMBER_SECS",
    ):
        assert required in guest, f"guest_suite.py missing scenario {required}"
