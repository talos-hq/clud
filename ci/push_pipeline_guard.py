#!/usr/bin/env python
"""Pre-push Stop-the-Line pipeline circuit-breaker guard for `./push` (PIPE-001).

Queries `talos-hq/clud` pipeline health (`CB-1..CB-6` via `ci/pipeline_health.py`)
with a bounded 5-second timeout. Fails open with a warning when offline,
unauthenticated, or timed out so offline development never stalls.

When `main` CI, `merge_group`, `Auto Release`, or release-blackout/patch-lease
signals are red, prints a Stop-the-Line banner and exits 2 unless the caller:
  - passes `--pipeline-fix`,
  - sets `CLUD_ALLOW_RED_MAIN=1` (or `CLUD_PUSH_ALLOW_RED_MAIN=1`), or
  - is on a pipeline-fix branch (`fix/ci-*`, `fix/release-*`, `fix/pipeline-*`).
"""

from __future__ import annotations

import argparse
import os
import sys
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

from ci import pipeline_health, process

GUARD_TIMEOUT_SECS = 5.0
EXIT_ALLOW = 0
EXIT_BLOCK_RED = 2
ALLOW_RED_MAIN_ENV_NAMES: tuple[str, ...] = (
    "CLUD_ALLOW_RED_MAIN",
    "CLUD_PUSH_ALLOW_RED_MAIN",
)
SKIP_FLAGS = frozenset({"--dry-run", "--prove-only", "-h", "--help"})
PIPELINE_FIX_BRANCH_PREFIXES: tuple[str, ...] = (
    "fix/ci-",
    "fix/release-",
    "fix/pipeline-",
)
_TRUTHY = frozenset({"1", "true", "yes", "on"})


class GuardOutcome(Enum):
    """Decision returned by the pre-push pipeline guard."""

    SKIPPED = "skipped"
    ALLOW_GREEN = "allow_green"
    ALLOW_DEGRADED = "allow_degraded"
    ALLOW_OVERRIDE = "allow_override"
    ALLOW_FAIL_OPEN = "allow_fail_open"
    BLOCK_RED_PIPELINE = "block_red_pipeline"


class OverrideKind(Enum):
    """Reason the caller was allowed past a red-pipeline check."""

    NONE = "none"
    PIPELINE_FIX_FLAG = "pipeline_fix_flag"
    ENV_OVERRIDE = "env_override"
    FIX_BRANCH = "fix_branch"


@dataclass(frozen=True)
class GuardEnvConfig:
    """Typed environment inputs parsed once at the CLI boundary."""

    allow_red_main: bool
    remote_gate_active: bool


@dataclass(frozen=True)
class GuardDecision:
    """Typed result of evaluating the pre-push pipeline health guard."""

    outcome: GuardOutcome
    exit_code: int
    override: OverrideKind
    message: str
    failing_urls: tuple[str, ...] = ()
    verdict: pipeline_health.PipelineVerdict | None = None


@dataclass(frozen=True)
class GuardRequest:
    """Options for evaluating the pre-push Stop-the-Line guard."""

    argv: tuple[str, ...] = ()
    pipeline_fix: bool = False
    allow_red_env: bool = False
    remote_gate_active: bool = False
    branch: str = ""
    repo: str = pipeline_health.DEFAULT_REPO
    timeout: float = GUARD_TIMEOUT_SECS
    lease_path: Path = pipeline_health.DEFAULT_LEASE_PATH


def _is_truthy(raw: str) -> bool:
    return raw.strip().lower() in _TRUTHY


def load_guard_env(env: Mapping[str, str] | None = None) -> GuardEnvConfig:
    """Parse process environment into a frozen GuardEnvConfig once at the boundary."""
    snap = os.environ if env is None else env
    allow_red = any(_is_truthy(snap.get(name, "")) for name in ALLOW_RED_MAIN_ENV_NAMES)
    remote_gate = _is_truthy(snap.get("SOLDR_REMOTE_GATE", ""))
    return GuardEnvConfig(allow_red_main=allow_red, remote_gate_active=remote_gate)


def is_pipeline_fix_branch(branch: str) -> bool:
    """Return True when branch matches an authorized pipeline-fix prefix."""
    cleaned = branch.strip()
    return any(cleaned.startswith(prefix) for prefix in PIPELINE_FIX_BRANCH_PREFIXES)


