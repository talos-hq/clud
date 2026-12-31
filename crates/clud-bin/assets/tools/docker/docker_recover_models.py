#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "running-process==4.10.1",
# ]
# ///
# managed-by: clud
"""Pure models, enums, parsers, GC helpers, and recovery plans for docker_recover.py."""

from __future__ import annotations

import argparse
import ctypes
import csv
import json
import ntpath
import os
import platform
import re
import shutil
import time
import typing
from collections.abc import Callable
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import NamedTuple, NewType

from running_process import CompletedProcess


SettingsPath = NewType("SettingsPath", str)


class HostOs(Enum):
    WINDOWS = "Windows"
    MACOS = "Darwin"
    LINUX = "Linux"
    OTHER = ""


def parse_host_os(system: str) -> HostOs:
    """The `platform.system()` name as an enum; unknown hosts are OTHER."""
    try:
        return HostOs(system)
    except ValueError:
        return HostOs.OTHER


def host_os() -> HostOs:
    return parse_host_os(platform.system())


@dataclass(frozen=True)
class DockerSettings:
    """The Docker Desktop settings that locate its data disks."""

    custom_wsl_distro_dir: str | None = None
    data_folder: str | None = None


def parse_docker_settings(raw: str) -> DockerSettings | None:
    """None when the JSON document is not an object."""
    data = json.loads(raw)
    if not isinstance(data, dict):
        return None
    return DockerSettings(
        custom_wsl_distro_dir=parse_setting_text(data.get("CustomWslDistroDir")),
        data_folder=parse_setting_text(data.get("DataFolder")),
    )


def parse_setting_text(value: object) -> str | None:
    if isinstance(value, str) and value.strip():
        return value.strip()
    return None


class DiskSource(Enum):
    """Where a storage candidate was discovered."""

    CUSTOM_WSL_DIR = "CustomWslDistroDir"
    CUSTOM_WSL_DIR_SCAN = "CustomWslDistroDir(scan)"
    DATA_FOLDER = "DataFolder"
    FALLBACK = "fallback"
    FALLBACK_SCAN = "fallback(scan)"

    def to_wire(self) -> str:
        return self.value


class DiskAction(Enum):
    COMPACT = "compact"
    PRUNE = "prune"
    DELETE = "delete"
    RESET = "reset"
    UNKNOWN = "unknown"


class RemedyStep(Enum):
    GC = "gc"
    RESTART = "restart"
    RESET = "reset"
    DISK = "disk"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value


class RecoveryMode(Enum):
    RESTART = "restart"
    RESET = "reset"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value


class ContainerState(Enum):
    RUNNING = "running"
    OTHER = "other"


_DOCKER_DESKTOP_DISTRO_RE = re.compile(r"docker-desktop", re.IGNORECASE)
_UNTAGGED_IMAGE_RE = re.compile(r"^(?:<none>:<none>|:)$")


def parse_disk_action(raw: str) -> DiskAction:
    for member in DiskAction:
        if member is not DiskAction.UNKNOWN and member.value == raw:
            return member
    return DiskAction.UNKNOWN


def parse_remedy_steps(raw_steps: list[str]) -> set[RemedyStep]:
    found: set[RemedyStep] = set()
    for item in raw_steps:
        for member in RemedyStep:
            if member.value == item:
                found.add(member)
    return found


def parse_recovery_mode(label: str) -> RecoveryMode:
    return RecoveryMode.RESET if label == "reset" else RecoveryMode.RESTART


def parse_container_state(raw: str) -> ContainerState:
    return (
        ContainerState.RUNNING
        if raw.strip().lower() == "running"
        else ContainerState.OTHER
    )


def parse_image_tags(ref: str) -> list[str]:
    return [] if _UNTAGGED_IMAGE_RE.match(ref) else [ref]


# --------------------------------------------------------------------------
# Exit codes — the public contract callers (SKILL.md, other tooling) rely on.
# --------------------------------------------------------------------------
EXIT_OK = 0
EXIT_UNHEALTHY = 1
EXIT_USAGE = 2
EXIT_REFUSED_CONFIRM = 3
EXIT_REFUSED_AMBIGUOUS = 4
EXIT_NOT_AUTO_EXECUTED = 64

# Bounded readiness polling — 10 attempts, 2s interval (issue #531; the
# FastLED WASM `8cf7f663` Windows Docker/WSL readiness-retry precedent).
READY_ATTEMPTS = 10
READY_INTERVAL_SECONDS = 2.0
# Issue #891: a Docker Desktop *cold* start routinely takes 60-120s, so the
# 20s bounded poll above (10 x 2s) reports "not ready" long before the engine
# has had a chance. Restart/reset use this longer budget instead.
READY_ATTEMPTS_COLD = 60
# Issue #891: the "$CLUD_EXE" tool runner aborts a child that emits nothing for
# 120s. Any wait longer than this must print a heartbeat.
PROGRESS_HEARTBEAT_SECONDS = 15.0
HELLO_WORLD_TIMEOUT_SECONDS = 120.0

class EngineState(Enum):
    OK = "ok"
    CLI_MISSING = "cli-missing"
    UNREACHABLE = "unreachable"
    SERVER_ERROR = "server-error"
    TIMEOUT = "timeout"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value

class WslDistroState(Enum):
    RUNNING = "Running"
    STOPPED = "Stopped"
    INSTALLING = "Installing"
    UNKNOWN = "unknown"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value

    # stringly: edge
    @classmethod
    def from_wire(cls, value: str | None) -> WslDistroState | None:
        if not value:
            return None
        lowered = value.strip().lower()
        for member in cls:
            if member.value.lower() == lowered:
                return member
        return cls.UNKNOWN

class DiskKind(Enum):
    WSL = "wsl"
    HYPERV_LEGACY = "hyperv-legacy"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value

class ServiceState(Enum):
    STOPPED = "STOPPED"
    START_PENDING = "START_PENDING"
    STOP_PENDING = "STOP_PENDING"
    RUNNING = "RUNNING"
    CONTINUE_PENDING = "CONTINUE_PENDING"
    PAUSE_PENDING = "PAUSE_PENDING"
    PAUSED = "PAUSED"
    UNKNOWN = "UNKNOWN"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value

    # stringly: edge
    @classmethod
    def from_wire(cls, value: str | None) -> ServiceState | None:
        if not value:
            return None
        upper = value.strip().upper()
        for member in cls:
            if member.value == upper:
                return member
        return cls.UNKNOWN


