"""Tests for the 3-tier macOS CI/release strategy (#3423, fleet policy TEST-006).

Verifies:
1. Tier 1 (Darling on Linux, no Docker/VM) vs Tier 2 (KVM docker-mac-x64) test
   partitioning for `x86_64-apple-darwin` Rust tests.
2. Zero-step GitHub hosted runner provisioning cancellation detection and
   bounded retry before `rollback-public`.
3. End-to-end release hosted macOS acquisition ceiling (<= 2 per release:
   1 consolidated `macos-15` signing/notarization/packaging/attestation job +
   at most 1 post-promotion `macos-15` probe).
4. Timeout floor (`timeout-minutes >= 45`) on every remaining macOS job across
   `ci.yml`, `_run-tests.yml`, `auto-release.yml`, and `installer-check.yml`.
"""

from __future__ import annotations

import json
from pathlib import Path

import pytest
import yaml

from ci import macos_provisioning_retry as retry_mod
from ci import macos_test_tiers as tiers

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / ".github" / "workflows"


def _load_yaml(name: str) -> dict:
    return yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))


# ------------------------------------------------ Tier 1 Darling / Tier 2 KVM --


def test_harness_level_classification_routes_integration_to_tier2_kvm() -> None:
    assert tiers.classify_harness(Path("clud-a1b2c3d4")) is tiers.HarnessKind.PARTITIONED_LIB
    assert tiers.classify_harness(Path("tap-deadbeef")) is tiers.HarnessKind.PARTITIONED_LIB
    assert tiers.classify_harness(Path("integration-12345678")) is tiers.HarnessKind.TIER2_ONLY
    assert tiers.classify_harness(Path("cli-abcdef01")) is tiers.HarnessKind.TIER2_ONLY
    assert tiers.classify_harness(Path("ready-feedface")) is tiers.HarnessKind.TIER2_ONLY


def test_partition_separates_pure_unit_tests_from_darwin_kernel_surface() -> None:
    sample_tests = [
        # Pure Rust unit tests -> Tier 1 Darling
        "args::tests::parses_yolo_flag",
        "command::tests::builds_launch_plan",
        "daemon::wire_prost::tests::daemon_request_line_prost_carries_frame_envelope",
        "daemon::client_compat::tests::compares_versions",
        "provider_catalog::tests::infers_provider_from_wire",
        "platform::unix::crash_report::tests::decodes_mach_exception",
        "platform::unix::config::tests::default_editor_is_open_t",
        "platform::unix::path_norm::tests::normalizes_posix_paths",
        "self_install::tests::plans_install_destination",
        "skills::tests::bundled_skills_parse_yaml",
        # Darwin kernel-surface tests -> Tier 2 KVM
        "platform::unix::remote_shell_tests::request_drop_keepalive_and_expiry_in_a_real_pty_session",
        "platform::unix::process_identity_zombie_tests::rejects_unreaped_zombie",
        "platform::unix::process_scan::tests::lists_running_processes",
        "platform::unix::process_tree::tests::kills_descendant_tree",
        "platform::unix::startup::tests::sigterm_sets_interrupted",
        "platform::unix::console_echo::tests::restores_termios_echo",
        "platform::unix::sync::local_socket::tests::roundtrips_unix_socket",
        "platform::unix::gh_broker::tests::broker_socket_accepts_request",
        "platform::unix::app_dialog::tests::osascript_dialog_prompt",
        "daemon::server::tests::accepts_client_connection",
        "daemon::client_tests::reconnects_over_unix_socket",
        "daemon::http::tests::serves_request",
        "daemon::orphan_census::group_tests::tracks_group_pids",
        "daemon::worker::lifecycle::tests::spawns_and_reaps_worker",
        "alias_link::tests::copy_is_the_last_resort_and_carries_source_mtime",
        "codex_bridge::tests::routes_request",
        "cpu_banner::tests::subtree_includes_self",
        "daemon::process_utils::tests::liveness_probes_find_a_live_process",
        "daemon::rp_broker::tests::accepts_client",
        "sync::tests::roundtrips_local_socket",
        "gh_broker::client::tests::connects_to_broker_socket",
        "wedge_watchdog::tests::kills_hung_child",
        "block_bad_cmd_self_kill_tests::sends_signal_to_self",
        "selector::tests::drives_raw_terminal",
        "some_module::tests::verifies_codesign_signature",
        "some_module::tests::starts_launchd_service",
        "some_module::tests::watches_kqueue_events",
        # External host CLI tools (git / Python 3) -> Tier 3 native macos-arm
        "block_bad_cmd::block_bad_cmd_stale_upstream::tests::detects_behind",
        "daemon::gc_service::extern_repo::tests::bare_repo_is_spared",
        "clud_hooks_run::clud_hooks_run_tests::runs_python_hook",
    ]
    result = tiers.partition_tests("clud", sample_tests)

    # Disjoint and complete 3-way partition.
    t1, t2, t3 = set(result.tier1), set(result.tier2), set(result.tier3_host_tools)
    assert t1 | t2 | t3 == set(sample_tests)
    assert not (t1 & t2)
    assert not (t1 & t3)
    assert not (t2 & t3)

    # Pure unit tests stay in Tier 1 Darling.
    expected_tier1 = {
        "args::tests::parses_yolo_flag",
        "command::tests::builds_launch_plan",
        "daemon::wire_prost::tests::daemon_request_line_prost_carries_frame_envelope",
        "daemon::client_compat::tests::compares_versions",
        "provider_catalog::tests::infers_provider_from_wire",
        "platform::unix::crash_report::tests::decodes_mach_exception",
        "platform::unix::config::tests::default_editor_is_open_t",
        "platform::unix::path_norm::tests::normalizes_posix_paths",
        "self_install::tests::plans_install_destination",
        "skills::tests::bundled_skills_parse_yaml",
    }
    expected_tier3 = {
        "block_bad_cmd::block_bad_cmd_stale_upstream::tests::detects_behind",
        "daemon::gc_service::extern_repo::tests::bare_repo_is_spared",
        "clud_hooks_run::clud_hooks_run_tests::runs_python_hook",
    }
    assert t1 == expected_tier1
    assert t3 == expected_tier3
    assert t2 == set(sample_tests) - expected_tier1 - expected_tier3
    # Every deferred Tier 2 / Tier 3 test carries a documented reason.
    for name in t2 | t3:
        assert result.reasons[name], name


