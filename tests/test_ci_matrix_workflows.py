"""Workflow wiring, routing, and cache-policy tests split from test_ci_matrix.py."""

from __future__ import annotations

import json
import os
import shutil
from pathlib import Path
from textwrap import dedent

import pytest
import tomllib
import yaml

from ci import process
from ci.ci_types import StrMap
from ci.platforms import IS_LINUX
from clud import _env
from tests.test_ci_matrix import (
    BUILD_YML,
    CI_YML,
    _ci_jobs,
    _job_block,
)


def test_run_tests_timeout_gives_ubuntu_fallback_integration_and_harness_45_minutes() -> None:
    """When Dell pool-select falls back to ubuntu-24.04, unsharded Linux integration
    and harness still need the 45-minute budget (4-vCPU ubuntu-24.04 hit 56% at 20m)."""
    from ci.run_tests_plan import compute_timeout_minutes, parse_test_suite

    run_tests = CI_YML.with_name("_run-tests.yml").read_text(encoding="utf-8")
    assert "timeout-minutes: ${{ inputs.timeout-minutes }}" in run_tests

    def eval_timeout(*, runner_labels: str, target: str, suite: str) -> int:
        return compute_timeout_minutes(
            target,
            parse_test_suite(suite),
            has_runner_labels=bool(runner_labels),
        )

    assert (
        eval_timeout(
            runner_labels='["self-hosted","linux","x64"]',
            target="x86_64-unknown-linux-gnu",
            suite="integration",
        )
        == 45
    )
    assert (
        eval_timeout(
            runner_labels='"ubuntu-24.04"',
            target="x86_64-unknown-linux-gnu",
            suite="integration",
        )
        == 45
    )
    assert (
        eval_timeout(
            runner_labels='"ubuntu-24.04"',
            target="x86_64-unknown-linux-gnu",
            suite="harness",
        )
        == 45
    )
    assert (
        eval_timeout(
            runner_labels="",
            target="x86_64-apple-darwin",
            suite="integration",
        )
        == 60
    )
    assert (
        eval_timeout(
            runner_labels='"ubuntu-24.04"',
            target="x86_64-apple-darwin",
            suite="darling-unit",
        )
        == 45
    )
    assert (
        eval_timeout(
            runner_labels='"ubuntu-24.04"',
            target="x86_64-apple-darwin",
            suite="kvm-kernel",
        )
        == 60
    )
    assert (
        eval_timeout(
            runner_labels="",
            target="x86_64-pc-windows-msvc",
            suite="integration",
        )
        == 45
    )
    assert (
        eval_timeout(
            runner_labels="",
            target="x86_64-pc-windows-msvc",
            suite="unit",
        )
        == 45
    )
    assert (
        eval_timeout(
            runner_labels="",
            target="aarch64-pc-windows-msvc",
            suite="unit",
        )
        == 45
    )
    assert (
        eval_timeout(
            runner_labels="",
            target="aarch64-pc-windows-msvc",
            suite="integration",
        )
        == 60
    )
    assert (
        eval_timeout(
            runner_labels="",
            target="aarch64-unknown-linux-gnu",
            suite="unit",
        )
        == 45
    )
    assert (
        eval_timeout(
            runner_labels="",
            target="aarch64-unknown-linux-gnu",
            suite="integration",
        )
        == 45
    )
    assert (
        eval_timeout(
            runner_labels="",
            target="x86_64-unknown-linux-gnu",
            suite="unit",
        )
        == 20
    )


