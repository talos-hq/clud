# pyright: strict
"""Two-stage typed CI planner, gate evaluator, and `ci-ok` plan builder (#3548).

Binds `# ci-plan: ci/ci_plan.py::CiPlan` on `ci.yml:static`,
`# ci-plan: ci/ci_plan.py::PreLintGatePlan` on `ci.yml:pre-lint-gate`,
`# ci-plan: ci/ci_plan.py::PoolBuildsPlan` on `ci.yml:pre-build-gate`,
`# ci-plan: ci/ci_plan.py::PostLinuxBuildGatePlan` on `ci.yml:post-linux-build-gate`,
`# ci-plan: ci/ci_plan.py::PostMacosArmGatePlan` on `ci.yml:post-macos-arm-gate`, and
`# ci-plan: ci/ci_plan.py::CiOkPlan` on `ci.yml:ci-ok`.

Stdlib-only and `# pyright: strict` so every `forge-quick` container executes
with zero installs and stays well inside the 256 MiB cgroup memory ceiling.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import cast

from ci.ci_types import JsonValue
from ci.queue_proof import verify_main_reuse
from ci.run_tests_plan import TestSuite, compute_timeout_minutes
from ci.workflow_plan_dsl import (
    GithubFileEntry,
    NeedResult,
    NeedsMap,
    PlanObject,
    PoolMode,
    WorkflowEvent,
    append_github_file,
    is_self_hosted_labels,
    need_outputs,
    need_plan,
    need_result,
    parse_bool_flag,
    parse_needs_json,
    write_typed_plan,
)


class CiMode(Enum):
    MINIMAL = "minimal"
    EXTENDED = "extended"
    FULL = "full"
    WINDOWS = "windows"
    MACOS = "macos"
    WINDOWS_MACOS = "windows+macos"


class CiGateStage(Enum):
    PRE_LINT = "pre-lint"
    PRE_BUILD = "pre-build"
    POST_LINUX_BUILD = "post-linux-build"
    POST_MACOS_ARM = "post-macos-arm"


def parse_ci_mode(raw: str) -> CiMode:
    cleaned = raw.strip().lower()
    for member in CiMode:
        if member.value == cleaned:
            return member
    raise ValueError(f"unknown CI mode: {raw!r}")


def parse_gate_stage(raw: str) -> CiGateStage:
    cleaned = raw.strip().lower()
    for member in CiGateStage:
        if member.value == cleaned:
            return member
    raise ValueError(f"unknown CI gate stage: {raw!r}")


def _parse_bool(raw: str) -> bool:
    return parse_bool_flag(raw)


@dataclass(frozen=True)
class StaticPreplan:
    """Internal Stage-0 step flags inside `ci.yml:static`."""

    need_ci_lint: bool
    verify_attestations: bool
    check_default_branch_reuse: bool
    dell_pool: bool
    pool_eligible: bool
    dylints_changed: bool


@dataclass(frozen=True)
class CiPlanInput:
    mode: CiMode
    event_name: str
    ref: str
    candidate_sha: str
    source_ref: str
    pool_eligible: bool
    dell_pool: bool
    dylints_changed: bool
    skip_lint: bool
    reuse: bool
    run_linux_integration: bool
    run_linux_harness: bool
    run_hosted_macos_arm: bool
    repository: str = ""
    pr_head_repo: str = ""
    pr_number: str = ""
    queue_reuse: bool = False
    run_windows_x64: bool | None = None
    run_macos_arm_build: bool | None = None
    run_macos_x64: bool | None = None
    run_linux_arm: bool | None = None
    run_windows_arm: bool | None = None


@dataclass(frozen=True)
class CiPlan:
    mode: CiMode
    source_ref: str
    source_repo: str
    save_lint_cache: bool
    lint_cache_suffix: str
    pool_eligible: bool
    dylints_changed: bool
    skip_lint: bool
    skip_lint_reuse: bool
    skip_unit_reuse: bool
    queue_reuse: bool
    run_queue_tests: bool
    run_cache_maint: bool
    run_lint_pool: bool
    run_lint: bool
    run_dylint_crates: bool
    run_pre_build_gate: bool
    run_build_linux_x64: bool
    run_test_linux_x64_integration: bool
    run_test_linux_x64_harness: bool
    run_windows_x64: bool
    run_macos_arm_build: bool
    run_hosted_macos_arm: bool
    run_linux_arm: bool
    run_windows_arm: bool
    run_macos_x64: bool
    run_auto_tag: bool
    run_nightly_report: bool
    run_release_drift_alarm: bool
    run_queue_cache_janitor: bool
    timeout_linux_x64_unit: int
    timeout_linux_x64_integration: int
    timeout_linux_x64_harness: int
    timeout_windows_x64: int
    timeout_macos_arm: int
    timeout_linux_arm: int


@dataclass(frozen=True)
class PreLintGatePlan:
    allow_lint: bool
    source_ref: str
    source_repo: str
    save_lint_cache: bool
    lint_cache_suffix: str
    runner_labels: str


@dataclass(frozen=True)
class PoolBuildsPlan:
    source_ref: str
    source_repo: str
    linux_x64_pool: bool
    run_inline_unit_tests: bool
    publish_linux_x64_bundle: bool
    run_hosted_linux_x64_unit: bool
    allow_dylint_crates: bool
    allow_build_linux_x64: bool
    allow_build_windows_x64: bool
    allow_build_macos_arm: bool
    allow_build_linux_arm: bool
    allow_build_windows_arm: bool
    allow_build_macos_x64: bool
    dylint_crates: str
    linux_x64: str
    linux_x64_integration: str
    linux_x64_harness: str
    windows_x64: str
    macos_arm: str
    linux_arm: str
    windows_arm: str
    macos_x64: str
    macos_darling: str
    macos_kvm: str


@dataclass(frozen=True)
class PostLinuxBuildGatePlan:
    allow_unit: bool
    allow_integration: bool
    allow_harness: bool
    source_ref: str
    unit_shards: tuple[str, ...]
    integration_runner: str
    harness_runner: str
    timeout_unit: int
    timeout_integration: int
    timeout_harness: int


@dataclass(frozen=True)
class PostMacosArmGatePlan:
    allow_test_macos_arm: bool
    source_ref: str
    timeout_macos_arm: int


@dataclass(frozen=True)
class CiOkPlan:
    verified: bool
    allow_auto_tag: bool
    source_ref: str


def compute_pool_eligible(
    *,
    forge_pool_labels: str,
    pool_mode: str,
    is_fork: bool,
    event_name: str,
    pr_head_repo: str,
    repository: str,
) -> bool:
    """RUN-007 / #3006: trusted non-fork refs route onto the Forge-CI Dell pool."""
    if not forge_pool_labels.strip():
        return False
    if PoolMode.from_wire(pool_mode) is PoolMode.HOSTED:
        return False
    event = WorkflowEvent.from_wire(event_name)
    if is_fork or event is WorkflowEvent.PULL_REQUEST_TARGET:
        return False
    return event is not WorkflowEvent.PULL_REQUEST or pr_head_repo.strip() == repository.strip()