# Engine reachability, split three ways (issue #891). Collapsing these is what
# made a 5xx engine report as "docker CLI could not be executed": the CLI was
# fine, the engine was not.
ENGINE_OK = EngineState.OK
ENGINE_CLI_MISSING = EngineState.CLI_MISSING
ENGINE_UNREACHABLE = EngineState.UNREACHABLE
ENGINE_SERVER_ERROR = EngineState.SERVER_ERROR
# A probe that ran out of time. Deliberately NOT `server-error`: a cold
# Docker Desktop times out the same way for a minute or two, and treating
# that as the wedged signature would recommend deleting the data disk during
# a perfectly normal start (issue #891 review).
ENGINE_TIMEOUT = EngineState.TIMEOUT

WINDOWS_DAEMON_GUARD_ARG = "__windows-daemon-guard"
WINDOWS_DAEMON_GUARD_MUTEX = r"Local\clud-docker-recover-daemon-guard"
WINDOWS_GUARD_PARENT_WAIT_SECONDS = 60.0
WINDOWS_GUARD_STARTUP_SECONDS = 300.0
WINDOWS_GUARD_CLI_SECONDS = 40.0
WINDOWS_GUARD_LOG_MAX_BYTES = 1024 * 1024
WINDOWS_GUARD_EMPTY_SAMPLES = 3
WINDOWS_GUARD_MONITOR_INTERVAL = 5.0
AUTHORITATIVE_WINDOWS_DOCKER_PROCESSES = {
    "docker desktop": "Docker Desktop",
    "com.docker.backend": "com.docker.backend",
    "com.docker.docker": "com.docker.docker",
}

# Advisory host-resource thresholds. Crossing them never blocks a healthy
# daemon — they surface as advisories, not failures.
LOW_DISK_BYTES = 2 * 1024**3
LOW_MEM_BYTES = 1 * 1024**3

# Garbage-collection default age threshold. GC reclaims *dangling* Docker
# objects (unused images, stopped containers, anonymous unreferenced
# volumes) — cheap to rebuild, so GC runs default-safe WITHOUT a
# confirmation gate, unlike VHD/raw-disk remediation. It is the lightest
# rung of the escalation ladder and is halved on the system/boot volume.
GC_DEFAULT_AGE_HOURS = 24.0

# The canonical WSL engine-disk filename Docker Desktop writes.
DOCKER_DATA_FILENAME = "docker_data.vhdx"

# Failure categories — classified before any action is taken.
CAT_HEALTHY = "healthy"
CAT_ENGINE_UNAVAILABLE = "engine-unavailable"
# Issue #891: the distro is Running and the server *answers* — with a 5xx —
# while RAM and disk are fine. `restart` does not fix this; the engine's data
# disk is wedged, and the ladder has to reach the gated data-disk reset.
CAT_ENGINE_WEDGED = "engine-wedged"
CAT_RESOURCE_PRESSURE = "resource-pressure"
CAT_STORAGE_PRESSURE = "storage-pressure"

# Storage kinds. WSL and Hyper-V/legacy locations are never conflated.
KIND_WSL = DiskKind.WSL
KIND_HYPERV_LEGACY = DiskKind.HYPERV_LEGACY


# ==========================================================================
# Pure decision layer — no IO, unit-tested directly (see
# tests/test_docker_recover.py). The IO layer below feeds these dataclasses.
# ==========================================================================
@dataclass
class HealthSnapshot:
    """A read-only snapshot of the Docker host, gathered by the IO layer."""

    client_present: bool
    server_ok: bool
    engine_error: str | None = None
    free_mem_bytes: int | None = None
    free_disk_bytes: int | None = None
    runtime_processes: list[str] = field(default_factory=list)
    build_child_present: bool | None = None
    wsl_docker_distro_state: WslDistroState | None = None
    #: One of the ENGINE_* constants (issue #891). `None` on snapshots from
    #: before the split; treated as "unknown", never as a 5xx.
    engine_state: EngineState | None = None

@dataclass
class HealthReport:
    healthy: bool
    category: str
    failures: list[str] = field(default_factory=list)
    advisories: list[str] = field(default_factory=list)

def classify_failure(snap: HealthSnapshot) -> str:
    """Classify the host state BEFORE acting.

    A reachable server is healthy regardless of low resources (those are
    advisory). When the server is unreachable, storage pressure and memory
    pressure are ruled out first; the residual — engine down while the host
    has resources to spare — is the incident case from #531 (a killed
    `com.docker.build` child, pipe absent while the UI stayed alive).
    """
    if snap.server_ok:
        return CAT_HEALTHY
    if snap.free_disk_bytes is not None and snap.free_disk_bytes < LOW_DISK_BYTES:
        return CAT_STORAGE_PRESSURE
    if snap.free_mem_bytes is not None and snap.free_mem_bytes < LOW_MEM_BYTES:
        return CAT_RESOURCE_PRESSURE
    if engine_is_wedged(snap):
        return CAT_ENGINE_WEDGED
    return CAT_ENGINE_UNAVAILABLE

def engine_is_wedged(snap: HealthSnapshot) -> bool:
    """Distro Running + server answering 5xx + resources fine (issue #891).

    This is a different failure from #531's "pipe absent while the UI stayed
    alive": here the server is *reachable* and returns an error, which is the
    signature of a corrupted engine data disk. Distinguishing it matters
    because the remedy differs — `restart` will not clear it.

    Deliberately conservative: an unknown distro state or an unknown engine
    state does not qualify, so this can only ever narrow a diagnosis that
    would otherwise be `engine-unavailable`.
    """
    # Only a *classified* 5xx qualifies. A bare probe timeout does not: a
    # cold Docker Desktop produces one for a minute or two, and #891's own
    # evidence was 12+ minutes of sustained HTTP 500, not a single timeout.
    if snap.engine_state is not ENGINE_SERVER_ERROR:
        return False
    return snap.wsl_docker_distro_state is WslDistroState.RUNNING

