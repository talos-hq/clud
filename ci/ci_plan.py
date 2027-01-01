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
from dataclasses import dataclass, replace
from enum import Enum
from pathlib import Path
from typing import TypedDict

from ci.ci_ok_attempt import JobConclusion
from ci.ci_types import JsonObject, parse_object
from ci.queue_proof import ReuseProof, parse_reuse_document, verify_main_reuse
from ci.run_tests_plan import TestSuite, compute_timeout_minutes
from ci.workflow_plan_dsl import (
    GithubFileEntry,
    Need,
    NeedResult,
    Needs,
    PoolMode,
    WorkflowEvent,
    append_github_file,
    is_self_hosted_labels,
    need_result,
    parse_bool_flag,
    parse_need_plan,
    parse_needs_json,
    parse_plan,
    write_typed_plan,
)


class CiMode(Enum):
    MINIMAL = "minimal"
    EXTENDED = "extended"
    FULL = "full"
    WINDOWS = "windows"
    MACOS = "macos"
    WINDOWS_MACOS = "windows+macos"

    def to_wire(self) -> str:
        return self.value


class CiGateStage(Enum):
    PRE_LINT = "pre-lint"
    PRE_BUILD = "pre-build"
    POST_LINUX_BUILD = "post-linux-build"
    POST_MACOS_ARM = "post-macos-arm"

    def to_wire(self) -> str:
        return self.value


class CiJob(Enum):
    """The `ci.yml` jobs the gates read or require."""

    STATIC = "static"
    LINT_POOL = "lint-pool"
    CACHE_MAINT = "cache-maint"
    PRE_LINT_GATE = "pre-lint-gate"
    LINT = "lint"
    POOL_BUILDS = "pool-builds"
    PRE_BUILD_GATE = "pre-build-gate"
    DYLINT_CRATES = "dylint-crates"
    BUILD_LINUX_X64 = "build-linux-x64"
    POST_LINUX_BUILD_GATE = "post-linux-build-gate"
    TEST_LINUX_X64_UNIT = "test-linux-x64-unit"
    TEST_LINUX_X64_INTEGRATION = "test-linux-x64-integration"
    TEST_LINUX_X64_HARNESS = "test-linux-x64-harness"
    BUILD_WINDOWS_X64 = "build-windows-x64"
    TEST_WINDOWS_X64 = "test-windows-x64"
    BUILD_MACOS_ARM = "build-macos-arm"
    POST_MACOS_ARM_GATE = "post-macos-arm-gate"
    TEST_MACOS_ARM = "test-macos-arm"
    BUILD_LINUX_ARM = "build-linux-arm"
    TEST_LINUX_ARM = "test-linux-arm"
    BUILD_WINDOWS_ARM = "build-windows-arm"
    TEST_WINDOWS_ARM = "test-windows-arm"
    BUILD_MACOS_X64 = "build-macos-x64"
    TEST_MACOS_X64 = "test-macos-x64"
    QUEUE_RUST = "queue-rust"
    QUEUE_PYTHON = "queue-python"
    QUEUE_POLICY = "queue-policy"

    def to_wire(self) -> str:
        return self.value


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
    pool_mode: PoolMode,
    is_fork: bool,
    event_name: str,
    pr_head_repo: str,
    repository: str,
) -> bool:
    """RUN-007 / #3006: trusted non-fork refs route onto the Forge-CI Dell pool."""
    if not forge_pool_labels.strip():
        return False
    if pool_mode is PoolMode.HOSTED:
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
    pool_mode = PoolMode.from_wire(env.get("CLUD_LINUX_X64_POOL_MODE", "").strip())

    is_main_push = event is WorkflowEvent.PUSH and ref == "refs/heads/main"
    is_same_repo_pr = event is WorkflowEvent.PULL_REQUEST and pr_head_repo == repo
    verify_attestations = (not candidate_sha) and (
        event is WorkflowEvent.MERGE_GROUP or is_same_repo_pr
    )
    check_default_branch_reuse = is_main_push and (not candidate_sha)
    need_ci_lint = verify_attestations or check_default_branch_reuse
    dell_pool = bool(forge_pool_labels) and pool_mode is not PoolMode.HOSTED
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
            raise ValueError(f"nightly run resolved mode {inp.mode.to_wire()!r}, not 'full'")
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


