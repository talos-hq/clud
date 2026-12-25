"""Contract tests for the Dylint tool, library, and nightly pins.

Issue #911 normalized clud onto a supported Dylint and deleted the recovery
scaffolding that earlier 6.0.x releases needed; forge-ci/ci.yml#623 collapsed
the 4-shard `_dylint.yml` matrix into the single `lint` job in `ci.yml`
running `soldr lint --check --cross-dylint` alongside `dylints/*` crate tests.
"""

from __future__ import annotations

import re
from pathlib import Path

import tomllib

ROOT = Path(__file__).resolve().parent.parent
DYLINT_VERSION = "6.6.0"
DYLINT_NIGHTLY = "nightly-2026-11-13"
LINT_DIRS = sorted(p.parent for p in (ROOT / "dylints").glob("*/Cargo.toml"))
CI_WORKFLOW = ROOT / ".github" / "workflows" / "ci.yml"


def _toml(path: Path) -> dict:
    with path.open("rb") as handle:
        return tomllib.load(handle)


def _lint_job_text() -> str:
    text = CI_WORKFLOW.read_text(encoding="utf-8")
    return text.split("\n  lint:\n", 1)[1].split("\n  dylint-crates:\n", 1)[0]


def _dylint_crates_job_text() -> str:
    text = CI_WORKFLOW.read_text(encoding="utf-8")
    return text.split("\n  dylint-crates:\n", 1)[1].split("\n  pool-builds:\n", 1)[0]


def test_dylint_stack_versions_stay_in_lockstep() -> None:
    assert [p.name for p in LINT_DIRS] == [
        "ban_dirs_home_dir",
        "ban_live_tui_stderr",
        "ban_manual_slash_normalize",
        "ban_sqlite_open_in_loop",
        "ban_untimed_blocking",
        "enforce_lokr_boundary",
        "enforce_platform_boundary",
    ]
    for lint_dir in LINT_DIRS:
        assert (lint_dir / "rust-toolchain.toml").exists(), lint_dir
        assert not (lint_dir / "rust-toolchain").exists(), lint_dir
        lint_manifest = _toml(lint_dir / "Cargo.toml")
        toolchain = _toml(lint_dir / "rust-toolchain.toml")
        assert lint_manifest["dependencies"]["dylint_linting"] == f"={DYLINT_VERSION}", lint_dir
        assert toolchain["toolchain"]["channel"] == DYLINT_NIGHTLY, lint_dir
    lint_job = _lint_job_text()
    dylint_crates_job = _dylint_crates_job_text()

    assert "soldr lint rust --check --cross-dylint" in lint_job
    assert 'SOLDR_FORCE_MANAGED_CARGO_SUBCOMMANDS: "1"' in lint_job
    assert f"dylint-toolchain: {DYLINT_NIGHTLY}" in lint_job
    assert "SOLDR_DYLINT_TOOLCHAIN:" not in lint_job
    assert 'dylint: "true"' in lint_job
    assert f'cargo-dylint-version: "{DYLINT_VERSION}"' in lint_job
    assert f'dylint-link-version: "{DYLINT_VERSION}"' in lint_job
    for triple in (
        "aarch64-unknown-linux-gnu",
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc",
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
    ):
        assert triple in lint_job, triple
    assert "soldr rustup component add --toolchain nightly-2026-11-13 rustfmt" in lint_job
    assert "for manifest in dylints/*/Cargo.toml; do" in lint_job
    assert "soldr cargo test" not in lint_job
    assert "soldr cargo test --locked" in dylint_crates_job
    assert f"dylint-toolchain: {DYLINT_NIGHTLY}" in dylint_crates_job
    assert "--no-cache" not in lint_job
    assert set(re.findall(r"nightly-\d{4}-\d{2}-\d{2}", lint_job)) == {DYLINT_NIGHTLY}
    assert set(re.findall(r"nightly-\d{4}-\d{2}-\d{2}", dylint_crates_job)) == {DYLINT_NIGHTLY}

    readme = (ROOT / "dylints" / "README.md").read_text(encoding="utf-8")
    assert f"Soldr's verified {DYLINT_VERSION}" in readme
    assert set(re.findall(r"nightly-\d{4}-\d{2}-\d{2}", readme)) == {DYLINT_NIGHTLY}


