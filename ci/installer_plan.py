# pyright: strict
"""Typed two-stage planner and gate evaluator for `.github/workflows/installer-check.yml` (#3548).

Stage 1 (`plan` job on `forge-quick`): computes `InstallerPlan` once from raw
GitHub Actions context (`inputs.mode`, `inputs.release_tag`, `github.event_name`,
PR labels/head) and writes compact JSON `plan` via `write_typed_plan`.

Stage 1 gate evaluators (`candidate-build-gate`, `candidate-catalog-gate`):
inspect `toJSON(needs)` and `PLAN_JSON` and emit typed `CandidateGatePlan` /
`CandidateCatalogGatePlan` outputs so every downstream consumer uses a single
canonical `when_gated(...)` expression.
"""

from __future__ import annotations

import argparse
import os
import sys
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum

from ci.workflow_plan_dsl import (
    NeedResult,
    Needs,
    WorkflowEvent,
    need_result,
    parse_need_plan,
    parse_needs_json,
    write_typed_plan,
)


class InstallerMode(Enum):
    CANDIDATE = "candidate"
    RELEASED = "released"


class InstallerGateStage(Enum):
    CANDIDATE_BUILD = "candidate-build"
    CANDIDATE_CATALOG = "candidate-catalog"


class InstallerJob(Enum):
    """The `installer-check.yml` jobs the gates read."""

    PLAN = "plan"
    CANDIDATE_BUILD = "candidate-build"
    CANDIDATE_CATALOG = "candidate-catalog"

    def to_wire(self) -> str:
        return self.value


def parse_installer_mode(raw: str) -> InstallerMode:
    cleaned = (raw.strip() or "released").lower()
    for member in InstallerMode:
        if member.value == cleaned:
            return member
    raise ValueError(f"unknown installer mode: {raw!r}")


def parse_gate_stage(raw: str) -> InstallerGateStage:
    cleaned = raw.strip().lower()
    for member in InstallerGateStage:
        if member.value == cleaned:
            return member
    raise ValueError(f"unknown installer gate stage: {raw!r}")


@dataclass(frozen=True)
class InstallerPlanInput:
    event_name: str
    mode: InstallerMode
    release_tag: str
    pr_labels: str
    pr_head_sha: str
    pr_head_repo: str
    github_sha: str
    github_repository: str


@dataclass(frozen=True)
class InstallerPlan:
    mode: InstallerMode
    release_tag: str
    source_ref: str
    source_repo: str
    run_candidate_lanes: bool
    run_public_lanes: bool
    run_public_macos: bool
    run_catalog_unit_suite: bool


@dataclass(frozen=True)
class CandidateGatePlan:
    allow_candidate_catalog: bool
    allow_candidate_dsh: bool
    source_ref: str
    source_repo: str


@dataclass(frozen=True)
class CandidateCatalogGatePlan:
    allow_candidate_hosts: bool
    source_ref: str
    source_repo: str


def compute_installer_plan(inp: InstallerPlanInput) -> InstallerPlan:
    """Compute all lane booleans and pinned checkout coordinates once."""
    is_pr = WorkflowEvent.from_wire(inp.event_name) is WorkflowEvent.PULL_REQUEST
    labels = {label.strip() for label in inp.pr_labels.split(",") if label.strip()}
    run_candidate_lanes = is_pr and bool(labels & {"ci-full", "ci:full"})
    tag = inp.release_tag.strip()
    run_public_lanes = bool(tag)
    run_public_macos = run_public_lanes and (inp.mode is InstallerMode.RELEASED)
    run_catalog_unit_suite = run_public_lanes or run_candidate_lanes
    source_ref = (inp.pr_head_sha.strip() if is_pr else "") or inp.github_sha.strip()
    source_repo = (inp.pr_head_repo.strip() if is_pr else "") or inp.github_repository.strip()

    return InstallerPlan(
        mode=inp.mode,
        release_tag=tag,
        source_ref=source_ref,
        source_repo=source_repo,
        run_candidate_lanes=run_candidate_lanes,
        run_public_lanes=run_public_lanes,
        run_public_macos=run_public_macos,
        run_catalog_unit_suite=run_catalog_unit_suite,
    )


