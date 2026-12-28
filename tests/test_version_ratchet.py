"""RED -> GREEN tests for GEN-046 version-gated ratchets and feature-flag GC."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from ci import version_ratchet


def _write_fixture_repo(
    root: Path,
    *,
    version: str,
    baseline_count: int,
    include_expired_flag: bool = True,
) -> None:
    (root / "Cargo.toml").write_text(
        f'[workspace.package]\nversion = "{version}"\n', encoding="utf-8"
    )
    (root / "pyproject.toml").write_text(
        f'[project]\nname = "clud"\nversion = "{version}"\n', encoding="utf-8"
    )
    ci_dir = root / "ci"
    ci_dir.mkdir(exist_ok=True)
    baseline = {
        "_comment": "fixture",
        "rules": {"PY-002": {"ci/sample.py": baseline_count}} if baseline_count else {"PY-002": {}},
        "version_caps": [
            {"at_version": "2.9.0", "max_total": 10, "issue": "talos-hq/clud#3551"},
            {"at_version": "2.10.0", "max_total": 0, "issue": "talos-hq/clud#3551"},
        ],
    }
    (ci_dir / "py_lint_baseline.json").write_text(json.dumps(baseline), encoding="utf-8")
    gates = (
        [
            {
                "id": "CLUD_EXPERIMENTAL_DAEMON",
                "introduced_at": "2.8.0",
                "promote_at": "2.9.0",
                "owner_issue": "talos-hq/clud#3551",
                "paths": ["crates/clud-bin/src/daemon/types.rs"],
            }
        ]
        if include_expired_flag
        else []
    )
    (ci_dir / "feature_flags.json").write_text(
        json.dumps({"feature_gates": gates}), encoding="utf-8"
    )


def test_real_repo_passes_at_current_version_and_fails_at_unmet_milestone() -> None:
    current = version_ratchet.check_repo()
    assert current.ok, current.violations

    bumped = version_ratchet.check_repo(current_version=version_ratchet.SemVer(2, 9, 0))
    assert not bumped.ok
    assert any("PY-002" in v or "max_total=550" in v for v in bumped.violations)
    assert any("CLUD_EXPERIMENTAL_DAEMON" in v for v in bumped.violations)


def test_version_bump_red_to_green_lifecycle(tmp_path: Path) -> None:
    # 1. Current version 2.8.89 -> GREEN
    _write_fixture_repo(tmp_path, version="2.8.89", baseline_count=25, include_expired_flag=True)
    assert version_ratchet.check_repo(tmp_path).ok

    # 2. Bump to 2.9.0 without burning down debt or retiring flag -> RED
    _write_fixture_repo(tmp_path, version="2.9.0", baseline_count=25, include_expired_flag=True)
    red = version_ratchet.check_repo(tmp_path)
    assert not red.ok
    assert any("max_total=10" in v for v in red.violations)
    assert any("CLUD_EXPERIMENTAL_DAEMON" in v for v in red.violations)
    assert version_ratchet.main(["--repo", str(tmp_path)]) == 1

    # 3. Burn down debt to <= 10 and retire expired flag -> GREEN
    _write_fixture_repo(tmp_path, version="2.9.0", baseline_count=8, include_expired_flag=False)
    assert version_ratchet.check_repo(tmp_path).ok
    assert version_ratchet.main(["--repo", str(tmp_path)]) == 0

    # 4. Bump to 2.10.0 with remaining debt -> RED, then 0 -> GREEN
    _write_fixture_repo(tmp_path, version="2.10.0", baseline_count=8, include_expired_flag=False)
    assert not version_ratchet.check_repo(tmp_path).ok
    _write_fixture_repo(tmp_path, version="2.10.0", baseline_count=0, include_expired_flag=False)
    assert version_ratchet.check_repo(tmp_path).ok


def test_semver_numeric_ordering_and_lockstep_check(tmp_path: Path) -> None:
    assert version_ratchet.SemVer.parse("2.8.100") > version_ratchet.SemVer.parse("2.8.89")
    assert version_ratchet.SemVer.parse("2.10.0") > version_ratchet.SemVer.parse("2.9.99")
    assert version_ratchet.SemVer.parse("3.0.0") > version_ratchet.SemVer.parse("2.99.99")

    (tmp_path / "Cargo.toml").write_text('[workspace.package]\nversion = "2.8.89"\n')
    (tmp_path / "pyproject.toml").write_text('[project]\nname = "clud"\nversion = "2.9.0"\n')
    with pytest.raises(ValueError, match="version mismatch"):
        version_ratchet.read_workspace_version(tmp_path)


def test_schema_validation_rejects_bad_caps_and_gates() -> None:
    bad_caps = (
        version_ratchet.VersionCap(version_ratchet.SemVer(2, 9, 0), 10, "#1"),
        version_ratchet.VersionCap(version_ratchet.SemVer(2, 9, 0), 20, "#1"),
    )
    errors = version_ratchet.validate_version_caps_schema(bad_caps)
    assert len(errors) == 3

    bad_gate = version_ratchet.FeatureGate(
        id="BAD",
        introduced_at=version_ratchet.SemVer(2, 9, 0),
        promote_at=version_ratchet.SemVer(2, 9, 0),
        owner_issue="#1",
    )
    assert version_ratchet.validate_feature_gates_schema((bad_gate,))
