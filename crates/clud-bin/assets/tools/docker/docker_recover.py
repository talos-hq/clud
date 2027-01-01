#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "running-process==4.10.1",
# ]
# ///
# managed-by: clud
"""docker_recover.py — cross-platform Docker Desktop recovery + diagnostics.

Diagnoses a wedged Docker Desktop (engine pipe/socket absent while the
backend/UI stay alive — the failure mode from zackees/clud#531, whose root
cause was a killed `com.docker.build` child, NOT memory or disk pressure)
and drives a bounded, non-destructive recovery. It classifies the failure
(engine-unavailable / engine-wedged / resource-pressure / storage-pressure) before acting,
polls readiness on a bounded schedule (10 attempts, 2s interval — the
FastLED WASM `8cf7f663` precedent), and verifies recovery against the
server API plus a minimal container run.

The single hard rule: this tool NEVER compacts, prunes, deletes, resets, or
otherwise mutates Docker storage on its own. `doctor` is strictly read-only.
Every restart/reset states plainly that containers stop but images and
volumes are preserved. Any VHD / `Docker.raw` / `data-root` remediation is
refused unless (a) the caller passes `--yes`, (b) exactly one storage
candidate is unambiguous, and (c) Docker/WSL is fully stopped — and even
then v0 only prints the vetted backup + compaction plan rather than running
it.

Windows storage resolver (per zackees/clud#531 follow-up comment):
`%LOCALAPPDATA%\\Docker\\wsl\\data\\docker_data.vhdx` is only the fallback
default — it is NOT authoritative. The resolver reads Docker Desktop's
`settings-store.json`, honours `CustomWslDistroDir` for the live WSL engine
disk, inspects `DataFolder` separately as a Hyper-V/legacy location (never
conflated with WSL storage), scores every candidate, and refuses any
destructive action while more than one candidate stays plausible.

Usage:

    "$CLUD_EXE" tool run docker/docker_recover.py doctor
    "$CLUD_EXE" tool run docker/docker_recover.py gc [--age-hours N] [--dry-run]
    "$CLUD_EXE" tool run docker/docker_recover.py restart [--yes]
    "$CLUD_EXE" tool run docker/docker_recover.py reset [--yes]
    "$CLUD_EXE" tool run docker/docker_recover.py disk [--action compact|prune|delete|reset] \
        [--select <path>] [--yes]

Subcommands:
    doctor   Read-only report: client/server availability, engine error,
             host free memory + disk, Docker runtime processes, the resolved
             Docker data-disk path/size + confidence, and recent relevant
             logs. Mutates nothing (no restart, no disk write, no rotation).
    gc       Reclaim dangling Docker objects (unused images, stopped
             containers, anonymous unreferenced volumes) older than an age
             threshold (`trim` is an alias). Default-safe: NO confirmation
             gate — pruned objects are cheap to rebuild. Never touches
             running containers, images backing a running container, or named
             volumes. The lightest rung of the escalation ladder; more
             aggressive on the system/boot volume. Idempotent one-shot,
             suitable for periodic cron / Task Scheduler / `clud schedule`.
    restart  Restart the normal Docker runtime via a documented clean
             sequence. Containers stop; images/volumes are preserved.
             Refused without --yes. Bounded readiness wait, then verifies.
    reset    Platform runtime reset (`wsl --shutdown` + relaunch on Windows).
             Same --yes gate and preservation guarantees as restart.
    disk     Report Docker storage candidates (read-only by default). A
             mutating --action is refused unless the candidate is
             unambiguous AND --yes is given AND Docker is stopped; even then
             v0 prints the plan instead of executing it.

Exit codes:
    0   success — daemon healthy (doctor) or recovery verified (restart/reset)
    1   unhealthy — doctor found a blocking problem, or recovery failed with
        the original diagnosis preserved in the report
    2   usage error
    3   destructive action refused pending confirmation / precondition
        (needs --yes, or Docker/WSL still running)
    4   destructive action refused — storage candidate is ambiguous or
        unresolved; the user must select one before any disk action
    64  requested but deliberately not auto-executed in v0 (destructive disk
        mutation prints the vetted plan instead of running it)
"""

from __future__ import annotations

import argparse
import ctypes
import csv
import json
import ntpath
import os
import platform
import shutil
import sys
import tempfile
import time
import typing
from collections.abc import Mapping
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import NamedTuple

from running_process import (
    CompletedProcess,
    RunningProcess,
    TimeoutExpired,
    launch_detached,
)
from running_process.command_render import list2cmdline

import importlib.util
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    import docker_recover_models as _m
    from docker_recover_models import *  # noqa: F403
else:
    _MODELS_NAME = "clud_docker_recover_models"
    _m = sys.modules.get(_MODELS_NAME)
    if _m is None:
        _models_path = Path(__file__).resolve().with_name("docker_recover_models.py")
        _models_spec = importlib.util.spec_from_file_location(_MODELS_NAME, _models_path)
        if _models_spec is None or _models_spec.loader is None:
            raise ImportError(f"cannot load {_models_path}")
        _m = importlib.util.module_from_spec(_models_spec)
        sys.modules[_MODELS_NAME] = _m
        _models_spec.loader.exec_module(_m)
    for _name in dir(_m):
        if not _name.startswith("__"):
            globals().setdefault(_name, getattr(_m, _name))


_age_hours = _m._age_hours
_consider = _m._consider
_human_bytes = _m._human_bytes
_parse_docker_size = _m._parse_docker_size
_parse_windows_docker_process_identities = _m._parse_windows_docker_process_identities
_pick_wsl_disk = _m._pick_wsl_disk
_print_report_header = _m._print_report_header
_print_resolution = _m._print_resolution
host_free_disk = _m.host_free_disk


def host_free_memory() -> int | None:
    return _m.host_free_memory_impl(_run)


def gather_gc_inventory() -> GcInventory:
    return _m.gather_gc_inventory_impl(_run)


def execute_gc(plan: GcPlan) -> GcResult:
    return _m.execute_gc_impl(plan, _run)


def _write_bounded_diagnostic_log(
    stream, path: Path, *, max_bytes: int | None = None
) -> None:
    _m.write_bounded_diagnostic_log_impl(
        stream, path, max_bytes=WINDOWS_GUARD_LOG_MAX_BYTES if max_bytes is None else max_bytes
    )


def _append_bounded_diagnostic_line(
    path: Path, line: str | bytes, *, max_bytes: int | None = None
) -> None:
    _m.append_bounded_diagnostic_line_impl(
        path, line, max_bytes=WINDOWS_GUARD_LOG_MAX_BYTES if max_bytes is None else max_bytes
    )


