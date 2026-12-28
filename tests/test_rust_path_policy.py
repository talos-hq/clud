"""Unit tests for the fail-closed Rust build path classifier (WS-6, #3566)."""

from __future__ import annotations

import re
from pathlib import Path

import pytest
import yaml

from ci.rust_path_policy import (
    ALWAYS_RUST_EXACT,
    NON_BUILD_CI_FILES,
    classify_changed_paths,
    is_rust_relevant_path,
    read_changed_files,
    resolve_rust_changed,
    runs_built_binary,
)

REPO_ROOT = Path(__file__).resolve().parents[1]
_INCLUDE_RE = re.compile(r'include(?:_str|_bytes)?!\(\s*"([^"]+)"')
_RERUN_RE = re.compile(r'cargo:rerun-if-changed=([^"]+)')


def test_every_rust_include_macro_target_triggers_rust_build() -> None:
    """Every compile-time include!/include_str!/include_bytes! target must set rust_changed=True."""
    checked = 0
    missed: list[str] = []
    for rs_file in sorted(REPO_ROOT.rglob("*.rs")):
        if any(part in (".git", "target", "vendor", ".venv") for part in rs_file.parts):
            continue
        text = rs_file.read_text(encoding="utf-8", errors="replace")
        for target in _INCLUDE_RE.findall(text):
            resolved = (rs_file.parent / target).resolve()
            if not resolved.is_relative_to(REPO_ROOT):
                continue
            rel = resolved.relative_to(REPO_ROOT).as_posix()
            checked += 1
            if not is_rust_relevant_path(rel, repo_root=REPO_ROOT):
                missed.append(f"{rs_file.relative_to(REPO_ROOT).as_posix()} -> {rel}")
    assert checked > 0
    assert not missed, f"compile-time include targets missed: {missed}"


def test_every_build_rs_rerun_if_changed_path_triggers_rust_build() -> None:
    """Every cargo:rerun-if-changed path in build.rs files must set rust_changed=True."""
    checked = 0
    missed: list[str] = []
    for build_rs in sorted(REPO_ROOT.rglob("build.rs")):
        if any(part in (".git", "target", "vendor", ".venv") for part in build_rs.parts):
            continue
        text = build_rs.read_text(encoding="utf-8", errors="replace")
        for target in _RERUN_RE.findall(text):
            resolved = (build_rs.parent / target).resolve()
            if not resolved.is_relative_to(REPO_ROOT):
                continue
            rel = resolved.relative_to(REPO_ROOT).as_posix()
            checked += 1
            if not is_rust_relevant_path(rel, repo_root=REPO_ROOT):
                missed.append(f"{build_rs.relative_to(REPO_ROOT).as_posix()} -> {rel}")
    assert checked >= 2
    assert not missed, f"build.rs rerun-if-changed targets missed: {missed}"


def test_every_non_ci_rust_attestation_input_triggers_rust_build() -> None:
    """Every non-ci/** input in ci-attestations.yml lanes.rust.inputs triggers Rust build."""
    doc = yaml.safe_load((REPO_ROOT / "ci-attestations.yml").read_text(encoding="utf-8"))
    patterns: list[str] = doc["lanes"]["rust"]["inputs"]

    sample_map = {
        "**/*.rs": "docs/example.rs",
        "**/Cargo.toml": "subdir/Cargo.toml",
        "Cargo.lock": "Cargo.lock",
        "rust-toolchain*": "rust-toolchain.toml",
        "**/rust-toolchain*": "dylints/clud_dylints/rust-toolchain.toml",
        "**/.rustfmt.toml": ".rustfmt.toml",
        "**/rustfmt.toml": "crates/rustfmt.toml",
        "**/clippy.toml": "clippy.toml",
        "**/.clippy.toml": "subdir/.clippy.toml",
        "**/.cargo/**": ".cargo/config.toml",
        "crates/**": "crates/clud-bin/src/main.rs",
        "testbins/**": "testbins/mock-agent/src/main.rs",
        "dylints/**": "dylints/clud_dylints/src/lib.rs",
        "clud-webterm/**": "clud-webterm/src/main.rs",
        "proto/**": "proto/clud_v1.proto",
        "src/clud/**": "src/clud/mcp_server.py",
        "tests/fixtures/**": "tests/fixtures/openrouter_catalog_sample.json",
    }

    for pattern in patterns:
        if pattern == "ci/**":
            continue
        sample = sample_map.get(pattern, pattern)
        assert is_rust_relevant_path(sample, repo_root=REPO_ROOT), (
            f"ci-attestations.yml rust input {pattern!r} (sample {sample!r}) was not Rust-relevant"
        )