def detect_dylints_changed(*, effective_event: str, changed_files_path: str) -> bool:
    """GEN-019: PRs and merge groups run `dylint-crates` only when `dylints/` changed."""
    if WorkflowEvent.from_wire(effective_event) not in (
        WorkflowEvent.PULL_REQUEST,
        WorkflowEvent.MERGE_GROUP,
    ):
        return True
    if not changed_files_path.strip():
        return False
    path = Path(changed_files_path)
    if not path.is_file():
        return False
    return any(
        line.strip().startswith("dylints/")
        for line in path.read_text(encoding="utf-8").splitlines()
    )


def compute_static_preplan(env: Mapping[str, str]) -> StaticPreplan:
    """Compute step-level gates inside `ci.yml:static` before mode/reuse steps."""
    raw_event = env.get("GITHUB_EVENT_NAME", "").strip()
    event = WorkflowEvent.from_wire(raw_event)
    candidate_sha = env.get("CANDIDATE_SHA", "").strip()
    effective_event = WorkflowEvent.WORKFLOW_DISPATCH.to_wire() if candidate_sha else raw_event
    ref = env.get("GITHUB_REF", "").strip()
    repo = env.get("GITHUB_REPOSITORY", "").strip()
    pr_head_repo = env.get("PR_HEAD_REPO", "").strip()
    is_fork = _parse_bool(env.get("IS_FORK", "false"))
    forge_pool_labels = env.get("FORGE_POOL_LABELS", "").strip()
    pool_mode = env.get("CLUD_LINUX_X64_POOL_MODE", "").strip()

    is_main_push = event is WorkflowEvent.PUSH and ref == "refs/heads/main"
    is_same_repo_pr = event is WorkflowEvent.PULL_REQUEST and pr_head_repo == repo
    verify_attestations = (not candidate_sha) and (
        event is WorkflowEvent.MERGE_GROUP or is_same_repo_pr
    )
    check_default_branch_reuse = is_main_push and (not candidate_sha)
    need_ci_lint = verify_attestations or check_default_branch_reuse
    dell_pool = bool(forge_pool_labels) and PoolMode.from_wire(pool_mode) is not PoolMode.HOSTED
    pool_eligible = compute_pool_eligible(
        forge_pool_labels=forge_pool_labels,
        pool_mode=pool_mode,
        is_fork=is_fork,
        event_name=raw_event,
        pr_head_repo=pr_head_repo,
        repository=repo,
    )
    dylints_changed = detect_dylints_changed(
        effective_event=effective_event,
        changed_files_path=env.get("CHANGED_FILES", ""),
    )
    return StaticPreplan(
        need_ci_lint=need_ci_lint,
        verify_attestations=verify_attestations,
        check_default_branch_reuse=check_default_branch_reuse,
        dell_pool=dell_pool,
        pool_eligible=pool_eligible,
        dylints_changed=dylints_changed,
    )