def elevated_restart_command(pid: int, *, running_process: str | None = None) -> list[str]:
    return _m.elevated_restart_command_impl(
        pid, running_process=running_process, resolver=shutil.which
    )


# ---- Windows storage resolver -------------------------------------------


def resolve_windows_docker_disks(  # noqa: C901
    settings: DockerSettings | None,
    probe: SystemDiskProbe,
    *,
    localappdata: str | None = None,
    wsl_distro_base: str | None = None,
) -> DiskResolution:
    """Resolve the live Docker storage disk(s) on Windows.

    Order (per #531 follow-up): configured `CustomWslDistroDir` first, then
    `DataFolder` as a SEPARATE Hyper-V/legacy location, and only if no
    configured WSL disk materialises do we fall back to a short explicit set
    of defaults (never a recursive profile scan). Ambiguity among WSL
    candidates always wins over action: `chosen` is set only when exactly
    one WSL candidate strictly out-scores the rest.
    """
    candidates: list[DiskCandidate] = []
    notes: list[str] = []
    settings_present = settings is not None
    custom_wsl = settings.custom_wsl_distro_dir if settings else None
    data_folder = settings.data_folder if settings else None

    # 1. CustomWslDistroDir — the authoritative live WSL engine disk.
    if custom_wsl:
        root = probe.resolve_final(custom_wsl)
        notes.append(f"CustomWslDistroDir configured: {custom_wsl} -> {root}")
        for rel in (
            ntpath.join("disk", DOCKER_DATA_FILENAME),
            ntpath.join("data", DOCKER_DATA_FILENAME),
        ):
            _consider(
                candidates,
                probe,
                ntpath.join(root, rel),
                kind=KIND_WSL,
                source=DiskSource.CUSTOM_WSL_DIR,
                configured_parent=root,
            )
        for extra in probe.glob_vhdx(root):
            _consider(
                candidates,
                probe,
                extra,
                kind=KIND_WSL,
                source=DiskSource.CUSTOM_WSL_DIR_SCAN,
                configured_parent=root,
            )

    # 2. DataFolder — Hyper-V / legacy VM layout ONLY. Never a WSL disk.
    if data_folder:
        root = probe.resolve_final(data_folder)
        notes.append(f"DataFolder configured (legacy/Hyper-V only): {data_folder} -> {root}")
        for rel in (
            "DockerDesktop.vhdx",
            ntpath.join("DockerDesktop", "DockerDesktop.vhdx"),
        ):
            _consider(
                candidates,
                probe,
                ntpath.join(root, rel),
                kind=KIND_HYPERV_LEGACY,
                source=DiskSource.DATA_FOLDER,
                configured_parent=root,
            )

    # 3. Fallback — only when settings are missing/stale OR no configured
    #    WSL disk materialised. Never mutate a default-path candidate merely
    #    because the configured lookup came up empty.
    have_configured_wsl = any(c.kind == KIND_WSL for c in candidates)
    used_fallback = (not settings_present) or (not have_configured_wsl)
    if used_fallback:
        notes.append("using explicit fallback default set (no configured WSL disk found)")
        fallback_roots: list[FallbackRoot] = []
        if localappdata:
            fallback_roots.append(FallbackRoot(ntpath.join(localappdata, "Docker", "wsl"), KIND_WSL))
            fallback_roots.append(FallbackRoot(ntpath.join(localappdata, "DockerDesktop"), KIND_WSL))
        if wsl_distro_base:
            fallback_roots.append(FallbackRoot(wsl_distro_base, KIND_WSL))
        if data_folder:
            fallback_roots.append(FallbackRoot(data_folder, KIND_HYPERV_LEGACY))
        for entry in fallback_roots:
            root, kind = entry.root, entry.disk_kind
            rroot = probe.resolve_final(root)
            for rel in (
                ntpath.join("disk", DOCKER_DATA_FILENAME),
                ntpath.join("data", DOCKER_DATA_FILENAME),
                DOCKER_DATA_FILENAME,
                "ext4.vhdx",
            ):
                _consider(
                    candidates,
                    probe,
                    ntpath.join(rroot, rel),
                    kind=kind,
                    source=DiskSource.FALLBACK,
                    configured_parent=None,
                )
            for extra in probe.glob_vhdx(rroot):
                _consider(
                    candidates,
                    probe,
                    extra,
                    kind=kind,
                    source=DiskSource.FALLBACK_SCAN,
                    configured_parent=None,
                )

    candidates.sort(key=lambda c: c.score, reverse=True)
    chosen, ambiguous = _pick_wsl_disk(candidates)
    return DiskResolution(
        candidates=candidates,
        chosen=chosen,
        ambiguous=ambiguous,
        settings_present=settings_present,
        settings_source=None,  # filled in by the caller that knows the path
        used_fallback=used_fallback,
        notes=notes,
    )


def disk_action_gate(
    resolution: DiskResolution,
    *,
    confirmed: bool,
    docker_stopped: bool,
) -> DiskGateDecision:
    """Gate a destructive storage action. Returns (exit_code, message).

    EXIT_OK means every gate passed and the caller may proceed. This
    function itself NEVER mutates anything — it only decides.
    """
    if resolution.chosen is None:
        return DiskGateDecision(
            EXIT_REFUSED_AMBIGUOUS,
            "refusing storage action: the active Docker disk is ambiguous or "
            "unresolved. Re-run `disk` to see candidates, then pass "
            "`--select <path>` to choose one.",
        )
    if not confirmed:
        return DiskGateDecision(
            EXIT_REFUSED_CONFIRM,
            "refusing storage action without --yes. Containers are unaffected, "
            "but backup/compaction/deletion are irreversible — pass --yes to "
            "confirm you have a backup and understand the impact.",
        )
    if not docker_stopped:
        return DiskGateDecision(
            EXIT_REFUSED_CONFIRM,
            "refusing storage action: Docker Desktop / WSL must be fully "
            "stopped first (run `reset` or `wsl --shutdown`). Back up "
            f"{resolution.chosen.path} before any compaction.",
        )
    return DiskGateDecision(EXIT_OK, "gates passed")


# ---- Garbage collection (dangling Docker objects) ------------------------


def gc_age_threshold_hours(
    on_system_volume: bool, base_hours: float = GC_DEFAULT_AGE_HOURS
) -> float:
    """GC is more aggressive on the system/boot volume (smaller, shared with
    the OS): reclaim younger objects there than on a dedicated data drive."""
    return base_hours / 2.0 if on_system_volume else base_hours


