# pyright: strict
"""Single source of truth for the CI target matrix.

Emits the `build` and `test` matrices consumed by `.github/workflows/ci.yml`.
Keeping this in Python rather than YAML means the triple -> {build host, cross
strategy, exec runner} mapping exists exactly once, and is unit-testable.

Design: docs/architecture/ci.md
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import TypedDict, TypeVar, cast

from ci.ci_ok_attempt import (
    config_from_env,
    fetch_repo_json,
)
from ci.ci_types import JsonObject, parse_object
from ci.path_routing import RouteSelection, route_changed_files
from ci.platforms import OsFamily, parse_target_os
from ci.windows_sensitive import windows_reasons
from ci.workflow_plan_dsl import BuildTarget, serialize_typed_plan


class CiEvent(Enum):
    WORKFLOW_DISPATCH = "workflow_dispatch"
    SCHEDULE = "schedule"
    PUSH = "push"
    MERGE_GROUP = "merge_group"
    PULL_REQUEST = "pull_request"
    OTHER = "other"


class DispatchTier(Enum):
    FULL = "full"
    OTHER = "other"


# stringly: edge
def _parse_ci_event(raw: str) -> CiEvent:
    for member in CiEvent:
        if member is not CiEvent.OTHER and member.value == raw:
            return member
    return CiEvent.OTHER


def parse_dispatch_tier(raw: str) -> DispatchTier:
    return DispatchTier.FULL if raw == DispatchTier.FULL.value else DispatchTier.OTHER


def _is_windows_x64_target(target: Target) -> bool:
    return BuildTarget.from_wire(target.triple) is BuildTarget.WINDOWS_X64


def _is_linux_wheel_target(target: Target) -> bool:
    return parse_target_os(target.triple) is OsFamily.LINUX


# `zigbuild` is gone: the strategy was retired when soldr took ownership of
# the Linux cross (#859); `ci/xbuild.py::cargo_argv` refuses it structurally.
# `native` remains only as xbuild's local-development default — no CI lane
# uses it (#863).
class Strategy(Enum):
    NATIVE = "native"
    SOLDR = "soldr"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value


class TargetTier(Enum):
    CORE = "core"
    FULL = "full"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value


class Mode(Enum):
    MINIMAL = "minimal"
    EXTENDED = "extended"
    FULL = "full"
    WINDOWS = "windows"
    MACOS = "macos"
    WINDOWS_MACOS = "windows+macos"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value


QUEUE_BASE_BRANCH = "main"
FULL_TIER_LABEL = "ci-full"
EXTENDED_TIER_LABEL = "ci-test"
#: Windows iteration mode (#1310, #1652): the routine Linux x64 lanes plus the
#: Windows x64 build and suites. `CI OK` gates on all of them. Attested PRs defer
#: this coverage to the merge group. See
#: docs/architecture/ci.md#current-ci-selection.
WINDOWS_TIER_LABEL = "ci-windows"
#: macOS iteration mode: the routine Linux x64 lanes plus both Darwin builds
#: and suites (Apple Silicon and Intel), without ci-full's Windows and Linux
#: ARM lanes. Same `CI OK` contract as ci-windows.
MACOS_TIER_LABEL = "ci-macos"
LEGACY_FULL_TIER_LABEL = "ci:full"


@dataclass(frozen=True)
class Target:
    """One shippable triple and how CI produces + exercises it."""

    triple: str
    #: Runner that executes the compiled artifacts. Always native.
    exec_runs_on: str
    #: Cross-compile strategy used when building on Linux.
    strategy: Strategy
    #: `core` is the extended one-per-OS set; `full` adds the second architecture
    #: of each OS. Minimal mode selects Linux x64 alone.
    tier: TargetTier
    #: Artifact name the release pipeline publishes this triple's wheel under.
    artifact: str
    #: Runner that compiles. Every triple cross-builds on Linux via the soldr
    #: blessed path, so this is uniform -- it stays a field so a future target
    #: that genuinely cannot cross has somewhere to say so.
    build_runs_on: str = "ubuntu-24.04"


TARGETS: tuple[Target, ...] = (
    Target(
        "x86_64-unknown-linux-gnu",
        "ubuntu-24.04",
        Strategy.SOLDR,
        TargetTier.CORE,
        "wheels-linux-x86",
    ),
    Target(
        "x86_64-pc-windows-msvc",
        "windows-2025",
        Strategy.SOLDR,
        TargetTier.CORE,
        "wheels-windows-x86",
    ),
    Target(
        "aarch64-apple-darwin",
        "macos-15",
        Strategy.SOLDR,
        TargetTier.FULL,
        "wheels-macos-arm",
    ),
    Target(
        "aarch64-unknown-linux-gnu",
        "ubuntu-24.04-arm",
        Strategy.SOLDR,
        TargetTier.FULL,
        "wheels-linux-arm",
    ),
    # whisper-rs is cfg-excluded on this triple (crates/clud-bin/Cargo.toml:149),
    # so there is no C++/CMake to cross at all -- the cheapest cross in the set.
    Target(
        "aarch64-pc-windows-msvc",
        "windows-11-arm",
        Strategy.SOLDR,
        TargetTier.FULL,
        "wheels-windows-arm",
    ),
    # TEST-006 (#3423): x86_64-apple-darwin executes on Linux via Tier 1 Darling
    # (pure Rust unit tests, no Docker/VM) and Tier 2 KVM (docker-mac-x64 strictly
    # for Darwin kernel-surface tests / binary smoke), never on hosted macos-15-intel.
    Target(
        "x86_64-apple-darwin",
        "ubuntu-24.04",
        Strategy.SOLDR,
        TargetTier.FULL,
        "wheels-macos-x86",
    ),
)

#: The sdist is source-only, so exactly one target must produce it.
SDIST_TARGET = "x86_64-unknown-linux-gnu"

SUITES: tuple[str, ...] = ("unit", "integration")

#: The Linux x64 unit suite runs as three independent jobs (see
#: `ci/pytest_shard.py`): the Rust harnesses, then each half of the pytest
#: suite. The suite is CPU-bound and hosted runners are two physical cores, so
#: separate machines are the only parallelism that helps. The names are the
#: matrix values in `ci.yml`.
LINUX_X64_UNIT_SHARDS: tuple[str, ...] = ("rust", "py1of3", "py2of3", "py3of3")

#: TEST-006 (#3423): `x86_64-apple-darwin` runs on Linux in two partitioned tiers:
#: Tier 1 (`darling-unit`: pure Rust unit tests under Darling, no Docker/VM) and
#: Tier 2 (`kvm-kernel`: Darwin kernel-surface tests & binary smoke in KVM).
MACOS_X64_TIERS: tuple[str, ...] = ("darling-unit", "kvm-kernel")

#: Retained for shard-weight tests; macOS x64 integration moved to Tier 2 KVM.
MACOS_X64_INTEGRATION_SHARDS: tuple[str, ...] = ("py1of2", "py2of2")


def resolve_tier(  # noqa: C901
    event_name: str,
    dispatch_tier: DispatchTier,
    pr_labels: str,
    candidate_sha: str | None = None,
    event_sha: str | None = None,
    provenance_verified: bool = False,
) -> Mode:
    """Pick CI coverage; manual full runs need proven source provenance."""
    event = _parse_ci_event(event_name)
    if event is CiEvent.WORKFLOW_DISPATCH:
        if dispatch_tier is not DispatchTier.FULL or not candidate_sha or len(candidate_sha) != 40:
            raise ValueError("full dispatch requires a 40-character candidate SHA")
        if not provenance_verified:
            raise ValueError("full dispatch requires verified source/workflow provenance")
        return Mode.FULL
    # The nightly native run on main (#1849): every lane, no labels to read.
    if event is CiEvent.SCHEDULE:
        return Mode.FULL
    if event is CiEvent.PUSH:
        return Mode.MINIMAL
    if event not in (CiEvent.PULL_REQUEST, CiEvent.MERGE_GROUP):
        raise ValueError(f"unsupported CI event: {event_name}")
    labels = {label.strip() for label in pr_labels.split(",") if label.strip()}
    if FULL_TIER_LABEL in labels or LEGACY_FULL_TIER_LABEL in labels:
        raise ValueError(
            "PR label 'ci-full'/'ci:full' is banned on pull_request runs; "
            "use targeted labels ('ci-windows', 'ci-macos', 'ci-test') or "
            "workflow_dispatch instead"
        )
    unknown = {label for label in labels if label.startswith("ci-")} - {
        EXTENDED_TIER_LABEL,
        WINDOWS_TIER_LABEL,
        MACOS_TIER_LABEL,
    }
    if unknown:
        raise ValueError(f"unknown CI labels: {', '.join(sorted(unknown))}")
    if EXTENDED_TIER_LABEL in labels:
        return Mode.EXTENDED
    if WINDOWS_TIER_LABEL in labels and MACOS_TIER_LABEL in labels:
        # Both Windows x64 and macOS lanes without escalating to Mode.FULL's
        # windows-arm / linux-arm targets.
        return Mode.WINDOWS_MACOS
    if WINDOWS_TIER_LABEL in labels:
        return Mode.WINDOWS
    if MACOS_TIER_LABEL in labels:
        return Mode.MACOS
    return Mode.MINIMAL


def resolve_hosted_macos_arm(
    event_name: str, pr_labels: str, *, skip_hosted_macos: bool = False
) -> bool:
    """TEST-006 (#3423): gate real GitHub-hosted `macos-15` test lanes.

    Regular PRs (even `mode == 'full'` / `platform/unix/**`) already cross-build
    both Apple targets and run 6,700+ real Mach-O tests via Tier 1 Darling +
    Tier 2 KVM on Linux, avoiding hosted macOS capacity cancellations. Real
    hosted `test-macos-arm` runs ONLY on:
    - nightly `schedule`
    - manual `workflow_dispatch` (when `skip_hosted_macos` is false; Auto Release
      sets `skip_hosted_macos: true` and uses its consolidated Tier 3 job)
    - PRs and merge groups explicitly opted in with the `ci-macos` label
    """
    if skip_hosted_macos:
        return False
    event = _parse_ci_event(event_name)
    if event in (CiEvent.SCHEDULE, CiEvent.WORKFLOW_DISPATCH):
        return True
    if event in (CiEvent.PULL_REQUEST, CiEvent.MERGE_GROUP):
        labels = {label.strip() for label in pr_labels.split(",") if label.strip()}
        return MACOS_TIER_LABEL in labels
    return False


def with_auto_windows(tier: Mode, event_name: str, reasons: list[str]) -> Mode:
    """Add the Windows x64 lanes a path-sensitive PR needs (DD-224).

    `reasons` is `ci.windows_sensitive.windows_reasons` for the PR's changed
    files. The queue must run the native lanes deferred by an attested PR.
    """
    if (
        _parse_ci_event(event_name) not in (CiEvent.PULL_REQUEST, CiEvent.MERGE_GROUP)
        or not reasons
    ):
        return tier
    if tier is Mode.MINIMAL:
        return Mode.WINDOWS
    if tier is Mode.MACOS:
        return Mode.WINDOWS_MACOS
    return tier


@dataclass(frozen=True)
class PathRoutingResult:
    tier: Mode
    run_windows_x64: bool
    run_macos_arm_build: bool
    run_macos_x64: bool
    run_linux_arm: bool
    run_windows_arm: bool
    run_integration: bool
    run_harness: bool


@dataclass(frozen=True)
class MatrixRoutingPlan:
    """Structured JSON handoff emitted by `ci.ci_matrix` and parsed by `ci.ci_plan`."""

    tier: Mode
    run_windows_x64: bool
    run_macos_arm_build: bool
    run_macos_x64: bool
    run_linux_arm: bool
    run_windows_arm: bool
    run_linux_integration: bool
    run_linux_harness: bool
    run_hosted_macos_arm: bool


def apply_path_routing(
    tier: Mode, event_name: str, selection: RouteSelection, *, macos_label: bool = False
) -> PathRoutingResult:
    """Apply TEST-004 path-sensitive OS and Linux-suite routing (#3402).

    - Pull requests add Windows x64 and/or macOS lanes when `selection.windows`
      or `selection.macos` matched, combining into `Mode.WINDOWS_MACOS` rather
      than escalating to `Mode.FULL` (so `windows-arm` and `linux-arm` are
      strictly reserved for true `Mode.FULL` runs).
    - Merge groups use the same rules on the final queue diff and PR labels.
    - Other events (`push`, `schedule`, `workflow_dispatch`) follow their tier.
    """
    event = _parse_ci_event(event_name)
    effective = tier
    if event in (CiEvent.PULL_REQUEST, CiEvent.MERGE_GROUP):
        if selection.windows:
            effective = with_auto_windows(effective, event_name, list(selection.windows))
        if selection.macos or macos_label:
            if effective is Mode.MINIMAL:
                effective = Mode.MACOS
            elif effective in (Mode.WINDOWS, Mode.EXTENDED):
                effective = Mode.WINDOWS_MACOS

    run_windows_x64 = effective in (Mode.EXTENDED, Mode.FULL, Mode.WINDOWS, Mode.WINDOWS_MACOS)
    run_macos_arm_build = effective in (Mode.FULL, Mode.MACOS, Mode.WINDOWS_MACOS)
    run_macos_x64 = effective in (Mode.FULL, Mode.MACOS, Mode.WINDOWS_MACOS)
    run_linux_arm = effective is Mode.FULL
    run_windows_arm = effective is Mode.FULL

    run_integration = (tier in (Mode.EXTENDED, Mode.FULL)) or (
        effective in (Mode.EXTENDED, Mode.FULL)
    )
    run_harness = (tier in (Mode.EXTENDED, Mode.FULL)) or (effective in (Mode.EXTENDED, Mode.FULL))
    if event in (CiEvent.PULL_REQUEST, CiEvent.MERGE_GROUP):
        run_integration = run_integration or bool(selection.integration)
        run_harness = run_harness or bool(selection.harness)

    return PathRoutingResult(
        tier=effective,
        run_windows_x64=run_windows_x64,
        run_macos_arm_build=run_macos_arm_build,
        run_macos_x64=run_macos_x64,
        run_linux_arm=run_linux_arm,
        run_windows_arm=run_windows_arm,
        run_integration=run_integration,
        run_harness=run_harness,
    )


def _read_checkout_file(path: str) -> str | None:
    try:
        return Path(path).read_text(encoding="utf-8", errors="replace")
    except FileNotFoundError:
        return None


def changed_file_reasons(changed_files: str) -> list[str]:
    """Read the workflow's changed-file list and classify it from the checkout."""
    listed = Path(changed_files).read_text(encoding="utf-8").splitlines()
    return windows_reasons([line for line in listed if line.strip()], _read_checkout_file)


def changed_file_routing(changed_files: str) -> RouteSelection:
    """Read the workflow's changed-file list and compute TEST-004 routing."""
    listed = Path(changed_files).read_text(encoding="utf-8").splitlines()
    return route_changed_files([line for line in listed if line.strip()], _read_checkout_file)


def selected(tier: Mode | TargetTier) -> list[Target]:
    if tier in (Mode.FULL, TargetTier.FULL):
        return list(TARGETS)
    if tier in (TargetTier.CORE, Mode.EXTENDED):
        return [target for target in TARGETS if target.tier is TargetTier.CORE]
    if tier is Mode.MINIMAL:
        return [TARGETS[0]]
    if tier is Mode.WINDOWS:
        # #1652: the routine Linux x64 lanes run too, so CI OK covers them.
        return [TARGETS[0], *(t for t in TARGETS if _is_windows_x64_target(t))]
    if tier is Mode.MACOS:
        return [TARGETS[0], *(t for t in TARGETS if t.triple.endswith("-apple-darwin"))]
    if tier is Mode.WINDOWS_MACOS:
        return [
            TARGETS[0],
            *(
                t
                for t in TARGETS
                if _is_windows_x64_target(t) or t.triple.endswith("-apple-darwin")
            ),
        ]
    raise ValueError(f"unsupported CI tier: {tier}")


BuildRow = TypedDict("BuildRow", {"target": str, "strategy": str, "runs-on": str})
ExecRow = TypedDict("ExecRow", {"target": str, "runs-on": str, "suite": str})
SmokeRow = TypedDict("SmokeRow", {"target": str, "runs-on": str, "artifact": str})
StaticMuslRow = TypedDict(
    "StaticMuslRow", {"target": str, "strategy": str, "runs-on": str, "artifact": str}
)
ReleaseRow = TypedDict(
    "ReleaseRow",
    {"target": str, "strategy": str, "runs-on": str, "artifact": str, "include-sdist": bool},
)
RowT = TypeVar("RowT", ReleaseRow, SmokeRow)


class BuildMatrix(TypedDict):
    include: list[BuildRow]


class ExecMatrix(TypedDict):
    include: list[ExecRow]


class ReleaseMatrix(TypedDict):
    include: list[ReleaseRow]


class SmokeMatrix(TypedDict):
    include: list[SmokeRow]


class StaticMuslMatrix(TypedDict):
    include: list[StaticMuslRow]


def build_matrix(targets: list[Target]) -> BuildMatrix:
    """Build-side matrix: one entry per triple, all on the same Linux builder.

    Darwin used to need a fallback here: `vendor/whisper-rs-sys/build.rs:27-28`
    emits `-framework Accelerate` unconditionally for apple targets, so without
    an SDK on the Linux runner the link failed and the job had to be rerouted to
    a native macOS builder. `soldr prepare --target <apple-triple>` provisions
    that SDK, so the fallback -- and the MACOS_SDK_URL repo variable it keyed
    off -- is gone.
    """
    return {
        "include": [
            {
                "target": target.triple,
                "strategy": target.strategy.to_wire(),
                "runs-on": target.build_runs_on,
            }
            for target in targets
        ]
    }


def exec_matrix(targets: list[Target]) -> ExecMatrix:
    """Exec-side matrix: triple x suite, always on a native runner.

    Splitting unit and integration into separate jobs costs one extra bundle
    download (seconds) and halves the critical path on the slowest platform.
    """
    return {
        "include": [
            {"target": target.triple, "runs-on": target.exec_runs_on, "suite": suite}
            for target in targets
            for suite in SUITES
        ]
    }


def release_matrix() -> ReleaseMatrix:
    """Release-side matrix: all six triples, wheel artifacts, no test bundle.

    Deliberately derived from the same TARGETS table -- and therefore the same
    cross-compile strategy -- as CI. If release shipped natively-built wheels
    while CI only ever exercised cross-built binaries, CI would not be testing
    the artifact that ships.
    """
    rows = build_matrix(list(TARGETS))["include"]
    return {
        "include": [
            {
                **row,
                "artifact": target.artifact,
                "include-sdist": target.triple == SDIST_TARGET,
            }
            for row, target in zip(rows, TARGETS, strict=True)
        ]
    }


def wheel_smoke_matrix() -> SmokeMatrix:
    """Release-wheel install smoke (#1545): Linux native exec runners.

    Windows wheels skip the exec-bit contract (no Unix modes). macOS wheel
    install-smoke is consolidated into Tier 3 `macos-release-attest` on `macos-15`
    (TEST-006 / #3423) so a release does not acquire two extra hosted macOS VMs.
    """
    return {
        "include": [
            {
                "target": target.triple,
                "runs-on": target.exec_runs_on,
                "artifact": target.artifact,
            }
            for target in TARGETS
            if _is_linux_wheel_target(target)
        ]
    }


def static_musl_matrix() -> StaticMuslMatrix:
    """Native Linux downloads built apart from the six PyPI wheel targets."""
    return {
        "include": [
            {
                "target": f"{arch}-unknown-linux-musl",
                "strategy": "soldr",
                "runs-on": runner,
                "artifact": f"standalone-musl-{arch}",
            }
            for arch, runner in (
                ("x86_64", "ubuntu-24.04"),
                ("aarch64", "ubuntu-24.04"),
            )
        ]
    }


def macos_only(rows: list[RowT]) -> list[RowT]:
    """Keep the ``*-apple-darwin`` rows (the notarize_only proof run builds nothing else)."""
    return [row for row in rows if row["target"].endswith("-apple-darwin")]


def auto_routing(event_name: str, changed_files: str) -> RouteSelection:
    """Classify a pull_request or merge_group diff; fail closed if missing."""
    event = _parse_ci_event(event_name)
    if event not in (CiEvent.PULL_REQUEST, CiEvent.MERGE_GROUP):
        return RouteSelection()
    if not changed_files:
        raise ValueError(f"a {event_name} run needs --changed-files (CHANGED_FILES)")
    selection = changed_file_routing(changed_files)
    for reason in selection.windows:
        print(f"::notice title=Windows paths (tested nightly and at release)::{reason}")
    for reason in selection.macos:
        print(f"::notice title=macOS paths (tested nightly and at release)::{reason}")
    for reason in selection.integration:
        print(f"::notice title=Linux integration auto-selected::{reason}")
    for reason in selection.harness:
        print(f"::notice title=Linux harness auto-selected::{reason}")
    return selection


@dataclass(frozen=True)
class QueuePull:
    """The queued PR; `labels` is None when GitHub sent no label list."""

    number: int | None
    base_ref: str | None
    base_sha: str | None
    head_sha: str | None
    labels: tuple[str | None, ...] | None


def parse_queue_pull(pull: JsonObject) -> QueuePull:
    base = pull.child("base")
    raw_labels = pull.members.get("labels")
    labels: tuple[str | None, ...] | None = None
    if isinstance(raw_labels, list):
        rows = cast(list[object], raw_labels)
        labels = tuple(parse_object(row).text("name") for row in rows)
    return QueuePull(
        number=pull.integer("number"),
        base_ref=base.text("ref"),
        base_sha=base.text("sha"),
        head_sha=pull.child("head").text("sha"),
        labels=labels,
    )


def _label_names(pull: QueuePull) -> str:
    if pull.labels is None:
        raise ValueError("missing queue PR labels")
    names: list[str] = []
    for name in pull.labels:
        if name is None or not name.strip():
            raise ValueError("invalid queue PR label")
        names.append(name)
    return ",".join(names)


def queue_labels(env: Mapping[str, str]) -> str:
    """Resolve labels only for a single squash commit directly atop the event base.

    A stacked group, a missing fetch or either branch moving during verification
    can leave the PR's labels incomplete. Run every selectable suite in those cases.
    """
    ref = env["MERGE_REF"]
    base = env["MERGE_BASE"]
    parents = env["MERGE_PARENTS"]
    match = re.fullmatch(r"refs/heads/gh-readonly-queue/main/pr-([1-9][0-9]*)-([0-9a-f]{40})", ref)
    if not match or not re.fullmatch(r"[0-9a-f]{40}", base):
        raise ValueError("invalid queue ref or base")
    all_labels = ",".join((EXTENDED_TIER_LABEL, WINDOWS_TIER_LABEL, MACOS_TIER_LABEL))
    fetched_head = env.get("MERGE_PR_HEAD", "")
    if parents != base or match[2] != base or not re.fullmatch(r"[0-9a-f]{40}", fetched_head):
        return all_labels
    config = config_from_env(env)
    if not config.token:
        raise ValueError("missing queue token")
    pull = fetch_repo_json(config, f"pulls/{match[1]}", parse_queue_pull)
    if pull.number != int(match[1]) or pull.base_ref != QUEUE_BASE_BRANCH:
        raise ValueError("queue PR identity mismatch")
    labels = _label_names(pull)
    # Compare the head from the same API snapshot as the labels against the
    # pull ref fetched before GATE-008, without another mutable lookup.
    if pull.base_sha != base or pull.head_sha != fetched_head:
        return all_labels
    return labels


def emit(outputs: dict[str, str]) -> None:
    path = os.environ.get("GITHUB_OUTPUT")
    lines = [f"{key}={value}" for key, value in outputs.items()]
    if path:
        with open(path, "a", encoding="utf-8") as handle:
            handle.write("\n".join(lines) + "\n")
    for line in lines:
        print(line)


def main(argv: list[str] | None = None) -> int:
    env = os.environ.copy()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--event-name", default=env.get("EVENT_NAME", ""))
    parser.add_argument("--dispatch-tier", default=env.get("DISPATCH_TIER", ""))
    parser.add_argument("--pr-labels", default=env.get("PR_LABELS", ""))
    parser.add_argument("--candidate-sha", default=env.get("CANDIDATE_SHA", ""))
    parser.add_argument("--event-sha", default=env.get("EVENT_SHA", ""))
    parser.add_argument(
        "--provenance-verified",
        default=env.get("PROVENANCE_VERIFIED", "false"),
    )
    parser.add_argument(
        "--skip-hosted-macos",
        default=env.get("SKIP_HOSTED_MACOS", "false"),
    )
    parser.add_argument(
        "--changed-files",
        default=env.get("CHANGED_FILES", ""),
        help="File listing the PR's changed paths, one per line (pull_request only).",
    )
    parser.add_argument(
        "--release",
        action="store_true",
        help="Emit the release matrix (all triples, wheel artifacts, no test bundle).",
    )
    parser.add_argument(
        "--macos-only",
        action="store_true",
        help="With --release: only the macOS wheels (Auto Release's notarize_only proof run).",
    )
    args = parser.parse_args(argv)

    if args.release:
        build, smoke = release_matrix(), wheel_smoke_matrix()
        if args.macos_only:
            build["include"] = macos_only(build["include"])
            smoke["include"] = macos_only(smoke["include"])
        emit(
            {
                "build": json.dumps(build, separators=(",", ":")),
                "static_musl": json.dumps(static_musl_matrix(), separators=(",", ":")),
                "smoke": json.dumps(smoke, separators=(",", ":")),
            }
        )
        return 0

    if _parse_ci_event(args.event_name) is CiEvent.MERGE_GROUP:
        args.pr_labels = queue_labels(env)
    tier = resolve_tier(
        args.event_name,
        parse_dispatch_tier(args.dispatch_tier),
        args.pr_labels,
        args.candidate_sha,
        args.event_sha,
        args.provenance_verified == "true",
    )
    selection = auto_routing(args.event_name, args.changed_files)
    routed = apply_path_routing(
        tier,
        args.event_name,
        selection,
        macos_label=MACOS_TIER_LABEL in {label.strip() for label in args.pr_labels.split(",")},
    )
    tier = routed.tier
    run_hosted_macos_arm = resolve_hosted_macos_arm(
        args.event_name,
        args.pr_labels,
        skip_hosted_macos=(args.skip_hosted_macos == "true"),
    )
    routing_plan = MatrixRoutingPlan(
        tier=routed.tier,
        run_windows_x64=routed.run_windows_x64,
        run_macos_arm_build=routed.run_macos_arm_build,
        run_macos_x64=routed.run_macos_x64,
        run_linux_arm=routed.run_linux_arm,
        run_windows_arm=routed.run_windows_arm,
        run_linux_integration=routed.run_integration,
        run_linux_harness=routed.run_harness,
        run_hosted_macos_arm=run_hosted_macos_arm,
    )
    targets = selected(tier)
    emit(
        {
            "tier": tier.to_wire(),
            "routing": serialize_typed_plan(routing_plan),
            "auto_windows": json.dumps(list(selection.windows), separators=(",", ":")),
            "auto_macos": json.dumps(list(selection.macos), separators=(",", ":")),
            "build": json.dumps(build_matrix(targets), separators=(",", ":")),
            "test": json.dumps(exec_matrix(targets), separators=(",", ":")),
        }
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