def test_linux_x64_unit_shards_require_the_bundle_producer_to_pass() -> None:
    from ci.ci_plan import (
        CiMode,
        CiPlanInput,
        compute_ci_plan,
        evaluate_post_linux_build_gate,
        evaluate_pre_build_gate,
    )
    from ci.workflow_plan_dsl import parse_needs, serialize_typed_plan

    jobs = _ci_jobs()
    assert jobs["test-linux-x64-unit"]["needs"] == "post-linux-build-gate"
    assert "build-linux-x64" in jobs["post-linux-build-gate"]["needs"]
    static_json = serialize_typed_plan(
        compute_ci_plan(
            CiPlanInput(
                mode=CiMode.MINIMAL,
                event_name="pull_request",
                ref="refs/pull/1/merge",
                candidate_sha="",
                source_ref="a" * 40,
                pool_eligible=False,
                dell_pool=False,
                dylints_changed=False,
                skip_lint=False,
                reuse=False,
                run_linux_integration=False,
                run_linux_harness=False,
                run_hosted_macos_arm=False,
            )
        )
    )
    pre_build_json = serialize_typed_plan(
        evaluate_pre_build_gate(
            parse_needs(
                {
                    "static": {"result": "success", "outputs": {"plan": static_json}},
                    "cache-maint": {"result": "skipped", "outputs": {}},
                    "pool-builds": {"result": "skipped", "outputs": {}},
                }
            ),
            forge_pool_labels="",
        )
    )
    assert evaluate_post_linux_build_gate(
        parse_needs(
            {
                "static": {"result": "success", "outputs": {"plan": static_json}},
                "pre-build-gate": {"result": "success", "outputs": {"plan": pre_build_json}},
                "build-linux-x64": {"result": "success", "outputs": {}},
            }
        )
    ).allow_unit
    assert not evaluate_post_linux_build_gate(
        parse_needs(
            {
                "static": {"result": "success", "outputs": {"plan": static_json}},
                "pre-build-gate": {"result": "success", "outputs": {"plan": pre_build_json}},
                "build-linux-x64": {"result": "failure", "outputs": {}},
            }
        )
    ).allow_unit


def test_dell_linux_build_uses_local_packages_instead_of_a_remote_venv() -> None:
    build = BUILD_YML.read_text(encoding="utf-8")
    assert "local-uv-cache: ${{ fromJSON(steps.plan.outputs.plan).setup_local_uv_cache }}" in build
    setup = (CI_YML.parent.parent / "actions" / "setup-build" / "action.yml").read_text(
        encoding="utf-8"
    )
    assert 'cache_dir="$tool_cache/clud-uv/$GITHUB_REPOSITORY_ID"' in setup
    assert 'printf \'UV_CACHE_DIR=%s\\n\' "$cache_dir" >> "$GITHUB_ENV"' in setup
    for step in ("Restore venv", "Save venv"):
        block = setup.split(f"- name: {step}\n", 1)[1].split("\n    - name:", 1)[0]
        assert "steps.local-uv-cache.outputs.enabled != 'true'" in block


def test_only_dell_linux_compiles_opt_in_to_a_local_cook_peer() -> None:
    build = BUILD_YML.read_text(encoding="utf-8")
    assert (
        "local-cook-peer: ${{ fromJSON(steps.plan.outputs.plan).setup_local_cook_peer }}" in build
    )
    assert (
        "cook-all-targets: ${{ fromJSON(steps.plan.outputs.plan).setup_cook_all_targets }}" in build
    )
    setup = (CI_YML.parent.parent / "actions" / "setup-build" / "action.yml").read_text(
        encoding="utf-8"
    )
    assert "persistent-cook-peer-root: ${{ steps.local-cook-peer.outputs.root }}" in setup


