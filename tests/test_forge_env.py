"""Unit tests for ci/forge_env.py persistent Forge node-cache controller (#3177)."""

from __future__ import annotations

import json
import os
import shutil
from pathlib import Path
from typing import NamedTuple

import pytest

from ci import forge_env
from ci.ci_types import StrMap


class _FakeUsage(NamedTuple):
    total: int
    used: int
    free: int


def _parse_kv(path: Path) -> StrMap:
    out = StrMap()
    if not path.is_file():
        return out
    for line in path.read_text(encoding="utf-8").splitlines():
        if "=" in line:
            key, value = line.split("=", 1)
            out[key] = value
    return out


def test_probe_hosted_runner_uses_actions_mode_and_no_50gb_override(tmp_path: Path) -> None:
    github_env = tmp_path / "github.env"
    github_output = tmp_path / "github.out"
    runner_temp = tmp_path / "temp"
    workspace = tmp_path / "workspace"
    workspace.mkdir()

    env = {
        "RUNNER_ENVIRONMENT": "github-hosted",
        "GITHUB_EVENT_NAME": "pull_request",
        "GITHUB_ENV": str(github_env),
        "GITHUB_OUTPUT": str(github_output),
    }
    contract = forge_env.probe(env, "lint", runner_temp, workspace)
    assert contract.forge_ci is False
    assert contract.trust is forge_env.Trust.HOSTED
    assert contract.cache_mode is forge_env.CacheMode.ACTIONS
    assert contract.cache_root == ""

    exported = _parse_kv(github_env)
    assert exported["FORGE_CACHE_MODE"] == "actions"
    assert "ZCCACHE_CACHE_SIZE_BYTES" not in exported
    assert "SOLDR_CACHE_DIR" not in exported


def test_probe_fork_pr_fails_closed_even_on_forge_dell_runner(tmp_path: Path) -> None:
    zccache_mount = tmp_path / "forge-zccache"
    zccache_mount.mkdir()
    event_path = tmp_path / "event.json"
    event_path.write_text(
        json.dumps(
            {
                "repository": {"full_name": "talos-hq/clud"},
                "pull_request": {"head": {"repo": {"full_name": "external-user/clud"}}},
            }
        ),
        encoding="utf-8",
    )
    github_env = tmp_path / "github.env"

    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-fsx3mn2-dyn-talos-hq-6-jit-abc",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "internal",
        "ZCCACHE_CACHE_DIR": str(zccache_mount),
        "GITHUB_EVENT_NAME": "pull_request",
        "GITHUB_REPOSITORY": "talos-hq/clud",
        "GITHUB_EVENT_PATH": str(event_path),
        "GITHUB_ENV": str(github_env),
    }
    contract = forge_env.probe(env, "lint", tmp_path / "temp", tmp_path / "ws")
    assert contract.trust is forge_env.Trust.FORK
    assert contract.cache_mode is forge_env.CacheMode.ACTIONS
    assert contract.cache_root == ""


