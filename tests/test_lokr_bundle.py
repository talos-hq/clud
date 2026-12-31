"""Contract tests for the linked `lokr` library architecture (#3103)."""

from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path

import tomllib


@dataclass(frozen=True, order=True)
class _Semver:
    major: int
    minor: int
    patch: int


ROOT = Path(__file__).resolve().parent.parent


def test_lokr_is_linked_as_rust_dependency_without_external_bundle_scaffolding() -> None:
    manifest = tomllib.loads(
        (ROOT / "crates" / "clud-bin" / "Cargo.toml").read_text(encoding="utf-8")
    )
    assert "lokr" in manifest["dependencies"], "clud-bin must link lokr directly as a Rust crate"
    assert not (ROOT / "crates" / "clud-bin" / "src" / "managed_lokr.rs").exists()
    assert not (ROOT / "crates" / "clud-bin" / "assets" / "lokr-release.json").exists()
    assert not (ROOT / "ci" / "lokr_bundle.py").exists()


def test_build_rs_has_no_external_lokr_bundle_env_vars() -> None:
    build_rs = (ROOT / "crates" / "clud-bin" / "build.rs").read_text(encoding="utf-8")
    assert "CLUD_BUNDLED_LOKR_" not in build_rs
    assert "CLUD_LOKR_" not in build_rs


def _semver(version: str) -> _Semver:
    parts = version.split(".")
    assert len(parts) >= 3, f"expected semver X.Y.Z, got {version!r}"
    return _Semver(int(parts[0]), int(parts[1]), int(parts[2]))


def test_cargo_lock_unifies_lokr_and_clud_on_single_kernal_api_with_paste_support() -> None:
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))
    packages = lock.get("package", [])
    kernal_versions = [pkg["version"] for pkg in packages if pkg.get("name") == "kernal-api"]
    lokr_versions = [pkg["version"] for pkg in packages if pkg.get("name") == "lokr"]

    # clud's secret_prompt::lokr matches lokr's Hello JSON against kernal_api::json::Value,
    # so clud and lokr must resolve to the exact same kernal-api crate in Cargo.lock (#3328).
    assert len(kernal_versions) == 1, (
        f"expected single kernal-api in Cargo.lock, found {kernal_versions}"
    )
    assert _semver(kernal_versions[0]) >= _Semver(0, 1, 50), (
        f"kernal-api >= 0.1.50 required for gfx-egui clipboard paste, found {kernal_versions[0]}"
    )
    assert len(lokr_versions) == 1, f"expected single lokr in Cargo.lock, found {lokr_versions}"
    assert _semver(lokr_versions[0]) >= _Semver(0, 1, 7), (
        f"lokr >= 0.1.7 required for prompt input fixes (#3599), found {lokr_versions[0]}"
    )