def compute_ci_plan(inp: CiPlanInput) -> CiPlan:
    """Compute all Stage-2 lane booleans and test timeouts once."""
    event = WorkflowEvent.from_wire(inp.event_name)
    if event is WorkflowEvent.SCHEDULE:
        if inp.mode is not CiMode.FULL:
            raise ValueError(f"nightly run resolved mode {inp.mode.value!r}, not 'full'")
        if inp.skip_lint or inp.reuse:
            raise ValueError("nightly run must not skip or reuse any job")

    is_main_push = event is WorkflowEvent.PUSH and inp.ref == "refs/heads/main"
    is_candidate = bool(inp.candidate_sha.strip())
    # Verified default-branch reuse (#3602): applies on both Dell pool and
    # hosted fallback so tree-identical main pushes reuse merge_group unit
    # coverage instead of re-running unit tests.
    skip_unit_reuse = is_main_push and (not is_candidate) and inp.reuse
    # Non-full tree-identical main pushes reuse the merge_group Lint verdict
    # (verified live by ci-lint gate via --default-branch-reuse) instead of
    # queueing a duplicate Lint run. Full / candidate / nightly runs always lint.
    skip_lint_reuse = (
        is_main_push and (not is_candidate) and inp.reuse and inp.mode is not CiMode.FULL
    )

    queue_reuse = (
        is_main_push and not is_candidate and inp.queue_reuse and inp.mode is CiMode.MINIMAL
    )
    run_lint = not (inp.skip_lint or skip_lint_reuse or queue_reuse)
    run_integration = inp.mode in (CiMode.EXTENDED, CiMode.FULL) or inp.run_linux_integration
    run_harness = inp.mode in (CiMode.EXTENDED, CiMode.FULL) or inp.run_linux_harness
    run_windows_x64 = (
        inp.run_windows_x64
        if inp.run_windows_x64 is not None
        else inp.mode in (CiMode.EXTENDED, CiMode.FULL, CiMode.WINDOWS, CiMode.WINDOWS_MACOS)
    )
    run_macos_arm_build = (
        inp.run_macos_arm_build
        if inp.run_macos_arm_build is not None
        else inp.mode in (CiMode.FULL, CiMode.MACOS, CiMode.WINDOWS_MACOS)
    )
    run_linux_arm = inp.run_linux_arm if inp.run_linux_arm is not None else inp.mode is CiMode.FULL
    run_windows_arm = (
        inp.run_windows_arm if inp.run_windows_arm is not None else inp.mode is CiMode.FULL
    )
    run_macos_x64 = (
        inp.run_macos_x64
        if inp.run_macos_x64 is not None
        else inp.mode in (CiMode.FULL, CiMode.MACOS, CiMode.WINDOWS_MACOS)
    )
    # GEN-047: pull requests, merge groups and ordinary pushes never build or
    # test Windows or macOS, whatever the label or changed paths say;
    # cross-target `soldr lint` is their compile proof. The nightly run and the
    # release's exact-SHA full CI (a candidate SHA) own the native lanes.
    native_allowed = is_candidate or event not in (
        WorkflowEvent.PULL_REQUEST,
        WorkflowEvent.MERGE_GROUP,
        WorkflowEvent.PUSH,
    )
    run_windows_x64 = native_allowed and run_windows_x64
    run_windows_arm = native_allowed and run_windows_arm
    run_macos_arm_build = native_allowed and run_macos_arm_build
    run_macos_x64 = native_allowed and run_macos_x64
    is_pr = event is WorkflowEvent.PULL_REQUEST
    # CI OK independently checks the base policy and exact queue tree.
    # The proof covers cross compilation via Clippy, never test execution.
    verified = inp.skip_lint and not is_candidate and bool(inp.repository)
    queue_tests = verified and event is WorkflowEvent.MERGE_GROUP
    verified_pr = verified and is_pr and inp.pr_head_repo == inp.repository
    # #3677: the queue owns all selected coverage deferred by an attested PR.
    # Its direct Rust and Python jobs always own the Linux unit suites.
    selected = any(
        (
            run_integration,
            run_harness,
            run_windows_x64,
            run_macos_arm_build,
            run_linux_arm,
            run_windows_arm,
            run_macos_x64,
        )
    )
    run_builds = not (verified_pr or (queue_tests and not selected) or queue_reuse)
    source_repo = (inp.pr_head_repo.strip() if is_pr else "") or inp.repository.strip()
    pr_num = inp.pr_number.strip()
    lint_cache_suffix = f"pr-{pr_num}" if pr_num else ""

    return CiPlan(
        mode=inp.mode,
        source_ref=inp.source_ref.strip(),
        source_repo=source_repo,
        save_lint_cache=is_main_push,
        lint_cache_suffix=lint_cache_suffix,
        pool_eligible=inp.pool_eligible,
        dylints_changed=inp.dylints_changed,
        skip_lint=inp.skip_lint,
        skip_lint_reuse=skip_lint_reuse,
        skip_unit_reuse=skip_unit_reuse,
        queue_reuse=queue_reuse,
        run_queue_tests=queue_tests,
        run_cache_maint=is_main_push and (not is_candidate),
        run_lint_pool=run_lint,
        run_lint=run_lint,
        run_dylint_crates=(run_builds or queue_tests) and inp.dylints_changed,
        run_pre_build_gate=run_builds or (queue_tests and inp.dylints_changed),
        run_build_linux_x64=run_builds,
        run_test_linux_x64_integration=run_builds and run_integration,
        run_test_linux_x64_harness=run_builds and run_harness,
        run_windows_x64=run_builds and run_windows_x64,
        run_macos_arm_build=run_builds and run_macos_arm_build,
        run_hosted_macos_arm=run_builds and native_allowed and inp.run_hosted_macos_arm,
        run_linux_arm=run_builds and run_linux_arm,
        run_windows_arm=run_builds and run_windows_arm,
        run_macos_x64=run_builds and run_macos_x64,
        run_auto_tag=is_main_push and (not is_candidate),
        run_nightly_report=event is WorkflowEvent.SCHEDULE,
        run_release_drift_alarm=(not is_candidate)
        and (event is WorkflowEvent.SCHEDULE or is_main_push),
        run_queue_cache_janitor=(not is_candidate)
        and (event is WorkflowEvent.MERGE_GROUP or is_main_push),
        timeout_linux_x64_unit=compute_timeout_minutes(
            "x86_64-unknown-linux-gnu", TestSuite.UNIT, has_runner_labels=False
        ),
        timeout_linux_x64_integration=compute_timeout_minutes(
            "x86_64-unknown-linux-gnu", TestSuite.INTEGRATION, has_runner_labels=True
        ),
        timeout_linux_x64_harness=compute_timeout_minutes(
            "x86_64-unknown-linux-gnu", TestSuite.HARNESS, has_runner_labels=True
        ),
        timeout_windows_x64=compute_timeout_minutes(
            "x86_64-pc-windows-msvc", TestSuite.UNIT, has_runner_labels=False
        ),
        timeout_macos_arm=compute_timeout_minutes(
            "aarch64-apple-darwin", TestSuite.UNIT, has_runner_labels=False
        ),
        timeout_linux_arm=compute_timeout_minutes(
            "aarch64-unknown-linux-gnu", TestSuite.UNIT, has_runner_labels=False
        ),
    )