def is_system_volume(path: str | None, *, system_drive: str | None = None) -> bool:
    """True when `path` lives on the system/boot volume.

    Windows: compare the drive letter to %SystemDrive% (default C:). POSIX: a
    root-filesystem data-root (`/var/lib/docker`) is treated as the system
    volume. An unknown path is assumed to be the system volume — the
    conservative, more-aggressive choice for GC."""
    if not path:
        return True
    drive = ntpath.splitdrive(path)[0]
    if drive:
        sysdrive = (system_drive or "C:").rstrip("\\/").upper()
        return drive.rstrip("\\/").upper() == sysdrive
    return True  # POSIX root-fs data-root


def plan_gc(
    inventory: GcInventory,
    *,
    now: float,
    on_system_volume: bool,
    base_age_hours: float = GC_DEFAULT_AGE_HOURS,
) -> GcPlan:
    """Select reclaimable dangling objects. Pure — no IO.

    Never selects: running containers, images backing a running container
    (`in_use`), named volumes, in-use volumes, or anything below the
    (possibly tightened) age threshold. Volumes carry no age gate — Docker
    prunes anonymous unreferenced volumes regardless of age, and so do we.
    """
    age = gc_age_threshold_hours(on_system_volume, base_age_hours)
    images = [
        img
        for img in inventory.images
        if not img.in_use and _age_hours(now, img.created_epoch) >= age
    ]
    containers = [
        c
        for c in inventory.containers
        if not c.running and _age_hours(now, c.created_epoch) >= age
    ]
    volumes = [v for v in inventory.volumes if v.anonymous and not v.in_use]
    return GcPlan(images, containers, volumes, age, on_system_volume)


def recommended_remedy(report: HealthReport, *, disk_low: bool) -> list[RemedyStep]:
    """Escalation ladder, lightest rung first: GC (reclaim dangling objects)
    precedes restart/reset, which precede gated VHD/disk remediation."""
    steps: list[RemedyStep] = []
    if disk_low:
        steps.append(RemedyStep.GC)
    if not report.healthy:
        steps.append(RemedyStep.RESTART)
    if report.category == FailureCategory.ENGINE_WEDGED:
        # Issue #891: a wedged engine survives both restart and reset — the
        # incident that produced this ladder needed the data disk deleted, and
        # nothing lighter worked. `disk` stays gated and never auto-executes,
        # so naming it here is a recommendation, not an action.
        steps.append(RemedyStep.RESET)
        if RemedyStep.DISK not in steps:
            steps.append(RemedyStep.DISK)
    if disk_low and RemedyStep.DISK not in steps:
        steps.append(RemedyStep.DISK)
    return steps


# ---- Recovery plans (pure, testable text) --------------------------------


# ==========================================================================
# IO layer — thin, monkeypatched wholesale in tests. Each function is a
# best-effort probe that degrades to a safe default rather than raising.
# ==========================================================================
def docker_cli_present() -> bool:
    return shutil.which("docker") is not None


def _run(
    cmd: list[str],
    timeout: float = 20.0,
    *,
    env: Mapping[str, str] | None = None,
) -> CompletedProcess | None:
    try:
        return RunningProcess.run(
            cmd,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
            check=False,
            env=dict(env) if env is not None else None,
        )
    except (OSError, RuntimeError, TimeoutExpired):
        return None


def docker_server_version() -> str | None:
    """Server version via the engine API, or None when unreachable."""
    r = _run(["docker", "version", "--format", "{{.Server.Version}}"])
    if r is None or r.returncode != 0:
        return None
    out = r.stdout.strip()
    return out or None


def _run_timed(
    cmd: list[str], timeout: float = 20.0
) -> TimedCommandResult:
    """`_run`, but reporting *why* it failed.

    Issue #891: `_run` collapses a timeout and a missing binary to the same
    `None`, so an engine answering 5xx slowly was reported as "docker CLI
    could not be executed" — blaming the CLI for the engine's fault. The
    second element is True when the call timed out.
    """
    try:
        return TimedCommandResult(
            RunningProcess.run(
                cmd,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=timeout,
                check=False,
            ),
            False,
        )
    except TimeoutExpired:
        return TimedCommandResult(None, True)
    except (OSError, RuntimeError):
        return TimedCommandResult(None, False)


def probe_engine() -> EngineProbeResult:
    """Return `(ENGINE_* state, message)` for the Docker engine.

    Three outcomes, never conflated (issue #891):

    * `ENGINE_CLI_MISSING`  - the `docker` binary could not be executed.
    * `ENGINE_SERVER_ERROR` - the server answered and the answer was a 5xx /
      init-control-API stall. That is the documented signature of a
      corrupted engine data disk.
    * `ENGINE_TIMEOUT`      - the probe ran out of time without an answer.
      Distinct from the above on purpose: a cold start looks identical for a
      minute or two, so this must not by itself recommend disk deletion.
    * `ENGINE_UNREACHABLE`  - the CLI ran and reported no server.
    """
    result, timed_out = _run_timed(
        ["docker", "version", "--format", "{{.Server.Version}}"]
    )
    if timed_out:
        return EngineProbeResult(
            ENGINE_TIMEOUT,
            "docker server did not respond within the probe timeout "
            "(still starting, or wedged — re-run `doctor` to distinguish)",
        )
    if result is None:
        return EngineProbeResult(ENGINE_CLI_MISSING, "docker CLI could not be executed")
    if result.returncode != 0:
        message = (result.stderr or result.stdout).strip() or "unknown engine error"
        return EngineProbeResult(classify_engine_message(message), message)
    return (
        EngineProbeResult(ENGINE_OK, None)
        if (result.stdout or "").strip()
        else EngineProbeResult(ENGINE_UNREACHABLE, "docker server reported no version")
    )


def run_hello_world(out=None) -> CheckOutcome:
    """Verify with a minimal container run.

    Issue #891: this call is silent for up to 120s, which starves the clud
    tool runner's progress heartbeat and gets the whole recovery killed with
    exit 124 — observed twice on `reset --yes`, both times at exactly 120s.
    Announcing the wait before blocking keeps the runner fed.
    """
    sink = out or sys.stderr
    write = sink.write
    flush = getattr(sink, "flush", lambda: None)
    write(
        "  verifying with `docker run --rm hello-world` "
        f"(up to {HELLO_WORLD_TIMEOUT_SECONDS:g}s; first run pulls the image)\n"
    )
    flush()
    r = _run(["docker", "run", "--rm", "hello-world"], timeout=HELLO_WORLD_TIMEOUT_SECONDS)
    if r is None:
        return CheckOutcome(False, "docker run could not be executed")
    if r.returncode != 0:
        return CheckOutcome(False, (r.stderr or r.stdout).strip())
    return CheckOutcome(True, "hello-world container ran successfully")