def assess_health(snap: HealthSnapshot) -> HealthReport:
    """Turn a snapshot into blocking failures + non-blocking advisories.

    Low free disk / memory are advisories: they never flip a reachable
    daemon to unhealthy (the #531 low-space-advisory acceptance criterion).
    """
    failures: list[str] = []
    advisories: list[str] = []

    if not snap.client_present:
        failures.append("docker CLI not found on PATH — Docker is not installed")
    if not snap.server_ok:
        err = snap.engine_error or "no server response"
        if snap.engine_state == ENGINE_TIMEOUT:
            failures.append(f"docker engine did not answer in time: {err}")
        elif snap.engine_state == ENGINE_SERVER_ERROR:
            # Issue #891: saying "unreachable" here sent the operator after
            # the CLI and the pipe, when the server was answering and sick.
            failures.append(
                "docker server reachable but engine unhealthy "
                f"(HTTP 5xx / init control API not responding): {err}"
            )
        else:
            failures.append(f"docker engine unreachable: {err}")

    if snap.free_disk_bytes is not None and snap.free_disk_bytes < LOW_DISK_BYTES:
        advisories.append(
            f"low free disk: {_human_bytes(snap.free_disk_bytes)} "
            f"(< {_human_bytes(LOW_DISK_BYTES)} advisory threshold)"
        )
    if snap.free_mem_bytes is not None and snap.free_mem_bytes < LOW_MEM_BYTES:
        advisories.append(
            f"low free memory: {_human_bytes(snap.free_mem_bytes)} "
            f"(< {_human_bytes(LOW_MEM_BYTES)} advisory threshold)"
        )

    healthy = snap.client_present and snap.server_ok
    return HealthReport(
        healthy=healthy,
        category=classify_failure(snap),
        failures=failures,
        advisories=advisories,
    )

@dataclass
class DiskCandidate:
    """One plausible Docker storage disk, with provenance + a score."""

    path: str
    resolved_path: str
    size_bytes: int | None
    kind: DiskKind
    source: DiskSource
    score: int
    signals: list[str] = field(default_factory=list)

    @property
    def confidence(self) -> str:
        if self.score >= 75:
            return "high"
        if self.score >= 40:
            return "medium"
        return "low"

@dataclass
class DiskResolution:
    candidates: list[DiskCandidate]
    chosen: DiskCandidate | None
    ambiguous: bool
    settings_present: bool
    settings_source: SettingsPath | None
    used_fallback: bool
    notes: list[str] = field(default_factory=list)

class SystemDiskProbe:
    """Real filesystem probe surface the Windows resolver depends on.

    Split behind this narrow interface so tests inject canned data without
    touching a real Windows registry or filesystem (methods: read_text,
    exists, size_bytes, resolve_final, recent_write, glob_vhdx).
    """

    def read_text(self, path: str) -> str | None:
        try:
            return Path(path).read_text(encoding="utf-8")
        except OSError:
            return None

    def exists(self, path: str) -> bool:
        return Path(path).is_file()

    def size_bytes(self, path: str) -> int | None:
        try:
            return Path(path).stat().st_size
        except OSError:
            return None

    def resolve_final(self, path: str) -> str:
        """Resolve junctions/symlinks to the final on-disk path."""
        try:
            return str(Path(path).resolve())
        except OSError:
            return path

    def recent_write(self, path: str, within_hours: float = 24.0) -> bool:
        try:
            mtime = Path(path).stat().st_mtime
        except OSError:
            return False
        return (time.time() - mtime) <= within_hours * 3600.0

    def glob_vhdx(self, root: str) -> list[str]:
        """Constrained `*.vhdx` scan one level below `root` and its
        conventional `disk/` + `data/` subdirs — never a recursive
        user-profile walk."""
        out: list[str] = []
        for sub in ("", "disk", "data"):
            base = Path(root, sub) if sub else Path(root)
            try:
                out.extend(str(p) for p in base.glob("*.vhdx"))
            except OSError:
                continue
        return out

class DockerSettingsRead(NamedTuple):
    settings: DockerSettings | None
    source: SettingsPath | None

class CandidateScore(NamedTuple):
    score: int
    signals: list[str]

@dataclass(frozen=True)
class FallbackRoot:
    root: str
    disk_kind: DiskKind

class WslDiskPick(NamedTuple):
    chosen: DiskCandidate | None
    ambiguous: bool

class DiskGateDecision(NamedTuple):
    exit_code: int
    message: str

class TimedCommandResult(NamedTuple):
    completed: CompletedProcess | None
    timed_out: bool

class EngineProbeResult(NamedTuple):
    engine_state: EngineState
    message: str | None

class CheckOutcome(NamedTuple):
    ok: bool
    detail: str

class WindowsProcessIdentity(NamedTuple):
    name: str
    pid: int

class RecoveryCheckResult(NamedTuple):
    ok: bool
    details: list[str]

class WslServiceQuery(NamedTuple):
    service_status: ServiceStatus
    binary_path: str | None

# pyrighter: edge
def read_docker_settings(
    appdata: str | None, probe: SystemDiskProbe
) -> DockerSettingsRead:
    """Read Docker Desktop settings, current name first then legacy.

    Returns (settings, source_path) or (None, None) when nothing
    parseable is found.
    """
    if not appdata:
        return DockerSettingsRead(None, None)
    for name in ("settings-store.json", "settings.json"):
        path = ntpath.join(appdata, "Docker", name)
        raw = probe.read_text(path)
        if raw is None:
            continue
        try:
            settings = parse_docker_settings(raw)
        except (ValueError, TypeError):
            continue
        if settings is not None:
            return DockerSettingsRead(settings, SettingsPath(path))
    return DockerSettingsRead(None, None)

def _score_candidate(
    *,
    path: str,
    configured_parent: str | None,
    resolved_path: str,
    recent: bool,
) -> CandidateScore:
    score = 0
    signals: list[str] = []
    if configured_parent is not None and resolved_path.lower().startswith(
        configured_parent.lower()
    ):
        score += 50
        signals.append("configured-parent-match")
    if ntpath.basename(path).lower() == DOCKER_DATA_FILENAME:
        score += 25
        signals.append("exact-docker-data-filename")
    # An existing (probed) candidate always has a resolved path on disk.
    score += 15
    signals.append("resolved-path-exists")
    if recent:
        score += 10
        signals.append("recent-docker-write")
    return CandidateScore(score, signals)