def _runner_output(outputs: PlanObject, key: str) -> str:
    raw = outputs.get(key)
    if isinstance(raw, str) and raw.strip():
        return raw.strip()
    return '"ubuntu-24.04"'


def evaluate_pre_lint_gate(needs: NeedsMap) -> PreLintGatePlan:
    static_ok = need_result(needs, "static") is NeedResult.SUCCESS
    cache_ok = need_result(needs, "cache-maint").is_ok_or_skipped()
    pool_ok = need_result(needs, "lint-pool").is_ok_or_skipped()
    plan = need_plan(needs, "static")
    allow = static_ok and cache_ok and pool_ok and bool(plan.get("run_lint", False))
    runner_labels = _runner_output(need_outputs(needs, "lint-pool"), "runner-labels")
    return PreLintGatePlan(
        allow_lint=allow,
        source_ref=str(plan.get("source_ref") or ""),
        source_repo=str(plan.get("source_repo") or ""),
        save_lint_cache=bool(plan.get("save_lint_cache", False)),
        lint_cache_suffix=str(plan.get("lint_cache_suffix") or ""),
        runner_labels=runner_labels,
    )


def evaluate_pre_build_gate(needs: NeedsMap, *, forge_pool_labels: str) -> PoolBuildsPlan:
    static_ok = need_result(needs, "static") is NeedResult.SUCCESS
    cache_ok = need_result(needs, "cache-maint").is_ok_or_skipped()
    pool_ok = need_result(needs, "pool-builds").is_ok_or_skipped()
    plan = need_plan(needs, "static")
    pool_out = need_outputs(needs, "pool-builds")

    # #3633: keep Dell forge-pool dedicated to Rust builds and unattested Lint;
    # run all 6 Linux integration + harness shards on hosted ubuntu-24.04 (2s
    # startup, matching test-linux-x64-unit) instead of starving the 3-host pool.
    _ = forge_pool_labels
    hosted_linux_runner = '"ubuntu-24.04"'
    linux_x64 = _runner_output(pool_out, "linux_x64")
    linux_x64_pool = is_self_hosted_labels(linux_x64)
    units_covered = bool(plan.get("skip_unit_reuse", False) or plan.get("run_queue_tests", False))
    # #3602: Dell pool runs ONLY fast Rust unit tests (~2m) inline; hosted
    # ubuntu-24.04 runs the 3 sharded Python unit jobs (py1of3..py3of3)
    # concurrently so the 21m serial Python suite never blocks the Dell pool.
    run_inline_unit = linux_x64_pool and not units_covered
    run_hosted_unit = not units_covered
    publish_bundle = (
        run_hosted_unit
        or bool(plan.get("run_test_linux_x64_integration", False))
        or bool(plan.get("run_test_linux_x64_harness", False))
    )

    base_ok = static_ok and pool_ok
    return PoolBuildsPlan(
        source_ref=str(plan.get("source_ref") or ""),
        source_repo=str(plan.get("source_repo") or ""),
        linux_x64_pool=linux_x64_pool,
        run_inline_unit_tests=run_inline_unit,
        publish_linux_x64_bundle=publish_bundle,
        run_hosted_linux_x64_unit=run_hosted_unit,
        allow_dylint_crates=base_ok and bool(plan.get("run_dylint_crates", False)),
        allow_build_linux_x64=base_ok and cache_ok and bool(plan.get("run_build_linux_x64", False)),
        allow_build_windows_x64=base_ok and bool(plan.get("run_windows_x64", False)),
        allow_build_macos_arm=base_ok and bool(plan.get("run_macos_arm_build", False)),
        allow_build_linux_arm=base_ok and bool(plan.get("run_linux_arm", False)),
        allow_build_windows_arm=base_ok and bool(plan.get("run_windows_arm", False)),
        allow_build_macos_x64=base_ok and bool(plan.get("run_macos_x64", False)),
        dylint_crates=_runner_output(pool_out, "dylint_crates"),
        linux_x64=linux_x64,
        linux_x64_integration=hosted_linux_runner,
        linux_x64_harness=hosted_linux_runner,
        windows_x64=_runner_output(pool_out, "windows_x64"),
        macos_arm=_runner_output(pool_out, "macos_arm"),
        linux_arm=_runner_output(pool_out, "linux_arm"),
        windows_arm=_runner_output(pool_out, "windows_arm"),
        macos_x64=_runner_output(pool_out, "macos_x64"),
        macos_darling=_runner_output(pool_out, "macos_darling"),
        macos_kvm=_runner_output(pool_out, "macos_kvm"),
    )