@pytest.mark.parametrize(
    "path",
    [
        "crates/clud-bin/src/main.rs",
        "crates/clud-bin/assets/skills/do/SKILL.md",
        "testbins/mock-agent/src/main.rs",
        "dylints/clud_dylints/src/lib.rs",
        "clud-webterm/build.rs",
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        "proto/clud_v1.proto",
        "src/clud/__init__.py",
        "src/clud/mcp_server.py",
        "pyproject.toml",
        "uv.lock",
        "ci.toml",
        "ci-attestations.yml",
        "bosn.toml",
        "bosn/Dockerfile",
        "build",
        "lint",
        "test",
        ".github/workflows/ci.yml",
        ".github/actions/setup-build/action.yml",
        ".claude/settings.json",
        ".codex/hooks.json",
        "docs/cli-grammar.md",
        "docs/architecture/grind.md",
        "models/README.md",
        "ci/xbuild.py",
        "ci/build_wheel.py",
        "ci/bundle.py",
        "ci/run_bundle.py",
        "ci/forge_env.py",
        "ci/suite_check.py",
        "ci/test.py",
        "ci/env.py",
        "ci/process.py",
        "ci/unlisted_future_script.py",
        "tests/conftest.py",
        "tests/process.py",
        "tests/integration/test_daemon_restart.py",
        "tests/harness/test_grind.py",
        "tests/harness_codex/test_codex_harness.py",
        "tests/fixtures/openrouter_catalog_sample.json",
        "tests/test_hello.py",
        "tests/test_hook_stdin.py",
        "unknown/top_level/file.txt",
        "",
        "../outside.md",
    ],
)
def test_rust_and_build_coupled_paths_always_require_rust_build(path: str) -> None:
    assert is_rust_relevant_path(path, repo_root=REPO_ROOT) is True


@pytest.mark.parametrize(
    "path",
    [
        "README.md",
        "CLAUDE.md",
        "AGENTS.md",
        "CODEX.md",
        "CHANGELOG.md",
        "llms.txt",
        "LICENSE",
        ".coderabbit.yaml",
        "docs/architecture/ci.md",
        "docs/DESIGN_DECISIONS.md",
        ".github/ISSUE_TEMPLATE/bug.md",
        ".github/pull_request_template.md",
        ".claude/skills/session-control/SKILL.md",
        ".codex/skills/example/SKILL.md",
        ".agents/rules/AGENTS.md",
        ".clud/settings.json",
        "contrib/agent-directives/README.md",
        "models/selection-policy.json",
        "tests/test_ci_matrix.py",
        "tests/test_rust_path_policy.py",
        "tests/test_unit_shards.py",
        "ci/ci_matrix.py",
        "ci/ci_plan.py",
        "ci/ci_workflow_spec.py",
        "ci/workflow_plan_dsl.py",
        "ci/path_routing.py",
        "ci/rust_path_policy.py",
        "ci/windows_sensitive.py",
        "ci/banned_imports.py",
        "ci/lint.py",
        "ci/attest.py",
        "ci/cancel_superseded.py",
        "ci/ci_ok_attempt.py",
        "ci/auto_tag.py",
        "ci/release_drift.py",
        "ci/cache_lockfile_changed.py",
    ],
)
def test_allowlisted_non_rust_paths_skip_rust_build(path: str) -> None:
    assert is_rust_relevant_path(path, repo_root=REPO_ROOT) is False


def test_rust_files_inside_non_rust_prefixes_still_fail_closed() -> None:
    """A .rs or Cargo.toml file anywhere in the repo must never be skipped."""
    for path in (
        "docs/example.rs",
        "contrib/demo/Cargo.toml",
        ".claude/rust-toolchain.toml",
        "models/.cargo/config.toml",
    ):
        assert is_rust_relevant_path(path, repo_root=REPO_ROOT) is True


def test_binary_dependent_test_detection_handles_transitive_and_missing_files(
    tmp_path: Path,
) -> None:
    tests_dir = tmp_path / "tests"
    tests_dir.mkdir()
    bin_marker = "CLUD_TEST" + "_BINARY"
    (tests_dir / "_bin_helper.py").write_text(f'BIN = "{bin_marker}"\n', encoding="utf-8")
    (tests_dir / "test_uses_helper.py").write_text(
        "from _bin_helper import BIN\n\ndef test_ok(): pass\n", encoding="utf-8"
    )
    (tests_dir / "test_pure.py").write_text("def test_ok(): assert 1 == 1\n", encoding="utf-8")
    ci_tests = tests_dir / "ci"
    ci_tests.mkdir()
    (ci_tests / "test_pure_ci.py").write_text("def test_ci(): assert True\n", encoding="utf-8")
    (tests_dir / "test_cycle_a.py").write_text("import test_cycle_b\n", encoding="utf-8")
    (tests_dir / "test_cycle_b.py").write_text("import test_cycle_a\n", encoding="utf-8")

    assert runs_built_binary(tests_dir / "test_uses_helper.py", tests_root=tests_dir) is True
    assert runs_built_binary(tests_dir / "test_pure.py", tests_root=tests_dir) is False
    assert runs_built_binary(ci_tests / "test_pure_ci.py", tests_root=tests_dir) is False
    assert runs_built_binary(tests_dir / "test_cycle_a.py", tests_root=tests_dir) is False
    # Missing / deleted test file fails closed.
    assert runs_built_binary(tests_dir / "test_deleted.py", tests_root=tests_dir) is True

    assert is_rust_relevant_path("tests/test_uses_helper.py", repo_root=tmp_path) is True
    assert is_rust_relevant_path("tests/test_pure.py", repo_root=tmp_path) is False
    assert is_rust_relevant_path("tests/ci/test_pure_ci.py", repo_root=tmp_path) is False
    assert is_rust_relevant_path("tests/test_deleted.py", repo_root=tmp_path) is True