def test_probe_and_select_trusted_dell_runner_exports_shared_50gb_node_domain(
    tmp_path: Path,
) -> None:
    zccache_mount = tmp_path / "forge-zccache"
    zccache_mount.mkdir()
    github_env = tmp_path / "github.env"
    github_output = tmp_path / "github.out"
    runner_temp = tmp_path / "temp"
    workspace = tmp_path / "ws"
    workspace.mkdir()

    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-fsx3mn2-dyn-talos-hq-6-jit-abc",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "ZCCACHE_CACHE_DIR": str(zccache_mount),
        "SOLDR_CACHE_DIR": str(tmp_path / "soldr"),
        "CARGO_HOME": str(tmp_path / "cargo"),
        "RUSTUP_HOME": str(tmp_path / "rustup"),
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_ENV": str(github_env),
        "GITHUB_OUTPUT": str(github_output),
    }
    contract = forge_env.probe(env, "x86_64-unknown-linux-gnu", runner_temp, workspace)
    assert contract.forge_ci is True
    assert contract.trust is forge_env.Trust.TRUSTED
    assert contract.cache_mode is forge_env.CacheMode.NODE
    expected_root = (
        zccache_mount.resolve() / "clud-host-ci" / "x86_64-unknown-linux-gnu" / "slot-0" / "host-ci"
    )
    assert Path(contract.cache_root) == expected_root
    assert (expected_root / "cache" / "zccache").is_dir()

    exported = _parse_kv(github_env)
    assert exported["FORGE_CACHE_MODE"] == "node"
    assert exported["FORGE_CACHE_ROOT"] == str(expected_root)
    assert exported["ZCCACHE_CACHE_SIZE_BYTES"] == str(forge_env.FORGE_ZCCACHE_MAX_BYTES)
    # probe records FORGE_CACHE_ROOT without clobbering setup-soldr's pre-run env;
    # select switches SOLDR_CACHE_DIR + ZCCACHE_CACHE_DIR after setup-soldr finishes.
    assert "SOLDR_CACHE_DIR" not in exported

    select_env_file = tmp_path / "select.env"
    selected = forge_env.select(
        {
            "FORGE_CACHE_MODE": "node",
            "FORGE_CACHE_ROOT": str(expected_root),
            "GITHUB_ENV": str(select_env_file),
        }
    )
    assert selected == expected_root
    sel_kv = _parse_kv(select_env_file)
    assert sel_kv["SOLDR_CACHE_DIR"] == str(expected_root)
    assert sel_kv["ZCCACHE_CACHE_DIR"] == str(expected_root / "cache" / "zccache")
    assert Path(sel_kv["ZCCACHE_CACHE_DIR"]).is_relative_to(Path(sel_kv["SOLDR_CACHE_DIR"]))
    assert sel_kv["ZCCACHE_CACHE_SIZE_BYTES"] == "53687091200"


def test_select_is_noop_when_not_in_node_cache_mode(tmp_path: Path) -> None:
    select_env_file = tmp_path / "select.env"
    selected = forge_env.select(
        {
            "FORGE_CACHE_MODE": "actions",
            "FORGE_CACHE_ROOT": "",
            "GITHUB_ENV": str(select_env_file),
        }
    )
    assert selected is None
    assert _parse_kv(select_env_file) == {}


def test_dylint_trees_attach_seal_and_reuse_across_runs(tmp_path: Path) -> None:
    zccache_mount = tmp_path / "forge-zccache"
    zccache_mount.mkdir()
    runner_temp_1 = tmp_path / "temp1"
    workspace_1 = tmp_path / "ws1"
    workspace_1.mkdir()

    base_env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-jw22zc3-dyn-talos-hq-1-jit-111",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "ZCCACHE_CACHE_DIR": str(zccache_mount),
        "GITHUB_EVENT_NAME": "push",
    }

    # First run: cold, attach creates symlinks into persistent dylint-trees.
    c1 = forge_env.probe(base_env, "lint", runner_temp_1, workspace_1)
    assert c1.cache_mode is forge_env.CacheMode.NODE
    assert c1.cache_warm is False
    assert forge_env.attach_dylint(runner_temp_1, workspace_1, env=base_env) is True

    libs = workspace_1 / "target" / "dylint" / "libraries"
    tgt = workspace_1 / "target" / "dylint" / "target"
    assert libs.is_symlink()
    assert tgt.is_symlink()
    (libs / "liblint.so").write_bytes(b"elf-dylint")
    (tgt / "rlib.rmeta").write_bytes(b"meta")

    # Release on success seals .warm inventory.
    forge_env.release(runner_temp_1, success=True)

    # Second run on a fresh workspace reuses the warm trees automatically.
    runner_temp_2 = tmp_path / "temp2"
    workspace_2 = tmp_path / "ws2"
    workspace_2.mkdir()
    c2 = forge_env.probe(base_env, "lint", runner_temp_2, workspace_2)
    assert c2.cache_mode is forge_env.CacheMode.NODE
    assert c2.cache_warm is True
    assert (workspace_2 / "target" / "dylint" / "libraries" / "liblint.so").read_bytes() == (
        b"elf-dylint"
    )

    # Failed release does NOT re-seal .warm, so a third run starts cold.
    forge_env.release(runner_temp_2, success=False)
    runner_temp_3 = tmp_path / "temp3"
    workspace_3 = tmp_path / "ws3"
    workspace_3.mkdir()
    c3 = forge_env.probe(base_env, "lint", runner_temp_3, workspace_3)
    assert c3.cache_warm is False