_PY_UNIT_SHARDS: tuple[str, ...] = ("py1of3", "py2of3", "py3of3")
_HOSTED_UNIT_SHARDS: tuple[str, ...] = ("rust", "py1of3", "py2of3", "py3of3")


def evaluate_post_linux_build_gate(needs: NeedsMap) -> PostLinuxBuildGatePlan:
    static_ok = need_result(needs, "static") is NeedResult.SUCCESS
    pre_ok = need_result(needs, "pre-build-gate") is NeedResult.SUCCESS
    build_ok = need_result(needs, "build-linux-x64") is NeedResult.SUCCESS
    plan = need_plan(needs, "static")
    pre_plan = need_plan(needs, "pre-build-gate")
    ready = static_ok and pre_ok and build_ok
    linux_x64_pool = bool(pre_plan.get("linux_x64_pool", False))
    return PostLinuxBuildGatePlan(
        allow_unit=ready and bool(pre_plan.get("run_hosted_linux_x64_unit", False)),
        allow_integration=ready and bool(plan.get("run_test_linux_x64_integration", False)),
        allow_harness=ready and bool(plan.get("run_test_linux_x64_harness", False)),
        source_ref=str(plan.get("source_ref") or ""),
        unit_shards=_PY_UNIT_SHARDS if linux_x64_pool else _HOSTED_UNIT_SHARDS,
        integration_runner=str(pre_plan.get("linux_x64_integration") or '"ubuntu-24.04"'),
        harness_runner=str(pre_plan.get("linux_x64_harness") or '"ubuntu-24.04"'),
        timeout_unit=int(cast(int, plan.get("timeout_linux_x64_unit", 20))),
        timeout_integration=int(cast(int, plan.get("timeout_linux_x64_integration", 45))),
        timeout_harness=int(cast(int, plan.get("timeout_linux_x64_harness", 45))),
    )