def _consider(
    out: list[DiskCandidate],
    probe: SystemDiskProbe,
    path: str,
    *,
    kind: DiskKind,
    source: DiskSource,
    configured_parent: str | None,
) -> None:
    if not probe.exists(path):
        return
    resolved = probe.resolve_final(path)
    if any(c.resolved_path.lower() == resolved.lower() for c in out):
        return
    score, signals = _score_candidate(
        path=path,
        configured_parent=configured_parent,
        resolved_path=resolved,
        recent=probe.recent_write(path),
    )
    out.append(
        DiskCandidate(
            path=path,
            resolved_path=resolved,
            size_bytes=probe.size_bytes(path),
            kind=kind,
            source=source,
            score=score,
            signals=signals,
        )
    )

def _pick_wsl_disk(candidates: list[DiskCandidate]) -> WslDiskPick:
    """Choose the single unambiguous WSL engine disk, or refuse.

    Hyper-V/legacy candidates are never eligible as the WSL disk. Ambiguity
    (two WSL candidates tied at the top score) leaves `chosen` unset.
    """
    wsl = [c for c in candidates if c.kind == KIND_WSL]
    if not wsl:
        return WslDiskPick(None, False)
    top = wsl[0].score
    tied = [c for c in wsl if c.score == top]
    if len(tied) == 1:
        return WslDiskPick(tied[0], False)
    return WslDiskPick(None, True)

def apply_selection(resolution: DiskResolution, select: str | None) -> DiskResolution:
    """Honour an explicit user disk selection, clearing ambiguity."""
    if not select:
        return resolution
    want = ntpath.normcase(ntpath.normpath(select))
    for cand in resolution.candidates:
        if ntpath.normcase(ntpath.normpath(cand.path)) == want or (
            ntpath.normcase(ntpath.normpath(cand.resolved_path)) == want
        ):
            resolution.chosen = cand
            resolution.ambiguous = False
            resolution.notes.append(f"user selected candidate: {cand.path}")
            return resolution
    resolution.notes.append(f"--select {select} matched no candidate; refusing")
    resolution.chosen = None
    return resolution

@dataclass
class GcImage:
    id: str
    tags: list[str]
    created_epoch: float
    size_bytes: int
    in_use: bool

    @property
    def dangling(self) -> bool:
        return not self.tags or all(t.endswith(":<none>") or t == "<none>" for t in self.tags)

@dataclass
class GcContainer:
    id: str
    running: bool
    created_epoch: float
    size_bytes: int = 0

@dataclass
class GcVolume:
    name: str
    anonymous: bool
    in_use: bool
    size_bytes: int = 0

@dataclass
class GcInventory:
    images: list[GcImage] = field(default_factory=list)
    containers: list[GcContainer] = field(default_factory=list)
    volumes: list[GcVolume] = field(default_factory=list)

@dataclass
class GcPlan:
    images: list[GcImage]
    containers: list[GcContainer]
    volumes: list[GcVolume]
    age_hours: float
    on_system_volume: bool

    @property
    def reclaimable_bytes(self) -> int:
        return (
            sum(i.size_bytes for i in self.images)
            + sum(c.size_bytes for c in self.containers)
            + sum(v.size_bytes for v in self.volumes)
        )

    @property
    def is_empty(self) -> bool:
        return not (self.images or self.containers or self.volumes)

def _age_hours(now: float, epoch: float) -> float:
    return (now - epoch) / 3600.0

def windows_disk_unlock_steps(path: str) -> list[str]:
    """The step the old plan was missing (issue #891, highest-value gap).

    After `wsl --shutdown` the VHDX stays SURFACE-ATTACHED at the Hyper-V/HCS
    level — `Get-DiskImage` reports `Attached=True` — and both `Remove-Item`
    and `Optimize-VHD` fail with "being used by another process". Verified
    across repeated attempts, including with WslService stopped. The reliable
    release is `Dismount-DiskImage`, which freed it instantly and let the
    delete succeed on the next try.

    The `docker_stopped` gate (server unreachable + no docker processes) is
    necessary but NOT sufficient: it passes while the VHD is still attached.
    """
    return [
        f"Release the surface-attached VHD: `Dismount-DiskImage -ImagePath '{path}'`.",
        f"Verify it released: `Get-DiskImage -ImagePath '{path}'` must report "
        "`Attached : False` before continuing.",
        "If still attached: stop WslService (and LxssManager), retry the "
        "dismount; as a last resort stop vmcompute (Hyper-V Host Compute "
        "Service) — note its dependents (e.g. hns) so you can restart them — "
        "then retry, and restart the services afterwards.",
    ]

def windows_disk_plan(action: DiskAction, path: str) -> list[str]:
    """The vetted manual plan for a Windows disk action, as testable text.

    Extracted from `cmd_disk` so the dismount/verify sequence is asserted by
    a unit test rather than only existing inside a print statement.
    """
    steps = [
        f"Back up {path} to a separate volume first.",
        # Issue #891 gap 5: the UI respawns and can re-attach the disk
        # mid-operation, so the service goes first and processes are
        # re-checked immediately before any mutation.
        "Stop the `com.docker.service` Windows service FIRST, then quit "
        "Docker Desktop.",
        "Confirm Docker Desktop and WSL are fully stopped (`wsl --shutdown`).",
    ]
    if action in (DiskAction.DELETE, DiskAction.COMPACT):
        steps.extend(windows_disk_unlock_steps(path))
        steps.append(
            "Re-check for respawned Docker Desktop / com.docker.backend / "
            "com.docker.build processes immediately before mutating the disk."
        )
    if action is DiskAction.COMPACT:
        steps.append(f"Compact: `Optimize-VHD -Path '{path}' -Mode Full` (admin).")
    elif action is DiskAction.PRUNE:
        # ci-lint: allow GEN-030 human opt-in recovery instruction text, never executed
        steps.append(
            "Prune from a HEALTHY daemon: `docker system prune` (opt-in)."  # ci-lint: allow GEN-030 text only
        )
    elif action is DiskAction.DELETE:
        steps.append(f"Delete only after backup: remove {path}; Docker recreates it.")
    elif action is DiskAction.RESET:
        steps.append(
            "Factory reset via Docker Desktop > Troubleshoot (wipes images/volumes)."
        )
    steps.append("Relaunch Docker Desktop and run `doctor` to verify.")
    return steps