def test_tier2_only_harness_routes_all_tests_to_tier2() -> None:
    tests = ["pty::pty_pump::echoes", "signals::ctrlc::handles_sigterm"]
    result = tiers.partition_tests("integration", tests)
    assert result.tier1 == ()
    assert set(result.tier2) == set(tests)


def test_darling_argv_enforces_single_threaded_exact_execution() -> None:
    argv = tiers.darling_test_argv(
        "darling", Path("/bundle/tests/clud-1234"), ("args::a", "command::b")
    )
    assert argv[:3] == ["darling", "shell", "/bundle/tests/clud-1234"]
    assert "--test-threads=1" in argv
    assert "--exact" in argv
    assert "args::a" in argv
    assert "command::b" in argv


def test_darling_env_places_home_and_uncreated_prefix_in_root(tmp_path: Path) -> None:
    env = tiers.darling_env({"PATH": "/usr/bin", "USER": "ci"}, tmp_path)
    assert env["HOME"] == str(tmp_path / "home")
    assert (tmp_path / "home").is_dir()
    assert env["TMPDIR"] == "/tmp"
    assert env["DPREFIX"] == str(tmp_path / "dprefix")
    # DPREFIX must remain uncreated so Darling's checkPrefixDir() runs setupPrefix().
    assert not (tmp_path / "dprefix").exists()
    assert env["CLUD_DARLING_TIER1"] == "1"
    assert env["RUST_BACKTRACE"] == "1"


def test_darling_base_never_uses_dev_shm() -> None:
    base = tiers._pick_darling_base()
    assert base.as_posix() != "/dev/shm"
    assert not base.as_posix().startswith("/dev/shm/")


def test_darling_guest_path_prefixes_volumes_system_root(tmp_path: Path) -> None:
    harness = tmp_path / "clud-1234"
    guest = tiers.darling_guest_path(harness)
    assert guest.as_posix().startswith("/Volumes/SystemRoot/")
    assert guest.as_posix().endswith("/clud-1234")