_HOSTED_RUNNER = '"ubuntu-24.04"'

#: What a gate assumes about each field `static` did not publish.
_ABSENT_CI_PLAN = CiPlan(
    mode=CiMode.MINIMAL,
    source_ref="",
    source_repo="",
    save_lint_cache=False,
    lint_cache_suffix="",
    pool_eligible=False,
    dylints_changed=False,
    skip_lint=False,
    skip_lint_reuse=False,
    skip_unit_reuse=False,
    queue_reuse=False,
    run_queue_tests=False,
    run_cache_maint=False,
    run_lint_pool=False,
    run_lint=False,
    run_dylint_crates=False,
    run_pre_build_gate=False,
    run_build_linux_x64=False,
    run_test_linux_x64_integration=False,
    run_test_linux_x64_harness=False,
    run_windows_x64=False,
    run_macos_arm_build=False,
    run_hosted_macos_arm=False,
    run_linux_arm=False,
    run_windows_arm=False,
    run_macos_x64=False,
    run_auto_tag=False,
    run_nightly_report=False,
    run_release_drift_alarm=False,
    run_queue_cache_janitor=False,
    timeout_linux_x64_unit=20,
    timeout_linux_x64_integration=45,
    timeout_linux_x64_harness=45,
    timeout_windows_x64=60,
    timeout_macos_arm=60,
    timeout_linux_arm=60,
)

#: The same for `pre-build-gate`.
_ABSENT_POOL_BUILDS_PLAN = PoolBuildsPlan(
    source_ref="",
    source_repo="",
    linux_x64_pool=False,
    run_inline_unit_tests=False,
    publish_linux_x64_bundle=False,
    run_hosted_linux_x64_unit=False,
    allow_dylint_crates=False,
    allow_build_linux_x64=False,
    allow_build_windows_x64=False,
    allow_build_macos_arm=False,
    allow_build_linux_arm=False,
    allow_build_windows_arm=False,
    allow_build_macos_x64=False,
    dylint_crates=_HOSTED_RUNNER,
    linux_x64=_HOSTED_RUNNER,
    linux_x64_integration=_HOSTED_RUNNER,
    linux_x64_harness=_HOSTED_RUNNER,
    windows_x64=_HOSTED_RUNNER,
    macos_arm=_HOSTED_RUNNER,
    linux_arm=_HOSTED_RUNNER,
    windows_arm=_HOSTED_RUNNER,
    macos_x64=_HOSTED_RUNNER,
    macos_darling=_HOSTED_RUNNER,
    macos_kvm=_HOSTED_RUNNER,
)


def _static_plan(needs: Needs, absent: CiPlan = _ABSENT_CI_PLAN) -> CiPlan:
    return parse_need_plan(needs.of(CiJob.STATIC), absent)


def _pre_build_plan(needs: Needs) -> PoolBuildsPlan:
    return parse_need_plan(needs.of(CiJob.PRE_BUILD_GATE), _ABSENT_POOL_BUILDS_PLAN)


@dataclass(frozen=True)
class PoolBuildRunners:
    """Runner labels (JSON text) the `pool-builds` job picked per lane."""

    dylint_crates: str
    linux_x64: str
    windows_x64: str
    macos_arm: str
    linux_arm: str
    windows_arm: str
    macos_x64: str
    macos_darling: str
    macos_kvm: str


def _parse_runner(raw: str | None) -> str:
    return (raw or "").strip() or _HOSTED_RUNNER


def parse_pool_build_runners(outputs: JsonObject) -> PoolBuildRunners:
    return PoolBuildRunners(
        dylint_crates=_parse_runner(outputs.text("dylint_crates")),
        linux_x64=_parse_runner(outputs.text("linux_x64")),
        windows_x64=_parse_runner(outputs.text("windows_x64")),
        macos_arm=_parse_runner(outputs.text("macos_arm")),
        linux_arm=_parse_runner(outputs.text("linux_arm")),
        windows_arm=_parse_runner(outputs.text("windows_arm")),
        macos_x64=_parse_runner(outputs.text("macos_x64")),
        macos_darling=_parse_runner(outputs.text("macos_darling")),
        macos_kvm=_parse_runner(outputs.text("macos_kvm")),
    )