def evaluate_post_macos_arm_gate(needs: NeedsMap) -> PostMacosArmGatePlan:
    static_ok = need_result(needs, "static") is NeedResult.SUCCESS
    build_ok = need_result(needs, "build-macos-arm") is NeedResult.SUCCESS
    plan = need_plan(needs, "static")
    return PostMacosArmGatePlan(
        allow_test_macos_arm=static_ok
        and build_ok
        and bool(plan.get("run_hosted_macos_arm", False)),
        source_ref=str(plan.get("source_ref") or ""),
        timeout_macos_arm=int(cast(int, plan.get("timeout_macos_arm", 60))),
    )


_PY_UNIT_SHARD_NAMES: frozenset[str] = frozenset(
    {
        "Test linux-x64 (unit) (py1of3) / x86_64-unknown-linux-gnu unit",
        "Test linux-x64 (unit) (py2of3) / x86_64-unknown-linux-gnu unit",
        "Test linux-x64 (unit) (py3of3) / x86_64-unknown-linux-gnu unit",
    }
)
_DELL_UNIT_REUSE_JOB_NAMES: frozenset[str] = _PY_UNIT_SHARD_NAMES | {
    "Build linux-x64 / x86_64-unknown-linux-gnu",
}
_HOSTED_UNIT_SHARD_NAMES: frozenset[str] = _PY_UNIT_SHARD_NAMES | {
    "Test linux-x64 (unit) (rust) / x86_64-unknown-linux-gnu unit",
}


# stringly: edge
def _hosted_unit_reuse_verified(
    reuse_doc: object, push_sha: str, *, linux_x64_pool: bool = False
) -> bool:
    if not isinstance(reuse_doc, Mapping):
        return False
    doc = cast(Mapping[str, object], reuse_doc)
    event_val = doc.get("event_name") if "event_name" in doc else doc.get("event")
    if doc.get("reuse") is not True or event_val != "push":
        return False
    if push_sha and doc.get("sha") != push_sha:
        return False
    raw_jobs = doc.get("jobs")
    if not isinstance(raw_jobs, list):
        return False
    proved: set[str] = set()
    for item in cast(list[object], raw_jobs):
        if not isinstance(item, Mapping):
            continue
        row = cast(Mapping[str, object], item)
        name = row.get("name")
        if isinstance(name, str) and row.get("conclusion") == "success":
            proved.add(name)
    required_names = _DELL_UNIT_REUSE_JOB_NAMES if linux_x64_pool else _HOSTED_UNIT_SHARD_NAMES
    return required_names <= proved


@dataclass(frozen=True)
class _ConditionalRequiredJobs:
    flag: str
    jobs: tuple[str, ...]


_CONDITIONAL_REQUIRED_JOBS: tuple[_ConditionalRequiredJobs, ...] = (
    _ConditionalRequiredJobs("run_queue_tests", ("queue-rust", "queue-python", "queue-policy")),
    _ConditionalRequiredJobs("run_dylint_crates", ("dylint-crates",)),
    _ConditionalRequiredJobs("run_test_linux_x64_integration", ("test-linux-x64-integration",)),
    _ConditionalRequiredJobs("run_test_linux_x64_harness", ("test-linux-x64-harness",)),
    _ConditionalRequiredJobs("run_windows_x64", ("build-windows-x64", "test-windows-x64")),
    _ConditionalRequiredJobs("run_macos_arm_build", ("build-macos-arm", "post-macos-arm-gate")),
    _ConditionalRequiredJobs("run_linux_arm", ("build-linux-arm", "test-linux-arm")),
    _ConditionalRequiredJobs("run_windows_arm", ("build-windows-arm", "test-windows-arm")),
    _ConditionalRequiredJobs("run_macos_x64", ("build-macos-x64", "test-macos-x64")),
)


# stringly: edge
def _exact_main_proof(reuse_doc: object, push_sha: str) -> bool:
    if not push_sha or not isinstance(reuse_doc, Mapping):
        return False
    evidence = cast(Mapping[str, object], reuse_doc)
    return (
        evidence.get("proving_sha") == push_sha
        and evidence.get("sha") == push_sha
        and evidence.get("ref") == "refs/heads/main"
        and evidence.get("event_name") == "push"
        and evidence.get("reuse") is True
    )