def list_docker_processes() -> list[str]:
    names = (
        "Docker Desktop",
        "com.docker.backend",
        "com.docker.build",
        "dockerd",
        "com.docker.docker",
    )
    found: list[str] = []
    if host_os() is HostOs.WINDOWS:
        r = _run(["tasklist"])
    else:
        r = _run(["ps", "-A", "-o", "comm"])
    if r is None or r.returncode != 0:
        return found
    haystack = r.stdout.lower()
    for name in names:
        if name.lower() in haystack:
            found.append(name)
    return found


def _windows_docker_process_identities(
    *, timeout: float = 20.0
) -> set[WindowsProcessIdentity]:
    result = _run(["tasklist", "/FO", "CSV", "/NH"], timeout=timeout)
    if result is None or result.returncode != 0:
        return set()
    return _parse_windows_docker_process_identities(result.stdout)


def wsl_status() -> str | None:
    r = _run(["wsl", "--status"])
    return r.stdout.strip() if r and r.returncode == 0 else None


def wsl_list_verbose() -> str | None:
    r = _run(["wsl", "--list", "--verbose"])
    return r.stdout if r and r.returncode == 0 else None


def gather_snapshot() -> HealthSnapshot:
    client = docker_cli_present()
    server = docker_server_version() if client else None
    processes = list_docker_processes()
    listing = wsl_list_verbose() if host_os() is HostOs.WINDOWS else None
    # Issue #891: probe once and keep the *state*, not just the message, so
    # `classify_failure` can tell "server answered 5xx" from "server absent".
    if server is not None:
        engine_state, engine_error = ENGINE_OK, None
    elif client:
        engine_state, engine_error = probe_engine()
    else:
        engine_state, engine_error = ENGINE_CLI_MISSING, "no docker CLI"
    return HealthSnapshot(
        client_present=client,
        server_ok=server is not None,
        engine_state=engine_state,
        engine_error=engine_error,
        free_mem_bytes=host_free_memory(),
        free_disk_bytes=host_free_disk(),
        runtime_processes=processes,
        build_child_present=("com.docker.build" in processes) if processes else None,
        wsl_docker_distro_state=wsl_docker_distro_state(listing),
    )


def wait_for_docker(
    check=docker_server_version,
    *,
    attempts: int = READY_ATTEMPTS,
    interval: float = READY_INTERVAL_SECONDS,
    sleep=time.sleep,
    out=None,
) -> bool:
    """Bounded readiness poll. Returns True once `check()` is truthy.

    Issue #891: callers recovering from a *cold* start pass
    `READY_ATTEMPTS_COLD`, because Docker Desktop routinely needs 60-120s
    while the default 10 x 2s budget declares failure at 20s. Every attempt
    prints, so the poll keeps the "$CLUD_EXE" tool runner's progress heartbeat alive
    instead of being killed at 120s with exit 124.
    """
    sink = out or sys.stderr
    write = sink.write
    # Flush every line: `_run_recovery` passes stdout, which is block-buffered
    # under a pipe, and buffered progress is invisible progress as far as the
    # runner's watchdog is concerned.
    flush = getattr(sink, "flush", lambda: None)
    budget = attempts * interval
    write(f"  waiting for the engine (up to {budget:g}s, {attempts} attempts)\n")
    flush()
    for i in range(attempts):
        if check():
            write(f"  engine ready after {i + 1} attempt(s)\n")
            flush()
            return True
        write(f"  readiness attempt {i + 1}/{attempts}: engine not ready\n")
        flush()
        if i < attempts - 1:
            sleep(interval)
    return False


def verify_recovery(out=None) -> RecoveryCheckResult:
    """Confirm recovery via the server API AND a minimal container run."""
    details: list[str] = []
    version = docker_server_version()
    if version is None:
        return RecoveryCheckResult(False, ["docker server API still unreachable"])
    details.append(f"docker server API reachable: v{version}")
    ok, msg = run_hello_world(out=out)
    details.append(msg)
    return RecoveryCheckResult(ok, details)


# ---- Garbage-collection IO -----------------------------------------------


def _data_disk_on_system_volume() -> bool:
    if host_os() is HostOs.WINDOWS:
        resolution = _windows_resolution()
        path = resolution.chosen.path if resolution.chosen else None
        return is_system_volume(path, system_drive=os.environ.get("SystemDrive", "C:"))
    return True  # macOS/Linux data-root typically lives on the system volume


# ==========================================================================
# Presentation helpers.
# ==========================================================================


def _windows_resolution() -> DiskResolution:
    probe = SystemDiskProbe()
    settings, source = read_docker_settings(os.environ.get("APPDATA"), probe)
    resolution = resolve_windows_docker_disks(
        settings,
        probe,
        localappdata=os.environ.get("LOCALAPPDATA"),
    )
    resolution.settings_source = source
    return resolution


# ==========================================================================
# Subcommands.
# ==========================================================================
def cmd_doctor(_args: argparse.Namespace) -> int:
    """Strictly read-only. Mutates nothing — no restart, no disk write."""
    out = sys.stdout
    snap = gather_snapshot()
    report = assess_health(snap)
    system_name = platform.system()
    system = parse_host_os(system_name)

    _print_report_header(out, "docker doctor (read-only)")
    out.write(f"platform: {system_name}\n")
    out.write(f"docker CLI present: {snap.client_present}\n")
    out.write(f"docker server reachable: {snap.server_ok}\n")
    if snap.engine_error:
        out.write(f"engine error: {snap.engine_error}\n")
    out.write(f"host free memory: {_human_bytes(snap.free_mem_bytes)}\n")
    out.write(f"host free disk: {_human_bytes(snap.free_disk_bytes)}\n")
    out.write(f"docker runtime processes: {', '.join(snap.runtime_processes) or 'none detected'}\n")
    out.write(f"classification: {report.category.to_wire()}\n")

    if system is HostOs.WINDOWS:
        status = wsl_status()
        out.write(f"wsl --status: {'ok' if status else 'unavailable'}\n")
        distro_state_label = (
            snap.wsl_docker_distro_state.to_wire()
            if snap.wsl_docker_distro_state is not None
            else "unknown"
        )
        out.write(f"docker-desktop distro state: {distro_state_label}\n")
        _print_resolution(out, _windows_resolution())
    elif system is HostOs.MACOS:
        out.write(
            "macOS storage: Docker.raw default at "
            "~/Library/Containers/com.docker.docker/Data/vms/0/data/Docker.raw "
            "(query Docker Desktop settings for a relocated disk before acting)\n"
        )
    else:
        out.write(
            "linux storage: data-root normally /var/lib/docker "
            "(confirm with `docker info -f '{{.DockerRootDir}}'` before acting)\n"
        )

    for advisory in report.advisories:
        out.write(f"ADVISORY: {advisory}\n")

    disk_low = snap.free_disk_bytes is not None and snap.free_disk_bytes < LOW_DISK_BYTES
    remedy = recommended_remedy(report, disk_low=disk_low)
    if remedy:
        ladder = " -> ".join(step.to_wire() for step in remedy)
        out.write(f"recommended remedy (lightest first): {ladder}\n")
        if RemedyStep.GC in remedy:
            out.write(
                "  gc is the lightest rung — reclaim dangling images/containers/"
                "anonymous volumes first (safe, reversible) before restart/reset "
                "or VHD remediation.\n"
            )
        if RemedyStep.DISK in remedy:
            # Issue #891: the lighter rungs each say what they cost, and
            # restart/reset are advertised as preserving images and volumes.
            # The terminal rung must not be the one recommendation that stays
            # silent about being irreversible.
            out.write(
                "  disk is the LAST rung. Bare `disk` is read-only (it only "
                "resolves and reports). `disk --action delete` irreversibly "
                "removes every image, container, volume and build cache — "
                "Docker recreates an empty data disk. Exhaust restart/reset "
                "first.\n"
            )

    if report.healthy:
        out.write("\ndoctor: healthy\n")
        return EXIT_OK
    sys.stderr.write("\nDOCTOR FOUND PROBLEMS:\n")
    for failure in report.failures:
        sys.stderr.write(f"  - {failure}\n")
    sys.stderr.write(f"  category: {report.category.to_wire()}\n")
    return EXIT_UNHEALTHY


