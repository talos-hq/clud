# pyright: strict
"""Typed build-target plan & cache helpers for `.github/workflows/_build-target.yml` (#3548).

Replaces 48 stringly `inputs.*` comparisons, 9 raw target-triple checks, the
10-op PR candidate isolation guard, the 13-op webterm cache step `if:`, the 5x
repeated inline unit-test gate, and inline `GITHUB_OUTPUT`/`GITHUB_ENV` shell
writes with frozen `@dataclass(frozen=True)` decisions.
"""

from __future__ import annotations

import argparse
import os
import sys
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

from ci.check_wheel_size import LINUX_X64_MAX_MB, RELEASE_MAX_MB
from ci.workflow_plan_dsl import (
    BuildTarget,
    GithubFileEntry,
    RunnerEnv,
    RunnerOs,
    WorkflowEvent,
    append_github_file,
    parse_bool_flag,
    write_typed_plan,
)


class BuildProfile(Enum):
    DEV = "dev"
    RELEASE = "release"


class BuildStrategy(Enum):
    NATIVE = "native"
    SOLDR = "soldr"


def parse_build_profile(raw: str) -> BuildProfile:
    cleaned = (raw.strip() or "dev").lower()
    for member in BuildProfile:
        if member.value == cleaned:
            return member
    raise ValueError(f"unknown build profile: {raw!r}")


def parse_build_strategy(raw: str) -> BuildStrategy:
    cleaned = (raw.strip() or "native").lower()
    for member in BuildStrategy:
        if member.value == cleaned:
            return member
    raise ValueError(f"unknown build strategy: {raw!r}")


def _parse_bool(raw: str) -> bool:
    return parse_bool_flag(raw)


@dataclass(frozen=True)
class BuildTargetPlanInput:
    target: str
    strategy: BuildStrategy
    profile: BuildProfile
    compile_bins: bool
    bundle: bool
    publish_bundle: bool
    run_unit_tests: bool
    wheel_artifact: str
    standalone_artifact: str
    candidate_artifact: str
    include_sdist: bool
    sign_windows: bool
    runner_labels: str
    save_cache: str
    workflow_ref: str
    repository: str
    ref: str
    event_name: str
    runner_os: str
    runner_env: str


@dataclass(frozen=True)
class BuildTargetPlan:
    profile: BuildProfile
    strategy: BuildStrategy
    is_release: bool
    is_windows: bool
    is_macos: bool
    is_linux_x64: bool
    is_linux_gnu: bool
    is_musl_arm64: bool
    build_binaries: bool
    build_wheel: bool
    build_standalone: bool
    build_candidate: bool
    fetch_kitty_bundle: bool
    use_webterm_cache: bool
    save_webterm_cache_eligible: bool
    verify_linux_glibc: bool
    sign_windows_release: bool
    verify_windows_wheel: bool
    verify_release_dist_symbols: bool
    stage_debuginfo: bool
    run_inline_unit_tests: bool
    publish_test_bundle: bool
    upload_wheel_artifact: bool
    build_sdist: bool
    setup_save_cache: str
    setup_cook: bool
    setup_cook_all_targets: bool
    setup_local_uv_cache: bool
    setup_local_cook_peer: bool
    on_dell_runner: bool
    self_hosted_linux: bool
    defer_native_version_flag: str
    wheel_max_mb: int | None
    wheel_max_mb_flag: str
    windows_no_debug_flag: str
    timeout_scale: int


def _validate_build_guards(inp: BuildTargetPlanInput) -> None:
    expected_release_ref = f"{inp.repository}/.github/workflows/auto-release.yml@{inp.ref}"
    if inp.profile is BuildProfile.RELEASE and inp.workflow_ref != expected_release_ref:
        raise ValueError(
            f"profile=release requested by {inp.workflow_ref!r}; "
            "only Auto Release may build --release"
        )
    if inp.candidate_artifact and (
        inp.profile is not BuildProfile.DEV
        or bool(inp.standalone_artifact)
        or inp.bundle
        or inp.run_unit_tests
        or bool(inp.wheel_artifact)
        or inp.include_sdist
    ):
        raise ValueError("A PR candidate must be one dev-profile direct executable.")


