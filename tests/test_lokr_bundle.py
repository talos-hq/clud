"""Contract tests for the linked `lokr` library architecture (#3103)."""

from __future__ import annotations

from pathlib import Path

import tomllib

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