def _run_recovery(args: argparse.Namespace, *, mode: RecoveryMode) -> int:
    label = mode.to_wire()
    out = sys.stdout
    system = host_os()
    snap = gather_snapshot()
    report = assess_health(snap)
    diagnosis = f"category={report.category.to_wire()}; " + (
        "engine reachable" if snap.server_ok else (snap.engine_error or "engine unreachable")
    )

    _print_report_header(out, f"docker {label}")
    out.write(f"initial diagnosis: {diagnosis}\n")

    if report.healthy and not getattr(args, "force", False):
        out.write("daemon already healthy — nothing to do (pass --force to restart anyway)\n")
        return EXIT_OK

    plan = restart_plan_for(system)
    out.write(f"planned {label} sequence:\n")
    for step in plan:
        out.write(f"  - {step}\n")

    if not args.yes:
        out.write(
            f"\nrefusing to {label} without --yes. Re-run with --yes to proceed. "
            "Containers will stop; images and volumes are preserved.\n"
        )
        return EXIT_REFUSED_CONFIRM

    out.write(f"\nexecuting {label} (containers will stop; images/volumes preserved)...\n")
    out.flush()
    for detail in _execute_restart(system, hard=mode is RecoveryMode.RESET):
        out.write(f"  launch: {detail}\n")
        # Issue #891: this loop is the longest silent stretch of a recovery
        # (a hard reset can spend 60s in `wsl --shutdown` alone), and the
        # "$CLUD_EXE" tool runner kills a child that prints nothing for 120s. Flush
        # each line rather than letting a pipe buffer them all to the end.
        out.flush()
    # Issue #891: both labels are recovering from a COLD Docker Desktop, and
    # a cold start routinely takes 60-120s. The default 10 x 2s budget gave
    # up at 20s and reported "engine not ready" while Desktop was still
    # starting normally.
    ready = wait_for_docker(attempts=READY_ATTEMPTS_COLD, out=out)
    if not ready:
        sys.stderr.write(f"{label} FAILED: engine not ready after bounded wait\n")
        sys.stderr.write(f"  preserved diagnosis: {diagnosis}\n")
        return EXIT_UNHEALTHY

    ok, details = verify_recovery(out=out)
    for detail in details:
        out.write(f"  verify: {detail}\n")
    if ok:
        out.write(f"{label}: recovery verified\n")
        return EXIT_OK
    sys.stderr.write(f"{label} FAILED: verification did not pass\n")
    sys.stderr.write(f"  preserved diagnosis: {diagnosis}\n")
    return EXIT_UNHEALTHY


def _command_result_detail(label: str, result: CompletedProcess | None) -> str:
    if result is None:
        return f"{label}: command could not be executed"
    output = (result.stderr or result.stdout).strip().replace("\r", " ").replace("\n", " ")
    suffix = f": {output}" if output else ""
    return f"{label}: exit {result.returncode}{suffix}"


def _windows_docker_desktop_executable(
    *, env: Mapping[str, str] | None = None, exists=os.path.isfile
) -> str | None:
    """Resolve Docker Desktop's executable without depending on PATH."""
    values = os.environ if env is None else env
    roots: list[str] = []
    for key in ("ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"):
        value = values.get(key)
        if value and ntpath.normcase(value) not in {ntpath.normcase(root) for root in roots}:
            roots.append(value)

    candidates = [
        ntpath.join(root, "Docker", "Docker", "Docker Desktop.exe") for root in roots
    ]
    localappdata = values.get("LOCALAPPDATA")
    if localappdata:
        candidates.append(ntpath.join(localappdata, "Docker", "Docker Desktop.exe"))

    return next((candidate for candidate in candidates if exists(candidate)), None)


def _launch_windows_docker_desktop(executable: str) -> CheckOutcome:
    """Launch Desktop independently and positively declare it as a daemon."""
    try:
        launch_detached(
            list2cmdline([executable]),
            cwd=ntpath.dirname(executable),
            originator="clud-docker-recover",
        )
    except OSError as exc:
        return CheckOutcome(False, f"direct Docker Desktop launch failed for {executable}: {exc}")
    return CheckOutcome(
        True, f"direct Docker Desktop launch started {executable} via launch_detached"
    )


def _windows_docker_desktop_log_path(log_dir: Path | None = None) -> Path:
    """Return the durable, bounded log location for the guarded CLI launch."""
    directory = log_dir or Path(tempfile.gettempdir(), "clud", "docker-recover")
    return directory / "docker-desktop-start.log"