def test_forge_env_node_cache_domain_is_wired_into_lint_and_builds() -> None:
    """#3177/#3415/#3420: lint delegates setup-soldr + probe/select to setup-build."""
    ci_text = CI_YML.read_text(encoding="utf-8")
    lint_job = _job_block(ci_text, "lint")
    assert "uses: ./.github/actions/setup-build" in lint_job
    assert "uses: forge-ci/setup-soldr@" not in lint_job
    assert "actions/setup-python" not in lint_job
    assert 'sync-python: "false"' in lint_job
    assert "uv run --no-project --python 3.13 python -m ci.forge_env attach-dylint" in lint_job
    assert "uv run --no-project --python 3.13 python -m ci.forge_env release" in lint_job
    assert (
        lint_job.index("uses: ./.github/actions/setup-build")
        < lint_job.index("uv run --no-project --python 3.13 python -m ci.forge_env attach-dylint")
        < lint_job.index("soldr lint rust --check --cross-dylint")
        < lint_job.index("uv run --no-project --python 3.13 python -m ci.forge_env release")
    )
    assert 'CARGO_INCREMENTAL: "0"' in lint_job
    # #3482 B4: keep dev/test debug settings in manifests, not workflow-only
    # CARGO_PROFILE_* env vars that soldr hashes into verdict and Dylint keys.

    ci_doc = yaml.safe_load(ci_text)
    for job_name in ("lint", "dylint-crates"):
        job_env = ci_doc["jobs"][job_name].get("env") or {}
        assert "CARGO_PROFILE_DEV_DEBUG" not in job_env, job_name
        assert "CARGO_PROFILE_TEST_DEBUG" not in job_env, job_name

    setup = (CI_YML.parent.parent / "actions" / "setup-build" / "action.yml").read_text(
        encoding="utf-8"
    )
    assert "-m ci.forge_env probe" in setup
    assert "-m ci.forge_env select" in setup
    assert "if: inputs.cook != 'true'" in setup
    assert (
        setup.index("-m ci.forge_env probe")
        < setup.index("uses: forge-ci/setup-soldr@")
        < setup.index("-m ci.forge_env select")
        < setup.index("- name: Prepare cross toolchain")
    )

    build_text = BUILD_YML.read_text(encoding="utf-8")
    assert "-m ci.forge_env release" in build_text
    build_env = yaml.safe_load(build_text)["jobs"]["build"].get("env") or {}
    assert "CARGO_PROFILE_DEV_DEBUG" not in build_env
    assert "CARGO_PROFILE_TEST_DEBUG" not in build_env


def test_excluded_manifests_own_lean_dev_and_test_profiles() -> None:
    """#3175/#3482/#3551: root inherits test from dev (RUST-041); excluded keep lean profiles."""

    repo_root = CI_YML.parents[2]
    for rel in ("Cargo.toml", "dylints/clud_dylints/Cargo.toml", "clud-webterm/Cargo.toml"):
        manifest = tomllib.loads((repo_root / rel).read_text(encoding="utf-8"))
        dev = manifest["profile"]["dev"]
        assert dev["debug"] == "line-tables-only", rel
        assert dev["package"]["*"]["debug"] is False, rel
        if rel == "Cargo.toml":
            # RUST-041: Cargo's [profile.test] inherits [profile.dev]; avoid redundant overrides.
            assert "test" not in manifest["profile"], rel
        else:
            assert manifest["profile"]["test"]["package"]["*"]["debug"] is False, rel


def test_build_target_wires_webterm_companion_cache() -> None:
    """#3179: desktop target wheel builds wire CLUD_WEBTERM_CACHE_DIR before Build wheel."""
    build_text = BUILD_YML.read_text(encoding="utf-8")
    assert "-m ci.build_target_plan prepare-webterm-cache" in build_text
    assert build_text.index("Prepare clud-webterm binary cache") < build_text.index(
        "- name: Build wheel"
    )
    plan_mod = (CI_YML.parents[2] / "ci" / "build_target_plan.py").read_text(encoding="utf-8")
    assert "CLUD_WEBTERM_CACHE_DIR" in plan_mod


def test_cancel_superseded_runs_on_forge_quick_with_allowlisted_actions() -> None:
    """#3181/#3096/#3098: cancel-superseded uses fork-safe forge-quick with system Python."""
    text = CI_YML.read_text(encoding="utf-8")
    cancel = _job_block(text, "cancel-superseded")
    assert "vars.FORGE_QUICK_LABELS != ''" in cancel
    assert "fromJSON(vars.FORGE_QUICK_LABELS) || 'ubuntu-24.04'" in cancel
    assert "uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1" in cancel
    assert "actions/setup-python" not in cancel
    # python-name-lint: allow-next-line -- soldrix-quick ships system Python
    assert "python3 -m ci.cancel_superseded" in cancel


def test_python_sync_finishes_before_starting_the_soldr_cache_daemon() -> None:
    setup = (CI_YML.parent.parent / "actions" / "setup-build" / "action.yml").read_text(
        encoding="utf-8"
    )
    assert (
        setup.index("- name: Restore venv")
        < setup.index("run: bash ci/sync_build_python.sh")
        < setup.index("- name: Setup soldr")
    )