def test_binary_test_detection_matches_conftest_classification() -> None:
    """Every top-level tests/test_*.py marked binary by conftest.py must trigger Rust build."""
    import tests.conftest as conftest

    top_level = sorted((REPO_ROOT / "tests").glob("test_*.py"))
    assert len(top_level) > 100
    binary_count = 0
    pure_count = 0
    for test_file in top_level:
        rel = test_file.relative_to(REPO_ROOT).as_posix()
        conftest_runs = conftest._runs_built_binary(test_file)
        policy_runs = is_rust_relevant_path(rel, repo_root=REPO_ROOT)
        if conftest_runs:
            binary_count += 1
            assert policy_runs is True, f"{rel} runs binary in conftest but policy returned False"
        elif not policy_runs:
            pure_count += 1
    assert binary_count >= 50
    assert pure_count >= 150


@pytest.mark.parametrize(
    ("kwargs", "expected"),
    [
        # Non-Rust PR and merge_group on minimal mode -> skip Rust build.
        (
            {"event_name": "pull_request", "mode": "minimal", "changed_paths": ["README.md"]},
            False,
        ),
        (
            {
                "event_name": "merge_group",
                "mode": "minimal",
                "changed_paths": ["docs/architecture/ci.md", "tests/test_ci_matrix.py"],
            },
            False,
        ),
        # Mixed PR (doc + Rust) -> run Rust build.
        (
            {
                "event_name": "pull_request",
                "mode": "minimal",
                "changed_paths": ["README.md", "crates/clud-bin/src/args.rs"],
            },
            True,
        ),
        # Non-PR/merge_group events -> ALWAYS fail closed.
        ({"event_name": "push", "mode": "minimal", "changed_paths": ["README.md"]}, True),
        ({"event_name": "schedule", "mode": "full", "changed_paths": ["README.md"]}, True),
        (
            {"event_name": "workflow_dispatch", "mode": "full", "changed_paths": ["README.md"]},
            True,
        ),
        ({"event_name": "workflow_call", "mode": "full", "changed_paths": ["README.md"]}, True),
        # Non-minimal modes -> ALWAYS fail closed.
        ({"event_name": "pull_request", "mode": "extended", "changed_paths": ["README.md"]}, True),
        ({"event_name": "pull_request", "mode": "full", "changed_paths": ["README.md"]}, True),
        ({"event_name": "pull_request", "mode": "windows", "changed_paths": ["README.md"]}, True),
        ({"event_name": "pull_request", "mode": "macos", "changed_paths": ["README.md"]}, True),
        # Integration / harness / dylints / candidate_sha -> ALWAYS fail closed.
        (
            {
                "event_name": "pull_request",
                "mode": "minimal",
                "changed_paths": ["README.md"],
                "run_linux_integration": True,
            },
            True,
        ),
        (
            {
                "event_name": "merge_group",
                "mode": "minimal",
                "changed_paths": ["README.md"],
                "run_linux_harness": True,
            },
            True,
        ),
        (
            {
                "event_name": "pull_request",
                "mode": "minimal",
                "changed_paths": ["README.md"],
                "dylints_changed": True,
            },
            True,
        ),
        (
            {
                "event_name": "pull_request",
                "mode": "minimal",
                "changed_paths": ["README.md"],
                "candidate_sha": "a" * 40,
            },
            True,
        ),
        # Empty or unreadable diff -> ALWAYS fail closed.
        ({"event_name": "pull_request", "mode": "minimal", "changed_paths": []}, True),
        ({"event_name": "merge_group", "mode": "minimal", "changed_paths": None}, True),
    ],
)
def test_resolve_rust_changed_event_mode_and_fail_closed_matrix(
    kwargs: dict[str, object], expected: bool
) -> None:
    decision = resolve_rust_changed(repo_root=REPO_ROOT, **kwargs)  # type: ignore[arg-type]
    assert decision.rust_changed is expected


def test_read_changed_files_handles_missing_and_present_files(tmp_path: Path) -> None:
    assert read_changed_files("") is None
    assert read_changed_files(tmp_path / "missing.txt") is None
    listing = tmp_path / "changed.txt"
    listing.write_text("README.md\n\n  docs/architecture/ci.md  \n", encoding="utf-8")
    assert read_changed_files(listing) == ["README.md", "docs/architecture/ci.md"]


def test_classify_changed_paths_reports_triggering_paths() -> None:
    decision = classify_changed_paths(
        ["README.md", "crates/clud-bin/src/args.rs", "Cargo.toml"], repo_root=REPO_ROOT
    )
    assert decision.rust_changed is True
    assert decision.triggering_paths == ("crates/clud-bin/src/args.rs", "Cargo.toml")


def test_non_build_ci_allowlist_and_exact_rust_sets_are_disjoint() -> None:
    assert ALWAYS_RUST_EXACT.isdisjoint(NON_BUILD_CI_FILES)