def _launch_windows_docker_desktop_guard() -> CheckOutcome:
    """Start a declared-daemon parent that owns Docker's CLI launch subtree."""
    script = os.path.abspath(__file__)
    try:
        launch_detached(
            list2cmdline([sys.executable, script, WINDOWS_DAEMON_GUARD_ARG]),
            cwd=os.path.dirname(script),
            originator="clud-docker-recover-guard",
        )
    except Exception as exc:  # noqa: BLE001 - see below; a guard failure must not abort recovery
        # Deliberately broader than `OSError` (#1058). running-process signals
        # launch failures through its own `RuntimeError`/`Exception` subclasses
        # -- `ProcessAbnormalExit`, `ProbeUnavailableError`,
        # `DaemonOutputNotAvailableError` -- none of which derive from
        # `OSError`. The reported failure was exactly that shape:
        #
        #     RuntimeError: daemon I/O error: The system cannot find the file
        #     specified. (os error 2)
        #
        # so the narrow catch let it propagate out of `_execute_restart`, and a
        # `restart --yes --force` aborted *before touching Docker at all* while
        # `doctor` still reported healthy. The caller already has a complete
        # fallback below this call -- direct executable launch, then the CLI
        # path -- and it was simply never reached.
        #
        # Failing to start an optional guard process is never a reason to
        # abandon a recovery the user explicitly asked for. The return value
        # keeps this distinguishable from a failed restart: this message says
        # the *guard* did not start, and the fallback appends its own outcome
        # after it.
        return CheckOutcome(False, f"Docker Desktop daemon guard launch failed: {exc}")
    return CheckOutcome(
        True,
        "Docker Desktop daemon guard started via launch_detached (CLI diagnostics: "
        f"{_windows_docker_desktop_log_path()})",
    )


def _run_windows_desktop_cli(
    *, timeout: float, log_dir: Path | None = None
) -> CompletedProcess | None:
    """Run Desktop's CLI through running-process with streamed diagnostics.

    `running-process --wall-clock-timeout` owns the required CLI-phase
    deadline and tree cleanup on every platform. Its merged output is drained
    incrementally to a bounded durable log.
    """
    command = ["docker", "desktop", "start"]
    log_path = _windows_docker_desktop_log_path(log_dir)
    log_directory = log_path.parent
    try:
        log_directory.mkdir(parents=True, exist_ok=True)
        # Fail before launch rather than silently discarding the only useful
        # startup diagnostics when the detached guard cannot create its log.
        log_path.touch(exist_ok=True)
    except OSError:
        return None

    try:
        process = RunningProcess(
            command,
            capture=True,
            text=False,
        )
    except OSError:
        return None

    try:
        returncode = process.wait(
            echo=lambda line: _append_bounded_diagnostic_line(log_path, line),
            timeout=timeout,
        )
    except TimeoutError:
        return None
    except OSError:
        return None
    if not isinstance(returncode, int):
        return None
    return CompletedProcess(command, returncode, stdout="", stderr="")


@dataclass(frozen=True)
class GuardMutex:
    """The held singleton mutex; `handle` is None off Windows, where nothing is locked."""

    handle: int | None


def _acquire_windows_guard_mutex() -> GuardMutex | None:
    """Acquire the per-session singleton mutex held for the guard's lifetime."""
    if host_os() is not HostOs.WINDOWS:
        return GuardMutex(None)
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.CreateMutexW.argtypes = [ctypes.c_void_p, ctypes.c_bool, ctypes.c_wchar_p]
    kernel32.CreateMutexW.restype = ctypes.c_void_p
    kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
    kernel32.CloseHandle.restype = ctypes.c_bool
    handle = kernel32.CreateMutexW(None, False, WINDOWS_DAEMON_GUARD_MUTEX)
    if not handle:
        return None
    if ctypes.get_last_error() == 183:  # ERROR_ALREADY_EXISTS
        kernel32.CloseHandle(handle)
        return None
    return GuardMutex(int(handle))


def _release_windows_guard_mutex(mutex: GuardMutex) -> None:
    if host_os() is not HostOs.WINDOWS or mutex.handle is None:
        return
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
    kernel32.CloseHandle.restype = ctypes.c_bool
    kernel32.CloseHandle(mutex.handle)


def _windows_server_ready(*, timeout: float = 1.0) -> bool:
    result = _run(
        ["docker", "version", "--format", "{{.Server.Version}}"],
        timeout=timeout,
    )
    return bool(result is not None and result.returncode == 0 and result.stdout.strip())


def _wait_for_windows_server_deadline(
    *,
    seconds: float = WINDOWS_GUARD_PARENT_WAIT_SECONDS,
    interval: float = 2.0,
    check=_windows_server_ready,
    now=time.monotonic,
    sleep=time.sleep,
) -> bool:
    """Wait for the engine with a real wall-clock deadline."""
    deadline = now() + seconds
    while True:
        remaining = deadline - now()
        if remaining <= 0:
            return False
        if check(timeout=min(1.0, remaining)):
            return True
        remaining = deadline - now()
        if remaining <= 0:
            return False
        sleep(min(interval, remaining))


class LaunchRoute(Enum):
    CLI = "CLI"
    DIRECT = "direct"

    def to_wire(self) -> str:
        return self.value


def _windows_desktop_launch_observation(
    baseline: set[WindowsProcessIdentity],
    *,
    route: LaunchRoute = LaunchRoute.CLI,
) -> str | None:
    if docker_server_version() is not None:
        return f"Docker server API observed after {route.to_wire()} launch"
    new_processes = sorted(_windows_docker_process_identities() - baseline)
    if new_processes:
        rendered = ", ".join(f"{name} (PID {pid})" for name, pid in new_processes)
        return f"new Docker runtime process observed after {route.to_wire()} launch: " + rendered
    return None


def _windows_daemon_guard_main() -> int:
    """Own Docker's launch tree until Desktop exits, then retire quietly."""
    mutex = _acquire_windows_guard_mutex()
    if mutex is None:
        return EXIT_OK
    try:
        deadline = time.monotonic() + WINDOWS_GUARD_STARTUP_SECONDS
        baseline = _windows_docker_process_identities(timeout=1.0)
        _run_windows_desktop_cli(timeout=WINDOWS_GUARD_CLI_SECONDS)
        ready = _windows_server_ready(timeout=1.0)
        new_process = bool(
            _windows_docker_process_identities(timeout=1.0) - baseline
        )
        if not ready and not new_process:
            executable = _windows_docker_desktop_executable()
            if executable is not None:
                _launch_windows_docker_desktop(executable)

        while not ready and time.monotonic() < deadline:
            remaining = deadline - time.monotonic()
            ready = _windows_server_ready(timeout=min(1.0, max(remaining, 0.01)))
            if not ready and remaining > 0:
                time.sleep(min(2.0, remaining))
        if not ready:
            return EXIT_UNHEALTHY

        # Require sustained absence before retiring so a transient API/process
        # handoff cannot remove the positive daemon boundary.
        empty_samples = 0
        while empty_samples < WINDOWS_GUARD_EMPTY_SAMPLES:
            api_ready = _windows_server_ready(timeout=1.0)
            processes = _windows_docker_process_identities(timeout=1.0)
            empty_samples = 0 if api_ready or processes else empty_samples + 1
            if empty_samples < WINDOWS_GUARD_EMPTY_SAMPLES:
                time.sleep(WINDOWS_GUARD_MONITOR_INTERVAL)
        return EXIT_OK
    finally:
        _release_windows_guard_mutex(mutex)