def test_darling_container_fault_classifier_never_retries_real_test_failures() -> None:
    assert not tiers._is_darling_container_fault(0, "")
    assert tiers._is_darling_container_fault(1, "")
    assert tiers._is_darling_container_fault(
        134, "Failed to allocate stack of 65536 bytes: 17 (File exists)"
    )
    # Real libtest failure prints `test result: FAILED.` and must NOT be retried.
    assert not tiers._is_darling_container_fault(
        101, "test foo::bar ... FAILED\ntest result: FAILED. 0 passed; 1 failed\n"
    )
    assert tiers.DARLING_RECYCLE_EVERY_BATCHES <= 40


def test_batch_exact_filters_splits_large_lists_without_dropping_tests() -> None:
    names = tuple(f"module_{i}::sub::test_case_name_{i:04d}" for i in range(400))
    batches = tiers.batch_exact_filters(names, max_chars=500)
    assert len(batches) > 1
    assert [name for batch in batches for name in batch] == list(names)
    for batch in batches:
        assert sum(len(n) + 1 for n in batch) <= 500 or len(batch) == 1


def test_kvm_tier2_prepare_and_verify_roundtrip(tmp_path: Path) -> None:
    bundle = tmp_path / "bundle"
    bin_dir = bundle / "target" / "debug"
    tests_dir = bundle / "tests"
    bin_dir.mkdir(parents=True)
    tests_dir.mkdir(parents=True)
    for name in ("clud", "mock-agent", "daemon-stub", "clud-ctrlc-probe", "tap"):
        (bin_dir / name).write_bytes(b"\xcf\xfa\xed\xfe" + b"\0" * 32)
    (tests_dir / "clud-1111").write_bytes(b"\xcf\xfa\xed\xfe" + b"\0" * 32)
    (tests_dir / "integration-2222").write_bytes(b"\xcf\xfa\xed\xfe" + b"\0" * 32)
    (bundle / "manifest.json").write_text(
        json.dumps(
            {
                "target": "x86_64-apple-darwin",
                "profile": "dev",
                "profile_dir": "debug",
                "binaries": ["clud", "mock-agent", "daemon-stub", "clud-ctrlc-probe", "tap"],
                "harnesses": ["clud-1111", "integration-2222"],
                "wheels": [],
            }
        ),
        encoding="utf-8",
    )

    share_dir = tmp_path / "share"
    script_out = tmp_path / "guest.sh"
    gh_out = tmp_path / "gh_out"
    tiers.prepare_kvm_tier2(bundle, share_dir, script_out, gh_out)

    assert (share_dir / "clud").is_file()
    assert (share_dir / "integration-2222").is_file()
    assert (share_dir / "tier2-patterns.txt").is_file()
    script = script_out.read_text(encoding="utf-8")
    assert "uname -m" in script
    assert "--version" in script
    assert "--help" in script
    assert "tier2-patterns.txt" in script
    assert "CARGO_TARGET_DIR=/tmp/work/target" in script
    assert "CLUD_TEST_BLOCK_BAD_CMD_BINARY=" in script
    assert "clud-block-bad-cmd" in script
    assert "/tmp/work/target/debug/deps/integration-2222" in script
    assert "run_batch_list" in script
    assert 'rm -f "/tmp/work/target/debug/deps/integration-2222"' in script
    assert 'rm -f "/tmp/work/target/debug/deps/clud-1111"' in script
    assert "CLUD_TEST_SECRET_STORE_DIR=/tmp/work/secret-store" in script
    assert "pmset -a sleep 0 displaysleep 0 disksleep 0" in script
    assert 'caffeinate -dimsu -w "$$"' in script
    assert "[kvm]" in script
    assert "script<<" in gh_out.read_text(encoding="utf-8")

    # Verify collected results: happy path archives logs too
    collected = tmp_path / "collected"
    collected.mkdir()
    logs_dir = tmp_path / "logs"
    (collected / "summary.txt").write_text(
        "\n".join(f"{name}=pass" for name in tiers.KVM_REQUIRED_CHECKS) + "\n",
        encoding="utf-8",
    )
    (collected / "clud-1111.log").write_text(
        "test result: ok. 5 passed; 0 failed; 0 ignored\n",
        encoding="utf-8",
    )
    tiers.verify_kvm_tier2(collected, guest_exit_code=0, logs_dir=logs_dir)
    assert (logs_dir / "macos-kvm" / "summary.txt").is_file()
    assert (logs_dir / "macos-kvm" / "clud-1111.log").is_file()

    # Verify rejects failed check AND archives + prints failing test diagnostics
    (collected / "summary.txt").write_text(
        "arch=pass\nfetch_clud=pass\nversion=fail:bad\nhelp=pass\ntier2_tests=fail:1\n",
        encoding="utf-8",
    )
    (collected / "integration-2222-pty.log").write_text(
        "test pty::pty_pump::echoes ... FAILED\nfailures:\n    pty::pty_pump::echoes\n"
        "test result: FAILED. 0 passed; 1 failed\n",
        encoding="utf-8",
    )
    with pytest.raises(RuntimeError, match="version"):
        tiers.verify_kvm_tier2(collected, guest_exit_code=1, logs_dir=logs_dir)
    assert (logs_dir / "macos-kvm" / "integration-2222-pty.log").is_file()


