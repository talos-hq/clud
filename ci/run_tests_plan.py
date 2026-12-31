# pyright: strict
"""Typed execution plan for `.github/workflows/_run-tests.yml` (talos-hq/clud#3548).

Replaces the 31-operator `timeout-minutes:` ternary and 34 stringly `inputs.*`
comparisons in `_run-tests.yml` with a single frozen `@dataclass(frozen=True)`
JSON `plan` emitted once per job.
"""

from __future__ import annotations

import os
import sys
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum

from ci.workflow_plan_dsl import BuildTarget, RunnerEnv, RunnerOs, write_typed_plan


class TestSuite(Enum):
    UNIT = "unit"
    INTEGRATION = "integration"
    HARNESS = "harness"
    WHEEL_SMOKE = "wheel-smoke"
    DARLING_UNIT = "darling-unit"
    KVM_KERNEL = "kvm-kernel"

    def to_wire(self) -> str:
        return self.value


class TestShard(Enum):
    ALL = "all"
    RUST = "rust"
    PY1OF2 = "py1of2"
    PY2OF2 = "py2of2"
    PY1OF3 = "py1of3"
    PY2OF3 = "py2of3"
    PY3OF3 = "py3of3"

    def to_wire(self) -> str:
        return self.value


def parse_test_suite(raw: str) -> TestSuite:
    cleaned = raw.strip().lower()
    for member in TestSuite:
        if member.value == cleaned:
            return member
    raise ValueError(f"unknown test suite: {raw!r}")


def parse_test_shard(raw: str) -> TestShard:
    cleaned = (raw.strip() or "all").lower()
    for member in TestShard:
        if member.value == cleaned:
            return member
    raise ValueError(f"unknown test shard: {raw!r}")


def compute_timeout_minutes(
    target: str, suite: TestSuite, *, has_runner_labels: bool = False
) -> int:
    """Single source of truth for `_run-tests.yml` job `timeout-minutes`."""
    parsed_target = BuildTarget.from_wire(target)
    if suite is TestSuite.KVM_KERNEL:
        return 60
    if suite is TestSuite.DARLING_UNIT:
        return 45
    if parsed_target.is_macos:
        return 60
    if parsed_target is BuildTarget.WINDOWS_ARM64 and suite is TestSuite.INTEGRATION:
        return 60
    if has_runner_labels and suite in (TestSuite.INTEGRATION, TestSuite.HARNESS):
        return 45
    if parsed_target in (
        BuildTarget.WINDOWS_X64,
        BuildTarget.WINDOWS_ARM64,
        BuildTarget.LINUX_ARM64,
    ) and suite in (TestSuite.UNIT, TestSuite.INTEGRATION):
        return 45
    return 20


def compute_timeout_scale(*, target: str, runner_os: str, runner_env: str) -> int:
    """Compute `CLUD_TEST_TIMEOUT_SCALE` for the runner class and target."""
    if RunnerEnv.from_wire(runner_env) is RunnerEnv.SELF_HOSTED:
        return 6
    if BuildTarget.from_wire(target) is BuildTarget.LINUX_ARM64:
        return 4
    if RunnerOs.from_wire(runner_os) is RunnerOs.WINDOWS:
        return 3
    return 1


@dataclass(frozen=True)
class RunTestsPlanInput:
    target: str
    suite: TestSuite
    shard: TestShard
    runner_labels: str
    runner_os: str
    runner_env: str


@dataclass(frozen=True)
class RunTestsPlan:
    suite: TestSuite
    shard: TestShard
    timeout_minutes: int
    timeout_scale: int
    is_wheel_smoke: bool
    is_darling_unit: bool
    is_kvm_kernel: bool
    is_standard_bundle: bool
    rehearse_gatekeeper: bool
    run_kitty_gui_smoke: bool
    install_glab: bool
    install_claude_code: bool
    native_window_runtime: bool
    use_private_home: bool
    bundle_name: str
    failure_log_name: str


def compute_run_tests_plan(inp: RunTestsPlanInput) -> RunTestsPlan:
    """Compute all step gates, bundle name, and timeout parameters once."""
    is_wheel_smoke = inp.suite is TestSuite.WHEEL_SMOKE
    is_darling_unit = inp.suite is TestSuite.DARLING_UNIT
    is_kvm_kernel = inp.suite is TestSuite.KVM_KERNEL
    is_standard_bundle = not (is_wheel_smoke or is_darling_unit or is_kvm_kernel)
    parsed_target = BuildTarget.from_wire(inp.target)
    run_kitty_gui_smoke = (
        parsed_target is BuildTarget.WINDOWS_X64 and inp.suite is TestSuite.INTEGRATION
    )
    install_glab = inp.suite is TestSuite.UNIT
    install_claude_code = inp.suite is TestSuite.HARNESS
    native_window_runtime = inp.shard in (TestShard.ALL, TestShard.PY1OF3)
    self_hosted_linux = (
        RunnerOs.from_wire(inp.runner_os) is RunnerOs.LINUX
        and RunnerEnv.from_wire(inp.runner_env) is RunnerEnv.SELF_HOSTED
    )
    use_private_home = self_hosted_linux and inp.shard in (TestShard.RUST, TestShard.ALL)
    bundle_name = "" if is_wheel_smoke else f"bundle-{inp.target}"
    shard_suffix = "" if inp.shard is TestShard.ALL else f"-{inp.shard.to_wire()}"
    failure_log_name = f"failure-logs-{inp.suite.to_wire()}-{inp.target}{shard_suffix}"

    return RunTestsPlan(
        suite=inp.suite,
        shard=inp.shard,
        timeout_minutes=compute_timeout_minutes(
            inp.target, inp.suite, has_runner_labels=bool(inp.runner_labels.strip())
        ),
        timeout_scale=compute_timeout_scale(
            target=inp.target, runner_os=inp.runner_os, runner_env=inp.runner_env
        ),
        is_wheel_smoke=is_wheel_smoke,
        is_darling_unit=is_darling_unit,
        is_kvm_kernel=is_kvm_kernel,
        is_standard_bundle=is_standard_bundle,
        rehearse_gatekeeper=(
            parsed_target is BuildTarget.MACOS_ARM64
            and inp.suite is TestSuite.UNIT
            and RunnerOs.from_wire(inp.runner_os) is RunnerOs.MACOS
            and RunnerEnv.from_wire(inp.runner_env) is RunnerEnv.GITHUB_HOSTED
        ),
        run_kitty_gui_smoke=run_kitty_gui_smoke,
        install_glab=install_glab,
        install_claude_code=install_claude_code,
        native_window_runtime=native_window_runtime,
        use_private_home=use_private_home,
        bundle_name=bundle_name,
        failure_log_name=failure_log_name,
    )


def plan_from_env(env: Mapping[str, str]) -> RunTestsPlan:
    return compute_run_tests_plan(
        RunTestsPlanInput(
            target=env["TEST_TARGET"].strip(),
            suite=parse_test_suite(env["TEST_SUITE"]),
            shard=parse_test_shard(env.get("TEST_SHARD", "all")),
            runner_labels=env.get("RUNNER_LABELS", ""),
            runner_os=env.get("RUNNER_OS_NAME", env.get("RUNNER_OS", "")),
            runner_env=env.get("RUNNER_ENV", ""),
        )
    )


def main() -> int:
    plan = plan_from_env(os.environ)
    encoded = write_typed_plan(plan, os.environ.get("GITHUB_OUTPUT"))
    print(f"plan={encoded}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