def _wait_for_windows_desktop_launch(
    check,
    *,
    attempts: int = 3,
    interval: float = 1.0,
    sleep=time.sleep,
) -> str | None:
    """Briefly observe an asynchronous CLI launch before using the fallback."""
    for index in range(attempts):
        observation = check()
        if observation is not None:
            return observation
        if index < attempts - 1:
            sleep(interval)
    return None


# ---- WslService STOP_PENDING recovery (issue #632) -----------------------
#
# `reset --yes` cannot recover Docker when WSL itself is wedged: `WslService`
# sits in STOP_PENDING indefinitely (WAIT_HINT=0, CHECKPOINT=0), and both
# `wsl --shutdown` and `wsl -l -v` hang until their timeouts. Recovery needs one
# UAC-elevated, tightly scoped operation — force-terminate the exact
# SCM-reported wslservice.exe PID, then start the service.
#
# That is a privileged kill, so every check here is **fail-closed**: anything
# unexpected refuses rather than guesses. The decision is a pure function over
# an injected snapshot so all six states in the acceptance list are unit-tested
# without a wedged WSL, which is not something CI can produce on demand.


def query_wsl_service() -> WslServiceQuery:
    """Ask SCM for the service's state/PID and its registered binary."""
    queryex = _run(["sc", "queryex", WSL_SERVICE], timeout=15.0)
    status = parse_sc_queryex(queryex.stdout) if queryex else ServiceStatus(None, None)
    qc = _run(["sc", "qc", WSL_SERVICE], timeout=15.0)
    binary = parse_sc_qc_binary_path(qc.stdout) if qc else None
    return WslServiceQuery(status, binary)


def recover_wsl_service() -> RecoveryCheckResult:
    """Diagnose and, if every gate passes, force-recover a wedged `WslService`.

    Returns `(recovered, details)`; `details` carries the original diagnosis and
    each guarded decision so the command output explains itself.

    Storage safety is unconditional: this terminates a process and starts a
    service. It never unregisters a distro, deletes a VHD, or touches Docker
    images/volumes.
    """
    details: list[str] = []
    status, binary = query_wsl_service()
    state_label = status.state.to_wire() if status.state is not None else "unknown"
    details.append(
        f"SCM: {WSL_SERVICE} state={state_label} "
        f"pid={status.pid or 0} binary={binary or 'unknown'}"
    )

    allowed, reason = wsl_service_recovery_gate(status, binary)
    details.append(reason)
    if not allowed:
        return RecoveryCheckResult(False, details)

    # Re-check immediately before terminating: the diagnosis above and the kill
    # below are separated by an elevation prompt the user may sit on for a
    # while, and a PID can be recycled in that window.
    recheck, recheck_binary = query_wsl_service()
    allowed_now, recheck_reason = wsl_service_recovery_gate(recheck, recheck_binary)
    if not allowed_now or recheck.pid is None or recheck.pid != status.pid:
        details.append(
            "service identity changed between diagnosis and termination "
            f"(was pid={status.pid}, now pid={recheck.pid or 0}: {recheck_reason}) "
            "— aborting rather than killing a recycled PID"
        )
        return RecoveryCheckResult(False, details)

    ok, elevate_detail = _elevated_wsl_service_restart(recheck.pid)
    details.append(elevate_detail)
    if not ok:
        return RecoveryCheckResult(False, details)

    running = _wait_for_wsl_service_running()
    details.append(
        f"{WSL_SERVICE} reached RUNNING" if running
        else f"{WSL_SERVICE} did not reach RUNNING within the wait budget"
    )
    return RecoveryCheckResult(running, details)


def _elevated_wsl_service_restart(pid: int) -> CheckOutcome:
    """Run the scoped terminate-and-start under a visible UAC prompt."""
    try:
        command = elevated_restart_command(pid)
    except RunningProcessUnavailable as exc:
        # Fail before prompting. A UAC dialog the operator approves only for
        # cmd.exe to fail on an unresolvable binary — leaving the service
        # stopped — is strictly worse than saying so up front.
        return CheckOutcome(False, f"{exc} — WSL was left untouched")
    result = _run(command, timeout=120.0)
    if result is None:
        return CheckOutcome(False, "elevated recovery could not be launched (or timed out)")
    if result.returncode != 0:
        # A declined UAC prompt surfaces here; say so plainly rather than
        # reporting a generic failure the operator cannot act on.
        return CheckOutcome(
            False,
            "elevation was denied or the elevated command failed "
            f"(exit {result.returncode}) — WSL was left untouched",
        )
    return CheckOutcome(True, f"elevated recovery ran: terminated pid={pid}, started {WSL_SERVICE}")


def _wait_for_wsl_service_running(
    *, attempts: int = 20, interval: float = 1.0
) -> bool:
    for index in range(attempts):
        status, _binary = query_wsl_service()
        if status.state is ServiceState.RUNNING:
            return True
        if index < attempts - 1:
            time.sleep(interval)
    return False