# ---------------------------------- Zero-step provisioning cancellation retry --


def test_zero_step_provisioning_cancellation_is_detected_precisely() -> None:
    cancelled_zero_step = {
        "id": 158884200627,
        "name": "Verify promoted public bytes / Public released native install on macos-15",
        "conclusion": "cancelled",
        "runner_name": "",
        "steps": [],
    }
    annotations = [
        {
            "annotation_level": "failure",
            "message": (
                "The job was not acquired by Runner of type hosted even after multiple attempts"
            ),
        }
    ]
    messages = retry_mod.parse_annotations(json.dumps(annotations).encode())
    assert retry_mod.is_zero_step_provisioning_cancellation(
        retry_mod.parse_job(cancelled_zero_step)
    )
    assert retry_mod.is_zero_step_provisioning_cancellation(
        retry_mod.parse_job(cancelled_zero_step), messages
    )

    # A job that actually started on a runner and failed a step is NEVER a provisioning error.
    real_failure = {
        "id": 200,
        "name": "Verify promoted public bytes / Public released native install on macos-15",
        "conclusion": "failure",
        "runner_name": "GitHub Actions 14",
        "steps": [{"name": "Fetch anonymous HTTPS catalog", "conclusion": "failure"}],
    }
    assert not retry_mod.is_zero_step_provisioning_cancellation(retry_mod.parse_job(real_failure))

    # A job cancelled mid-execution (with runner_name or steps) is NOT a zero-step acquisition fail.
    mid_run_cancel = {
        "id": 201,
        "name": "Verify promoted public bytes / Public released native install on macos-15",
        "conclusion": "cancelled",
        "runner_name": "GitHub Actions 14",
        "steps": [{"name": "Checkout", "conclusion": "success"}],
    }
    assert not retry_mod.is_zero_step_provisioning_cancellation(retry_mod.parse_job(mid_run_cancel))


def _classify(jobs: list[dict], **kwargs) -> retry_mod.ProvisioningDiagnosis:
    raw = json.dumps({"jobs": jobs}).encode()
    return retry_mod.classify_jobs(retry_mod.parse_jobs(raw), **kwargs)


def test_classify_jobs_and_bounded_retry_never_excuse_real_failures() -> None:
    scope = "Verify promoted public bytes"
    prov_job = {
        "id": 1,
        "name": f"{scope} / Public released native install on macos-15",
        "conclusion": "cancelled",
        "runner_name": "",
        "steps": [],
    }
    green_job = {
        "id": 2,
        "name": f"{scope} / Public released native install on ubuntu-24.04",
        "conclusion": "success",
        "runner_name": "GitHub Actions 2",
        "steps": [{"name": "Run", "conclusion": "success"}],
    }
    real_fail = {
        "id": 3,
        "name": f"{scope} / Public released native install on windows-2025",
        "conclusion": "failure",
        "runner_name": "GitHub Actions 3",
        "steps": [{"name": "Run", "conclusion": "failure"}],
    }

    # Provisioning-only cancellation -> retry eligible while under bound.
    diag = _classify([prov_job, green_job], scope_prefix=scope)
    assert diag.retry_eligible
    assert len(diag.provisioning_cancellations) == 1
    assert diag.real_failures == ()

    first = retry_mod.decide_retry(diag, attempt=1, max_attempts=2)
    assert first.should_retry
    assert not first.should_rollback

    exhausted = retry_mod.decide_retry(diag, attempt=2, max_attempts=2)
    assert not exhausted.should_retry
    assert exhausted.should_rollback

    # Mixed (1 provisioning + 1 real failure) -> NEVER retry; rollback immediately!
    mixed = _classify([prov_job, real_fail, green_job], scope_prefix=scope)
    assert not mixed.retry_eligible
    assert len(mixed.real_failures) == 1
    mixed_decision = retry_mod.decide_retry(mixed, attempt=1, max_attempts=2)
    assert not mixed_decision.should_retry
    assert mixed_decision.should_rollback

    # No failed jobs found (e.g. skipped matrix) -> fail closed, do not excuse rollback.
    empty = _classify([green_job], scope_prefix=scope)
    assert not empty.retry_eligible