def parse_lint_runner(outputs: JsonObject) -> str:
    return _parse_runner(outputs.text("runner-labels"))


def evaluate_pre_lint_gate(needs: Needs) -> PreLintGatePlan:
    static_ok = need_result(needs, CiJob.STATIC) is NeedResult.SUCCESS
    cache_ok = need_result(needs, CiJob.CACHE_MAINT).is_ok_or_skipped()
    pool_ok = need_result(needs, CiJob.LINT_POOL).is_ok_or_skipped()
    plan = _static_plan(needs)
    allow = static_ok and cache_ok and pool_ok and plan.run_lint
    runner_labels = parse_lint_runner(needs.of(CiJob.LINT_POOL).outputs)
    return PreLintGatePlan(
        allow_lint=allow,
        source_ref=plan.source_ref,
        source_repo=plan.source_repo,
        save_lint_cache=plan.save_lint_cache,
        lint_cache_suffix=plan.lint_cache_suffix,
        runner_labels=runner_labels,
    )


def evaluate_pre_build_gate(needs: Needs, *, forge_pool_labels: str) -> PoolBuildsPlan:
    static_ok = need_result(needs, CiJob.STATIC) is NeedResult.SUCCESS
    cache_ok = need_result(needs, CiJob.CACHE_MAINT).is_ok_or_skipped()
    pool_ok = need_result(needs, CiJob.POOL_BUILDS).is_ok_or_skipped()
    plan = _static_plan(needs)
    runners = parse_pool_build_runners(needs.of(CiJob.POOL_BUILDS).outputs)

    # #3633: keep Dell forge-pool dedicated to Rust builds and unattested Lint;
    # run all 6 Linux integration + harness shards on hosted ubuntu-24.04 (2s
    # startup, matching test-linux-x64-unit) instead of starving the 3-host pool.
    _ = forge_pool_labels
    linux_x64 = runners.linux_x64
    linux_x64_pool = is_self_hosted_labels(linux_x64)
    units_covered = plan.skip_unit_reuse or plan.run_queue_tests
    # #3602: Dell pool runs ONLY fast Rust unit tests (~2m) inline; hosted
    # ubuntu-24.04 runs the 3 sharded Python unit jobs (py1of3..py3of3)
    # concurrently so the 21m serial Python suite never blocks the Dell pool.
    run_inline_unit = linux_x64_pool and not units_covered
    run_hosted_unit = not units_covered
    publish_bundle = (
        run_hosted_unit or plan.run_test_linux_x64_integration or plan.run_test_linux_x64_harness
    )

    base_ok = static_ok and pool_ok
    return PoolBuildsPlan(
        source_ref=plan.source_ref,
        source_repo=plan.source_repo,
        linux_x64_pool=linux_x64_pool,
        run_inline_unit_tests=run_inline_unit,
        publish_linux_x64_bundle=publish_bundle,
        run_hosted_linux_x64_unit=run_hosted_unit,
        allow_dylint_crates=base_ok and plan.run_dylint_crates,
        allow_build_linux_x64=base_ok and cache_ok and plan.run_build_linux_x64,
        allow_build_windows_x64=base_ok and plan.run_windows_x64,
        allow_build_macos_arm=base_ok and plan.run_macos_arm_build,
        allow_build_linux_arm=base_ok and plan.run_linux_arm,
        allow_build_windows_arm=base_ok and plan.run_windows_arm,
        allow_build_macos_x64=base_ok and plan.run_macos_x64,
        dylint_crates=runners.dylint_crates,
        linux_x64=linux_x64,
        linux_x64_integration=_HOSTED_RUNNER,
        linux_x64_harness=_HOSTED_RUNNER,
        windows_x64=runners.windows_x64,
        macos_arm=runners.macos_arm,
        linux_arm=runners.linux_arm,
        windows_arm=runners.windows_arm,
        macos_x64=runners.macos_x64,
        macos_darling=runners.macos_darling,
        macos_kvm=runners.macos_kvm,
    )