def windows_restart_plan() -> list[str]:
    return [
        "Stop orphaned Docker helper processes (com.docker.build, "
        "com.docker.backend) if wedged.",
        "Run `wsl --shutdown` to cycle the WSL2 utility VM.",
        "Relaunch Docker Desktop (`docker desktop start`, or start "
        '"Docker Desktop.exe").',
        "Poll `docker version` on a bounded schedule "
        f"({READY_ATTEMPTS} attempts, {READY_INTERVAL_SECONDS:g}s interval).",
        "Verify with `docker run --rm hello-world` and `docker buildx ls`.",
        "Containers will STOP during this sequence; images and volumes are "
        "PRESERVED.",
    ]

def macos_restart_plan() -> list[str]:
    return [
        "Quit Docker Desktop, then relaunch it "
        "(`open -a Docker`, or `docker desktop start`).",
        "Poll `docker version` on a bounded schedule "
        f"({READY_ATTEMPTS} attempts, {READY_INTERVAL_SECONDS:g}s interval).",
        "Verify with `docker run --rm hello-world`.",
        "Containers will STOP; images and volumes (Docker.raw) are PRESERVED.",
    ]

def linux_restart_plan() -> list[str]:
    return [
        "Restart the engine service (`sudo systemctl restart docker`, or "
        "`sudo service docker restart`).",
        "Poll `docker version` on a bounded schedule "
        f"({READY_ATTEMPTS} attempts, {READY_INTERVAL_SECONDS:g}s interval).",
        "Verify with `docker run --rm hello-world`.",
        "Containers will STOP; images and volumes (data-root, normally "
        "/var/lib/docker) are PRESERVED.",
    ]

def restart_plan_for(system: HostOs) -> list[str]:
    if system is HostOs.WINDOWS:
        return windows_restart_plan()
    if system is HostOs.MACOS:
        return macos_restart_plan()
    return linux_restart_plan()

def classify_engine_message(message: str) -> EngineState:
    """Pure: does this CLI error mean the server answered, or that it is gone?

    The daemon-unreachable wording is stable across platforms ("cannot
    connect to the Docker daemon", "the docker daemon is not running"); a 5xx
    or the WSL init-control-API stall means the server *is* there and sick.
    """
    lowered = message.lower()
    unreachable_markers = (
        "cannot connect to the docker daemon",
        "is the docker daemon running",
        "the docker daemon is not running",
        "no such file or directory",
        "system cannot find the file specified",
    )
    if any(marker in lowered for marker in unreachable_markers):
        return ENGINE_UNREACHABLE
    server_markers = (
        "500 internal server error",
        "http 500",
        "init control api",
        "request returned 5",
        "internal server error",
    )
    if any(marker in lowered for marker in server_markers):
        return ENGINE_SERVER_ERROR
    return ENGINE_UNREACHABLE

def host_free_disk(path: str | None = None) -> int | None:
    try:
        return shutil.disk_usage(path or os.getcwd()).free
    except OSError:
        return None

def host_free_memory_impl(run_fn: Callable[..., CompletedProcess | None]) -> int | None:
    system = host_os()
    try:
        if system is HostOs.LINUX:
            return _linux_free_mem()
        if system is HostOs.WINDOWS:
            return _windows_free_mem()
        if system is HostOs.MACOS:
            return _macos_free_mem(run_fn)
    except (OSError, ValueError, RuntimeError):
        return None
    return None

def _linux_free_mem() -> int | None:
    for line in Path("/proc/meminfo").read_text(encoding="utf-8").splitlines():
        if line.startswith("MemAvailable:"):
            return int(line.split()[1]) * 1024
    return None

def _windows_free_mem() -> int | None:
    import ctypes

    class _MemStatus(ctypes.Structure):
        _fields_ = [
            ("dwLength", ctypes.c_ulong),
            ("dwMemoryLoad", ctypes.c_ulong),
            ("ullTotalPhys", ctypes.c_ulonglong),
            ("ullAvailPhys", ctypes.c_ulonglong),
            ("ullTotalPageFile", ctypes.c_ulonglong),
            ("ullAvailPageFile", ctypes.c_ulonglong),
            ("ullTotalVirtual", ctypes.c_ulonglong),
            ("ullAvailVirtual", ctypes.c_ulonglong),
            ("ullAvailExtendedVirtual", ctypes.c_ulonglong),
        ]

    stat = _MemStatus()
    stat.dwLength = ctypes.sizeof(_MemStatus)
    windll = getattr(ctypes, "windll", None)
    if windll is None:
        return None
    kernel32 = windll.kernel32
    if not kernel32.GlobalMemoryStatusEx(ctypes.byref(stat)):
        return None
    return int(stat.ullAvailPhys)

def _macos_free_mem(run_fn: Callable[..., CompletedProcess | None]) -> int | None:
    r = run_fn(["vm_stat"])
    if r is None or r.returncode != 0:
        return None
    page_size = 4096
    free_pages = 0
    for line in r.stdout.splitlines():
        if line.find("page size of") >= 0:
            page_size = int("".join(ch for ch in line if ch.isdigit()) or page_size)
        elif line.startswith(("Pages free:", "Pages inactive:", "Pages speculative:")):
            free_pages += int(line.rstrip(".").split()[-1])
    return free_pages * page_size if free_pages else None

def _parse_windows_docker_process_identities(text: str) -> set[WindowsProcessIdentity]:
    identities: set[WindowsProcessIdentity] = set()
    for row in csv.reader(text.splitlines()):
        if len(row) < 2:
            continue
        image = ntpath.splitext(row[0])[0].lower()
        name = AUTHORITATIVE_WINDOWS_DOCKER_PROCESSES.get(image)
        if name is None:
            continue
        try:
            pid = int(row[1].replace(",", ""))
        except ValueError:
            continue
        identities.add(WindowsProcessIdentity(name, pid))
    return identities