@pytest.mark.skipif(not IS_LINUX, reason="Linux queue shell contract")
@pytest.mark.parametrize("available", [True, False])
def test_queue_cache_python_avoids_download_when_available(tmp_path: Path, available: bool) -> None:
    """#3664: only bootstrap uv for queue cache handling on a cold Python host."""
    setup = CI_YML.parent.parent / "actions" / "setup-build" / "action.yml"
    steps = yaml.safe_load(setup.read_text(encoding="utf-8"))["runs"]["steps"]
    uv = next(step for step in steps if step.get("uses", "").startswith("astral-sh/setup-uv@"))
    assert uv.get("if") == "steps.cache-python.outputs.found != 'true'"
    detect = next(step for step in steps if step.get("id") == "cache-python")
    assert detect["if"] == "inputs.ci-tests == 'true' && inputs.sync-python == 'false'"
    output = tmp_path / "output"
    env_file = tmp_path / "env"
    log = tmp_path / "log"
    bash = shutil.which("bash")
    assert bash is not None
    for name in ("python", "uv"):
        shim = tmp_path / name
        shim.write_text(
            f"#!{bash}\nif [[ $1 == -I ]]; then exit {int(not available)}; fi\n"
            f'echo "{name} $*" >> "$LOG"\n'
            'if [[ "$*" == *select-moves-cache ]]; then exit 1; fi\n',
            encoding="utf-8",
        )
        shim.chmod(0o755)
    env = _env.snapshot() | {
        "PATH": str(tmp_path),
        "GITHUB_OUTPUT": str(output),
        "GITHUB_ENV": str(env_file),
        "SYNC_PYTHON": "false",
        "FORGE_TARGET": "x86_64-unknown-linux-gnu",
        "GITHUB_WORKSPACE": str(tmp_path),
        "LOG": str(log),
        "BASH_ENV": "",  # clud's agent shells preload `set -u`; GitHub's do not
    }
    process.run([bash, "-ec", detect["run"]], check=True, env=_env.child_env(env))
    if available:
        assert output.read_text().strip() == "found=true"
        assert env_file.read_text().strip() == f"FORGE_CACHE_PYTHON={tmp_path}/python"
        env["FORGE_CACHE_PYTHON"] = str(tmp_path / "python")
    else:
        assert not output.exists()
    for name in ("Probe Forge node cache", "Select shared Forge node cache domain"):
        shell = next(step["run"] for step in steps if step.get("name") == name)
        shell = shell.replace("${{ runner.temp }}", str(tmp_path))
        process.run([bash, "-ec", shell], check=True, env=_env.child_env(env))
    prefix = "python" if available else "uv run --no-project --python 3.13 python"
    calls = log.read_text().splitlines()
    assert len(calls) == 3
    for line, operation in zip(calls, ("probe", "select-moves-cache", "select"), strict=True):
        assert line.startswith(f"{prefix} -m ci.forge_env {operation}")