def current_branch(repo_root: Path) -> str:
    """Return the active git branch name, or empty string if unavailable."""
    res = process.run(
        ["git", "rev-parse", "--abbrev-ref", "HEAD"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        check=False,
        timeout=15,
    )
    return (res.stdout or "").strip() if res.returncode == 0 else ""


def should_skip_guard(argv: Sequence[str], *, remote_gate_active: bool = False) -> bool:
    """Return True when `./push` should skip the pre-push pipeline guard."""
    return remote_gate_active or any(arg in SKIP_FLAGS for arg in argv)


def resolve_override(*, pipeline_fix: bool, allow_red_env: bool, branch: str) -> OverrideKind:
    """Determine whether the caller holds a valid red-pipeline override."""
    if pipeline_fix:
        return OverrideKind.PIPELINE_FIX_FLAG
    if allow_red_env:
        return OverrideKind.ENV_OVERRIDE
    if is_pipeline_fix_branch(branch):
        return OverrideKind.FIX_BRANCH
    return OverrideKind.NONE


def _format_red_banner(report: pipeline_health.PipelineHealthReport) -> str:
    lines = [
        "========================================================================",
        f"STOP-THE-LINE: Refusing ./push because the {report.repo} pipeline is RED",
        f"  Cause: {report.summary}",
    ]
    for url in report.failing_urls:
        lines.append(f"  Failing run: {url}")
    if report.probe_error is not None:
        lines.append(f"  Incomplete probe warning: {report.probe_error}")
    lines.extend(
        [
            "  Triage first: uv run --no-project python -m ci.pipeline_health",
            "  If this branch fixes the red pipeline, re-run with: ./push --pipeline-fix",
            "  (or set CLUD_ALLOW_RED_MAIN=1, or use a fix/ci-* / fix/release-* /",
            "  fix/pipeline-* branch)",
            "========================================================================",
        ]
    )
    return "\n".join(lines)


def _format_degraded_warning(report: pipeline_health.PipelineHealthReport) -> str:
    if report.probe_error is not None:
        return (
            "push-pipeline-guard: warning: unable to verify pipeline health "
            f"(DEGRADED, fail-open): {report.summary}"
        )
    return f"push-pipeline-guard: warning: pipeline health degraded (proceeding): {report.summary}"


def decide_from_report(report: pipeline_health.PipelineHealthReport) -> GuardDecision:
    """Purely map a PipelineHealthReport into a GuardDecision."""
    if report.verdict is pipeline_health.PipelineVerdict.RED_STOP_THE_LINE:
        return GuardDecision(
            outcome=GuardOutcome.BLOCK_RED_PIPELINE,
            exit_code=EXIT_BLOCK_RED,
            override=OverrideKind.NONE,
            message=_format_red_banner(report),
            failing_urls=report.failing_urls,
            verdict=report.verdict,
        )
    if report.verdict is pipeline_health.PipelineVerdict.DEGRADED:
        outcome = (
            GuardOutcome.ALLOW_FAIL_OPEN
            if report.probe_error is not None
            else GuardOutcome.ALLOW_DEGRADED
        )
        return GuardDecision(
            outcome=outcome,
            exit_code=EXIT_ALLOW,
            override=OverrideKind.NONE,
            message=_format_degraded_warning(report),
            failing_urls=report.failing_urls,
            verdict=report.verdict,
        )
    return GuardDecision(
        outcome=GuardOutcome.ALLOW_GREEN,
        exit_code=EXIT_ALLOW,
        override=OverrideKind.NONE,
        message="",
        verdict=report.verdict,
    )


def evaluate_push_guard(
    request: GuardRequest,
    *,
    runner: pipeline_health.CommandRunner = pipeline_health.default_runner,
    clock: pipeline_health.Clock = pipeline_health.default_clock,
) -> GuardDecision:
    """Run the pre-push pipeline health check and return a GuardDecision."""
    if should_skip_guard(request.argv, remote_gate_active=request.remote_gate_active):
        return GuardDecision(
            outcome=GuardOutcome.SKIPPED,
            exit_code=EXIT_ALLOW,
            override=OverrideKind.NONE,
            message="",
        )
    override = resolve_override(
        pipeline_fix=request.pipeline_fix,
        allow_red_env=request.allow_red_env,
        branch=request.branch,
    )
    if override is not OverrideKind.NONE:
        return GuardDecision(
            outcome=GuardOutcome.ALLOW_OVERRIDE,
            exit_code=EXIT_ALLOW,
            override=override,
            message="",
        )
    report = pipeline_health.probe_stop_the_line_fast(
        repo=request.repo,
        runner=runner,
        timeout=request.timeout,
        lease_path=request.lease_path,
        clock=clock,
    )
    return decide_from_report(report)


def main(
    argv: Sequence[str] | None = None,
    *,
    runner: pipeline_health.CommandRunner = pipeline_health.default_runner,
    env: Mapping[str, str] | None = None,
) -> int:
    root = Path(__file__).resolve().parent.parent
    raw_argv = tuple(sys.argv[1:] if argv is None else argv)
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--repo", default=pipeline_health.DEFAULT_REPO)
    parser.add_argument("--repo-root", type=Path, default=root)
    parser.add_argument("--branch", default="")
    parser.add_argument("--pipeline-fix", action="store_true")
    parser.add_argument("--timeout", type=float, default=GUARD_TIMEOUT_SECS)
    args, _unknown = parser.parse_known_args(list(raw_argv))

    env_cfg = load_guard_env(env)
    branch = args.branch or current_branch(args.repo_root)
    decision = evaluate_push_guard(
        GuardRequest(
            argv=raw_argv,
            pipeline_fix=args.pipeline_fix,
            allow_red_env=env_cfg.allow_red_main,
            remote_gate_active=env_cfg.remote_gate_active,
            branch=branch,
            repo=args.repo,
            timeout=args.timeout,
            lease_path=args.repo_root / "ci" / "fleet-patch-lease.toml",
        ),
        runner=runner,
    )
    if decision.message:
        print(decision.message, file=sys.stderr)
    return decision.exit_code


if __name__ == "__main__":
    raise SystemExit(main())
