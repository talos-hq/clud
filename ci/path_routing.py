# pyright: strict
"""Declarative TEST-004 path-to-suite and path-to-OS router (#3402, forge-ci/ci.yml#518).

Classifies a PR or merge-group diff into:
- Linux integration suite (`test-linux-x64-integration`, cheap Dell runner)
- Linux harness suite (`test-linux-x64-harness`, cheap Dell runner)
- Windows x64 lanes (`windows` mode on PRs)
- macOS ARM + x64 lanes (`macos` mode on PRs)

Patterns use `fnmatchcase` semantics where `*` matches across `/`, so `dir/*`
matches a whole subtree. Keep every table narrow and declarative so doc-only
and isolated unit edits stay on `minimal`.
"""

from __future__ import annotations

from collections.abc import Callable, Iterable
from dataclasses import dataclass
from fnmatch import fnmatchcase

from ci.windows_sensitive import windows_reasons

_SRC = "crates/clud-bin/src/"

#: Paths that exercise or back the Linux integration suite.
INTEGRATION_PATHS: tuple[str, ...] = (
    "tests/integration/*",
    "testbins/mock-agent/*",
    f"{_SRC}daemon/*",
    f"{_SRC}serve_*",
    f"{_SRC}remote_connect/*",
    f"{_SRC}codex_*",
    f"{_SRC}board_*",
    f"{_SRC}session/*",
    f"{_SRC}session_*",
    f"{_SRC}loop_*",
    f"{_SRC}voice/*",
    f"{_SRC}version_dir*",
    f"{_SRC}trampoline.rs",
    f"{_SRC}orphan_reaper*",
    f"{_SRC}job_orphan_reaper.rs",
)

#: Paths that exercise or back the Linux real-Claude harness suite.
HARNESS_PATHS: tuple[str, ...] = (
    "tests/harness/*",
    "tests/harness_codex/*",
    "crates/clud-bin/assets/skills/*",
    "crates/clud-bin/assets/agents/*",
    "crates/clud-bin/assets/tools/github/pr_merge*",
    "crates/clud-bin/assets/tools/grind/*",
    "crates/clud-bin/assets/workflows/*",
    f"{_SRC}grind*",
    f"{_SRC}block_bad_cmd_grind*",
    f"{_SRC}worktree*",
    f"{_SRC}claude_worktree*",
    f"{_SRC}block_bad_cmd_claude_worktrees*",
    f"{_SRC}workflow/*",
    f"{_SRC}skills.rs",
    f"{_SRC}claude_files.rs",
)

#: Paths whose changes require native macOS verification (`macos` mode).
MACOS_PATHS: tuple[str, ...] = (
    "crates/*/src/platform/unix/*",
    "crates/*/src/platform/mod.rs",
    f"{_SRC}codex_bridge/socket.rs",
    "ci/macos_package.py",
    "ci/sign_macos_release.py",
    "tests/*macos*.py",
    "crates/clud-bin/tests/integration/*/platform/unix/*",
)

#: Additional Windows-specific paths beyond `ci.windows_sensitive.WINDOWS_SENSITIVE_PATHS`.
WINDOWS_EXTRA_PATHS: tuple[str, ...] = (
    f"{_SRC}remote_connect/*",
    f"{_SRC}win_creation_flags.rs",
    f"{_SRC}block_bad_cmd_sudo*",
    f"{_SRC}secret_prompt*",
    "tests/*windows*.py",
    "tests/test_clud_sudo*.py",
    "tests/test_lokr_bundle.py",
    "crates/clud-bin/tests/integration/*/platform/windows/*",
)


@dataclass(frozen=True)
class RouteSelection:
    """Path-sensitive suites and native OS lanes implied by a diff."""

    integration: tuple[str, ...] = ()
    harness: tuple[str, ...] = ()
    windows: tuple[str, ...] = ()
    macos: tuple[str, ...] = ()


def _match_patterns(changed: Iterable[str], patterns: tuple[str, ...]) -> list[str]:
    reasons: list[str] = []
    for path in changed:
        pattern = next((p for p in patterns if fnmatchcase(path, p)), None)
        if pattern is not None:
            reasons.append(f"{path} matches {pattern}")
    return reasons


def route_changed_files(
    changed: Iterable[str], read: Callable[[str], str | None]
) -> RouteSelection:
    """Classify changed repository paths into suites and native OS tiers."""
    paths = [line.strip() for line in changed if line.strip()]
    integration = _match_patterns(paths, INTEGRATION_PATHS)
    harness = _match_patterns(paths, HARNESS_PATHS)
    macos = _match_patterns(paths, MACOS_PATHS)

    windows = list(windows_reasons(paths, read))
    seen_windows = set(windows)
    for reason in _match_patterns(paths, WINDOWS_EXTRA_PATHS):
        if reason not in seen_windows:
            windows.append(reason)
            seen_windows.add(reason)

    return RouteSelection(
        integration=tuple(integration),
        harness=tuple(harness),
        windows=tuple(windows),
        macos=tuple(macos),
    )