def test_root_and_dylint_share_one_toolchain() -> None:
    """One nightly everywhere (DD-254): a split pin silently ends artifact sharing."""
    assert _toml(ROOT / "rust-toolchain.toml")["toolchain"]["channel"] == DYLINT_NIGHTLY
    action = (ROOT / ".github" / "actions" / "setup-build" / "action.yml").read_text(
        encoding="utf-8"
    )
    assert f'default: "{DYLINT_NIGHTLY}"' in action
    # setup-soldr's Dylint cache holds the whole nightly but its key ignores the
    # root toolchain, so a copy saved while the root was stable breaks setup.
    assert "cache-key-suffix: lint-nightly\n" in _lint_job_text()
    # The nightly pin must not let workspace crates depend on unstable features.
    metadata = _toml(ROOT / "Cargo.toml")["workspace"]["metadata"]["soldr"]
    assert metadata["allow_features"] == []


def test_full_local_lint_runs_the_custom_dylint() -> None:
    script = (ROOT / "lint").read_text(encoding="utf-8")
    assert "-m ci.lint" in script
    assert "soldr dylint" not in script
    with (ROOT / "Cargo.toml").open("rb") as handle:
        steps = tomllib.load(handle)["workspace"]["metadata"]["soldr"]["lint"]["steps"]
    assert "dylint" in steps


def test_dylint_lockfile_matches_the_pinned_version() -> None:
    """The lockfile is committed, so it can drift from Cargo.toml silently."""
    for lint_dir in LINT_DIRS:
        lock = (lint_dir / "Cargo.lock").read_text(encoding="utf-8")
        assert f'name = "dylint_linting"\nversion = "{DYLINT_VERSION}"' in lock, lint_dir


def test_unified_lint_job_runs_soldr_lint_without_scaffolding() -> None:
    """Single unified `soldr lint rust --check --cross-dylint` pass; no sharded `_dylint.yml`."""
    assert not (ROOT / ".github" / "workflows" / "_dylint.yml").exists()
    lint_job = _lint_job_text()
    assert "soldr lint rust --check --cross-dylint" in lint_job
    assert "soldr dylint prepare" not in lint_job
    assert "soldr prepare --target" not in lint_job
    assert "cargo install cargo-dylint" not in lint_job
    assert "build-std" not in lint_job
    assert "rustup target add" not in lint_job
    for banned in (
        "build_dylint_driver",
        "Build published Dylint driver",
        "Set up Dylint Python environment",
        "missing-alias",
        "libban_manual_slash_normalize@",
        "set +e",
        "for attempt in",
    ):
        assert banned not in lint_job, (
            f"{banned!r} is Dylint recovery scaffolding removed in #911; "
            "if Dylint regressed, move the version pin instead of restoring it"
        )


def test_dylint_dependency_checks_stay_cached() -> None:
    """`lint` keeps zccache enabled via setup-build so warm cross-target passes stay fast."""
    lint_job = _lint_job_text()
    setup_build = (ROOT / ".github" / "actions" / "setup-build" / "action.yml").read_text(
        encoding="utf-8"
    )
    assert "ZCCACHE_DISABLE" not in lint_job
    assert "soldr --no-cache" not in lint_job
    assert "uses: ./.github/actions/setup-build" in lint_job
    assert "cache: true" in setup_build


def test_dylint_driver_builder_is_gone() -> None:
    assert not (ROOT / "ci" / "build_dylint_driver.py").exists()


def test_lint_crate_links_through_dylint_link() -> None:
    for lint_dir in LINT_DIRS:
        config = lint_dir / ".cargo" / "config.toml"
        assert config.exists(), f"{lint_dir.name} must configure the dylint-link linker"
        parsed = _toml(config)
        assert parsed["target"]["cfg(all())"]["rustflags"] == ["-C", "linker=dylint-link"]
