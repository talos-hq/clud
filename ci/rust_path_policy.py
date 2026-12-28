"""Fail-closed Rust build path classifier for CI (WS-6, #3566).

Stdlib-only: runs inside `ci.yml:static` on `forge-quick` with system Python
and zero third-party packages. Any unknown, unclassified, missing, empty, or
unreadable path or diff fails closed to `rust_changed = True`.

`rust_changed = False` is emitted ONLY when:
- event is `pull_request` or `merge_group` (never `push`, `schedule`,
  `workflow_dispatch`, or `workflow_call`),
- resolved CI mode is `minimal` (never `extended`, `full`, `windows`, `macos`),
- neither `run_linux_integration`, `run_linux_harness`, `dylints_changed`, nor
  `candidate_sha` is set, and
- every changed path in a non-empty diff belongs to the explicit non-Rust
  allowlist (and none matches any Rust, build, workflow, compile-time
  `include_*!`, or binary-dependent test input).
"""

from __future__ import annotations

import argparse
import os
import re
import sys
from collections.abc import Iterable
from dataclasses import dataclass
from pathlib import Path

#: Exact repository paths that MUST always trigger a Rust build (compile-time
#: `include_*!` targets outside crate trees plus root build/config files).
ALWAYS_RUST_EXACT: frozenset[str] = frozenset(
    {
        # Compile-time include_str!/include_bytes! targets outside crate dirs:
        ".claude/settings.json",
        ".codex/hooks.json",
        "bosn/Dockerfile",
        "docs/architecture/grind.md",
        "docs/cli-grammar.md",
        "models/README.md",
        "pyproject.toml",
        "src/clud/__init__.py",
        "src/clud/backend_protocol.py",
        "src/clud/mcp_server.py",
        "src/clud/mcp_validate.py",
        "src/clud/serve_mcp.py",
        "tests/fixtures/openrouter_catalog_sample.json",
        # Build, packaging, and test-harness configuration:
        "Cargo.toml",
        "Cargo.lock",
        "uv.lock",
        "ci.toml",
        "ci-attestations.yml",
        "bosn.toml",
        "build",
        "lint",
        "test",
    }
)

#: Directory prefixes that MUST always trigger a Rust build.
ALWAYS_RUST_PREFIXES: tuple[str, ...] = (
    "crates/",
    "testbins/",
    "dylints/",
    "clud-webterm/",
    "proto/",
    "src/clud/",
    "tests/fixtures/",
    "tests/integration/",
    "tests/harness/",
    "tests/harness_codex/",
    ".github/workflows/",
    ".github/actions/",
    ".cargo/",
)

#: Basenames anywhere in the tree that always affect Rust compilation/linting.
ALWAYS_RUST_BASENAMES: frozenset[str] = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        ".rustfmt.toml",
        "rustfmt.toml",
        "clippy.toml",
        ".clippy.toml",
    }
)

#: Root documentation and metadata files safe to validate without a Rust build.
NON_RUST_EXACT: frozenset[str] = frozenset(
    {
        "README.md",
        "CLAUDE.md",
        "AGENTS.md",
        "CODEX.md",
        "CHANGELOG.md",
        "llms.txt",
        "LICENSE",
        ".coderabbit.yaml",
    }
)

#: Directory/path prefixes safe when no `ALWAYS_RUST_*` exclusion matches.
NON_RUST_PREFIXES: tuple[str, ...] = (
    "docs/",
    ".github/ISSUE_TEMPLATE/",
    ".github/pull_request_template",
    ".claude/",
    ".codex/",
    ".agents/",
    ".clud/",
    "contrib/",
    "models/",
)

#: Explicit allowlist of pure-Python non-build CI scripts. Any unlisted `ci/**`
#: file fails closed to `rust_changed = True`.
NON_BUILD_CI_FILES: frozenset[str] = frozenset(
    {
        "ci/attest.py",
        "ci/attest_queue.py",
        "ci/auto_tag.py",
        "ci/banned_cross_tools.py",
        "ci/banned_empty_harnesses.py",
        "ci/banned_home_dir.py",
        "ci/banned_hook_paths.py",
        "ci/banned_imports.py",
        "ci/banned_legacy_deletion.py",
        "ci/banned_python3.py",
        "ci/banned_skill_sources.py",
        "ci/banned_untyped_json.json",
        "ci/banned_untyped_json.py",
        "ci/banned_wheel_writes.py",
        "ci/cache_lockfile_changed.py",
        "ci/cancel_superseded.py",
        "ci/ci_matrix.py",
        "ci/ci_ok_attempt.py",
        "ci/ci_plan.py",
        "ci/ci_workflow_spec.py",
        "ci/lint.py",
        "ci/path_routing.py",
        "ci/release_drift.py",
        "ci/rust_path_policy.py",
        "ci/windows_sensitive.py",
        "ci/workflow_plan_dsl.py",
    }
)