def test_shared_soldr_only_mount_leases_and_reaps_stale_slots(tmp_path: Path) -> None:
    soldr_mount = tmp_path / "forge-soldr"
    soldr_mount.mkdir()
    # Occupy slot-0 with an active lease and slot-1 with a stale lease.
    slot0_lease = soldr_mount / "clud-host-ci" / "lint" / "slot-0" / forge_env.LEASE
    slot0_lease.mkdir(parents=True)
    slot1_lease = soldr_mount / "clud-host-ci" / "lint" / "slot-1" / forge_env.LEASE
    slot1_lease.mkdir(parents=True)
    stale_time = 100.0
    os.utime(slot1_lease, (stale_time, stale_time))

    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-jw22zc3-dyn-talos-hq-3",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "SOLDR_CACHE_DIR": str(soldr_mount),
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_RUN_ID": "42",
        "GITHUB_JOB": "lint",
    }
    runner_temp = tmp_path / "temp"
    workspace = tmp_path / "ws"
    workspace.mkdir()
    contract = forge_env.probe(env, "lint", runner_temp, workspace)
    assert contract.cache_mode is forge_env.CacheMode.NODE
    assert "slot-1" in contract.cache_root

    forge_env.release(runner_temp, success=True)
    assert not slot1_lease.exists()


def test_probe_recovers_safely_on_symlink_cache_root(tmp_path: Path) -> None:
    zccache_mount = tmp_path / "forge-zccache"
    zccache_mount.mkdir()
    bad_domain = zccache_mount / "clud-host-ci" / "lint" / "slot-0" / "host-ci"
    bad_domain.parent.mkdir(parents=True)
    target = tmp_path / "outside"
    target.mkdir()
    bad_domain.symlink_to(target, target_is_directory=True)

    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-fsx3mn2-dyn-talos-hq-1",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "ZCCACHE_CACHE_DIR": str(zccache_mount),
        "GITHUB_EVENT_NAME": "push",
    }
    contract = forge_env.probe(env, "lint", tmp_path / "temp", tmp_path / "ws")
    assert contract.cache_mode is forge_env.CacheMode.ACTIONS
    assert contract.reason.startswith("probe-error:")


def test_probe_relocates_full_node_cache_mounts_to_runner_tool_cache(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """#3174/#3177: when /opt/forge-cache is near ENOSPC, relocate to RUNNER_TOOL_CACHE."""
    full_root = tmp_path / "forge-cache"
    for name in ("zccache", "soldr", "cargo", "rustup", "cook-store-shared"):
        (full_root / name).mkdir(parents=True)
    tool_cache = tmp_path / "toolcache"
    tool_cache.mkdir()
    github_env = tmp_path / "github.env"

    def fake_disk_usage(path: str | os.PathLike[str]) -> _FakeUsage:
        resolved = Path(path).resolve()
        if resolved.is_relative_to(full_root.resolve()):
            return _FakeUsage(total=280 * 1024**3, used=280 * 1024**3, free=130 * 1024**2)
        return _FakeUsage(total=791 * 1024**3, used=589 * 1024**3, free=202 * 1024**3)

    monkeypatch.setattr(shutil, "disk_usage", fake_disk_usage)

    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-fsx3mn2-dyn-talos-hq-5-jit-abc",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "ZCCACHE_CACHE_DIR": str(full_root / "zccache"),
        "SOLDR_CACHE_DIR": str(full_root / "soldr"),
        "CARGO_HOME": str(full_root / "cargo"),
        "RUSTUP_HOME": str(full_root / "rustup"),
        "SETUP_SOLDR_SHARED_COOK_STORE": str(full_root / "cook-store-shared"),
        "RUNNER_TOOL_CACHE": str(tool_cache),
        "GITHUB_EVENT_NAME": "pull_request",
        "GITHUB_ENV": str(github_env),
    }
    contract = forge_env.probe(env, "x86_64-unknown-linux-gnu", tmp_path / "temp", tmp_path / "ws")
    assert contract.cache_mode is forge_env.CacheMode.NODE
    assert Path(contract.cache_root).is_relative_to(tool_cache.resolve())
    assert "toolcache" in contract.reason

    exported = _parse_kv(github_env)
    assert Path(exported["RUSTUP_HOME"]).is_relative_to(tool_cache.resolve())
    assert Path(exported["CARGO_HOME"]).is_relative_to(tool_cache.resolve())
    assert Path(exported["SOLDR_CACHE_DIR"]).is_relative_to(tool_cache.resolve())
    assert Path(exported["ZCCACHE_CACHE_DIR"]).is_relative_to(Path(exported["SOLDR_CACHE_DIR"]))
    assert Path(exported["SETUP_SOLDR_SHARED_COOK_STORE"]).is_relative_to(tool_cache.resolve())
    assert exported["ZCCACHE_CACHE_SIZE_BYTES"] == str(forge_env.FORGE_ZCCACHE_MAX_BYTES)