def wsl_docker_distro_state(listing: str | None) -> WslDistroState | None:
    """Parse `wsl -l -v` output for the docker-desktop distro's state."""
    if not listing:
        return None
    # wsl -l -v emits UTF-16; when captured as text it can carry NULs.
    for raw in listing.replace("\x00", "").splitlines():
        low = raw.lower()
        if _DOCKER_DESKTOP_DISTRO_RE.search(low):
            for token in ("running", "stopped", "installing"):
                if token in low:
                    return WslDistroState.from_wire(token)
    return None

@dataclass
class GcResult:
    images_removed: int = 0
    containers_removed: int = 0
    volumes_removed: int = 0
    freed_bytes: int = 0

def _parse_docker_size(text: str) -> int:
    """Parse a Docker human size ('1.22GB', '512MB', '0B') into bytes."""
    units: dict[str, int] = {
        "B": 1,
        "KB": 10**3,
        "MB": 10**6,
        "GB": 10**9,
        "TB": 10**12,
        "KIB": 1024,
        "MIB": 1024**2,
        "GIB": 1024**3,
        "TIB": 1024**4,
    }
    s = text.strip().upper()
    num = ""
    for ch in s:
        if ch.isdigit() or ch == ".":
            num += ch
        else:
            break
    unit = s[len(num) :].strip() or "B"
    try:
        value = float(num) if num else 0.0
    except ValueError:
        return 0
    return int(value * units.get(unit, 1))

def _parse_docker_time(text: str) -> float:
    """Parse a Docker `CreatedAt` timestamp to epoch seconds.

    Unparseable input returns `now` (treated as fresh, so it is kept — the
    conservative choice for a default-safe GC)."""
    from datetime import datetime

    tokens = text.strip().split()
    candidate = " ".join(tokens[:3]) if len(tokens) >= 3 else text.strip()
    for fmt in ("%Y-%m-%d %H:%M:%S %z", "%Y-%m-%dT%H:%M:%SZ", "%Y-%m-%d %H:%M:%S"):
        try:
            return datetime.strptime(candidate, fmt).timestamp()
        except ValueError:
            continue
    return time.time()

def _list_running_image_refs(run_fn: Callable[..., CompletedProcess | None]) -> set[str]:
    refs: set[str] = set()
    r = run_fn(["docker", "ps", "--format", "{{.Image}}\t{{.ImageID}}"])
    if r is None or r.returncode != 0:
        return refs
    for line in r.stdout.splitlines():
        for part in line.split("\t"):
            if part.strip():
                refs.add(part.strip())
    return refs

def _list_images(run_fn: Callable[..., CompletedProcess | None]) -> list[GcImage]:
    running = _list_running_image_refs(run_fn)
    r = run_fn(
        [
            "docker",
            "image",
            "ls",
            "--all",
            "--no-trunc",
            "--format",
            "{{.ID}}\t{{.Repository}}:{{.Tag}}\t{{.CreatedAt}}\t{{.Size}}",
        ]
    )
    out: list[GcImage] = []
    if r is None or r.returncode != 0:
        return out
    for line in r.stdout.splitlines():
        parts = line.split("\t")
        if len(parts) < 4:
            continue
        iid, ref, created, size = parts[0], parts[1], parts[2], parts[3]
        out.append(
            GcImage(
                id=iid,
                tags=parse_image_tags(ref),
                created_epoch=_parse_docker_time(created),
                size_bytes=_parse_docker_size(size),
                in_use=(iid in running or ref in running),
            )
        )
    return out

def _list_containers(run_fn: Callable[..., CompletedProcess | None]) -> list[GcContainer]:
    r = run_fn(
        [
            "docker",
            "ps",
            "--all",
            "--no-trunc",
            "--format",
            "{{.ID}}\t{{.State}}\t{{.CreatedAt}}",
        ]
    )
    out: list[GcContainer] = []
    if r is None or r.returncode != 0:
        return out
    for line in r.stdout.splitlines():
        parts = line.split("\t")
        if len(parts) < 3:
            continue
        cid, state, created = parts[0], parts[1], parts[2]
        out.append(
            GcContainer(
                id=cid,
                running=(parse_container_state(state) is ContainerState.RUNNING),
                created_epoch=_parse_docker_time(created),
            )
        )
    return out

def _looks_anonymous(name: str) -> bool:
    return len(name) == 64 and all(c in "0123456789abcdef" for c in name.lower())

def _list_volumes(run_fn: Callable[..., CompletedProcess | None]) -> list[GcVolume]:
    unreferenced: set[str] = set()
    rd = run_fn(["docker", "volume", "ls", "-f", "dangling=true", "-q"])
    if rd and rd.returncode == 0:
        unreferenced = {x.strip() for x in rd.stdout.splitlines() if x.strip()}
    r = run_fn(["docker", "volume", "ls", "--format", "{{.Name}}\t{{.Labels}}"])
    out: list[GcVolume] = []
    if r is None or r.returncode != 0:
        return out
    for line in r.stdout.splitlines():
        parts = line.split("\t")
        name = parts[0].strip()
        labels = parts[1] if len(parts) > 1 else ""
        if not name:
            continue
        anon = labels.find("com.docker.volume.anonymous") >= 0 or _looks_anonymous(name)
        out.append(GcVolume(name=name, anonymous=anon, in_use=name not in unreferenced))
    return out

def gather_gc_inventory_impl(run_fn: Callable[..., CompletedProcess | None]) -> GcInventory:
    return GcInventory(
        images=_list_images(run_fn),
        containers=_list_containers(run_fn),
        volumes=_list_volumes(run_fn),
    )

def execute_gc_impl(plan: GcPlan, run_fn: Callable[..., CompletedProcess | None]) -> GcResult:
    """Remove the planned dangling objects. Never touches named volumes,
    running containers, or images backing a running container — the plan
    already excludes those."""
    result = GcResult()
    for img in plan.images:
        r = run_fn(["docker", "image", "rm", img.id])
        if r is not None and r.returncode == 0:
            result.images_removed += 1
            result.freed_bytes += img.size_bytes
    for c in plan.containers:
        r = run_fn(["docker", "rm", c.id])
        if r is not None and r.returncode == 0:
            result.containers_removed += 1
            result.freed_bytes += c.size_bytes
    for v in plan.volumes:
        r = run_fn(["docker", "volume", "rm", v.name])
        if r is not None and r.returncode == 0:
            result.volumes_removed += 1
            result.freed_bytes += v.size_bytes
    return result