@pytest.mark.skipif(not IS_LINUX, reason="Dell runner shell contract")
@pytest.mark.parametrize(
    ("runner", "physical_runner", "peer"),
    [
        ("dell-fsx3mn2-dyn-talos-hq-1", "dell-fsx3mn2-dyn-talos-hq-1", 2),
        ("dell-fsx3mn2-dyn-talos-hq-2", "dell-fsx3mn2-dyn-talos-hq-2", 1),
        (
            "dell-fsx3mn2-dyn-talos-hq-6-jit-37dd95ce84b6235f",
            "dell-fsx3mn2-dyn-talos-hq-6-jit-37dd95ce84b6235f",
            2,
        ),
        ("dell-fsx3mn2-dyn-talos-hq-1", "dell-fsx3mn2-dyn-talos-hq-2", None),
        ("dell-fsx3mn2-dyn-other-1", "dell-fsx3mn2-dyn-other-1", None),
    ],
)
def test_local_cook_peer_stays_on_the_same_host_and_lane(
    tmp_path: Path, runner: str, physical_runner: str, peer: int | None
) -> None:
    setup = (CI_YML.parent.parent / "actions" / "setup-build" / "action.yml").read_text(
        encoding="utf-8"
    )
    step = setup.split("- name: Select local Rust cook peer\n", 1)[1]
    shell = dedent(step.split("run: |\n", 1)[1].split("\n\n", 1)[0])
    output = tmp_path / "output"
    output.touch()
    for slot in (1, 2):
        slot_root = tmp_path / "slots" / f"dell-fsx3mn2-dyn-talos-hq-{slot}"
        cook_store = slot_root / "setup-soldr" / f"linux-x64-u{os.getuid()}" / "cook-store"
        cook_store.mkdir(parents=True)
        if slot == 2:
            (cook_store / "cook-base-v4-xbuild-x86_64-pc-windows-msvc.tar.zst").write_bytes(b"ok")
    process.run(
        ["bash", "-c", shell],
        check=True,
        env=_env.child_env(
            _env.snapshot()
            | {
                "RUNNER_NAME": runner,
                "OBS_RUNNER_NAME": physical_runner,
                "OBS_RUNNER_CACHE": str(tmp_path),
                "COOK_TARGET": "x86_64-pc-windows-msvc",
                "GITHUB_OUTPUT": str(output),
            }
        ),
    )
    selected = output.read_text(encoding="utf-8")
    if peer is None:
        assert selected == ""
    else:
        assert selected == (
            f"root={tmp_path}/slots/dell-fsx3mn2-dyn-talos-hq-{peer}"
            f"/setup-soldr/linux-x64-u{os.getuid()}\n"
        )


def _extract_claude_install_shell() -> str:
    run_tests = CI_YML.with_name("_run-tests.yml").read_text(encoding="utf-8")
    step = run_tests.split("- name: Install pinned Claude Code\n", 1)[1]
    return dedent(step.split("run: |\n", 1)[1].split("\n\n", 1)[0])


@pytest.mark.skipif(not IS_LINUX, reason="Dell runner shell contract")
def test_harness_claude_install_falls_back_from_broken_npm_mirror(tmp_path: Path) -> None:
    """#3059: Dell Layer-B npm_config_registry returning 405 must fall back to npmjs.org."""
    shell = _extract_claude_install_shell()
    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    log = tmp_path / "npm.log"
    npm_shim = fake_bin / "npm"
    npm_shim.write_text(
        dedent(
            f"""\
            #!/usr/bin/env bash
            set -euo pipefail
            printf '%s|%s\\n' "${{npm_config_registry:-}}" "$*" >> "{log}"
            if [[ "${{npm_config_registry:-}}" == http://172.17.0.1:7879/* ]]; then
              echo "npm error 405 Method Not Allowed" >&2
              exit 1
            fi
            prefix=""
            usercfg=""
            globalcfg=""
            while [[ $# -gt 0 ]]; do
              if [[ "$1" == "--prefix" ]]; then
                prefix="$2"
                shift 2
              elif [[ "$1" == --userconfig=* ]]; then
                usercfg="${{1#--userconfig=}}"
                shift
              elif [[ "$1" == --globalconfig=* ]]; then
                globalcfg="${{1#--globalconfig=}}"
                shift
              else
                shift
              fi
            done
            if [[ -n "$usercfg" && "$usercfg" == "$globalcfg" ]]; then
              echo "double-loading config $globalcfg" >&2
              exit 1
            fi
            mkdir -p "$prefix/bin"
            printf '#!/usr/bin/env bash\\necho 2.1.306\\n' > "$prefix/bin/claude"
            chmod +x "$prefix/bin/claude"
            """
        ),
        encoding="utf-8",
    )
    npm_shim.chmod(0o755)
    runner_temp = tmp_path / "temp"
    runner_temp.mkdir()
    gh_path = tmp_path / "github_path"
    gh_path.touch()

    base_env = _env.snapshot()
    env = {k: v for k, v in base_env.items() if k != "npm_config_registry"} | {
        "PATH": f"{fake_bin}:{base_env.get('PATH', '')}",
        "RUNNER_TEMP": str(runner_temp),
        "GITHUB_PATH": str(gh_path),
        "npm_config_registry": "http://172.17.0.1:7879/npm/",
    }
    res = process.run(
        ["bash", "-euo", "pipefail", "-c", shell],
        check=True,
        capture_output=True,
        text=True,
        env=_env.child_env(env),
    )
    assert "2.1.306" in res.stdout
    calls = log.read_text(encoding="utf-8").splitlines()
    assert len(calls) == 2
    assert calls[0].startswith("http://172.17.0.1:7879/npm/|")
    assert calls[1].startswith("|")
    expected_user = runner_temp / "npm-empty-userconfig"
    expected_global = runner_temp / "npm-empty-globalconfig"
    assert f"--userconfig={expected_user}" in calls[1]
    assert f"--globalconfig={expected_global}" in calls[1]
    assert expected_user.exists()
    assert expected_user.read_text(encoding="utf-8") == ""
    assert expected_global.exists()
    assert expected_global.read_text(encoding="utf-8") == ""
    assert str(runner_temp / "clud-npm-global" / "bin") in gh_path.read_text(encoding="utf-8")