def test_provisioning_gate_cli_semantics() -> None:
    assert (
        retry_mod.main(
            [
                "gate",
                "--initial-result",
                "success",
                "--retry-eligible",
                "false",
                "--retry-result",
                "skipped",
            ]
        )
        == 0
    )
    assert (
        retry_mod.main(
            [
                "gate",
                "--initial-result",
                "failure",
                "--retry-eligible",
                "true",
                "--retry-result",
                "success",
            ]
        )
        == 0
    )
    assert (
        retry_mod.main(
            [
                "gate",
                "--initial-result",
                "failure",
                "--retry-eligible",
                "true",
                "--retry-result",
                "failure",
            ]
        )
        == 1
    )
    assert (
        retry_mod.main(
            [
                "gate",
                "--initial-result",
                "failure",
                "--retry-eligible",
                "false",
                "--retry-result",
                "skipped",
            ]
        )
        == 1
    )


# ------------------------------------ Workflow consolidation & timeout floor --


def _release_direct_macos_jobs(release: dict) -> list[str]:
    found: list[str] = []
    for job_id, job in release["jobs"].items():
        runs_on = str(job.get("runs-on", ""))
        if "macos-" not in runs_on:
            continue
        matrix = job.get("strategy", {}).get("matrix", {})
        if isinstance(matrix, dict) and "include" in matrix:
            found.extend(
                f"auto-release:{job_id}:{row.get('runs-on', runs_on)}"
                for row in matrix["include"]
                if "macos-" in str(row.get("runs-on", runs_on))
            )
        elif isinstance(matrix, dict) and "artifact" in matrix:
            found.extend(f"auto-release:{job_id}:{art}" for art in matrix["artifact"])
        else:
            found.append(f"auto-release:{job_id}:{runs_on}")
    return found


def _ci_macos_jobs(skip_hosted_macos: bool) -> list[str]:
    ci_doc = _load_yaml("ci.yml")
    found: list[str] = []
    for job_id, job in ci_doc["jobs"].items():
        if job_id == "test-macos-arm" and skip_hosted_macos:
            continue
        runner = str(job.get("with", {}).get("runs-on", "")) or str(job.get("runs-on", ""))
        if "macos-" in runner:
            found.append(f"ci:{job_id}:{runner}")
    return found


def _installer_macos_jobs(mode: str) -> list[str]:
    from ci.installer_plan import (
        InstallerPlanInput,
        compute_installer_plan,
        parse_installer_mode,
    )

    installer = _load_yaml("installer-check.yml")
    plan = compute_installer_plan(
        InstallerPlanInput(
            event_name="workflow_call",
            mode=parse_installer_mode(mode),
            release_tag="v2.0.0",
            pr_labels="",
            pr_head_sha="",
            pr_head_repo="",
            github_sha="a" * 40,
            github_repository="talos-hq/clud",
        )
    )
    plan_fields = {
        "public-host": plan.run_public_lanes,
        "public-host-macos": plan.run_public_macos,
    }
    found: list[str] = []
    for job_id, job in installer["jobs"].items():
        if not job_id.startswith("public-"):
            continue
        if job_id in plan_fields and not plan_fields[job_id]:
            continue
        runs_on = str(job.get("runs-on", ""))
        if "macos-" in runs_on:
            found.append(f"installer-check({mode}):{job_id}:{runs_on}")
        elif "matrix.runner" in runs_on:
            for row in job.get("strategy", {}).get("matrix", {}).get("include", []):
                if "macos-" in str(row.get("runner", "")):
                    found.append(f"installer-check({mode}):{job_id}:{row['runner']}")
    return found