def _human_bytes(n: int | None) -> str:
    if n is None:
        return "unknown"
    step = 1024.0
    value = float(n)
    for unit in ("B", "KiB", "MiB", "GiB", "TiB"):
        if value < step:
            return f"{value:.1f} {unit}"
        value /= step
    return f"{value:.1f} PiB"

def _print_report_header(out, title: str) -> None:
    out.write(f"\n=== {title} ===\n")

def _print_resolution(out, resolution: DiskResolution) -> None:
    out.write("Docker storage resolution:\n")
    src = f" ({resolution.settings_source})" if resolution.settings_source else ""
    out.write(
        f"  settings: {'present' if resolution.settings_present else 'absent'}{src}; "
        f"fallback-used={resolution.used_fallback}\n"
    )
    for note in resolution.notes:
        out.write(f"  note: {note}\n")
    if not resolution.candidates:
        out.write("  no storage candidates found\n")
    for cand in resolution.candidates:
        marker = "*" if cand is resolution.chosen else "-"
        out.write(
            f"  {marker} [{cand.kind.to_wire()}] {cand.path} "
            f"size={_human_bytes(cand.size_bytes)} "
            f"confidence={cand.confidence} score={cand.score} "
            f"({', '.join(cand.signals)}) via {cand.source.to_wire()}\n"
        )
    if resolution.chosen is not None:
        out.write(f"  active WSL disk: {resolution.chosen.path}\n")
    elif resolution.ambiguous:
        out.write("  active WSL disk: AMBIGUOUS — refusing any storage action\n")

def write_bounded_diagnostic_log_impl(
    stream, path: Path, *, max_bytes: int = WINDOWS_GUARD_LOG_MAX_BYTES
) -> None:
    """Drain one stream incrementally while retaining only its newest 1 MiB.

    Running-process owns process and pipe lifetime; this helper only implements
    the durable bounded-log policy for supplied bytes.
    """
    retained = 0
    try:
        with path.open("wb") as log:
            while chunk := stream.read(8192):
                if len(chunk) > max_bytes:
                    chunk = chunk[-max_bytes:]
                if retained + len(chunk) > max_bytes:
                    log.seek(0)
                    log.truncate()
                    retained = 0
                log.write(chunk)
                log.flush()
                retained += len(chunk)
    except OSError:
        # Diagnostics must not alter the recovery path. Running-process still
        # owns the launch tree and the caller retains its hard wall-clock bound.
        return

def append_bounded_diagnostic_line_impl(
    path: Path, line: str | bytes, *, max_bytes: int = WINDOWS_GUARD_LOG_MAX_BYTES
) -> None:
    payload = line if isinstance(line, bytes) else line.encode("utf-8", errors="replace")
    payload += b"\n"
    if len(payload) > max_bytes:
        payload = payload[-max_bytes:]
    try:
        current_size = path.stat().st_size if path.exists() else 0
        mode = "wb" if current_size + len(payload) > max_bytes else "ab"
        with path.open(mode) as log:
            log.write(payload)
            log.flush()
    except OSError:
        return

#: The only service state this recovery is allowed to act on.
WSL_SERVICE = "WslService"
WSL_SERVICE_IMAGE = "wslservice.exe"


class ServiceStatus(typing.NamedTuple):
    """One SCM observation of a service."""

    state: ServiceState | None
    pid: int | None

def parse_sc_queryex(text: str) -> ServiceStatus:
    """Extract STATE and PID from `sc queryex <service>` output.

    Fail-closed: anything unrecognized yields `None` fields, which the gate
    then refuses on. `sc`'s output is localized on non-English Windows, so the
    *numeric* state code is preferred over the English name when present —
    `STATE : 3 STOP_PENDING` parses from the 3, not from the word.
    """
    state: ServiceState | None = None
    pid: int | None = None
    for raw in text.splitlines():
        line = raw.strip()
        if not line:
            continue
        key, sep, value = line.partition(":")
        if not sep:
            continue
        key = key.strip().upper()
        value = value.strip()
        if key == "STATE":
            parts = value.split()
            if parts and parts[0].isdigit():
                state = _SC_STATE_CODES.get(int(parts[0]))
                if state is None and len(parts) > 1:
                    state = ServiceState.from_wire(parts[1])
            elif parts:
                state = ServiceState.from_wire(parts[0])
        elif key == "PID":
            try:
                pid = int(value.split()[0])
            except (ValueError, IndexError):
                pid = None
    return ServiceStatus(state=state, pid=pid)

#: SCM numeric state codes. Numeric so a localized Windows still parses.
_SC_STATE_CODES: dict[int, ServiceState] = {
    1: ServiceState.STOPPED,
    2: ServiceState.START_PENDING,
    3: ServiceState.STOP_PENDING,
    4: ServiceState.RUNNING,
    5: ServiceState.CONTINUE_PENDING,
    6: ServiceState.PAUSE_PENDING,
    7: ServiceState.PAUSED,
}


def parse_sc_qc_binary_path(text: str) -> str | None:
    """Extract BINARY_PATH_NAME from `sc qc <service>` output."""
    for raw in text.splitlines():
        line = raw.strip()
        key, sep, value = line.partition(":")
        if not sep:
            continue
        if key.strip().upper().replace(" ", "_") == "BINARY_PATH_NAME":
            value = value.strip().strip('"')
            return value or None
    return None

def service_image_name(binary_path: str) -> str:
    r"""Lowercased executable name from an SCM `BINARY_PATH_NAME`.

    Splitting on whitespace to drop trailing service arguments is the obvious
    approach and it is wrong: the real path is
    `C:\Program Files\WSL\wslservice.exe`, so the first token is
    `C:\Program` and every genuine install would be refused forever.

    Handle the two shapes SCM actually emits:

    - quoted (`"C:\Program Files\WSL\wslservice.exe" -k netsvcs`) — take
      the quoted span;
    - unquoted, possibly with arguments — cut at the first `.exe`, which is the
      only reliable boundary when the path itself may contain spaces.
    """
    text = binary_path.strip()
    if text.startswith('"'):
        end = text.find('"', 1)
        if end > 0:
            return ntpath.basename(text[1:end]).lower()
        text = text[1:]
    lowered = text.lower()
    cut = lowered.find(".exe")
    if cut != -1:
        text = text[: cut + 4]
    return ntpath.basename(text).lower()