@pytest.mark.skipif(not IS_LINUX, reason="Dell runner shell contract")
def test_harness_claude_install_fails_without_fallback_when_already_upstream(
    tmp_path: Path,
) -> None:
    """When npm_config_registry is unset or already npmjs.org, failures propagate immediately."""
    shell = _extract_claude_install_shell()
    fake_bin = tmp_path / "bin"
    fake_bin.mkdir()
    log = tmp_path / "npm.log"
    npm_shim = fake_bin / "npm"
    npm_shim.write_text(
        f'#!/usr/bin/env bash\necho call >> "{log}"\nexit 1\n',
        encoding="utf-8",
    )
    npm_shim.chmod(0o755)
    runner_temp = tmp_path / "temp"
    runner_temp.mkdir()
    gh_path = tmp_path / "github_path"
    gh_path.touch()

    base_env = _env.snapshot()
    env = {k: v for k, v in base_env.items() if k != "npm_config_registry"} | {
        "PATH": f"{fake_bin}:{base_env.get('PATH', '')}",
        "RUNNER_TEMP": str(runner_temp),
        "GITHUB_PATH": str(gh_path),
    }
    res = process.run(
        ["bash", "-euo", "pipefail", "-c", shell],
        check=False,
        capture_output=True,
        text=True,
        env=_env.child_env(env),
    )
    assert res.returncode == 1
    assert len(log.read_text(encoding="utf-8").splitlines()) == 1


def _run_matrix_cli(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
    *,
    event_name: str,
    changed: list[str],
    pr_labels: str = "",
) -> StrMap:
    from ci import ci_matrix

    listing = tmp_path / "changed-files.txt"
    listing.write_text("\n".join(changed) + "\n", encoding="utf-8")
    monkeypatch.delenv("GITHUB_OUTPUT", raising=False)
    monkeypatch.chdir(tmp_path)
    argv = ["--event-name", event_name, "--changed-files", str(listing)]
    if pr_labels:
        argv.extend(["--pr-labels", pr_labels])
    assert ci_matrix.main(argv) == 0
    lines = capsys.readouterr().out.splitlines()
    return StrMap(line.split("=", 1) for line in lines if "=" in line and not line.startswith("::"))


