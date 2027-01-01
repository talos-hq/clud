# pyright: strict
"""Single environment probe and persistent Forge node-cache controller (#3177).

Modeled directly on ``forge-ci/soldr/.github/scripts/forge_env.py``:
- ``probe`` runs once before ``setup-soldr``. It inspects the runner mounts and
  event payload, acquires a persistent node-cache slot under
  ``<ZCCACHE_CACHE_DIR>/clud-host-ci/<scope>`` on trusted/internal Forge-CI
  runners (failing closed on forks), reuses warm Dylint trees when sealed, and
  emits the ``FORGE_*`` contract (including the 50 GiB zccache budget) to
  ``GITHUB_ENV`` and ``GITHUB_OUTPUT``.
- ``select`` runs after ``setup-soldr`` to switch ``SOLDR_CACHE_DIR`` and
  ``ZCCACHE_CACHE_DIR`` onto the shared node domain (keeping
  ``ZCCACHE_CACHE_DIR`` strictly inside ``SOLDR_CACHE_DIR`` so soldr's product
  root check always holds).
- ``attach-dylint`` symlinks ``target/dylint/{libraries,target}`` into the
  persistent node slot so Dylint libraries survive across JIT runner slots.
- ``release`` runs in an ``if: always()`` step to seal ``.warm`` on success and
  release any slot lease.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import stat
import sys
import time
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import cast
from uuid import uuid4

from ci.ci_types import parse_object

CONTRACT_VERSION = "1"
FORGE_ZCCACHE_MAX_BYTES = 50 * 1024 * 1024 * 1024  # 50 GiB (#3176, #3177)
MIN_NODE_CACHE_FREE_BYTES = 5 * 1024 * 1024 * 1024  # 5 GiB headroom guard (#3174)
SLOTS = 4
STALE_SECS = 6 * 3600
LEASE = ".lease"
WARM = ".warm"
STATE_FILE = "forge-node-cache-slot"
LEASE_OWNER_FILE = "forge-node-cache-owner"
DYLINT_ATTACHED = "forge-node-cache-dylint-attached"
DYLINT_TREES = ("libraries", "target")
CARGO_OK = ".cargo-ok"
CORRUPT_CRATE_AGE_SECS = 120
HOST_SCRUB_AGE_SECS = 300
DELL_SHARED_CARGO_HOME = Path("/opt/forge-cache/cargo")

RUNNER_CACHE_DIRS = (
    "SOLDR_CACHE_DIR",
    "ZCCACHE_CACHE_DIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
)


class Trust(Enum):
    TRUSTED = "trusted"
    INTERNAL = "internal"
    FORK = "fork"
    HOSTED = "hosted"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value

    @classmethod
    # stringly: edge
    def from_wire(cls, raw: str) -> Trust | None:
        cleaned = raw.strip().lower()
        for member in cls:
            if member.value == cleaned:
                return member
        return None


class CacheMode(Enum):
    NODE = "node"
    ACTIONS = "actions"
    NONE = "none"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value

    @classmethod
    # stringly: edge
    def from_wire(cls, raw: str) -> CacheMode | None:
        cleaned = raw.strip().lower()
        for member in cls:
            if member.value == cleaned:
                return member
        return None


class GitHubEventKind(Enum):
    PULL_REQUEST = "pull_request"
    PULL_REQUEST_TARGET = "pull_request_target"
    OTHER = "other"


class RunnerEnvironment(Enum):
    GITHUB_HOSTED = "github-hosted"
    OTHER = "other"


class LeaseSkipReason(Enum):
    NO_LEASE = "no-lease"
    NO_LEASE_CLASS = "no-lease-class"
    OTHER = "other"


def parse_github_event_kind(raw: str) -> GitHubEventKind:
    cleaned = raw.strip()
    if cleaned == "pull_request":
        return GitHubEventKind.PULL_REQUEST
    if cleaned == "pull_request_target":
        return GitHubEventKind.PULL_REQUEST_TARGET
    return GitHubEventKind.OTHER


def parse_runner_environment(raw: str) -> RunnerEnvironment:
    return (
        RunnerEnvironment.GITHUB_HOSTED
        if raw.strip().lower() == "github-hosted"
        else RunnerEnvironment.OTHER
    )


def parse_lease_skip_reason(raw: str) -> LeaseSkipReason:
    cleaned = raw.strip()
    if cleaned == "no-lease":
        return LeaseSkipReason.NO_LEASE
    if cleaned == "no-lease-class":
        return LeaseSkipReason.NO_LEASE_CLASS
    return LeaseSkipReason.OTHER


def parse_env_flag_one(raw: str | None) -> bool:
    return (raw or "").strip() == "1"


def parse_is_forge_pool_label(label: str) -> bool:
    return label in {"forge-pool", "forge-quick"}


def parse_is_cargo_home_key(key: str) -> bool:
    return key == "CARGO_HOME"


@dataclass(frozen=True)
class EnvEntry:
    """One ``KEY=VALUE`` line written to ``GITHUB_ENV`` or ``GITHUB_OUTPUT``."""

    key: str
    value: str


@dataclass(frozen=True)
class ForgeContract:
    """Normalized environment contract emitted by ``probe``."""

    version: str
    forge_ci: bool
    leased: bool
    trust: Trust
    cache_mode: CacheMode
    cache_root: str
    cache_warm: bool
    detail: str
    extra_env: tuple[EnvEntry, ...] = ()

    @property
    def reason(self) -> str:
        return self.detail

    def env_entries(self) -> tuple[EnvEntry, ...]:
        entries: list[EnvEntry] = [
            EnvEntry("FORGE_ENV_VERSION", self.version),
            EnvEntry("FORGE_CI", "1" if self.forge_ci else "0"),
            EnvEntry("FORGE_LEASED", "1" if self.leased else "0"),
            EnvEntry("FORGE_TRUST", self.trust.to_wire()),
            EnvEntry("FORGE_CACHE_MODE", self.cache_mode.to_wire()),
            EnvEntry("FORGE_CACHE_ROOT", self.cache_root),
            EnvEntry("FORGE_CACHE_WARM", "1" if self.cache_warm else "0"),
            EnvEntry("FORGE_REASON", self.detail),
        ]
        if self.cache_mode is CacheMode.NODE and self.cache_root:
            entries.append(EnvEntry("ZCCACHE_CACHE_SIZE_BYTES", str(FORGE_ZCCACHE_MAX_BYTES)))
        entries.extend(self.extra_env)
        return tuple(entries)

    def output_entries(self) -> tuple[EnvEntry, ...]:
        return (
            EnvEntry("FORGE_ENV_VERSION", self.version),
            EnvEntry("FORGE_CI", "1" if self.forge_ci else "0"),
            EnvEntry("FORGE_LEASED", "1" if self.leased else "0"),
            EnvEntry("FORGE_TRUST", self.trust.to_wire()),
            EnvEntry("FORGE_CACHE_MODE", self.cache_mode.to_wire()),
            EnvEntry("FORGE_CACHE_WARM", "1" if self.cache_warm else "0"),
            EnvEntry("FORGE_REASON", self.detail),
        )


@dataclass(frozen=True)
class SlotAcquisition:
    slot: Path | None
    detail: str
    warm: bool = False

    @property
    def reason(self) -> str:
        return self.detail


def _parse_labels(raw: str) -> tuple[str, ...]:
    text = raw.strip()
    if not text:
        return ()
    if text.startswith("["):
        try:
            parsed: object = json.loads(text)
            if isinstance(parsed, list):
                items = cast(list[object], parsed)
                return tuple(
                    item.strip() for item in items if isinstance(item, str) and item.strip()
                )
        except ValueError:
            pass
    return tuple(token for token in re.split(r"[\s,]+", text) if token)


@dataclass(frozen=True)
class EventRepositories:
    """The repositories a pull-request event names; "" where it names none."""

    head: str
    base: str


def parse_event_repositories(text: str) -> EventRepositories:
    event = parse_object(json.loads(text))
    head = event.child("pull_request").child("head").child("repo")
    base = event.child("repository")
    return EventRepositories(
        head=(head.text("full_name") or "").strip(), base=base.text("full_name") or ""
    )


def _fork_from_event_payload(env: Mapping[str, str]) -> bool:
    event_path = env.get("GITHUB_EVENT_PATH", "").strip()
    if not event_path:
        return False
    try:
        event = parse_event_repositories(Path(event_path).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return True
    if not event.head:
        return True
    base = (env.get("GITHUB_REPOSITORY", "").strip() or event.base).strip()
    if not base:
        return True
    return event.head.casefold() != base.casefold()


def _is_fork_pr(env: Mapping[str, str]) -> bool:
    if Trust.from_wire(env.get("FORGE_NODE_CACHE_TRUST", "")) is Trust.FORK:
        return True
    if parse_env_flag_one(env.get("FORGE_PR_IS_FORK")):
        return True
    event_kind = parse_github_event_kind(env.get("GITHUB_EVENT_NAME", ""))
    if event_kind is GitHubEventKind.PULL_REQUEST_TARGET:
        return True
    return event_kind is GitHubEventKind.PULL_REQUEST and _fork_from_event_payload(env)


def _is_forge_ci(env: Mapping[str, str]) -> bool:
    if (
        parse_runner_environment(env.get("RUNNER_ENVIRONMENT", ""))
        is RunnerEnvironment.GITHUB_HOSTED
    ):
        return False
    for key, value in env.items():
        if key.startswith("FORGE_NODE_CACHE") and value.strip():
            return True
    for key in (
        "FORGE_REPO_CACHE",
        "FORGE_REPO_CACHE_SKIPPED",
        "FORGE_FALLBACK_CACHE",
        "FORGE_CARGO_MIRROR_CONFIG",
        "FORGE_LEASE_ID",
        "OBS_RUNNER_STATE",
    ):
        if env.get(key, "").strip():
            return True
    if env.get("RUNNER_NAME", "").strip().lower().startswith("dell-"):
        return True
    labels = {label.lower() for label in _parse_labels(env.get("RUNNER_LABELS", ""))}
    return any(
        parse_is_forge_pool_label(label) or label.startswith(("lease:", "lease-"))
        for label in labels
    )


def _is_leased(env: Mapping[str, str], *, forge_ci: bool) -> bool:
    if not forge_ci:
        return False
    if parse_lease_skip_reason(env.get("FORGE_REPO_CACHE_SKIPPED", "")) is LeaseSkipReason.NO_LEASE:
        return False
    if (
        parse_lease_skip_reason(env.get("FORGE_NODE_CACHE_TRUST_FALLBACK", ""))
        is LeaseSkipReason.NO_LEASE_CLASS
    ):
        return False
    if env.get("FORGE_LEASE_ID", "").strip() or parse_env_flag_one(env.get("FORGE_REPO_CACHE")):
        return True
    labels = _parse_labels(env.get("RUNNER_LABELS", ""))
    return any(label.lower().startswith(("lease:", "lease-")) for label in labels)


def _resolve_trust(env: Mapping[str, str], *, forge_ci: bool, is_fork: bool) -> Trust:
    if is_fork:
        return Trust.FORK
    if not forge_ci:
        return Trust.HOSTED
    parsed = Trust.from_wire(env.get("FORGE_NODE_CACHE_TRUST", ""))
    if parsed in (Trust.TRUSTED, Trust.INTERNAL, Trust.FORK):
        return parsed
    if parse_env_flag_one(env.get("FORGE_NODE_CACHE")):
        return (
            Trust.INTERNAL
            if parse_github_event_kind(env.get("GITHUB_EVENT_NAME", ""))
            is GitHubEventKind.PULL_REQUEST
            else Trust.TRUSTED
        )
    return Trust.INTERNAL


def _writable_dir(raw: str | None) -> Path | None:
    if not raw or not raw.strip():
        return None
    path = Path(raw.strip())
    if not path.is_absolute():
        return None
    try:
        if path.is_dir() and os.access(path, os.W_OK | os.X_OK):
            return path.resolve()
    except OSError:
        return None
    return None


def _free_bytes(path: Path) -> int | None:
    try:
        return shutil.disk_usage(path).free
    except OSError:
        return None


def _has_disk_headroom(path: Path, minimum: int = MIN_NODE_CACHE_FREE_BYTES) -> bool:
    free = _free_bytes(path)
    return free is None or free >= minimum


def _relocate_full_tool_homes(env: Mapping[str, str]) -> tuple[EnvEntry, ...]:
    """Relocate env cache dirs off a nearly full mount onto RUNNER_TOOL_CACHE (#3174)."""
    tool_cache = _writable_dir(env.get("RUNNER_TOOL_CACHE"))
    if tool_cache is None or not _has_disk_headroom(tool_cache):
        return ()
    relocations: list[EnvEntry] = []
    for key, subdir in (
        ("RUSTUP_HOME", "clud-rustup"),
        ("FORGE_PERSISTENT_RUSTUP_HOME", "clud-rustup"),
        ("CARGO_HOME", "clud-cargo"),
        ("SOLDR_CACHE_DIR", "clud-soldr"),
        ("ZCCACHE_CACHE_DIR", "clud-soldr/cache/zccache"),
        ("SETUP_SOLDR_SHARED_COOK_STORE", "clud-cook-store"),
    ):
        current = _writable_dir(env.get(key))
        if current is None or _has_disk_headroom(current):
            continue
        free_gib = (_free_bytes(current) or 0) / (1024**3)
        dest = tool_cache / subdir
        dest.mkdir(parents=True, exist_ok=True)
        print(
            f"::warning::forge_env: {key}={current} has only {free_gib:.2f} GiB free "
            f"(< 5 GiB); relocating to {dest}"
        )
        relocations.append(EnvEntry(key, str(dest)))
    return tuple(relocations)


def _relocate_cargo_home_fallback(
    env: Mapping[str, str],
    failed_src: Path | None,
) -> EnvEntry | None:
    tool_cache = _writable_dir(env.get("RUNNER_TOOL_CACHE"))
    if tool_cache is None or not _has_disk_headroom(tool_cache):
        return None
    dest = tool_cache / "clud-cargo"
    dest.mkdir(parents=True, exist_ok=True)
    print(
        f"::warning::forge_env: CARGO_HOME registry at {failed_src} is unwritable; "
        f"relocating CARGO_HOME to {dest}"
    )
    return EnvEntry("CARGO_HOME", str(dest))


def _is_within_root(path: Path, root_resolved: Path) -> bool:
    try:
        return path.resolve().is_relative_to(root_resolved)
    except OSError:
        return False


def _heal_cargo_crate_dir(
    crate_dir: Path,
    now: float,
    registry_src_resolved: Path,
    *,
    min_age_secs: float = CORRUPT_CRATE_AGE_SECS,
) -> bool:
    """Purge or quarantine one stale half-extracted crate dir; return False if stuck."""
    if crate_dir.name.startswith(".") and ".corrupt-" in crate_dir.name:
        return True
    try:
        st = crate_dir.lstat()
    except OSError:
        return True
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
        return True
    if not _is_within_root(crate_dir, registry_src_resolved) or (crate_dir / CARGO_OK).exists():
        return True
    age = now - st.st_mtime
    if age <= min_age_secs:
        return True
    try:
        _rmtree_read_only_tolerant(crate_dir)
    except OSError as exc:
        quarantine = crate_dir.with_name(f".{crate_dir.name}.corrupt-{uuid4().hex[:8]}")
        try:
            crate_dir.rename(quarantine)
        except OSError:
            print(f"::warning::forge_env: could not remove corrupt crate dir {crate_dir}: {exc}")
            return False
        print(
            f"::warning::forge_env: quarantined stale half-extracted crate dir "
            f"{crate_dir} -> {quarantine.name} (missing {CARGO_OK}, age {age:.0f}s)"
        )
        return True
    print(
        f"::warning::forge_env: removed stale half-extracted crate dir "
        f"{crate_dir} (missing {CARGO_OK}, age {age:.0f}s)"
    )
    return True


def _heal_cargo_index_dir(
    index_dir: Path,
    now: float,
    registry_src_resolved: Path,
    *,
    min_age_secs: float = CORRUPT_CRATE_AGE_SECS,
) -> bool:
    """Purge stale half-extracted crate dirs missing .cargo-ok; return False if unwritable."""
    if index_dir.is_symlink() or not index_dir.is_dir():
        return True
    if not _is_within_root(index_dir, registry_src_resolved):
        return True
    if not os.access(index_dir, os.W_OK | os.X_OK):
        return False
    try:
        entries = list(index_dir.iterdir())
    except OSError:
        return False
    return all(
        _heal_cargo_crate_dir(c, now, registry_src_resolved, min_age_secs=min_age_secs)
        for c in entries
    )


def _scan_cargo_registry_src(
    registry_src: Path,
    *,
    min_age_secs: float = CORRUPT_CRATE_AGE_SECS,
) -> bool:
    """Return True if registry_src is writable and all index dirs healed cleanly."""
    if not os.access(registry_src, os.W_OK | os.X_OK):
        return False
    try:
        index_dirs = list(registry_src.iterdir())
    except OSError:
        return False
    now = time.time()
    registry_src_resolved = registry_src.resolve()
    return all(
        _heal_cargo_index_dir(d, now, registry_src_resolved, min_age_secs=min_age_secs)
        for d in index_dirs
    )


def scrub_cargo_registry(
    cargo_home: Path,
    *,
    min_age_secs: float = HOST_SCRUB_AGE_SECS,
) -> bool:
    """Scrub stale half-extracted crates missing .cargo-ok under ``cargo_home/registry/src``."""
    registry_dir = cargo_home / "registry"
    registry_src = registry_dir / "src"
    if any(p.is_symlink() for p in (cargo_home, registry_dir, registry_src)):
        return True
    if not registry_src.is_dir():
        return True
    return _scan_cargo_registry_src(registry_src, min_age_secs=min_age_secs)


def _heal_cargo_registry(
    env: Mapping[str, str],
    relocations: tuple[EnvEntry, ...],
) -> tuple[EnvEntry, ...]:
    """Scan Cargo registry/src dirs for corrupt half-extracted crates (#3291, CL-05)."""
    relocated_cargo = next(
        (entry.value for entry in relocations if parse_is_cargo_home_key(entry.key)),
        None,
    )
    candidates: list[Path] = []
    for raw in (
        relocated_cargo,
        env.get("CARGO_HOME", "").strip(),
        env.get("FORGE_PERSISTENT_CARGO_HOME", "").strip(),
    ):
        if raw:
            p = Path(raw)
            if p not in candidates:
                candidates.append(p)
    if not candidates and DELL_SHARED_CARGO_HOME.is_dir():
        candidates.append(DELL_SHARED_CARGO_HOME)

    healthy = True
    failed_src: Path | None = None
    for cargo_root in candidates:
        if not scrub_cargo_registry(cargo_root, min_age_secs=CORRUPT_CRATE_AGE_SECS):
            healthy = False
            failed_src = cargo_root / "registry" / "src"
    if healthy or relocated_cargo is not None:
        return relocations
    fallback = _relocate_cargo_home_fallback(
        env,
        failed_src,
    )
    if fallback is None:
        return relocations
    return (*relocations, fallback)


def _zccache_mount_only(env: Mapping[str, str], trust: Trust) -> bool:
    raw_trust = Trust.from_wire(env.get("FORGE_NODE_CACHE_TRUST", ""))
    if raw_trust not in (Trust.TRUSTED, Trust.INTERNAL) or trust not in (
        Trust.TRUSTED,
        Trust.INTERNAL,
    ):
        return False
    return _writable_dir(env.get("ZCCACHE_CACHE_DIR")) is not None


def _try_lease(slot: Path, owner: str, now: float) -> bool:
    lease = slot / LEASE
    slot.mkdir(parents=True, exist_ok=True)
    try:
        lease.mkdir()
    except FileExistsError:
        try:
            age = now - lease.stat().st_mtime
        except FileNotFoundError:
            return False
        if age < STALE_SECS:
            return False
        shutil.rmtree(lease, ignore_errors=True)
        try:
            lease.mkdir()
        except FileExistsError:
            return False
    (lease / "owner").write_text(owner + "\n", encoding="utf-8")
    return True


def _link(link: Path, dest: Path) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    if link.is_symlink() or link.is_file():
        link.unlink()
    elif link.exists():
        shutil.rmtree(link)
    link.parent.mkdir(parents=True, exist_ok=True)
    link.symlink_to(dest, target_is_directory=True)


def _retry_read_only_cleanup(
    remove: Callable[[str], object],
    path: str,
    error: BaseException,
) -> None:
    if not isinstance(error, PermissionError) or remove not in (os.unlink, os.rmdir):
        raise error
    entry = Path(path)
    parent = entry.parent
    parent.chmod(parent.stat().st_mode | stat.S_IWUSR)
    from ci.platforms import is_windows

    if is_windows() and remove is os.unlink and not entry.is_symlink():
        entry.chmod(entry.stat().st_mode | stat.S_IWUSR)
    remove(path)


def _rmtree_read_only_tolerant(path: Path) -> None:
    if sys.version_info >= (3, 12):
        shutil.rmtree(path, onexc=_retry_read_only_cleanup)
    else:
        shutil.rmtree(
            path,
            onerror=lambda remove, entry, exc_info: _retry_read_only_cleanup(
                remove, entry, exc_info[1]
            ),
        )


def _discard_tree(path: Path) -> None:
    try:
        if path.is_symlink():
            path.unlink()
        else:
            _rmtree_read_only_tolerant(path)
    except FileNotFoundError:
        pass
    except OSError as exc:
        print(f"::warning::forge_env: could not remove {path}: {exc}")


def _dir_is_populated(path: Path) -> bool:
    if path.is_symlink() or not path.is_dir():
        return False
    try:
        for _root, _dirs, files in os.walk(path):
            if files:
                return True
        return False
    except OSError:
        return False


def _dylint_pair_populated(root: Path) -> bool:
    return all(_dir_is_populated(root / name) for name in DYLINT_TREES)


def _dylint_inventory(slot: Path) -> str:
    root = slot / "dylint-trees"
    digest = hashlib.sha256()

    def visit(path: Path) -> None:
        info = path.lstat()
        mode = info.st_mode
        value: str | int = 0
        if stat.S_ISLNK(mode):
            value = os.readlink(path)
        elif stat.S_ISREG(mode):
            value = info.st_size
        record = (path.relative_to(root).as_posix(), stat.S_IFMT(mode), value)
        digest.update(json.dumps(record).encode("utf-8") + b"\n")
        if stat.S_ISDIR(mode):
            for child in sorted(path.iterdir()):
                visit(child)

    for name in DYLINT_TREES:
        tree = root / name
        if tree.is_symlink() or not tree.is_dir():
            raise FileNotFoundError(tree)
        visit(tree)
    return f"dylint-inventory-v1 {digest.hexdigest()}\n"


def _dylint_cache_hit(slot: Path) -> bool:
    if not _dylint_pair_populated(slot / "dylint-trees"):
        return False
    try:
        return (slot / WARM).read_text(encoding="utf-8") == _dylint_inventory(slot)
    except (OSError, UnicodeError):
        return False


def _replace_dylint_tree(source: Path | None, dest: Path) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    suffix = uuid4().hex
    incoming = dest.with_name(f".{dest.name}-{suffix}.incoming")
    previous = dest.with_name(f".{dest.name}-{suffix}.previous")
    keep_previous = False
    try:
        if source is None:
            incoming.mkdir()
        else:
            shutil.copytree(source, incoming, symlinks=True)
        if dest.is_symlink() or dest.exists():
            dest.rename(previous)
            keep_previous = True
        try:
            incoming.rename(dest)
        except BaseException:
            if keep_previous:
                previous.rename(dest)
                keep_previous = False
            raise
        keep_previous = False
    finally:
        _discard_tree(incoming)
        if keep_previous:
            print(f"::warning::forge_env: previous Dylint tree retained at {previous}")
        else:
            _discard_tree(previous)


def _dylint_target_root(workspace: Path, env: Mapping[str, str] | None = None) -> Path:
    mapping = os.environ if env is None else env
    configured = mapping.get("CARGO_TARGET_DIR", "").strip()
    if configured:
        target_dir = Path(configured)
        if not target_dir.is_absolute():
            target_dir = workspace / target_dir
        return target_dir / "dylint"
    return workspace / "target" / "dylint"


def attach_dylint(
    runner_temp: Path,
    workspace: Path,
    *,
    reuse: bool = False,
    env: Mapping[str, str] | None = None,
) -> bool:
    """Attach ``<target>/dylint/{libraries,target}`` to the node slot."""
    try:
        state = runner_temp / STATE_FILE
        if not state.is_file():
            return False
        slot = Path(state.read_text(encoding="utf-8").strip())
        restored_root = _dylint_target_root(workspace, env)
        if not reuse:
            both_populated = all(_dir_is_populated(restored_root / tree) for tree in DYLINT_TREES)
            for tree in DYLINT_TREES:
                path = restored_root / tree
                dest = slot / "dylint-trees" / tree
                if path.is_symlink():
                    path.unlink()
                restored = path if (both_populated and path.is_dir()) else None
                _replace_dylint_tree(restored, dest)
                _link(path, dest)
        else:
            for tree in DYLINT_TREES:
                path = restored_root / tree
                dest = slot / "dylint-trees" / tree
                _link(path, dest)
        (runner_temp / DYLINT_ATTACHED).touch()
        return True
    except Exception as exc:
        print(f"::warning::forge_env: could not attach Dylint trees: {exc}")
        return False


def _reuse_dylint(
    slot: Path,
    runner_temp: Path,
    workspace: Path,
    env: Mapping[str, str],
) -> bool:
    warm = _dylint_cache_hit(slot)
    (slot / WARM).unlink(missing_ok=True)
    if warm and attach_dylint(runner_temp, workspace, reuse=True, env=env):
        return True
    restored_root = _dylint_target_root(workspace, env)
    for tree in DYLINT_TREES:
        path = restored_root / tree
        if path.is_symlink():
            path.unlink()
    return False


def _has_runner_cache_dirs(env: Mapping[str, str]) -> bool:
    rustup_set = bool(env.get("RUSTUP_HOME") or env.get("FORGE_PERSISTENT_RUSTUP_HOME"))
    return rustup_set and all(
        env.get(name) for name in ("SOLDR_CACHE_DIR", "ZCCACHE_CACHE_DIR", "CARGO_HOME")
    )


def _log_mount_headroom(workspace: Path, env: Mapping[str, str]) -> None:
    parts: list[str] = []
    candidates = (
        ("workspace", workspace),
        ("zccache", _writable_dir(env.get("ZCCACHE_CACHE_DIR"))),
        ("soldr", _writable_dir(env.get("SOLDR_CACHE_DIR"))),
        ("toolcache", _writable_dir(env.get("RUNNER_TOOL_CACHE"))),
    )
    for label, path in candidates:
        if path is None:
            continue
        try:
            usage = shutil.disk_usage(path)
        except OSError:
            continue
        free_gib = usage.free / (1024**3)
        total_gib = usage.total / (1024**3)
        parts.append(f"{label}={free_gib:.1f}/{total_gib:.1f}GiB")
    if parts:
        print(f"forge_env: disk free: {' '.join(parts)}")


def _sanitize_slot_name(raw: str) -> str:
    stripped = raw.strip()
    if not stripped or stripped.startswith("."):
        return ""
    cleaned = re.sub(r"[^A-Za-z0-9._-]+", "-", stripped).strip("-")
    if not cleaned or cleaned.startswith(".") or cleaned in (".", ".."):
        return ""
    named = cleaned.strip(".-")
    if not named or named in (".", "..") or named.startswith("."):
        return ""
    return named


def _lease_slot(
    root: Path,
    env: Mapping[str, str],
    owner: str,
    now: float,
) -> Path | None:
    """Acquire an exclusive leased slot under ``root`` (never share unleased)."""
    raw_identity = env.get("FORGE_SLOT_NAME", "").strip() or env.get("OBS_RUNNER_NAME", "").strip()
    if raw_identity:
        named = _sanitize_slot_name(raw_identity)
        if named:
            candidate = root / named
            if (
                not candidate.is_symlink()
                and candidate.resolve().parent == root.resolve()
                and _try_lease(candidate, owner, now)
            ):
                return candidate
    for i in range(SLOTS):
        candidate = root / f"slot-{i}"
        if _try_lease(candidate, owner, now):
            return candidate
    return None


def _acquire_node_slot(
    env: Mapping[str, str],
    scope: str,
    runner_temp: Path,
    workspace: Path,
    *,
    trust: Trust,
) -> SlotAcquisition:
    cache_enabled = parse_env_flag_one(env.get("FORGE_NODE_CACHE")) and bool(
        env.get("SOLDR_CACHE_DIR")
    )
    full_runner_slot = cache_enabled and _has_runner_cache_dirs(env)
    pr_clone_slot = (not full_runner_slot) and _zccache_mount_only(env, trust)
    runner_slot = full_runner_slot or pr_clone_slot
    if not (cache_enabled or runner_slot):
        return SlotAcquisition(None, "no-node-cache")
    raw_mount = env.get("ZCCACHE_CACHE_DIR") if runner_slot else env.get("SOLDR_CACHE_DIR")
    mount = _writable_dir(raw_mount)
    if mount is None:
        return SlotAcquisition(None, "unwritable-node-cache")
    used_toolcache_fallback = False
    if not _has_disk_headroom(mount):
        free_gib = (_free_bytes(mount) or 0) / (1024**3)
        tool_cache = _writable_dir(env.get("RUNNER_TOOL_CACHE"))
        if tool_cache is not None and _has_disk_headroom(tool_cache):
            print(
                f"::warning::forge_env: node cache mount {mount} has only {free_gib:.2f} GiB free "
                f"(< 5 GiB); using RUNNER_TOOL_CACHE fallback {tool_cache}"
            )
            mount = tool_cache
            runner_slot = True
            used_toolcache_fallback = True
        else:
            print(
                f"::warning::forge_env: node cache mount {mount} has only {free_gib:.2f} GiB free "
                "(< 5 GiB) and no healthy RUNNER_TOOL_CACHE fallback"
            )
            return SlotAcquisition(None, "node-cache-low-disk")
    root = mount / "clud-host-ci" / scope
    if root.is_relative_to(runner_temp.resolve()):
        print(f"forge_env: ignoring temporary cache root {root}")
        return SlotAcquisition(None, "temp-cache-root")
    owner = f"{env.get('GITHUB_RUN_ID', '?')}/{env.get('GITHUB_JOB', '?')}/{uuid4().hex[:12]}"
    slot = _lease_slot(root, env, owner, time.time())
    if slot is None:
        print(f"forge_env: all {SLOTS} slots under {root} busy -- falling back")
        return SlotAcquisition(None, "slots-busy")
    if not runner_slot:
        reason = "node-leased-slot"
    elif used_toolcache_fallback:
        reason = "node-toolcache-enospc-fallback"
    else:
        reason = "node-zccache-slot" if pr_clone_slot else "node-runner-slot"
    print(f"forge_env: leased {slot} (owner={owner})")
    runner_temp.mkdir(parents=True, exist_ok=True)
    (runner_temp / DYLINT_ATTACHED).unlink(missing_ok=True)
    _write_text_atomic(runner_temp / STATE_FILE, str(slot))
    _write_text_atomic(runner_temp / LEASE_OWNER_FILE, owner + "\n")
    warm = _reuse_dylint(slot, runner_temp, workspace, env)
    return SlotAcquisition(slot=slot, detail=reason, warm=warm)


def _write_text_atomic(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f".{path.name}.{os.getpid()}.{uuid4().hex[:8]}.tmp")
    try:
        tmp.write_text(text, encoding="utf-8")
        os.replace(tmp, path)
    except BaseException:
        tmp.unlink(missing_ok=True)
        raise


def _prepare_domain_dir(domain: Path) -> None:
    if domain.is_symlink():
        raise ValueError(f"host CI cache root is a symlink: {domain}")
    domain.mkdir(parents=True, exist_ok=True)
    (domain / "cache" / "zccache").mkdir(parents=True, exist_ok=True)


def _write_kv_file(path: Path, entries: Sequence[EnvEntry]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a", encoding="utf-8") as handle:
        for entry in entries:
            safe_value = entry.value.replace("\r", " ").replace("\n", " ")
            handle.write(f"{entry.key}={safe_value}\n")


def _emit_contract(env: Mapping[str, str], contract: ForgeContract) -> None:
    github_env = env.get("GITHUB_ENV", "").strip()
    if github_env:
        _write_kv_file(Path(github_env), contract.env_entries())
    github_output = env.get("GITHUB_OUTPUT", "").strip()
    if github_output:
        _write_kv_file(Path(github_output), contract.output_entries())


def _safe_error_contract(exc: BaseException) -> ForgeContract:
    reason = f"probe-error:{type(exc).__name__}"
    print(f"::warning::forge_env: probe failed ({exc}); using hosted-safe contract ({reason})")
    return ForgeContract(
        version=CONTRACT_VERSION,
        forge_ci=False,
        leased=False,
        trust=Trust.HOSTED,
        cache_mode=CacheMode.ACTIONS,
        cache_root="",
        cache_warm=False,
        detail=reason,
    )


def _probe_impl(
    env: Mapping[str, str],
    scope: str,
    runner_temp: Path,
    workspace: Path,
) -> ForgeContract:
    is_fork = _is_fork_pr(env)
    forge_ci = _is_forge_ci(env)
    leased = _is_leased(env, forge_ci=forge_ci)
    trust = _resolve_trust(env, forge_ci=forge_ci, is_fork=is_fork)

    cache_disabled = parse_env_flag_one(env.get("FORGE_CACHE_DISABLE"))
    slot_acq = SlotAcquisition(None, "disabled")
    relocations: tuple[EnvEntry, ...] = ()
    if not cache_disabled and forge_ci and trust is not Trust.FORK:
        _log_mount_headroom(workspace, env)
        slot_acq = _acquire_node_slot(env, scope, runner_temp, workspace, trust=trust)
        relocations = _relocate_full_tool_homes(env)
        relocations = _heal_cargo_registry(env, relocations)

    if cache_disabled:
        return ForgeContract(
            version=CONTRACT_VERSION,
            forge_ci=forge_ci,
            leased=leased,
            trust=trust,
            cache_mode=CacheMode.NONE,
            cache_root="",
            cache_warm=False,
            detail="cache-disabled",
        )

    if slot_acq.slot is not None:
        domain = slot_acq.slot / "host-ci"
        _prepare_domain_dir(domain)
        prefix = "" if leased else "no-lease:"
        reason = f"{prefix}{slot_acq.reason}-{trust.to_wire()}"
        print(f"forge_env: prepared {domain} (persistent node cache, reason={reason})")
        return ForgeContract(
            version=CONTRACT_VERSION,
            forge_ci=forge_ci,
            leased=leased,
            trust=trust,
            cache_mode=CacheMode.NODE,
            cache_root=str(domain),
            cache_warm=slot_acq.warm,
            detail=reason,
            extra_env=relocations,
        )

    if trust is Trust.FORK:
        reason = "fork-pr"
    elif not forge_ci:
        reason = "hosted-github"
    else:
        reason = f"fallback-{slot_acq.reason}"
    return ForgeContract(
        version=CONTRACT_VERSION,
        forge_ci=forge_ci,
        leased=leased,
        trust=trust,
        cache_mode=CacheMode.ACTIONS,
        cache_root="",
        cache_warm=False,
        detail=reason,
        extra_env=relocations,
    )


def probe(
    env: Mapping[str, str],
    scope: str,
    runner_temp: Path,
    workspace: Path,
) -> ForgeContract:
    """Probe the runner once, emit the contract, and never fail the job."""
    try:
        contract = _probe_impl(env, scope, runner_temp, workspace)
    except Exception as exc:
        contract = _safe_error_contract(exc)
    _emit_contract(env, contract)
    return contract


def _shared_host_cache_active(env: Mapping[str, str], domain: Path) -> bool:
    """Return True when setup-soldr already preserved the host's shared /opt/forge-cache."""
    if not parse_env_flag_one(env.get("FORGE_NODE_CACHE")):
        return False
    soldr_dir = _writable_dir(env.get("SOLDR_CACHE_DIR"))
    zccache_dir = _writable_dir(env.get("ZCCACHE_CACHE_DIR"))
    if soldr_dir is None or zccache_dir is None:
        return False
    if not (_has_disk_headroom(soldr_dir) and _has_disk_headroom(zccache_dir)):
        return False
    return domain.resolve().is_relative_to(zccache_dir)


def select_moves_cache(env: Mapping[str, str]) -> bool:
    """Whether ``select`` will move the cache dirs, so a running daemon must stop first."""
    raw_root = env.get("FORGE_CACHE_ROOT", "").strip()
    if CacheMode.from_wire(env.get("FORGE_CACHE_MODE", "")) is not CacheMode.NODE or not raw_root:
        return False
    return not _shared_host_cache_active(env, Path(raw_root))


def select(env: Mapping[str, str]) -> Path | None:
    """Switch ``SOLDR_CACHE_DIR`` and ``ZCCACHE_CACHE_DIR`` onto the node domain.

    No-op unless ``FORGE_CACHE_MODE == "node"`` and ``FORGE_CACHE_ROOT`` is set,
    so GitHub-hosted and fork runs keep ``setup-soldr``'s Actions-cached dirs.
    When ``setup-soldr`` already kept the host's shared ``/opt/forge-cache``
    directories active (e.g., ``setup-soldr >= #774`` on Dell runners), keep
    them intact instead of re-extracting SDKs into a nested subdirectory.
    """
    if CacheMode.from_wire(env.get("FORGE_CACHE_MODE", "")) is not CacheMode.NODE:
        print(f"forge_env: select skipped (mode={env.get('FORGE_CACHE_MODE', 'unset')})")
        return None
    raw_root = env.get("FORGE_CACHE_ROOT", "").strip()
    if not raw_root:
        print("forge_env: select skipped (FORGE_CACHE_ROOT unset)")
        return None
    domain = Path(raw_root)
    github_env = env.get("GITHUB_ENV", "").strip()
    if _shared_host_cache_active(env, domain):
        if github_env:
            _write_kv_file(
                Path(github_env),
                (EnvEntry("ZCCACHE_CACHE_SIZE_BYTES", str(FORGE_ZCCACHE_MAX_BYTES)),),
            )
        soldr_dir = Path(env["SOLDR_CACHE_DIR"]).resolve()
        zccache_dir = Path(env["ZCCACHE_CACHE_DIR"]).resolve()
        print(
            f"forge_env: preserving shared host cache "
            f"(SOLDR_CACHE_DIR={soldr_dir}, ZCCACHE_CACHE_DIR={zccache_dir}, zccache_cap=50GiB)"
        )
        return soldr_dir
    _prepare_domain_dir(domain)
    if github_env:
        _write_kv_file(
            Path(github_env),
            (
                EnvEntry("SOLDR_CACHE_DIR", str(domain)),
                EnvEntry("ZCCACHE_CACHE_DIR", str(domain / "cache" / "zccache")),
                EnvEntry("ZCCACHE_CACHE_SIZE_BYTES", str(FORGE_ZCCACHE_MAX_BYTES)),
            ),
        )
    print(f"forge_env: selected shared node cache {domain} (zccache_cap=50GiB)")
    return domain


def _lease_still_owned_by(slot: Path, expected_owner: str | None) -> bool:
    if expected_owner is None:
        return True
    owner_path = slot / LEASE / "owner"
    try:
        current = owner_path.read_text(encoding="utf-8").strip()
    except OSError:
        return False
    return current == expected_owner


def _seal_dylint_warm(slot: Path) -> None:
    if not _dylint_pair_populated(slot / "dylint-trees"):
        soldr_dir = _writable_dir(os.environ.get("SOLDR_CACHE_DIR"))
        if soldr_dir is not None and _dir_is_populated(soldr_dir / "dylint" / "libraries"):
            print(
                "forge_env: Dylint libraries managed natively in "
                f"{soldr_dir / 'dylint' / 'libraries'}; no workspace .warm seal needed"
            )
        else:
            print(
                "::warning::forge_env: skipping .warm seal because Dylint "
                "libraries/target pair is incomplete"
            )
        return
    try:
        inventory = _dylint_inventory(slot)
    except OSError as exc:
        print(f"::warning::forge_env: could not seal Dylint trees: {exc}")
        return
    pending = slot / f".warm-{uuid4().hex}.incoming"
    try:
        pending.write_text(inventory, encoding="utf-8")
        pending.replace(slot / WARM)
    finally:
        pending.unlink(missing_ok=True)


def release(runner_temp: Path, *, success: bool = False) -> None:
    """Seal Dylint trees on success and release any acquired node slot lease."""
    state = runner_temp / STATE_FILE
    if not state.is_file():
        return
    slot = Path(state.read_text(encoding="utf-8").strip())
    attached = runner_temp / DYLINT_ATTACHED
    owner_file = runner_temp / LEASE_OWNER_FILE
    expected_owner = (
        owner_file.read_text(encoding="utf-8").strip() if owner_file.is_file() else None
    )
    still_owned = _lease_still_owned_by(slot, expected_owner)
    try:
        if success and attached.is_file() and still_owned:
            _seal_dylint_warm(slot)
    finally:
        if still_owned and _lease_still_owned_by(slot, expected_owner):
            shutil.rmtree(slot / LEASE, ignore_errors=True)
        else:
            print(
                f"::warning::forge_env: refusing to remove lease for {slot}; "
                f"owner no longer matches {expected_owner!r}"
            )
        attached.unlink(missing_ok=True)
        owner_file.unlink(missing_ok=True)
        state.unlink(missing_ok=True)
    print(f"forge_env: released {slot}")


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Forge-CI persistent node-cache controller")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_probe = sub.add_parser("probe")
    p_probe.add_argument("--target", default="lint")
    p_probe.add_argument("--runner-temp", type=Path, required=True)
    p_probe.add_argument("--workspace", type=Path, required=True)

    sub.add_parser("select")
    sub.add_parser("select-moves-cache", help="exit 0 when `select` will move the cache dirs")

    p_attach = sub.add_parser("attach-dylint")
    p_attach.add_argument("--runner-temp", type=Path, required=True)
    p_attach.add_argument("--workspace", type=Path, required=True)

    p_release = sub.add_parser("release")
    p_release.add_argument("--runner-temp", type=Path, required=True)

    p_scrub = sub.add_parser("scrub-registry")
    p_scrub.add_argument(
        "--cargo-home",
        type=Path,
        default=None,
        help="Cargo home to scrub (defaults to $CARGO_HOME or /opt/forge-cache/cargo)",
    )
    p_scrub.add_argument(
        "--min-age-secs",
        type=float,
        default=float(HOST_SCRUB_AGE_SECS),
        help="Minimum directory age in seconds before removing missing-.cargo-ok entries",
    )

    args = parser.parse_args(argv)
    if args.cmd == "probe":
        probe(os.environ, args.target, args.runner_temp, args.workspace)
        return 0
    if args.cmd == "select":
        select(os.environ)
        return 0
    if args.cmd == "select-moves-cache":
        return 0 if select_moves_cache(os.environ) else 1
    if args.cmd == "attach-dylint":
        is_cold_node = (
            os.environ.get("FORGE_CACHE_MODE") == "node"
            and os.environ.get("FORGE_CACHE_WARM") != "1"
        )
        if is_cold_node:
            attach_dylint(args.runner_temp, args.workspace, reuse=False)
        return 0
    if args.cmd == "release":
        success = os.environ.get("FORGE_JOB_STATUS", "").strip().lower() == "success"
        release(args.runner_temp, success=success)
        return 0
    if args.cmd == "scrub-registry":
        raw_home = args.cargo_home or (
            Path(os.environ["CARGO_HOME"])
            if os.environ.get("CARGO_HOME", "").strip()
            else DELL_SHARED_CARGO_HOME
        )
        return 0 if scrub_cargo_registry(raw_home, min_age_secs=args.min_age_secs) else 1
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