#: What a gate assumes about each field the `plan` job did not publish.
_ABSENT_INSTALLER_PLAN = InstallerPlan(
    mode=InstallerMode.RELEASED,
    release_tag="",
    source_ref="",
    source_repo="",
    run_candidate_lanes=False,
    run_public_lanes=False,
    run_public_macos=False,
    run_catalog_unit_suite=False,
)


def _upstream_plan(needs: Needs) -> InstallerPlan:
    return parse_need_plan(needs.of(InstallerJob.PLAN), _ABSENT_INSTALLER_PLAN)


def evaluate_candidate_build_gate(needs: Needs) -> CandidateGatePlan:
    plan = _upstream_plan(needs)
    ok = (
        need_result(needs, InstallerJob.PLAN) is NeedResult.SUCCESS
        and need_result(needs, InstallerJob.CANDIDATE_BUILD) is NeedResult.SUCCESS
        and plan.run_candidate_lanes
    )
    source_ref = plan.source_ref
    source_repo = plan.source_repo
    return CandidateGatePlan(
        allow_candidate_catalog=ok,
        allow_candidate_dsh=ok,
        source_ref=source_ref,
        source_repo=source_repo,
    )


def evaluate_candidate_catalog_gate(needs: Needs) -> CandidateCatalogGatePlan:
    plan = _upstream_plan(needs)
    ok = (
        need_result(needs, InstallerJob.PLAN) is NeedResult.SUCCESS
        and need_result(needs, InstallerJob.CANDIDATE_CATALOG) is NeedResult.SUCCESS
        and plan.run_candidate_lanes
    )
    source_ref = plan.source_ref
    source_repo = plan.source_repo
    return CandidateCatalogGatePlan(
        allow_candidate_hosts=ok,
        source_ref=source_ref,
        source_repo=source_repo,
    )


def plan_from_env(env: Mapping[str, str]) -> InstallerPlan:
    return compute_installer_plan(
        InstallerPlanInput(
            event_name=env.get("GITHUB_EVENT_NAME", ""),
            mode=parse_installer_mode(env.get("INSTALLER_MODE", "released")),
            release_tag=env.get("RELEASE_TAG", ""),
            pr_labels=env.get("PR_LABELS", ""),
            pr_head_sha=env.get("PR_HEAD_SHA", ""),
            pr_head_repo=env.get("PR_HEAD_REPO", ""),
            github_sha=env.get("GITHUB_SHA", ""),
            github_repository=env.get("GITHUB_REPOSITORY", ""),
        )
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("plan", help="emit InstallerPlan JSON to GITHUB_OUTPUT")
    gate_cmd = sub.add_parser("gate", help="evaluate Stage-1 installer gate")
    gate_cmd.add_argument("--stage", required=True, choices=[s.value for s in InstallerGateStage])
    args = parser.parse_args(argv)

    out_path = os.environ.get("GITHUB_OUTPUT")
    if args.command == "plan":
        plan = plan_from_env(os.environ)
        encoded = write_typed_plan(plan, out_path)
        print(f"plan={encoded}")
        return 0

    stage = parse_gate_stage(args.stage)
    needs = parse_needs_json(os.environ.get("NEEDS_JSON", "{}"))
    gate_plan: CandidateGatePlan | CandidateCatalogGatePlan = (
        evaluate_candidate_build_gate(needs)
        if stage is InstallerGateStage.CANDIDATE_BUILD
        else evaluate_candidate_catalog_gate(needs)
    )
    encoded = write_typed_plan(gate_plan, out_path)
    print(f"plan={encoded}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