def test_test_004_integration_edit_selects_linux_integration_only(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    out = _run_matrix_cli(
        tmp_path,
        monkeypatch,
        capsys,
        event_name="pull_request",
        changed=["tests/integration/test_daemon_restart.py"],
    )
    assert out["tier"] == "minimal"
    routing = json.loads(out["routing"])
    assert routing["run_linux_integration"] is True
    assert routing["run_linux_harness"] is False
    assert out["auto_windows"] == "[]"
    assert out["auto_macos"] == "[]"


def test_test_004_harness_edit_selects_linux_harness_only(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    out = _run_matrix_cli(
        tmp_path,
        monkeypatch,
        capsys,
        event_name="pull_request",
        changed=["tests/harness/test_grind.py"],
    )
    assert out["tier"] == "minimal"
    routing = json.loads(out["routing"])
    assert routing["run_linux_integration"] is False
    assert routing["run_linux_harness"] is True
    assert out["auto_windows"] == "[]"
    assert out["auto_macos"] == "[]"


def test_test_004_platform_unix_routes_to_macos_not_windows(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    out = _run_matrix_cli(
        tmp_path,
        monkeypatch,
        capsys,
        event_name="pull_request",
        changed=["crates/clud-bin/src/platform/unix/host.rs"],
    )
    assert out["tier"] == "macos"
    assert "aarch64-apple-darwin" in out["build"]
    assert "x86_64-apple-darwin" in out["build"]
    assert "x86_64-pc-windows-msvc" not in out["build"]
    assert out["auto_windows"] == "[]"
    assert "platform/unix/host.rs" in out["auto_macos"]


def test_test_004_platform_windows_routes_to_windows_not_macos(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    out = _run_matrix_cli(
        tmp_path,
        monkeypatch,
        capsys,
        event_name="pull_request",
        changed=["crates/clud-bin/src/platform/windows/console_input.rs"],
    )
    assert out["tier"] == "windows"
    assert "x86_64-pc-windows-msvc" in out["build"]
    assert "apple-darwin" not in out["build"]
    assert "platform/windows/console_input.rs" in out["auto_windows"]
    assert out["auto_macos"] == "[]"


def test_test_004_docs_and_isolated_unit_edits_stay_minimal(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    out = _run_matrix_cli(
        tmp_path,
        monkeypatch,
        capsys,
        event_name="pull_request",
        changed=["docs/architecture/ci.md", "crates/clud-bin/src/args.rs"],
    )
    assert out["tier"] == "minimal"
    routing = json.loads(out["routing"])
    assert routing["run_linux_integration"] is False
    assert routing["run_linux_harness"] is False
    assert out["auto_windows"] == "[]"
    assert out["auto_macos"] == "[]"


def test_test_004_merge_group_honors_linux_integration_and_harness_with_native_os(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    monkeypatch.setattr("ci.ci_matrix.queue_labels", lambda _env: "")
    out = _run_matrix_cli(
        tmp_path,
        monkeypatch,
        capsys,
        event_name="merge_group",
        changed=[
            "tests/integration/test_daemon_restart.py",
            "tests/harness/test_grind.py",
            "crates/clud-bin/src/platform/windows/console_input.rs",
            "crates/clud-bin/src/platform/unix/host.rs",
        ],
    )
    assert out["tier"] == "windows+macos"
    routing = json.loads(out["routing"])
    assert routing["tier"] == "windows+macos"
    assert routing["run_linux_integration"] is True
    assert routing["run_linux_harness"] is True
    assert routing["run_windows_x64"] is True
    assert routing["run_macos_arm_build"] is True
    assert routing["run_windows_arm"] is False
    assert routing["run_linux_arm"] is False
    assert "windows" in out["build"]
    assert "apple-darwin" in out["build"]


def test_test_004_pr_touching_windows_and_macos_never_leaks_arm_lanes(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    """Cross-OS PRs select windows+macos via structured JSON, never Mode.FULL / windows-arm."""
    out = _run_matrix_cli(
        tmp_path,
        monkeypatch,
        capsys,
        event_name="pull_request",
        changed=[
            "crates/clud-bin/src/platform/windows/console_input.rs",
            "crates/clud-bin/src/platform/unix/host.rs",
        ],
    )
    assert out["tier"] == "windows+macos"
    routing = json.loads(out["routing"])
    assert routing["tier"] == "windows+macos"
    assert routing["run_windows_x64"] is True
    assert routing["run_macos_arm_build"] is True
    assert routing["run_macos_x64"] is True
    assert routing["run_windows_arm"] is False
    assert routing["run_linux_arm"] is False
    assert "aarch64-pc-windows-msvc" not in out["build"]
    assert "aarch64-unknown-linux-gnu" not in out["build"]
    assert "x86_64-pc-windows-msvc" in out["build"]
    assert "aarch64-apple-darwin" in out["build"]
    assert "x86_64-apple-darwin" in out["build"]


def test_test_004_workflow_wiring_and_suite_check() -> None:
    ci_text = CI_YML.read_text(encoding="utf-8")
    static = _job_block(ci_text, "static")
    assert "github.event_name == 'merge_group'" in static
    assert "github.event.merge_group.base_sha" in static
    assert "ROUTING_JSON: ${{ steps.mode.outputs.routing }}" in static

    integration = _job_block(ci_text, "test-linux-x64-integration")
    assert "fromJSON(needs.post-linux-build-gate.outputs.plan).allow_integration" in integration
    harness = _job_block(ci_text, "test-linux-x64-harness")
    assert "fromJSON(needs.post-linux-build-gate.outputs.plan).allow_harness" in harness
    build_linux = _job_block(ci_text, "build-linux-x64")
    expected_publish = (
        "publish-bundle: "
        "${{ fromJSON(needs.pre-build-gate.outputs.plan).publish_linux_x64_bundle }}"
    )
    assert expected_publish in build_linux

    run_tests = CI_YML.with_name("_run-tests.yml").read_text(encoding="utf-8")
    assert "-m ci.suite_check" in run_tests
    build_target = BUILD_YML.read_text(encoding="utf-8")
    assert "-m ci.suite_check" in build_target


def test_test_004_every_routing_pattern_matches_a_tracked_file() -> None:
    from fnmatch import fnmatchcase

    from ci.path_routing import (
        HARNESS_PATHS,
        INTEGRATION_PATHS,
        MACOS_PATHS,
        WINDOWS_EXTRA_PATHS,
    )

    repo = CI_YML.parent.parent.parent
    tracked = [
        p.relative_to(repo).as_posix()
        for top in ("crates", "testbins", "tests", "ci")
        if (repo / top).is_dir()
        for p in (repo / top).rglob("*")
        if p.is_file()
    ]
    for group_name, patterns in (
        ("INTEGRATION_PATHS", INTEGRATION_PATHS),
        ("HARNESS_PATHS", HARNESS_PATHS),
        ("MACOS_PATHS", MACOS_PATHS),
        ("WINDOWS_EXTRA_PATHS", WINDOWS_EXTRA_PATHS),
    ):
        for pattern in patterns:
            assert any(fnmatchcase(path, pattern) for path in tracked), (group_name, pattern)


def test_default_branch_reuse_uses_forge_pool_labels_not_retired_runner_var() -> None:
    """Default-branch reuse must match pool_eligible (FORGE_POOL_LABELS) so ci-lint gate
    never rejects a skipped test-linux-x64-unit when hosted fallback runs on main push."""
    from ci.ci_plan import CiMode, CiPlanInput, compute_ci_plan

    text = CI_YML.read_text(encoding="utf-8")
    assert "CLUD_LINUX_X64_BUILD_RUNNER" not in text
    static = _job_block(text, "static")
    assert "FORGE_POOL_LABELS: ${{ vars.FORGE_POOL_LABELS }}" in static
    assert "DELL_POOL: ${{ fromJSON(steps.preplan.outputs.preplan).dell_pool }}" in static
    # Verified reuse skips unit tests and duplicate non-full Lint on Dell and hosted (#3602).
    dell_reused = compute_ci_plan(
        CiPlanInput(
            mode=CiMode.MINIMAL,
            event_name="push",
            ref="refs/heads/main",
            candidate_sha="",
            source_ref="a" * 40,
            pool_eligible=True,
            dell_pool=True,
            dylints_changed=False,
            skip_lint=False,
            reuse=True,
            run_linux_integration=False,
            run_linux_harness=False,
            run_hosted_macos_arm=False,
        )
    )
    assert dell_reused.skip_unit_reuse is True
    assert dell_reused.skip_lint_reuse is True
    assert dell_reused.run_lint is False
    # Hosted fallback on main push also skips test-linux-x64-unit and duplicate Lint.
    hosted_reused = compute_ci_plan(
        CiPlanInput(
            mode=CiMode.MINIMAL,
            event_name="push",
            ref="refs/heads/main",
            candidate_sha="",
            source_ref="a" * 40,
            pool_eligible=False,
            dell_pool=False,
            dylints_changed=False,
            skip_lint=False,
            reuse=True,
            run_linux_integration=False,
            run_linux_harness=False,
            run_hosted_macos_arm=False,
        )
    )
    assert hosted_reused.skip_unit_reuse is True
    assert hosted_reused.skip_lint_reuse is True
    assert hosted_reused.run_lint is False