def _execute_restart(system: HostOs, *, hard: bool) -> list[str]:  # noqa: C901
    details: list[str] = []
    if system is HostOs.WINDOWS:
        if hard:
            wsl = _run(["wsl", "--shutdown"], timeout=60.0)
            details.append(_command_result_detail("wsl --shutdown", wsl))
            # #632: `wsl --shutdown` returning nothing means it timed out or
            # could not run -- the signature of WslService wedged in
            # STOP_PENDING, where every `wsl` invocation hangs. Only the
            # explicitly-confirmed `reset --yes` path (hard) reaches here;
            # `restart --yes` stays the light path and never force-recovers.
            if wsl is None or wsl.returncode != 0:
                recovered, wsl_details = recover_wsl_service()
                details.extend(wsl_details)
                if recovered:
                    details.append(
                        "WSL service recovered; continuing to the Docker "
                        "relaunch and readiness checks"
                    )

        guard_ok, guard_detail = _launch_windows_docker_desktop_guard()
        details.append(guard_detail)
        if guard_ok:
            if _wait_for_windows_server_deadline():
                details.append("Docker server API observed after guarded CLI launch")
                return details
            details.append(
                "daemon guard started but the Docker server API was not observed "
                "within 60 seconds; the guarded startup attempt remains authoritative"
            )
            return details

        # Prefer launching the real executable through running-process's
        # detached-daemon API. `docker desktop start` may hand the launch off
        # through an existing CLI/service path; the direct high-level launch
        # gives running-process explicit ownership of the persistent process.
        executable = _windows_docker_desktop_executable()
        if executable is not None:
            baseline = _windows_docker_process_identities()
            ok, detail = _launch_windows_docker_desktop(executable)
            details.append(detail)
            if ok:
                observation = _wait_for_windows_desktop_launch(
                    check=lambda: _windows_desktop_launch_observation(
                        baseline, route=LaunchRoute.DIRECT
                    )
                )
                if observation is not None:
                    details.append(observation)
                    return details
                details.append(
                    "direct launch started but no Docker server API or new runtime "
                    "process was observed; trying CLI fallback"
                )
        else:
            details.append("direct Docker Desktop launch unavailable: executable not found")

        # Retain the CLI as a compatibility fallback for non-standard
        # installations or a direct launch failure.
        baseline = _windows_docker_process_identities()
        cli = _run(
            ["docker", "desktop", "start"],
            timeout=60.0,
        )
        details.append(_command_result_detail("docker desktop start", cli))
        if cli is not None and cli.returncode == 0:
            observation = _wait_for_windows_desktop_launch(
                check=lambda: _windows_desktop_launch_observation(baseline, route=LaunchRoute.CLI)
            )
            if observation is not None:
                details.append(observation)
                return details
            details.append(
                "CLI reported success but no Docker server API or runtime process was observed"
            )
    elif system is HostOs.MACOS:
        result = _run(["open", "-a", "Docker"], timeout=30.0)
        details.append(_command_result_detail("open -a Docker", result))
    else:
        result = _run(["sudo", "systemctl", "restart", "docker"], timeout=60.0)
        details.append(_command_result_detail("systemctl restart docker", result))
        if result is None:
            fallback = _run(["sudo", "service", "docker", "restart"], timeout=60.0)
            details.append(_command_result_detail("service docker restart", fallback))
    return details


def cmd_restart(args: argparse.Namespace) -> int:
    return _run_recovery(args, mode=RecoveryMode.RESTART)


def cmd_reset(args: argparse.Namespace) -> int:
    return _run_recovery(args, mode=RecoveryMode.RESET)


def cmd_disk(args: argparse.Namespace) -> int:
    out = sys.stdout
    system = platform.system()
    _print_report_header(out, "docker storage")

    if parse_host_os(system) is not HostOs.WINDOWS:
        out.write(
            f"storage resolution for {system} is report-only in v0. "
            "macOS: Docker.raw; Linux: data-root (normally /var/lib/docker). "
            "Query Docker config first; never auto-mutate.\n"
        )
        if args.action:
            out.write("refusing: destructive storage actions are Windows-only in v0.\n")
            return EXIT_NOT_AUTO_EXECUTED
        return EXIT_OK

    resolution = _windows_resolution()
    resolution = apply_selection(resolution, args.select)
    _print_resolution(out, resolution)

    if not args.action:
        return EXIT_OK

    docker_stopped = docker_server_version() is None and not list_docker_processes()
    code, message = disk_action_gate(resolution, confirmed=args.yes, docker_stopped=docker_stopped)
    if code != EXIT_OK:
        sys.stderr.write(f"\n{message}\n")
        return code

    # All gates passed. v0 deliberately does NOT auto-execute destructive
    # storage work — it prints the vetted plan instead (issue #531: never
    # compact, delete, prune, reset, or mutate Docker storage automatically).
    chosen = resolution.chosen
    assert chosen is not None  # guaranteed by the gate
    out.write(f"\ngates passed for `{args.action}` on {chosen.path}. v0 will NOT run it.\n")
    out.write("Vetted manual plan:\n")
    for index, step in enumerate(windows_disk_plan(parse_disk_action(args.action), chosen.path), start=1):
        out.write(f"  {index}. {step}\n")
    return EXIT_NOT_AUTO_EXECUTED


def cmd_gc(args: argparse.Namespace) -> int:
    """Reclaim dangling Docker objects. Default-safe: no confirmation gate,
    because pruned images/containers/anon volumes are cheap to rebuild. Never
    touches running containers, images backing a running container, named
    volumes, or objects below the age threshold. Idempotent one-shot — safe
    to wire into cron / Task Scheduler / `clud schedule`."""
    out = sys.stdout
    _print_report_header(out, "docker gc")

    if docker_server_version() is None:
        out.write(
            "docker engine unreachable — cannot GC. Restart the engine first "
            "(`restart`), then re-run gc.\n"
        )
        return EXIT_UNHEALTHY

    on_system = _data_disk_on_system_volume()
    free_before = host_free_disk()
    inventory = gather_gc_inventory()
    plan = plan_gc(
        inventory,
        now=time.time(),
        on_system_volume=on_system,
        base_age_hours=args.age_hours,
    )
    out.write(
        f"data disk on system volume: {on_system}; age threshold: {plan.age_hours:g}h\n"
    )
    out.write(
        f"reclaimable: {len(plan.images)} images, {len(plan.containers)} stopped "
        f"containers, {len(plan.volumes)} anonymous volumes "
        f"(~{_human_bytes(plan.reclaimable_bytes)})\n"
    )
    if args.dry_run:
        out.write("dry-run: nothing reclaimed. Named volumes are never touched.\n")
        return EXIT_OK

    result = execute_gc(plan)
    out.write(
        f"reclaimed: {result.images_removed} images, {result.containers_removed} "
        f"containers, {result.volumes_removed} anonymous volumes; "
        f"freed ~{_human_bytes(result.freed_bytes)}\n"
    )
    out.write(
        f"free disk before -> after: {_human_bytes(free_before)} -> "
        f"{_human_bytes(host_free_disk())}\n"
    )
    out.write("named volumes and running-container images were preserved.\n")
    return EXIT_OK


def main(argv: list[str]) -> int:
    if argv == [WINDOWS_DAEMON_GUARD_ARG]:
        return _windows_daemon_guard_main()

    parser = build_parser()
    args = parser.parse_args(argv)
    if args.cmd == "doctor":
        return cmd_doctor(args)
    if args.cmd == "restart":
        return cmd_restart(args)
    if args.cmd == "reset":
        return cmd_reset(args)
    if args.cmd == "disk":
        return cmd_disk(args)
    if args.cmd in ("gc", "trim"):
        return cmd_gc(args)
    parser.print_help(sys.stderr)
    return EXIT_USAGE


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