def test_attach_dylint_respects_cargo_target_dir(tmp_path: Path) -> None:
    zccache_mount = tmp_path / "forge-zccache"
    zccache_mount.mkdir()
    runner_temp = tmp_path / "temp"
    workspace = tmp_path / "ws"
    workspace.mkdir()
    custom_target = tmp_path / "overlay-target"

    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-fsx3mn2-dyn-talos-hq-1",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "ZCCACHE_CACHE_DIR": str(zccache_mount),
        "CARGO_TARGET_DIR": str(custom_target),
        "GITHUB_EVENT_NAME": "push",
    }
    contract = forge_env.probe(env, "lint", runner_temp, workspace)
    assert contract.cache_mode is forge_env.CacheMode.NODE
    assert forge_env.attach_dylint(runner_temp, workspace, env=env) is True
    assert (custom_target / "dylint" / "libraries").is_symlink()
    assert (custom_target / "dylint" / "target").is_symlink()
    assert not (workspace / "target" / "dylint").exists()


def _node_mode(cache_root: str) -> StrMap:
    return StrMap({"FORGE_CACHE_MODE": "node", "FORGE_CACHE_ROOT": cache_root})


def test_select_preserves_shared_host_forge_cache_when_already_active(tmp_path: Path) -> None:
    """When setup-soldr >= #774 already kept /opt/forge-cache/{soldr,zccache}, do not split it."""
    soldr_mount = tmp_path / "forge-cache" / "soldr"
    zccache_mount = tmp_path / "forge-cache" / "zccache"
    soldr_mount.mkdir(parents=True)
    zccache_mount.mkdir(parents=True)
    runner_temp = tmp_path / "temp"
    workspace = tmp_path / "ws"
    workspace.mkdir()

    probe_env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-fsx3mn2-dyn-talos-hq-3-jit-abc",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "SOLDR_CACHE_DIR": str(soldr_mount),
        "ZCCACHE_CACHE_DIR": str(zccache_mount),
        "CARGO_HOME": str(tmp_path / "forge-cache" / "cargo"),
        "FORGE_PERSISTENT_RUSTUP_HOME": str(tmp_path / "forge-cache" / "rustup"),
        "GITHUB_EVENT_NAME": "push",
    }
    contract = forge_env.probe(probe_env, "lint", runner_temp, workspace)
    assert contract.cache_mode is forge_env.CacheMode.NODE
    assert "node-runner-slot" in contract.reason

    # Nothing moves, so the warm soldr daemon must not be stopped (72 s on a Dell).
    assert not forge_env.select_moves_cache({**probe_env, **_node_mode(contract.cache_root)})
    unshared = {"SOLDR_CACHE_DIR": str(tmp_path / "other"), **_node_mode(contract.cache_root)}
    assert forge_env.select_moves_cache(unshared)
    assert not forge_env.select_moves_cache({**unshared, "FORGE_CACHE_MODE": "actions"})

    select_env_file = tmp_path / "select.env"
    selected = forge_env.select(
        {
            "FORGE_NODE_CACHE": "1",
            "FORGE_CACHE_MODE": "node",
            "FORGE_CACHE_ROOT": contract.cache_root,
            "SOLDR_CACHE_DIR": str(soldr_mount),
            "ZCCACHE_CACHE_DIR": str(zccache_mount),
            "GITHUB_ENV": str(select_env_file),
        }
    )
    assert selected == soldr_mount.resolve()
    sel_kv = _parse_kv(select_env_file)
    assert "SOLDR_CACHE_DIR" not in sel_kv
    assert "ZCCACHE_CACHE_DIR" not in sel_kv
    assert sel_kv["ZCCACHE_CACHE_SIZE_BYTES"] == str(forge_env.FORGE_ZCCACHE_MAX_BYTES)