def compute_build_target_plan(inp: BuildTargetPlanInput) -> BuildTargetPlan:
    """Validate release/candidate containment guards and compute all step flags."""
    _validate_build_guards(inp)

    is_release = inp.profile is BuildProfile.RELEASE
    target = BuildTarget.from_wire(inp.target)
    event = WorkflowEvent.from_wire(inp.event_name)
    runner_os = RunnerOs.from_wire(inp.runner_os)
    runner_env = RunnerEnv.from_wire(inp.runner_env)

    is_windows = target.is_windows
    is_macos = target.is_macos
    is_linux_x64 = target is BuildTarget.LINUX_X64
    is_linux_gnu = inp.target.endswith("-unknown-linux-gnu")
    is_musl_arm64 = target is BuildTarget.LINUX_MUSL_ARM64

    has_wheel = bool(inp.wheel_artifact)
    has_standalone = bool(inp.standalone_artifact)
    has_candidate = bool(inp.candidate_artifact)
    has_runner_labels = bool(inp.runner_labels)
    self_hosted = runner_env is RunnerEnv.SELF_HOSTED
    is_linux_runner = runner_os is RunnerOs.LINUX
    self_hosted_linux = self_hosted and is_linux_runner

    build_wheel = has_wheel or (inp.bundle and inp.publish_bundle)
    use_webterm_cache = build_wheel and (is_windows or is_macos)
    is_main_push = event is WorkflowEvent.PUSH and inp.ref == "refs/heads/main"
    setup_local_uv_cache = has_runner_labels and self_hosted_linux

    wheel_max_mb: int | None = None
    if is_release:
        wheel_max_mb = LINUX_X64_MAX_MB if is_linux_x64 else RELEASE_MAX_MB
    wheel_max_mb_flag = f"--max-mb {wheel_max_mb}" if wheel_max_mb is not None else ""

    if self_hosted:
        timeout_scale = 6
    elif runner_os is RunnerOs.WINDOWS:
        timeout_scale = 3
    else:
        timeout_scale = 1

    return BuildTargetPlan(
        profile=inp.profile,
        strategy=inp.strategy,
        is_release=is_release,
        is_windows=is_windows,
        is_macos=is_macos,
        is_linux_x64=is_linux_x64,
        is_linux_gnu=is_linux_gnu,
        is_musl_arm64=is_musl_arm64,
        build_binaries=inp.compile_bins and (not has_standalone) and (not has_candidate),
        build_wheel=build_wheel,
        build_standalone=has_standalone,
        build_candidate=event is WorkflowEvent.PULL_REQUEST and has_candidate,
        fetch_kitty_bundle=(target is BuildTarget.WINDOWS_X64) and build_wheel,
        use_webterm_cache=use_webterm_cache,
        save_webterm_cache_eligible=use_webterm_cache and is_main_push,
        verify_linux_glibc=is_release and is_linux_gnu and has_wheel,
        sign_windows_release=inp.sign_windows
        and is_release
        and event is not WorkflowEvent.PULL_REQUEST,
        verify_windows_wheel=is_windows and build_wheel,
        verify_release_dist_symbols=is_release and has_wheel,
        stage_debuginfo=is_release and (has_wheel or has_standalone),
        run_inline_unit_tests=inp.run_unit_tests
        and inp.bundle
        and is_linux_x64
        and is_linux_runner,
        publish_test_bundle=inp.bundle and inp.publish_bundle,
        upload_wheel_artifact=has_wheel,
        build_sdist=inp.include_sdist,
        setup_save_cache="false" if self_hosted else (inp.save_cache or "auto"),
        setup_cook=inp.compile_bins or (has_runner_labels and self_hosted),
        setup_cook_all_targets=inp.bundle and is_linux_x64,
        setup_local_uv_cache=setup_local_uv_cache,
        setup_local_cook_peer=setup_local_uv_cache and inp.compile_bins,
        on_dell_runner=self_hosted and has_runner_labels,
        self_hosted_linux=self_hosted_linux,
        defer_native_version_flag="--defer-native-version-check" if is_musl_arm64 else "",
        wheel_max_mb=wheel_max_mb,
        wheel_max_mb_flag=wheel_max_mb_flag,
        windows_no_debug_flag="--no-debug-symbols" if is_release else "",
        timeout_scale=timeout_scale,
    )