def compute_ci_ok_gate_plan(
    needs: NeedsMap,
    *,
    reuse_doc: object = None,
    push_sha: str = "",
) -> PlanObject:
    """Compute the exact `required_jobs` list for `ci-lint gate --plan`."""
    plan = need_plan(needs, "static")
    pre_plan = need_plan(needs, "pre-build-gate")

    required = ["static", "lint"]
    # ci-lint gate rechecks each skipped queue job against GitHub by ID and SHA.
    if plan.get("queue_reuse") is True:
        if not _exact_main_proof(reuse_doc, push_sha):
            raise ValueError("queue reuse requires proof for the exact main commit")
        required = ["static", "queue-rust", "queue-python", "queue-policy"]
    elif plan.get("run_build_linux_x64") is not False or plan.get("skip_lint") is not True:
        required.extend(
            [
                "pre-lint-gate",
                "pre-build-gate",
                "build-linux-x64",
                "post-linux-build-gate",
            ]
        )
        linux_x64_pool = bool(pre_plan.get("linux_x64_pool", False))
        skip_unit = bool(plan.get("skip_unit_reuse", False)) and _hosted_unit_reuse_verified(
            reuse_doc, push_sha, linux_x64_pool=linux_x64_pool
        )
        if not skip_unit and plan.get("run_queue_tests") is not True:
            required.append("test-linux-x64-unit")
    for entry in _CONDITIONAL_REQUIRED_JOBS:
        if bool(plan.get(entry.flag, False)):
            required.extend(entry.jobs)
    if bool(plan.get("run_macos_arm_build", False)) and bool(
        plan.get("run_hosted_macos_arm", False)
    ):
        required.append("test-macos-arm")

    # Any failed or cancelled job in `needs` is ALWAYS required so failures
    # remain visible regardless of plan flags.
    seen = set(required)
    for job_id in sorted(needs):
        if job_id not in seen and need_result(needs, job_id).is_failed_or_cancelled():
            required.append(job_id)
            seen.add(job_id)

    return PlanObject({"required_jobs": required, "mergeable": True})


def compute_ci_ok_plan(needs: NeedsMap, *, verified: bool) -> CiOkPlan:
    plan = need_plan(needs, "static")
    return CiOkPlan(
        verified=verified,
        allow_auto_tag=verified and bool(plan.get("run_auto_tag", False)),
        source_ref=str(plan.get("source_ref") or ""),
    )


def _cmd_preplan(out_path: str | None) -> int:
    preplan = compute_static_preplan(os.environ)
    encoded = write_typed_plan(preplan, out_path, key="preplan")
    print(f"preplan={encoded}")
    return 0


def _parse_routing_bool(routing: PlanObject, key: str) -> bool | None:
    if key not in routing:
        return None
    val = routing[key]
    if isinstance(val, bool):
        return val
    raise ValueError(f"routing JSON field {key!r} must be a bool, got {type(val).__name__}")


def _cmd_plan(out_path: str | None) -> int:
    env = os.environ.copy()
    preplan = parse_needs_json(env.get("PREPLAN_JSON", "{}"))
    routing_raw = env.get("ROUTING_JSON", "").strip()
    if not routing_raw:
        raise ValueError("ROUTING_JSON is required (structured JSON output from ci.ci_matrix)")
    routing = PlanObject(parse_needs_json(routing_raw))
    raw_tier = routing.get("tier")
    if not isinstance(raw_tier, str) or not raw_tier.strip():
        raise ValueError(f"ROUTING_JSON missing string 'tier': {routing_raw!r}")
    inp = CiPlanInput(
        mode=parse_ci_mode(raw_tier),
        event_name=env.get("GITHUB_EVENT_NAME", "").strip(),
        ref=env.get("GITHUB_REF", "").strip(),
        candidate_sha=env.get("CANDIDATE_SHA", "").strip(),
        source_ref=env["SOURCE_REF"].strip(),
        repository=env.get("GITHUB_REPOSITORY", "").strip(),
        pr_head_repo=env.get("PR_HEAD_REPO", "").strip(),
        pr_number=env.get("PR_NUMBER", "").strip(),
        pool_eligible=bool(preplan.get("pool_eligible", False)),
        dell_pool=bool(preplan.get("dell_pool", False)),
        dylints_changed=bool(preplan.get("dylints_changed", False)),
        skip_lint=_parse_bool(env.get("SKIP_LINT", "false")),
        reuse=_parse_bool(env.get("REUSE", "false")),
        queue_reuse=_parse_bool(env.get("QUEUE_REUSE", "false")),
        run_linux_integration=bool(_parse_routing_bool(routing, "run_linux_integration") or False),
        run_linux_harness=bool(_parse_routing_bool(routing, "run_linux_harness") or False),
        run_hosted_macos_arm=bool(_parse_routing_bool(routing, "run_hosted_macos_arm") or False),
        run_windows_x64=_parse_routing_bool(routing, "run_windows_x64"),
        run_macos_arm_build=_parse_routing_bool(routing, "run_macos_arm_build"),
        run_macos_x64=_parse_routing_bool(routing, "run_macos_x64"),
        run_linux_arm=_parse_routing_bool(routing, "run_linux_arm"),
        run_windows_arm=_parse_routing_bool(routing, "run_windows_arm"),
    )
    plan = compute_ci_plan(inp)
    encoded = write_typed_plan(plan, out_path)
    print(f"plan={encoded}")
    return 0