def test_concurrent_jobs_on_shared_zccache_mount_get_distinct_slots_and_preserve_dylint(
    tmp_path: Path,
) -> None:
    """CL-02: two concurrent Lint jobs sharing /opt/forge-cache/zccache never clobber each other."""
    zccache_mount = tmp_path / "opt-forge-cache" / "zccache"
    soldr_mount = tmp_path / "opt-forge-cache" / "soldr"
    zccache_mount.mkdir(parents=True)
    soldr_mount.mkdir(parents=True)

    common = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-fsx3mn2-dyn-talos-hq-jit",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "SOLDR_CACHE_DIR": str(soldr_mount),
        "ZCCACHE_CACHE_DIR": str(zccache_mount),
        "CARGO_HOME": str(tmp_path / "cargo"),
        "RUSTUP_HOME": str(tmp_path / "rustup"),
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_JOB": "lint",
    }
    env_a = {**common, "GITHUB_RUN_ID": "1001"}
    env_b = {**common, "GITHUB_RUN_ID": "1002"}

    temp_a, ws_a = tmp_path / "temp-a", tmp_path / "ws-a"
    temp_b, ws_b = tmp_path / "temp-b", tmp_path / "ws-b"
    ws_a.mkdir()
    ws_b.mkdir()

    c_a = forge_env.probe(env_a, "lint", temp_a, ws_a)
    assert c_a.cache_mode is forge_env.CacheMode.NODE
    assert forge_env.attach_dylint(temp_a, ws_a, env=env_a) is True
    live_lib = ws_a / "target" / "dylint" / "libraries" / "libjob_a.so"
    live_lib.write_bytes(b"live-job-a")

    c_b = forge_env.probe(env_b, "lint", temp_b, ws_b)
    assert c_b.cache_mode is forge_env.CacheMode.NODE
    assert c_b.cache_root != c_a.cache_root, "concurrent jobs must lease distinct slots"
    assert forge_env.attach_dylint(temp_b, ws_b, env=env_b) is True

    # Job B attaching its Dylint trees must NOT delete Job A's live libraries.
    assert live_lib.is_file()
    assert live_lib.read_bytes() == b"live-job-a"

    forge_env.release(temp_a, success=True)
    forge_env.release(temp_b, success=True)


def test_release_refuses_to_remove_lease_owned_by_another_job(tmp_path: Path) -> None:
    """CL-02: release() must not delete a .lease taken over by another owner."""
    soldr_mount = tmp_path / "forge-soldr"
    soldr_mount.mkdir()
    runner_temp = tmp_path / "temp-a"
    ws = tmp_path / "ws-a"
    ws.mkdir()

    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-jw22zc3-dyn-talos-hq-1",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "SOLDR_CACHE_DIR": str(soldr_mount),
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_RUN_ID": "2001",
        "GITHUB_JOB": "lint",
    }
    contract = forge_env.probe(env, "lint", runner_temp, ws)
    assert contract.cache_mode is forge_env.CacheMode.NODE
    slot = Path((runner_temp / forge_env.STATE_FILE).read_text(encoding="utf-8").strip())
    lease_owner = slot / forge_env.LEASE / "owner"
    assert lease_owner.is_file()

    # Simulate stale-lease takeover by a newer job.
    lease_owner.write_text("9999/lint/takeover\n", encoding="utf-8")

    forge_env.release(runner_temp, success=True)
    assert (slot / forge_env.LEASE).is_dir(), "must not remove another owner's active lease"
    assert lease_owner.read_text(encoding="utf-8").strip() == "9999/lint/takeover"