_PY_UNIT_SHARDS: tuple[str, ...] = ("py1of3", "py2of3", "py3of3")
_HOSTED_UNIT_SHARDS: tuple[str, ...] = ("rust", "py1of3", "py2of3", "py3of3")


def evaluate_post_linux_build_gate(needs: Needs) -> PostLinuxBuildGatePlan:
    static_ok = need_result(needs, CiJob.STATIC) is NeedResult.SUCCESS
    pre_ok = need_result(needs, CiJob.PRE_BUILD_GATE) is NeedResult.SUCCESS
    build_ok = need_result(needs, CiJob.BUILD_LINUX_X64) is NeedResult.SUCCESS
    plan = _static_plan(needs)
    pre_plan = _pre_build_plan(needs)
    ready = static_ok and pre_ok and build_ok
    linux_x64_pool = pre_plan.linux_x64_pool
    return PostLinuxBuildGatePlan(
        allow_unit=ready and pre_plan.run_hosted_linux_x64_unit,
        allow_integration=ready and plan.run_test_linux_x64_integration,
        allow_harness=ready and plan.run_test_linux_x64_harness,
        source_ref=plan.source_ref,
        unit_shards=_PY_UNIT_SHARDS if linux_x64_pool else _HOSTED_UNIT_SHARDS,
        integration_runner=pre_plan.linux_x64_integration,
        harness_runner=pre_plan.linux_x64_harness,
        timeout_unit=plan.timeout_linux_x64_unit,
        timeout_integration=plan.timeout_linux_x64_integration,
        timeout_harness=plan.timeout_linux_x64_harness,
    )


