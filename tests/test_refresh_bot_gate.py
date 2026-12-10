"""The scheduled refresh bots must test what they are about to commit (#1635).

Both bots land their refresh on `main` through a bot PR with auto-merge
(`main` requires the merge queue, #2518). 60f6087b showed that a refresh can
land a commit that turns `main` red, so each workflow runs the producer's own
tests against the regenerated file between the refresh and the commit (DD-127).
"""

from __future__ import annotations

import re
from pathlib import Path

import pytest

WORKFLOWS = Path(__file__).resolve().parents[1] / ".github" / "workflows"

# Flags that opt `uv run` out of syncing/building the root project (`build-backend = "soldr"`).
SAFE_UV_RUN_FLAGS = frozenset({"--no-project", "--no-sync", "--no-install-project"})
_UV_RUN_RE = re.compile(r"\buv\s+run\b")
_SHELL_SEP_RE = re.compile(r"\s*(?:&&|\|\||[;|])\s*")

# workflow file -> (producer module, producer test file)
BOTS = {
    "refresh-model-contexts.yml": (
        "ci.refresh_model_contexts",
        "tests/test_refresh_model_contexts.py",
    ),
    "refresh-openrouter-catalog.yml": (
        "ci.refresh_openrouter_catalog",
        "tests/test_refresh_openrouter_catalog.py",
    ),
}


def _steps(text: str) -> list[str]:
    """Split a single-job workflow into its step blocks, in order."""
    _, _, body = text.partition("    steps:\n")
    assert body, "workflow has no steps block"
    blocks: list[str] = []
    for line in body.splitlines():
        if line.startswith("      - "):
            blocks.append(line)
        elif blocks:
            blocks[-1] += "\n" + line
    return blocks


def _index(steps: list[str], needle: str) -> int:
    hits = [i for i, step in enumerate(steps) if needle in step]
    assert len(hits) == 1, f"expected exactly one step containing {needle!r}, found {len(hits)}"
    return hits[0]


@pytest.mark.parametrize("workflow", sorted(BOTS))
def test_bot_runs_producer_tests_between_refresh_and_commit(workflow: str) -> None:
    module, test_file = BOTS[workflow]
    steps = _steps((WORKFLOWS / workflow).read_text(encoding="utf-8"))
    refresh = _index(steps, f"python -m {module}")
    gate = _index(steps, "python -m pytest")
    commit = _index(steps, "git commit")
    assert refresh < gate < commit, "the test gate must run after the refresh and before the commit"
    assert test_file in steps[gate]
    # A failing gate must fail the job, so nothing may swallow its exit code.
    assert "continue-on-error" not in steps[gate]
    assert "|| true" not in steps[gate]


def _find_bare_uv_run(text: str) -> list[str]:
    """Return non-comment command segments invoking bare `uv run` without a project-bypass flag."""
    offenders: list[str] = []
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        for segment in _SHELL_SEP_RE.split(line):
            match = _UV_RUN_RE.search(segment)
            if not match:
                continue
            tokens = segment[match.end() :].split()
            has_safe_flag = any(
                tok in SAFE_UV_RUN_FLAGS
                or any(tok.startswith(f"{flag}=") for flag in SAFE_UV_RUN_FLAGS)
                for tok in tokens
            )
            if not has_safe_flag:
                offenders.append(segment.strip())
    return offenders


@pytest.mark.parametrize("workflow", sorted(BOTS))
def test_bot_never_syncs_the_project(workflow: str) -> None:
    # Bare `uv run` would trigger a full maturin build (CLAUDE.md, ci.md),
    # whereas `uv run --no-project` / `--no-sync` / `--no-install-project` bypass it.
    text = (WORKFLOWS / workflow).read_text(encoding="utf-8")
    assert _find_bare_uv_run(text) == []
    assert "uv run --no-project --python 3.13" in text


@pytest.mark.parametrize(
    ("snippet", "allowed"),
    [
        ("run: uv run --no-project --python 3.13 python -m ci.refresh_model_contexts", True),
        ("run: uv run --no-sync python -m pytest", True),
        ("run: uv run --no-install-project python -m pytest", True),
        ("# bare uv run in a comment is prose, not a command", True),
        ("run: uv run python -m ci.refresh_model_contexts", False),
        ("run: uv run --python 3.13 python -m ci.refresh_model_contexts", False),
        ("run: uv run --no-project python a.py && uv run python b.py", False),
    ],
)
def test_bare_uv_run_guard_allows_safe_flags_and_rejects_bare(
    snippet: str, allowed: bool
) -> None:
    offenders = _find_bare_uv_run(snippet)
    assert (offenders == []) is allowed, offenders


@pytest.mark.parametrize("workflow", sorted(BOTS))
def test_bot_lands_through_a_merge_queue_pr(workflow: str) -> None:
    """A direct push to `main` is always rejected, and a `GITHUB_TOKEN` PR
    triggers no `pull_request` workflows, so the commit step must push a branch
    and open the PR with a bot token (#2518)."""
    steps = _steps((WORKFLOWS / workflow).read_text(encoding="utf-8"))
    commit = steps[_index(steps, "git commit")]
    assert "REFRESH_BOT_TOKEN" in commit, "the commit step needs a bot token"
    assert "gh pr merge" in commit, "the PR must auto-enqueue"
    assert "--auto" in commit, "the PR must auto-enqueue"
    assert "HEAD:main" not in commit, "main requires the merge queue; never push to it"