def plan_from_env(env: Mapping[str, str]) -> BuildTargetPlan:
    return compute_build_target_plan(
        BuildTargetPlanInput(
            target=env["BUILD_TARGET"].strip(),
            strategy=parse_build_strategy(env.get("BUILD_STRATEGY", "native")),
            profile=parse_build_profile(env.get("BUILD_PROFILE", "dev")),
            compile_bins=_parse_bool(env.get("BUILD_COMPILE", "true")),
            bundle=_parse_bool(env.get("BUILD_BUNDLE", "true")),
            publish_bundle=_parse_bool(env.get("BUILD_PUBLISH_BUNDLE", "true")),
            run_unit_tests=_parse_bool(env.get("BUILD_RUN_UNIT_TESTS", "false")),
            wheel_artifact=env.get("BUILD_WHEEL_ARTIFACT", "").strip(),
            standalone_artifact=env.get("BUILD_STANDALONE_ARTIFACT", "").strip(),
            candidate_artifact=env.get("BUILD_CANDIDATE_ARTIFACT", "").strip(),
            include_sdist=_parse_bool(env.get("BUILD_INCLUDE_SDIST", "false")),
            sign_windows=_parse_bool(env.get("BUILD_SIGN_WINDOWS", "false")),
            runner_labels=env.get("BUILD_RUNNER_LABELS", "").strip(),
            save_cache=env.get("BUILD_SAVE_CACHE", "auto").strip(),
            workflow_ref=env.get("WORKFLOW_REF", "").strip(),
            repository=env.get("GITHUB_REPOSITORY", "").strip(),
            ref=env.get("GITHUB_REF", "").strip(),
            event_name=env.get("GITHUB_EVENT_NAME", "").strip(),
            runner_os=env.get("RUNNER_OS_NAME", env.get("RUNNER_OS", "")).strip(),
            runner_env=env.get("RUNNER_ENV", "").strip(),
        )
    )


@dataclass(frozen=True)
class WebtermCacheDecision:
    cache_dir: str
    persistent: bool
    target_dir: str | None


# stringly: edge
def resolve_webterm_cache(env: Mapping[str, str]) -> WebtermCacheDecision:
    """Resolve persistent Forge-CI or ephemeral `$RUNNER_TEMP` clud-webterm cache."""
    target_dir = "/tmp/clud-webterm-target" if env.get("RUNNER_OS", "") == "Linux" else None
    if env.get("FORGE_CACHE_MODE", "") == "node":
        candidates: list[Path] = []
        if soldr_dir := env.get("SOLDR_CACHE_DIR", "").strip():
            candidates.append(Path(soldr_dir) / "clud-webterm-cache")
        if forge_root := env.get("FORGE_CACHE_ROOT", "").strip():
            candidates.append(Path(forge_root).parent / "clud-webterm-cache")
        for candidate in candidates:
            try:
                candidate.mkdir(parents=True, exist_ok=True)
            except OSError:
                continue
            if os.access(candidate, os.W_OK):
                return WebtermCacheDecision(str(candidate), True, target_dir)

    runner_temp = env.get("RUNNER_TEMP", "/tmp").strip() or "/tmp"
    ephemeral = Path(runner_temp) / "clud-webterm-cache"
    ephemeral.mkdir(parents=True, exist_ok=True)
    return WebtermCacheDecision(str(ephemeral), False, target_dir)


def _cmd_prepare_webterm_cache() -> int:
    decision = resolve_webterm_cache(os.environ)
    env_entries: list[GithubFileEntry] = [
        GithubFileEntry("CLUD_WEBTERM_CACHE_DIR", decision.cache_dir)
    ]
    if decision.target_dir is not None:
        env_entries.append(GithubFileEntry("CLUD_WEBTERM_TARGET_DIR", decision.target_dir))
    append_github_file(os.environ.get("GITHUB_ENV"), env_entries)
    append_github_file(
        os.environ.get("GITHUB_OUTPUT"),
        [
            GithubFileEntry("dir", decision.cache_dir),
            GithubFileEntry("persistent", "true" if decision.persistent else "false"),
        ],
    )
    kind = "persistent Forge-CI" if decision.persistent else "ephemeral"
    print(f"Using {kind} clud-webterm cache: {decision.cache_dir}")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command")
    sub.add_parser("plan", help="emit BuildTargetPlan JSON to GITHUB_OUTPUT")
    sub.add_parser("prepare-webterm-cache", help="resolve clud-webterm cache dir")
    args = parser.parse_args(argv)

    if args.command == "prepare-webterm-cache":
        return _cmd_prepare_webterm_cache()

    try:
        plan = plan_from_env(os.environ)
    except ValueError as exc:
        print(f"::error::{exc}", file=sys.stderr)
        return 1
    encoded = write_typed_plan(plan, os.environ.get("GITHUB_OUTPUT"))
    print(f"plan={encoded}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