def wsl_service_recovery_gate(
    status: ServiceStatus,
    binary_path: str | None,
) -> CheckOutcome:
    """May we force-terminate this service PID? Returns `(allowed, reason)`.

    Fail-closed by construction — this authorizes a privileged kill, so every
    branch that is not positively "the wedged state we diagnosed" refuses. The
    reason string is returned rather than logged so the caller can print each
    guarded decision, which the issue asks for.

    Checks, in order:

    1. **State is exactly STOP_PENDING.** A running service is healthy and a
       stopped one needs a plain `sc start`; neither warrants a kill.
    2. **PID is present and nonzero.** SCM reports 0 for a service with no
       process, and killing PID 0 is meaningless at best.
    3. **The image is `wslservice.exe`.** The SCM-reported binary must be the
       executable we expect, so a mis-registered or hijacked service name
       cannot direct the kill at something else.
    """
    if status.state is not ServiceState.STOP_PENDING:
        state_label = status.state.to_wire() if status.state is not None else "unknown"
        return CheckOutcome(
            False,
            f"{WSL_SERVICE} state is {state_label}, not STOP_PENDING "
            "— no forced recovery (fail-closed)",
        )
    if not status.pid:
        return CheckOutcome(
            False,
            f"{WSL_SERVICE} reports no service PID — nothing safe to terminate",
        )
    if not binary_path:
        return CheckOutcome(
            False,
            f"{WSL_SERVICE} binary path is unknown — refusing to terminate an "
            "unverified image",
        )
    image = service_image_name(binary_path)
    if image != WSL_SERVICE_IMAGE:
        return CheckOutcome(
            False,
            f"{WSL_SERVICE} resolves to {image!r}, not {WSL_SERVICE_IMAGE!r} — "
            "refusing to terminate an unexpected image",
        )
    return CheckOutcome(
        True,
        f"{WSL_SERVICE} is STOP_PENDING with pid={status.pid} and image "
        f"{WSL_SERVICE_IMAGE}; forced recovery is authorized",
    )

class RunningProcessUnavailable(RuntimeError):
    """The running-process CLI could not be resolved for the elevated step."""

def _resolve_running_process_binary(resolver=None) -> str | None:
    """Absolute path to the running-process CLI, or None when unresolvable.

    Resolution happens here, in the *invoking* user's PATH, because the
    elevated step runs as Administrator — whose PATH does not generally carry
    the user venv or `~/.local/bin` that running-process installs into. A bare
    command name would simply not be found there, and `&&` would then skip the
    `sc start` that is the whole point of the operation.
    """
    # Bound at call time, not as a default: a def-time default would capture
    # the original `shutil.which` and ignore any later substitution.
    found = (resolver or shutil.which)("running-process")
    return str(Path(found).resolve()) if found else None

def elevated_restart_command_impl(
    pid: int,
    *,
    running_process: str | None = None,
    resolver: Callable[[str], str | None] | None = None,
) -> list[str]:
    """PowerShell argv for the scoped elevated operation.

    Shape-only so the blast radius is asserted in tests: exactly one blessed
    cross-platform tree termination against the validated PID and one
    `sc start`, with a visible UAC prompt (`-Verb RunAs`). Nothing here may
    grow a `wsl --unregister`, a `Remove-Item`, or a diskpart call — that is
    what the test guards.

    Raises `RunningProcessUnavailable` rather than emitting a command that
    would fail after the operator has already approved elevation.
    """
    validated = int(pid)
    binary = running_process or _resolve_running_process_binary(resolver=resolver)
    if binary is None:
        raise RunningProcessUnavailable(
            "running-process CLI not found on PATH — cannot terminate the "
            f"process holding {WSL_SERVICE}"
        )
    if "'" in binary:
        # The path is embedded in a single-quoted PowerShell argument; a quote
        # would break out of it. Refuse rather than build a malformed command.
        raise RunningProcessUnavailable(
            f"running-process path contains a quote and cannot be elevated safely: {binary}"
        )
    inner = f'"{binary}" --terminate-tree {validated} && sc.exe start {WSL_SERVICE}'
    return [
        "powershell.exe",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        f"Start-Process -FilePath cmd.exe -ArgumentList '/c {inner}' "
        "-Verb RunAs -Wait -WindowStyle Hidden",
    ]

def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="docker_recover",
        description="Cross-platform Docker Desktop recovery + diagnostics (read-only doctor; "
        "confirmation-gated, non-destructive recovery).",
    )
    sub = parser.add_subparsers(dest="cmd")

    sub.add_parser("doctor", help="read-only health + storage report; mutates nothing")

    p_restart = sub.add_parser("restart", help="clean restart of the normal Docker runtime")
    p_restart.add_argument("--yes", action="store_true", help="confirm the restart")
    p_restart.add_argument("--force", action="store_true", help="restart even if healthy")

    p_reset = sub.add_parser("reset", help="platform runtime reset (wsl --shutdown + relaunch)")
    p_reset.add_argument("--yes", action="store_true", help="confirm the reset")
    p_reset.add_argument("--force", action="store_true", help="reset even if healthy")

    p_disk = sub.add_parser("disk", help="report Docker storage; destructive actions are gated")
    p_disk.add_argument(
        "--action",
        choices=("compact", "prune", "delete", "reset"),
        help="requested destructive action (refused unless unambiguous + --yes + stopped)",
    )
    p_disk.add_argument("--select", help="disambiguate by selecting a candidate disk path")
    p_disk.add_argument("--yes", action="store_true", help="confirm the destructive action")

    p_gc = sub.add_parser(
        "gc",
        aliases=["trim"],
        help="reclaim dangling Docker objects (safe, no confirmation)",
    )
    p_gc.add_argument(
        "--age-hours",
        type=float,
        default=GC_DEFAULT_AGE_HOURS,
        help="reclaim images/containers older than this "
        "(default 24; halved on the system volume)",
    )
    p_gc.add_argument("--dry-run", action="store_true", help="report candidates without reclaiming")
    return parser