def evaluate_post_macos_arm_gate(needs: Needs) -> PostMacosArmGatePlan:
    static_ok = need_result(needs, CiJob.STATIC) is NeedResult.SUCCESS
    build_ok = need_result(needs, CiJob.BUILD_MACOS_ARM) is NeedResult.SUCCESS
    plan = _static_plan(needs)
    return PostMacosArmGatePlan(
        allow_test_macos_arm=static_ok and build_ok and plan.run_hosted_macos_arm,
        source_ref=plan.source_ref,
        timeout_macos_arm=plan.timeout_macos_arm,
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


def _hosted_unit_reuse_verified(
    proof: ReuseProof, push_sha: str, *, linux_x64_pool: bool = False
) -> bool:
    event = proof.event if proof.event_name is None else proof.event_name
    if not proof.reuse or event is not WorkflowEvent.PUSH:
        return False
    if push_sha and proof.sha != push_sha:
        return False
    proved = {job.name for job in proof.jobs or () if job.conclusion is JobConclusion.SUCCESS}
    required_names = _DELL_UNIT_REUSE_JOB_NAMES if linux_x64_pool else _HOSTED_UNIT_SHARD_NAMES
    return required_names <= proved


@dataclass(frozen=True)
class _ConditionalRequiredJobs:
    selected: bool
    jobs: tuple[CiJob, ...]


def _conditional_required_jobs(plan: CiPlan) -> tuple[_ConditionalRequiredJobs, ...]:
    return (
        _ConditionalRequiredJobs(
            plan.run_queue_tests,
            (
                CiJob.QUEUE_RUST,
                CiJob.QUEUE_PYTHON,
                CiJob.QUEUE_POLICY,
            ),
        ),
        _ConditionalRequiredJobs(plan.run_dylint_crates, (CiJob.DYLINT_CRATES,)),
        _ConditionalRequiredJobs(
            plan.run_test_linux_x64_integration, (CiJob.TEST_LINUX_X64_INTEGRATION,)
        ),
        _ConditionalRequiredJobs(plan.run_test_linux_x64_harness, (CiJob.TEST_LINUX_X64_HARNESS,)),
        _ConditionalRequiredJobs(
            plan.run_windows_x64,
            (
                CiJob.BUILD_WINDOWS_X64,
                CiJob.TEST_WINDOWS_X64,
            ),
        ),
        _ConditionalRequiredJobs(
            plan.run_macos_arm_build,
            (
                CiJob.BUILD_MACOS_ARM,
                CiJob.POST_MACOS_ARM_GATE,
            ),
        ),
        _ConditionalRequiredJobs(
            plan.run_linux_arm,
            (
                CiJob.BUILD_LINUX_ARM,
                CiJob.TEST_LINUX_ARM,
            ),
        ),
        _ConditionalRequiredJobs(
            plan.run_windows_arm,
            (
                CiJob.BUILD_WINDOWS_ARM,
                CiJob.TEST_WINDOWS_ARM,
            ),
        ),
        _ConditionalRequiredJobs(
            plan.run_macos_x64,
            (
                CiJob.BUILD_MACOS_X64,
                CiJob.TEST_MACOS_X64,
            ),
        ),
        _ConditionalRequiredJobs(
            plan.run_macos_arm_build and plan.run_hosted_macos_arm, (CiJob.TEST_MACOS_ARM,)
        ),
    )


def _exact_main_proof(proof: ReuseProof, push_sha: str) -> bool:
    return (
        bool(push_sha)
        and proof.proving_sha == push_sha
        and proof.sha == push_sha
        and proof.ref == "refs/heads/main"
        and proof.event_name is WorkflowEvent.PUSH
        and proof.reuse
    )


class GatePlan(TypedDict):
    """The `ci-lint gate --plan` document."""

    required_jobs: list[str]
    mergeable: bool


def compute_ci_ok_gate_plan(
    needs: Needs,
    *,
    reuse_proof: ReuseProof | None = None,
    push_sha: str = "",
) -> GatePlan:
    """Compute the exact `required_jobs` list for `ci-lint gate --plan`."""
    # Only a plan that says so waives the Linux build lanes; silence must not.
    plan = _static_plan(needs, replace(_ABSENT_CI_PLAN, run_build_linux_x64=True))
    pre_plan = _pre_build_plan(needs)
    proof = reuse_proof or ReuseProof()

    required = [CiJob.STATIC, CiJob.LINT]
    # ci-lint gate rechecks each skipped queue job against GitHub by ID and SHA.
    if plan.queue_reuse:
        if not _exact_main_proof(proof, push_sha):
            raise ValueError("queue reuse requires proof for the exact main commit")
        required = [CiJob.STATIC, CiJob.QUEUE_RUST, CiJob.QUEUE_PYTHON, CiJob.QUEUE_POLICY]
    elif plan.run_build_linux_x64 or not plan.skip_lint:
        required.extend(
            (
                CiJob.PRE_LINT_GATE,
                CiJob.PRE_BUILD_GATE,
                CiJob.BUILD_LINUX_X64,
                CiJob.POST_LINUX_BUILD_GATE,
            )
        )
        skip_unit = plan.skip_unit_reuse and _hosted_unit_reuse_verified(
            proof, push_sha, linux_x64_pool=pre_plan.linux_x64_pool
        )
        if not skip_unit and not plan.run_queue_tests:
            required.append(CiJob.TEST_LINUX_X64_UNIT)
    for entry in _conditional_required_jobs(plan):
        if entry.selected:
            required.extend(entry.jobs)

    # Any failed or cancelled job in `needs` is ALWAYS required so failures
    # remain visible regardless of plan flags.
    required_ids = [job.to_wire() for job in required]
    failed = (job for job, need in needs.jobs.items() if need.result.is_failed_or_cancelled())
    required_ids.extend(sorted(set(failed) - set(required_ids)))
    return {"required_jobs": required_ids, "mergeable": True}


def compute_ci_ok_plan(needs: Needs, *, verified: bool) -> CiOkPlan:
    plan = _static_plan(needs)
    return CiOkPlan(
        verified=verified,
        allow_auto_tag=verified and plan.run_auto_tag,
        source_ref=plan.source_ref,
    )


def _cmd_preplan(out_path: str | None) -> int:
    preplan = compute_static_preplan(os.environ)
    encoded = write_typed_plan(preplan, out_path, key="preplan")
    print(f"preplan={encoded}")
    return 0


@dataclass(frozen=True)
class RoutingOverrides:
    """`ci.ci_matrix` routing; None leaves that lane to the mode's default."""

    mode: CiMode
    run_linux_integration: bool | None
    run_linux_harness: bool | None
    run_hosted_macos_arm: bool | None
    run_windows_x64: bool | None
    run_macos_arm_build: bool | None
    run_macos_x64: bool | None
    run_linux_arm: bool | None
    run_windows_arm: bool | None


def _parse_routing_bool(routing: JsonObject, key: str) -> bool | None:
    if key not in routing.members:
        return None
    val = routing.members[key]
    if isinstance(val, bool):
        return val
    raise ValueError(f"routing JSON field {key!r} must be a bool, got {type(val).__name__}")


def parse_routing(raw: str) -> RoutingOverrides:
    routing = parse_object(json.loads(raw))
    tier = routing.text("tier")
    if tier is None or not tier.strip():
        raise ValueError(f"ROUTING_JSON missing string 'tier': {raw!r}")
    return RoutingOverrides(
        mode=parse_ci_mode(tier),
        run_linux_integration=_parse_routing_bool(routing, "run_linux_integration"),
        run_linux_harness=_parse_routing_bool(routing, "run_linux_harness"),
        run_hosted_macos_arm=_parse_routing_bool(routing, "run_hosted_macos_arm"),
        run_windows_x64=_parse_routing_bool(routing, "run_windows_x64"),
        run_macos_arm_build=_parse_routing_bool(routing, "run_macos_arm_build"),
        run_macos_x64=_parse_routing_bool(routing, "run_macos_x64"),
        run_linux_arm=_parse_routing_bool(routing, "run_linux_arm"),
        run_windows_arm=_parse_routing_bool(routing, "run_windows_arm"),
    )


_ABSENT_PREPLAN = StaticPreplan(
    need_ci_lint=False,
    verify_attestations=False,
    check_default_branch_reuse=False,
    dell_pool=False,
    pool_eligible=False,
    dylints_changed=False,
)


def _cmd_plan(out_path: str | None) -> int:
    env = os.environ.copy()
    preplan = parse_plan(env.get("PREPLAN_JSON", "") or "{}", _ABSENT_PREPLAN)
    routing_raw = env.get("ROUTING_JSON", "").strip()
    if not routing_raw:
        raise ValueError("ROUTING_JSON is required (structured JSON output from ci.ci_matrix)")
    routing = parse_routing(routing_raw)
    inp = CiPlanInput(
        mode=routing.mode,
        event_name=env.get("GITHUB_EVENT_NAME", "").strip(),
        ref=env.get("GITHUB_REF", "").strip(),
        candidate_sha=env.get("CANDIDATE_SHA", "").strip(),
        source_ref=env["SOURCE_REF"].strip(),
        repository=env.get("GITHUB_REPOSITORY", "").strip(),
        pr_head_repo=env.get("PR_HEAD_REPO", "").strip(),
        pr_number=env.get("PR_NUMBER", "").strip(),
        pool_eligible=preplan.pool_eligible,
        dell_pool=preplan.dell_pool,
        dylints_changed=preplan.dylints_changed,
        skip_lint=_parse_bool(env.get("SKIP_LINT", "false")),
        reuse=_parse_bool(env.get("REUSE", "false")),
        queue_reuse=_parse_bool(env.get("QUEUE_REUSE", "false")),
        run_linux_integration=bool(routing.run_linux_integration),
        run_linux_harness=bool(routing.run_linux_harness),
        run_hosted_macos_arm=bool(routing.run_hosted_macos_arm),
        run_windows_x64=routing.run_windows_x64,
        run_macos_arm_build=routing.run_macos_arm_build,
        run_macos_x64=routing.run_macos_x64,
        run_linux_arm=routing.run_linux_arm,
        run_windows_arm=routing.run_windows_arm,
    )
    plan = compute_ci_plan(inp)
    encoded = write_typed_plan(plan, out_path)
    print(f"plan={encoded}")
    return 0


def parse_selected_runners(raw: str) -> Need:
    """Read the selector steps' outputs as the `need` of a job that succeeded."""
    return Need(result=NeedResult.SUCCESS, outputs=parse_object(json.loads(raw)))


def with_selected_runners(stage: CiGateStage, needs: Needs, raw: str) -> Needs:
    """Present the runner selector steps of a gate job as its selector `need`.

    The selectors run as steps of the gate job itself, so a failed selector
    fails that job and every lane behind it.
    """
    if stage is CiGateStage.PRE_LINT:
        selector = CiJob.LINT_POOL
    elif stage is CiGateStage.PRE_BUILD:
        selector = CiJob.POOL_BUILDS
    else:
        return needs
    if not raw.strip():
        raise ValueError(f"--selected-runners is required for the {stage.to_wire()} gate")
    return Needs({**needs.jobs, selector.to_wire(): parse_selected_runners(raw)})


@dataclass(frozen=True)
class GateArgs:
    """Arguments of the `gate` command."""

    stage: CiGateStage
    selected_runners: str


def _cmd_gate(gate: GateArgs, out_path: str | None) -> int:
    stage = gate.stage
    needs = parse_needs_json(os.environ.get("NEEDS_JSON", "{}"))
    needs = with_selected_runners(stage, needs, gate.selected_runners)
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


def _cmd_gate_plan(needs_path: Path, reuse_path: Path | None, out_path: Path) -> int:
    needs = parse_needs_json(needs_path.read_text(encoding="utf-8"))
    proof = ReuseProof()
    if reuse_path is not None and reuse_path.is_file():
        text = reuse_path.read_text(encoding="utf-8").strip()
        if text:
            proof = parse_reuse_document(text)
    env = os.environ
    sha = env.get("GITHUB_SHA", "").strip()
    gate_plan = compute_ci_ok_gate_plan(needs, reuse_proof=proof, push_sha=sha)
    if _static_plan(needs).queue_reuse:
        verify_main_reuse(proof, sha, env)
    out_path.write_text(json.dumps(gate_plan, separators=(",", ":")) + "\n", encoding="utf-8")
    return 0


def _cmd_ci_ok_plan(needs_path: Path, verified: bool, out_path: str | None) -> int:
    needs = parse_needs_json(needs_path.read_text(encoding="utf-8"))
    encoded = write_typed_plan(compute_ci_ok_plan(needs, verified=verified), out_path)
    print(f"plan={encoded}")
    return 0


class PlanCommand(Enum):
    """The commands that take no arguments."""

    PREPLAN = "preplan"
    PLAN = "plan"


@dataclass(frozen=True)
class GatePlanArgs:
    """Arguments of the `gate-plan` command."""

    needs: Path
    reuse: Path | None
    out: Path


@dataclass(frozen=True)
class CiOkPlanArgs:
    """Arguments of the `ci-ok-plan` command."""

    needs: Path
    verified: bool


@dataclass(frozen=True)
class CiPlanArgs:
    """The one command the caller named, with its arguments."""

    command: PlanCommand | GateArgs | GatePlanArgs | CiOkPlanArgs


def parse_ci_plan_args(argv: list[str] | None) -> CiPlanArgs:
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
    if args.command == "gate":
        gate = GateArgs(parse_gate_stage(args.stage), args.selected_runners)
        return CiPlanArgs(gate)
    if args.command == "gate-plan":
        return CiPlanArgs(GatePlanArgs(args.needs, args.reuse, args.out))
    if args.command == "ci-ok-plan":
        return CiPlanArgs(CiOkPlanArgs(args.needs, args.verified))
    return CiPlanArgs(PlanCommand(args.command))


def main(argv: list[str] | None = None) -> int:
    args = parse_ci_plan_args(argv).command
    out_path = os.environ.get("GITHUB_OUTPUT")
    if isinstance(args, GateArgs):
        return _cmd_gate(args, out_path)
    if isinstance(args, GatePlanArgs):
        return _cmd_gate_plan(args.needs, args.reuse, args.out)
    if isinstance(args, CiOkPlanArgs):
        return _cmd_ci_ok_plan(args.needs, args.verified, out_path)
    if args is PlanCommand.PREPLAN:
        return _cmd_preplan(out_path)
    return _cmd_plan(out_path)


if __name__ == "__main__":
    sys.exit(main())