#: Mirrors `tests/conftest.py::_BINARY_REFERENCES`.
_BINARY_REFERENCES: tuple[str, ...] = (
    "CLUD_TEST_BINARY",
    "CLUD_TEST_BLOCK_BAD_CMD_BINARY",
    "CLUD_TEST_MOCK_AGENT_BINARY",
    "target/debug",
    '"target", "debug"',
    "pytestmark = pytest.mark.daemon",
)

#: Mirrors `tests/conftest.py::session_rm_path` hook-consumer modules.
_SESSION_RM_MODULES: frozenset[str] = frozenset(
    {
        "test_hook_stdin.py",
        "test_block_cd_hook.py",
        "test_cwd_changed_hook.py",
        "test_extern_hook_trust.py",
        "test_uv_run_hook_guard.py",
        "test_clud_hooks_dispatch.py",
        "test_gated_session.py",
    }
)

_LOCAL_IMPORT_RE = re.compile(r"^\s*(?:from|import)\s+(?:tests\.)?(_?[A-Za-z0-9_]+)", re.MULTILINE)
_TOP_LEVEL_TEST_RE = re.compile(r"^tests/(?:ci/)?test_[A-Za-z0-9_]+\.py$")


@dataclass(frozen=True)
class RustChangeDecision:
    """Result of classifying whether a CI run requires the Rust build lane."""

    rust_changed: bool
    reason: str
    triggering_paths: tuple[str, ...] = ()


def normalize_repo_path(raw: str) -> str:
    """Normalize a repo-relative path to POSIX form without leading `./`."""
    cleaned = raw.strip().replace("\\", "/")
    while cleaned.startswith("./"):
        cleaned = cleaned[2:]
    return cleaned


def _is_always_rust(norm_path: str) -> bool:
    """Return True if `norm_path` is unconditionally Rust/build-relevant."""
    if not norm_path or norm_path.startswith("/") or ".." in norm_path.split("/"):
        return True
    if norm_path in ALWAYS_RUST_EXACT:
        return True
    if norm_path.startswith(ALWAYS_RUST_PREFIXES):
        return True
    parts = norm_path.split("/")
    basename = parts[-1]
    if basename in ALWAYS_RUST_BASENAMES:
        return True
    if basename.endswith(".rs") or basename.startswith("rust-toolchain"):
        return True
    return ".cargo" in parts


def _sibling_candidates(source: str, path: Path, tests_root: Path) -> list[Path]:
    """Resolve existing sibling test/helper modules imported by `path`."""
    candidates: list[Path] = []
    for name in _LOCAL_IMPORT_RE.findall(source):
        if name == "conftest":
            continue
        for sibling in (tests_root / f"{name}.py", path.parent / f"{name}.py"):
            if sibling.is_file() and sibling.resolve() != path:
                candidates.append(sibling)
    return candidates


def runs_built_binary(
    path: Path,
    tests_root: Path | None = None,
    *,
    _cache: dict[Path, bool] | None = None,
) -> bool:
    """Fail-closed check: does `path` (or an imported sibling) run a built binary?

    Returns True (fail-closed) when `path` is missing or unreadable so deleted
    or un-checked-out test files never silently waive a Rust build.
    """
    resolved = path.resolve()
    cache = _cache if _cache is not None else {}
    if resolved in cache:
        return cache[resolved]
    if not resolved.is_file():
        cache[resolved] = True
        return True
    if resolved.name in _SESSION_RM_MODULES:
        cache[resolved] = True
        return True
    try:
        source = resolved.read_text(encoding="utf-8")
    except OSError:
        cache[resolved] = True
        return True

    if any(ref in source for ref in _BINARY_REFERENCES):
        cache[resolved] = True
        return True

    # Break import cycles optimistically while checking transitive imports.
    cache[resolved] = False
    root = tests_root.resolve() if tests_root is not None else resolved.parent
    runs = any(
        runs_built_binary(sibling, root, _cache=cache)
        for sibling in _sibling_candidates(source, resolved, root)
    )
    cache[resolved] = runs
    return runs


def _is_pure_python_test(norm_path: str, repo_root: Path) -> bool:
    """Return True iff `norm_path` is a readable Tier-0 pure-Python test module."""
    if _TOP_LEVEL_TEST_RE.fullmatch(norm_path) is None:
        return False
    return not runs_built_binary(repo_root / norm_path, tests_root=repo_root / "tests")


def is_rust_relevant_path(raw_path: str, repo_root: Path | None = None) -> bool:
    """Return True if changing `raw_path` requires the Rust build/test lane."""
    norm = normalize_repo_path(raw_path)
    if _is_always_rust(norm):
        return True
    if norm in NON_RUST_EXACT or norm in NON_BUILD_CI_FILES:
        return False
    if norm.startswith(NON_RUST_PREFIXES):
        return False
    root = repo_root if repo_root is not None else Path.cwd()
    return not _is_pure_python_test(norm, root)