def test_probe_heals_stale_half_extracted_cargo_crates_only(tmp_path: Path) -> None:
    """CL-05: purge stale crate dirs missing .cargo-ok (>120s), keep fresh and valid dirs."""
    zccache_mount = tmp_path / "forge-zccache"
    zccache_mount.mkdir()
    cargo_home = tmp_path / "cargo"
    index_dir = cargo_home / "registry" / "src" / "index.crates.io-abc123"
    corrupt_old = index_dir / "corrupt-old-1.0.0"
    fresh_inflight = index_dir / "inflight-fresh-1.0.0"
    valid_old = index_dir / "valid-old-1.0.0"
    for d in (corrupt_old, fresh_inflight, valid_old):
        d.mkdir(parents=True)
        (d / "Cargo.toml").write_text("[package]\nname='x'\n", encoding="utf-8")
    (valid_old / ".cargo-ok").write_text('{"v":1}', encoding="utf-8")

    old_ts = os.path.getmtime(corrupt_old) - 300
    os.utime(corrupt_old, (old_ts, old_ts))
    os.utime(valid_old, (old_ts, old_ts))

    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-fsx3mn2-dyn-talos-hq-1",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "ZCCACHE_CACHE_DIR": str(zccache_mount),
        "CARGO_HOME": str(cargo_home),
        "GITHUB_EVENT_NAME": "push",
    }
    forge_env.probe(env, "lint", tmp_path / "temp", tmp_path / "ws")

    assert not corrupt_old.exists(), "stale half-extracted crate dir must be purged"
    assert fresh_inflight.is_dir(), "fresh (<120s) crate dir may still be extracting"
    assert valid_old.is_dir(), "valid crate dir with .cargo-ok must be kept"


def test_probe_relocates_cargo_home_when_registry_src_is_unwritable(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """CL-05: relocate CARGO_HOME to RUNNER_TOOL_CACHE if registry/src is unwritable."""
    zccache_mount = tmp_path / "forge-zccache"
    zccache_mount.mkdir()
    cargo_home = tmp_path / "cargo"
    registry_src = cargo_home / "registry" / "src"
    registry_src.mkdir(parents=True)
    tool_cache = tmp_path / "toolcache"
    tool_cache.mkdir()
    github_env = tmp_path / "github.env"

    real_access = os.access

    def fake_access(path: os.PathLike[str] | str, mode: int, **kwargs) -> bool:
        if Path(path).resolve() == registry_src.resolve() and (mode & os.W_OK):
            return False
        return real_access(path, mode, **kwargs)

    monkeypatch.setattr(os, "access", fake_access)

    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-fsx3mn2-dyn-talos-hq-1",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "ZCCACHE_CACHE_DIR": str(zccache_mount),
        "CARGO_HOME": str(cargo_home),
        "RUNNER_TOOL_CACHE": str(tool_cache),
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_ENV": str(github_env),
    }
    forge_env.probe(env, "lint", tmp_path / "temp", tmp_path / "ws")

    exported = _parse_kv(github_env)
    assert Path(exported["CARGO_HOME"]).resolve() == (tool_cache / "clud-cargo").resolve()


