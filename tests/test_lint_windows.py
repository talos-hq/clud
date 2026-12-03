"""`bash lint` and `soldr lint` type-check every declared target (#1441, #2370, ci.yml#623)."""

from __future__ import annotations

from pathlib import Path

import tomllib

from ci import lint

ROOT = Path(lint.__file__).resolve().parent.parent


def _cargo() -> dict:
    with (ROOT / "Cargo.toml").open("rb") as fh:
        return tomllib.load(fh)


def _soldr_metadata() -> dict:
    return _cargo()["workspace"]["metadata"]["soldr"]


def test_declared_targets_cover_all_shipped_lanes() -> None:
    targets = set(_soldr_metadata()["targets"])
    expected = {
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc",
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
    }
    assert expected <= targets


def test_soldr_lint_runs_the_dylint_libraries() -> None:
    lint_meta = _soldr_metadata()["lint"]
    assert lint_meta["steps"] == ["fmt", "clippy", "dylint"]
    assert lint_meta["dylint_targets"] == "all"


def test_soldr_lint_extra_runs_the_static_checks() -> None:
    assert _soldr_metadata()["lint"]["extra"] == [["bash", "lint", "--static-only"]]


def test_canonical_third_party_dependency_profiles() -> None:
    """RUST-035 (forge-ci/ci.yml#585): shared cross-repo zccache profile keys."""
    profiles = _cargo()["profile"]
    expected = {"debug": False, "opt-level": 0, "codegen-units": 256}
    assert profiles["dev"]["package"]["*"] == expected
    assert profiles["test"]["package"]["*"] == expected


def test_standalone_ci_attestations_replaces_retired_local_gate_toml() -> None:
    assert not (ROOT / "local-gate.toml").exists()
    assert (ROOT / "ci-attestations.yml").is_file()


def test_clippy_goes_through_soldr_lint_for_every_target() -> None:
    assert lint.clippy_argv("/x/soldr", host_only=False) == ["/x/soldr", "lint", "rust"]


def test_host_only_skips_the_cross_targets() -> None:
    assert lint.clippy_argv("/x/soldr", host_only=True) == [
        "/x/soldr",
        "lint",
        "rust",
        "--host-only",
    ]