def read_changed_files(path: str | Path) -> list[str] | None:
    """Read newline-delimited changed paths; return None if missing/unreadable."""
    if not path:
        return None
    try:
        text = Path(path).read_text(encoding="utf-8")
    except OSError:
        return None
    return [line.strip() for line in text.splitlines() if line.strip()]


def classify_changed_paths(
    paths: Iterable[str] | None, repo_root: Path | None = None
) -> RustChangeDecision:
    """Classify an iterable of changed paths; empty/None fails closed to True."""
    if paths is None:
        return RustChangeDecision(True, "changed-file list unavailable (fail-closed)")
    normalized = [normalize_repo_path(p) for p in paths if p.strip()]
    if not normalized:
        return RustChangeDecision(True, "changed-file list is empty (fail-closed)")
    root = repo_root if repo_root is not None else Path.cwd()
    triggers = tuple(p for p in normalized if is_rust_relevant_path(p, repo_root=root))
    if triggers:
        sample = ", ".join(triggers[:5])
        suffix = f" (+{len(triggers) - 5} more)" if len(triggers) > 5 else ""
        return RustChangeDecision(
            True,
            f"Rust/build-relevant path(s) changed: {sample}{suffix}",
            triggering_paths=triggers,
        )
    return RustChangeDecision(False, f"all {len(normalized)} changed path(s) are non-Rust")


def _fail_closed_gate_reason(
    *,
    event_name: str,
    mode: str,
    run_linux_integration: bool,
    run_linux_harness: bool,
    dylints_changed: bool,
    candidate_sha: str,
) -> str | None:
    """Return a fail-closed reason if event/mode/flags mandate a Rust build."""
    if candidate_sha:
        return "candidate_sha pinned run requires full Rust build"
    if event_name not in ("pull_request", "merge_group"):
        return f"event {event_name or '<empty>'!r} always runs Rust build"
    if mode != "minimal":
        return f"CI mode {mode or '<empty>'!r} requires Rust build"
    if run_linux_integration:
        return "run_linux_integration requires compiled bundle"
    if run_linux_harness:
        return "run_linux_harness requires compiled bundle"
    if dylints_changed:
        return "dylints_changed requires Rust build"
    return None


def resolve_rust_changed(
    *,
    event_name: str,
    mode: str,
    changed_paths: Iterable[str] | None,
    run_linux_integration: bool = False,
    run_linux_harness: bool = False,
    dylints_changed: bool = False,
    candidate_sha: str = "",
    repo_root: Path | None = None,
) -> RustChangeDecision:
    """Resolve `rust_changed` with fail-closed event, mode, flag, and path guards."""
    gate_reason = _fail_closed_gate_reason(
        event_name=event_name,
        mode=mode,
        run_linux_integration=run_linux_integration,
        run_linux_harness=run_linux_harness,
        dylints_changed=dylints_changed,
        candidate_sha=candidate_sha,
    )
    if gate_reason is not None:
        return RustChangeDecision(True, gate_reason)
    return classify_changed_paths(changed_paths, repo_root=repo_root)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--event-name", default=os.environ.get("EVENT_NAME", ""))
    parser.add_argument("--mode", default=os.environ.get("CI_MODE", ""))
    parser.add_argument("--changed-files", default=os.environ.get("CHANGED_FILES", ""))
    parser.add_argument(
        "--run-linux-integration",
        default=os.environ.get("RUN_LINUX_INTEGRATION", "false"),
    )
    parser.add_argument(
        "--run-linux-harness",
        default=os.environ.get("RUN_LINUX_HARNESS", "false"),
    )
    parser.add_argument(
        "--dylints-changed",
        default=os.environ.get("DYLINTS_CHANGED", "false"),
    )
    parser.add_argument("--candidate-sha", default=os.environ.get("CANDIDATE_SHA", ""))
    parser.add_argument("--repo-root", type=Path, default=Path.cwd())
    args = parser.parse_args(argv)

    changed = read_changed_files(args.changed_files)
    decision = resolve_rust_changed(
        event_name=args.event_name,
        mode=args.mode,
        changed_paths=changed,
        run_linux_integration=args.run_linux_integration == "true",
        run_linux_harness=args.run_linux_harness == "true",
        dylints_changed=args.dylints_changed == "true",
        candidate_sha=args.candidate_sha,
        repo_root=args.repo_root,
    )
    value = "true" if decision.rust_changed else "false"
    gh_out = os.environ.get("GITHUB_OUTPUT")
    if gh_out:
        with open(gh_out, "a", encoding="utf-8") as handle:
            handle.write(f"rust_changed={value}\n")
    print(f"rust_changed={value}")
    print(f"::notice title=Rust path policy::{decision.reason}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