@pytest.mark.parametrize("bad_slot", ["..", ".", ".lease", ".warm", "/.lease", "../escape"])
def test_probe_rejects_traversal_and_reserved_slot_names(tmp_path: Path, bad_slot: str) -> None:
    """R2-CL-02a: traversal / dotfile FORGE_SLOT_NAME falls back to a safe slot under root."""
    zccache_mount = tmp_path / "forge-zccache"
    zccache_mount.mkdir()
    runner_temp = tmp_path / "temp"
    ws = tmp_path / "ws"
    ws.mkdir()

    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-fsx3mn2-dyn-talos-hq-1",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "ZCCACHE_CACHE_DIR": str(zccache_mount),
        "FORGE_SLOT_NAME": bad_slot,
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_RUN_ID": "3001",
        "GITHUB_JOB": "lint",
    }
    contract = forge_env.probe(env, "lint", runner_temp, ws)
    assert contract.cache_mode is forge_env.CacheMode.NODE
    root = (zccache_mount / "clud-host-ci" / "lint").resolve()
    slot = Path((runner_temp / forge_env.STATE_FILE).read_text(encoding="utf-8").strip()).resolve()
    assert slot.parent == root, f"slot {slot} escaped cache root {root}"
    assert slot.name == "slot-0"
    assert not (root.parent / forge_env.LEASE).exists()
    assert not (root / forge_env.LEASE).exists()


def test_probe_refuses_to_heal_symlinked_cargo_registry_src(tmp_path: Path) -> None:
    """R2-CL-05a: symlinked $CARGO_HOME/registry/src must be skipped with victim untouched."""
    zccache_mount = tmp_path / "forge-zccache"
    zccache_mount.mkdir()
    victim_index = tmp_path / "victim-root" / "index.crates.io-abc123"
    victim_crate = victim_index / "victim-crate-1.0.0"
    victim_crate.mkdir(parents=True)
    victim_file = victim_crate / "important.txt"
    victim_file.write_text("do not delete", encoding="utf-8")
    old_ts = os.path.getmtime(victim_crate) - 600
    os.utime(victim_crate, (old_ts, old_ts))

    cargo_home = tmp_path / "cargo"
    (cargo_home / "registry").mkdir(parents=True)
    (cargo_home / "registry" / "src").symlink_to(tmp_path / "victim-root", target_is_directory=True)

    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-fsx3mn2-dyn-talos-hq-1",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "ZCCACHE_CACHE_DIR": str(zccache_mount),
        "CARGO_HOME": str(cargo_home),
        "GITHUB_EVENT_NAME": "push",
    }
    forge_env.probe(env, "lint", tmp_path / "temp", tmp_path / "ws")

    assert victim_crate.is_dir(), "symlinked registry/src must not delete victim dir"
    assert victim_file.read_text(encoding="utf-8") == "do not delete"


def test_probe_heals_stale_crate_dir_with_read_only_files_and_subdir(tmp_path: Path) -> None:
    """R2-CL-05b: stale half-extracted crate containing read-only files/dirs is still purged."""
    zccache_mount = tmp_path / "forge-zccache"
    zccache_mount.mkdir()
    cargo_home = tmp_path / "cargo"
    index_dir = cargo_home / "registry" / "src" / "index.crates.io-abc123"
    corrupt_ro = index_dir / "corrupt-ro-1.0.0"
    ro_subdir = corrupt_ro / "src"
    ro_subdir.mkdir(parents=True)
    ro_file = ro_subdir / "lib.rs"
    ro_file.write_text("// partial\n", encoding="utf-8")

    # Make file and parent subdir read-only (0o444 / 0o555) to defeat bare shutil.rmtree.
    ro_file.chmod(0o444)
    ro_subdir.chmod(0o555)
    old_ts = os.path.getmtime(corrupt_ro) - 300
    os.utime(corrupt_ro, (old_ts, old_ts))

    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-fsx3mn2-dyn-talos-hq-1",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "ZCCACHE_CACHE_DIR": str(zccache_mount),
        "CARGO_HOME": str(cargo_home),
        "GITHUB_EVENT_NAME": "push",
    }
    try:
        forge_env.probe(env, "lint", tmp_path / "temp", tmp_path / "ws")
    finally:
        if ro_subdir.exists():
            ro_subdir.chmod(0o755)
        if ro_file.exists():
            ro_file.chmod(0o644)

    assert not corrupt_ro.exists(), "read-only stale crate dir must be purged"