def _count_normal_release_hosted_macos_jobs() -> list[str]:
    """Enumerate hosted macos-* acquisitions on the normal auto-release.yml path."""
    release = _load_yaml("auto-release.yml")
    skip_hosted_macos = bool(
        release["jobs"]["full-ci-gate"].get("with", {}).get("skip_hosted_macos", False)
    )
    return [
        *_release_direct_macos_jobs(release),
        *_ci_macos_jobs(skip_hosted_macos),
        *_installer_macos_jobs("candidate"),
        *_installer_macos_jobs("released"),
    ]


def test_auto_release_acquires_at_most_two_hosted_macos_vms_end_to_end() -> None:
    """TEST-006 / #3423: 18 hosted macOS VM acquisitions -> <= 2 per release."""
    acquisitions = _count_normal_release_hosted_macos_jobs()
    assert len(acquisitions) <= 2, f"expected <= 2 hosted macOS acquisitions, got {acquisitions}"
    assert any("auto-release:macos-release-attest" in item for item in acquisitions), acquisitions
    assert any("installer-check(released):public-host-macos" in item for item in acquisitions), (
        acquisitions
    )
    assert not any("macos-15-intel" in item for item in acquisitions), acquisitions


def test_every_remaining_macos_job_has_timeout_at_least_45_minutes() -> None:
    """Every remaining macOS job sets explicit timeout-minutes >= 45 (45-90m)."""
    # auto-release.yml consolidated job must be 90m
    release = _load_yaml("auto-release.yml")
    attest = release["jobs"]["macos-release-attest"]
    assert attest["runs-on"] == "macos-15"
    assert attest["timeout-minutes"] == 90

    # installer-check.yml: every job touching macOS has timeout-minutes >= 45
    installer = _load_yaml("installer-check.yml")
    for job_id in ("candidate-host", "candidate-dsh", "public-host", "public-host-macos"):
        job = installer["jobs"][job_id]
        timeout = job.get("timeout-minutes")
        assert isinstance(timeout, int), (job_id, timeout)
        assert timeout >= 45, (job_id, timeout)

    # _run-tests.yml: macOS suites (darling-unit, kvm-kernel, native apple-darwin) >= 45m
    from ci.run_tests_plan import TestSuite, compute_timeout_minutes

    run_tests_text = (WORKFLOWS / "_run-tests.yml").read_text(encoding="utf-8")
    assert "timeout-minutes: ${{ inputs.timeout-minutes }}" in run_tests_text
    assert compute_timeout_minutes("x86_64-apple-darwin", TestSuite.KVM_KERNEL) == 60
    assert compute_timeout_minutes("x86_64-apple-darwin", TestSuite.DARLING_UNIT) == 45
    assert compute_timeout_minutes("aarch64-apple-darwin", TestSuite.UNIT) == 60
    assert compute_timeout_minutes("aarch64-apple-darwin", TestSuite.INTEGRATION) == 60


def test_ci_wires_tier1_darling_and_tier2_kvm_for_macos_x64_without_hosted_macos() -> None:
    ci_doc = _load_yaml("ci.yml")
    job = ci_doc["jobs"]["test-macos-x64"]
    assert job["with"]["runs-on"] == "ubuntu-24.04"
    suites = [row["suite"] for row in job["strategy"]["matrix"]["include"]]
    assert suites == ["darling-unit", "kvm-kernel"]

    run_tests_text = (WORKFLOWS / "_run-tests.yml").read_text(encoding="utf-8")
    assert "ci.macos_test_tiers run-darling" in run_tests_text
    assert "ci.macos_test_tiers prepare-kvm" in run_tests_text
    assert "ci.macos_test_tiers verify-kvm" in run_tests_text
    assert "debs_20260608.zip" in run_tests_text
    assert tiers.DARLING_DEBS_SHA256 in run_tests_text
    assert "zackees/docker-mac-x64@" in run_tests_text
    run_tests_doc = _load_yaml("_run-tests.yml")
    steps_by_id = {
        step["id"]: step for step in run_tests_doc["jobs"]["test"]["steps"] if "id" in step
    }
    assert "always()" in str(steps_by_id["kvm_verify"].get("if", ""))
    assert not steps_by_id["macos_kvm"].get("continue-on-error")