def with_selected_runners(stage: CiGateStage, needs: PlanObject, raw: str) -> PlanObject:
    """Present the runner selector steps of a gate job as its selector `need`.

    The selectors run as steps of the gate job itself, so a failed selector
    fails that job and every lane behind it.
    """
    if stage is CiGateStage.PRE_LINT:
        selector = "lint-pool"
    elif stage is CiGateStage.PRE_BUILD:
        selector = "pool-builds"
    else:
        return needs
    if not raw.strip():
        raise ValueError(f"--selected-runners is required for the {stage} gate")
    merged = PlanObject(needs)
    merged[selector] = PlanObject(result="success", outputs=parse_needs_json(raw))
    return merged


def _cmd_gate(stage_raw: str, out_path: str | None, selected: str) -> int:
    stage = parse_gate_stage(stage_raw)
    needs = parse_needs_json(os.environ.get("NEEDS_JSON", "{}"))
    needs = with_selected_runners(stage, needs, selected)
    if stage is CiGateStage.PRE_LINT:
        res = evaluate_pre_lint_gate(needs)
        encoded = write_typed_plan(res, out_path)
        append_github_file(
            out_path,
            [
                GithubFileEntry("runner_labels", res.runner_labels),
            ],
        )
        print(f"plan={encoded}")
        return 0
    if stage is CiGateStage.PRE_BUILD:
        res_build = evaluate_pre_build_gate(
            needs, forge_pool_labels=os.environ.get("FORGE_POOL_LABELS", "")
        )
        encoded = write_typed_plan(res_build, out_path)
        append_github_file(
            out_path, [GithubFileEntry("dylint_crates_runner", res_build.dylint_crates)]
        )
        print(f"plan={encoded}")
        return 0
    if stage is CiGateStage.POST_LINUX_BUILD:
        res_post = evaluate_post_linux_build_gate(needs)
        encoded = write_typed_plan(res_post, out_path)
        append_github_file(
            out_path,
            [
                GithubFileEntry(
                    "unit_shards",
                    json.dumps(list(res_post.unit_shards), separators=(",", ":")),
                )
            ],
        )
        print(f"plan={encoded}")
        return 0
    encoded = write_typed_plan(evaluate_post_macos_arm_gate(needs), out_path)
    print(f"plan={encoded}")
    return 0


# stringly: edge
def _cmd_gate_plan(needs_path: Path, reuse_path: Path | None, out_path: Path) -> int:
    needs = parse_needs_json(needs_path.read_text(encoding="utf-8"))
    reuse_doc: JsonValue = None
    if reuse_path is not None and reuse_path.is_file():
        text = reuse_path.read_text(encoding="utf-8").strip()
        if text and text != "null":
            reuse_doc = json.loads(text)
    env = os.environ
    sha = env.get("GITHUB_SHA", "").strip()
    gate_plan = compute_ci_ok_gate_plan(needs, reuse_doc=reuse_doc, push_sha=sha)
    if need_plan(needs, "static").get("queue_reuse") is True:
        verify_main_reuse(reuse_doc, sha, env)
    out_path.write_text(json.dumps(gate_plan, separators=(",", ":")) + "\n", encoding="utf-8")
    return 0


def _cmd_ci_ok_plan(needs_path: Path, verified: bool, out_path: str | None) -> int:
    needs = parse_needs_json(needs_path.read_text(encoding="utf-8"))
    encoded = write_typed_plan(compute_ci_ok_plan(needs, verified=verified), out_path)
    print(f"plan={encoded}")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("preplan", help="compute static pre-step flags")
    sub.add_parser("plan", help="emit CiPlan JSON to GITHUB_OUTPUT")
    gate_cmd = sub.add_parser("gate", help="evaluate a Stage-1 CI gate")
    gate_cmd.add_argument("--stage", required=True, choices=[s.value for s in CiGateStage])
    gate_cmd.add_argument("--selected-runners", default="", help="JSON of the selector outputs")
    gp_cmd = sub.add_parser("gate-plan", help="write required_jobs plan.json for ci-lint gate")
    gp_cmd.add_argument("--needs", required=True, type=Path)
    gp_cmd.add_argument("--reuse", type=Path, default=None)
    gp_cmd.add_argument("--out", required=True, type=Path)
    ok_cmd = sub.add_parser("ci-ok-plan", help="emit CiOkPlan JSON to GITHUB_OUTPUT")
    ok_cmd.add_argument("--needs", required=True, type=Path)
    ok_cmd.add_argument("--verified", action="store_true")
    args = parser.parse_args(argv)

    out_path = os.environ.get("GITHUB_OUTPUT")
    if args.command == "preplan":
        return _cmd_preplan(out_path)
    if args.command == "plan":
        return _cmd_plan(out_path)
    if args.command == "gate":
        return _cmd_gate(args.stage, out_path, args.selected_runners)
    if args.command == "gate-plan":
        return _cmd_gate_plan(args.needs, args.reuse, args.out)
    return _cmd_ci_ok_plan(args.needs, args.verified, out_path)


if __name__ == "__main__":
    sys.exit(main())