def test_release_rechecks_lease_owner_after_sealing_warm(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """R2-CL-05b: takeover during _seal_dylint_warm must prevent deleting the new owner's lease."""
    soldr_mount = tmp_path / "forge-soldr"
    soldr_mount.mkdir()
    runner_temp = tmp_path / "temp-a"
    ws = tmp_path / "ws-a"
    ws.mkdir()

    env = {
        "RUNNER_ENVIRONMENT": "self-hosted",
        "RUNNER_NAME": "dell-jw22zc3-dyn-talos-hq-1",
        "FORGE_NODE_CACHE": "1",
        "FORGE_NODE_CACHE_TRUST": "trusted",
        "SOLDR_CACHE_DIR": str(soldr_mount),
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_RUN_ID": "2002",
        "GITHUB_JOB": "lint",
    }
    contract = forge_env.probe(env, "lint", runner_temp, ws)
    assert contract.cache_mode is forge_env.CacheMode.NODE
    assert forge_env.attach_dylint(runner_temp, ws, env=env) is True
    slot = Path((runner_temp / forge_env.STATE_FILE).read_text(encoding="utf-8").strip())
    lease_owner = slot / forge_env.LEASE / "owner"

    def takeover_during_seal(sealed_slot: Path) -> None:
        (sealed_slot / forge_env.LEASE / "owner").write_text(
            "9999/lint/mid-seal-takeover\n", encoding="utf-8"
        )

    monkeypatch.setattr(forge_env, "_seal_dylint_warm", takeover_during_seal)
    forge_env.release(runner_temp, success=True)

    assert (slot / forge_env.LEASE).is_dir(), "must not remove lease taken over during warm seal"
    assert lease_owner.read_text(encoding="utf-8").strip() == "9999/lint/mid-seal-takeover"


def test_scrub_registry_cli_and_quarantine_fallback(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """#3291: scrub-registry purges stale half-extracted crates and quarantines stuck dirs."""
    cargo_home = tmp_path / "forge-cargo"
    index_dir = cargo_home / "registry" / "src" / "index.crates.io-def456"
    stale = index_dir / "broken-crate-0.2.0"
    fresh = index_dir / "fresh-crate-0.1.0"
    ok_crate = index_dir / "healthy-crate-1.0.0"
    for d in (stale, fresh, ok_crate):
        d.mkdir(parents=True)
        (d / "Cargo.toml").write_text("[package]\nname='c'\n", encoding="utf-8")
    (ok_crate / ".cargo-ok").write_text("{}", encoding="utf-8")

    old_ts = os.path.getmtime(stale) - 600
    os.utime(stale, (old_ts, old_ts))
    os.utime(ok_crate, (old_ts, old_ts))

    rc = forge_env.main(
        ["scrub-registry", "--cargo-home", str(cargo_home), "--min-age-secs", "300"]
    )
    assert rc == 0
    assert not stale.exists()
    assert fresh.is_dir()
    assert ok_crate.is_dir()

    # If rmtree fails on a stale crate dir, quarantine it by renaming aside.
    stuck = index_dir / "stuck-crate-0.3.0"
    stuck.mkdir()
    os.utime(stuck, (old_ts, old_ts))

    def fail_rmtree(_path: Path) -> None:
        raise PermissionError("owned by another uid")

    monkeypatch.setattr(forge_env, "_rmtree_read_only_tolerant", fail_rmtree)
    assert forge_env.scrub_cargo_registry(cargo_home, min_age_secs=300) is True
    assert not stuck.exists()
    quarantined = [
        p for p in index_dir.iterdir() if p.name.startswith(".stuck-crate-0.3.0.corrupt-")
    ]
    assert len(quarantined) == 1


def test_setup_build_stops_the_daemon_only_when_the_cache_moves() -> None:
    root = Path(__file__).resolve().parents[1]
    action = (root / ".github/actions/setup-build/action.yml").read_text(encoding="utf-8")
    stop = action.index('"${SOLDR_BINARY:-soldr}" daemon stop')
    guard = action.rindex("if ", 0, stop)
    assert "ci.forge_env select-moves-cache" in action[guard:stop]