def test_auto_release_retries_zero_step_provisioning_before_rollback() -> None:
    release = _load_yaml("auto-release.yml")
    jobs = release["jobs"]
    assert "check-published-installer-provisioning" in jobs
    assert "retry-published-installer" in jobs
    gate = jobs["released-acceptance-gate"]
    assert "verify-published-installer" in gate["needs"]
    assert "check-published-installer-provisioning" in gate["needs"]
    assert "retry-published-installer" in gate["needs"]
    check_text = yaml.safe_dump(jobs["check-published-installer-provisioning"])
    assert "ci.macos_provisioning_retry inspect" in check_text
    gate_text = yaml.safe_dump(gate)
    assert "ci.macos_provisioning_retry gate" in gate_text
    retry_job = jobs["retry-published-installer"]
    assert "allow_retry_published_installer" in str(retry_job.get("if", ""))
    assert retry_job["uses"] == "./.github/workflows/installer-check.yml"


def test_hosted_macos_arm_runs_only_on_ci_macos_pr_or_nightly_or_non_release_dispatch() -> None:
    from ci.ci_matrix import resolve_hosted_macos_arm

    # Regular PRs (even full / workflow / platform/unix changes) use Darling + KVM on Linux.
    assert not resolve_hosted_macos_arm("pull_request", "")
    assert not resolve_hosted_macos_arm("pull_request", "ci-full")
    assert not resolve_hosted_macos_arm("pull_request", "ci-windows")
    # Explicit ci-macos opt-in PR keeps hosted macos-15.
    assert resolve_hosted_macos_arm("pull_request", "ci-macos")
    assert resolve_hosted_macos_arm("pull_request", "ci-macos,ci-full")
    assert not resolve_hosted_macos_arm("pull_request", "ci-macos", skip_hosted_macos=True)
    # Nightly schedule & manual dispatch run hosted macos-15 unless skip_hosted_macos=True.
    assert resolve_hosted_macos_arm("schedule", "")
    assert resolve_hosted_macos_arm("workflow_dispatch", "")
    assert not resolve_hosted_macos_arm("workflow_dispatch", "", skip_hosted_macos=True)
    # Push / merge_group never acquire hosted macos-15.
    assert not resolve_hosted_macos_arm("push", "")
    assert not resolve_hosted_macos_arm("merge_group", "")


def test_no_runner_also_fails_the_coverage_aggregate() -> None:
    """Run 52966812366 reports an abandoned runner and its dependent coverage check."""
    scope = "Verify promoted public bytes"
    parent = f"{scope} on all host platforms and guests"
    mac = {
        "id": 1,
        "name": f"{parent} / Public released native install on macos-15",
        "conclusion": "cancelled",
        "runner_name": "",
        "steps": [],
    }
    coverage = {
        "name": f"{parent} / Installer acceptance aggregate",
        "runner_name": "GitHub Actions 2",
        "conclusion": "failure",
        "steps": [{"name": "Reject missing, skipped, or failed coverage", "conclusion": "failure"}],
    }
    for jobs in ([coverage, mac], [mac, coverage]):
        diag = _classify(jobs, scope_prefix=scope)
        assert retry_mod.decide_retry(diag, attempt=1).should_retry
        assert retry_mod.decide_retry(diag, attempt=2).should_rollback

    unrelated = {**mac, "name": f"{scope} elsewhere / Public released native install on macos-15"}
    failure = {**coverage, "steps": [{"name": "Download evidence", "conclusion": "failure"}]}
    started = {**mac, "runner_name": "hosted"}
    for jobs in (
        [coverage],
        [coverage, unrelated],
        [coverage, started],
        [mac, failure],
        [mac, coverage, failure],
    ):
        assert retry_mod.decide_retry(
            _classify(jobs, scope_prefix=scope), attempt=1
        ).should_rollback
