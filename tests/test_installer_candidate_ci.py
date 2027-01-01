"""A PR candidate must keep its source and six native-host results together."""

from __future__ import annotations

import hashlib
import io
import json
import os
import platform
import re
from pathlib import Path

import pytest

from ci.installer_candidate import (
    REQUIRED_TARGETS,
    TARGETS,
    build_fixture,
    candidate_filename,
    parse_host_evidence,
    require_evidence,
    verify_artifact,
)
from ci.platforms import IS_MACOS, IS_WINDOWS
from tests.installer_windows_shells import assert_windows_shell_activation
from tests.process import run as run_process
from tests.test_installer_native_entry import installer_target  # noqa: F401
from tests.test_installer_public_ci import (
    assert_public_latest_install,
    require_evidence_lane_input,
)
from tests.test_installer_verify_native_assets import native_payload

SOURCE_SHA = "a" * 40
VERSION = "2.8.14"
TARGET = "x86_64-unknown-linux-musl"


def artifact(tmp_path, *, target=TARGET, source_sha=SOURCE_SHA, payload=None):
    payload = payload or native_payload("elf", "x86_64")
    filename = f"clud-{VERSION}-{target}"
    (tmp_path / filename).write_bytes(payload)
    metadata = {
        "source_sha": source_sha,
        "target": target,
        "version": VERSION,
        "profile": "dev",
        "filename": filename,
        "size_bytes": len(payload),
        "sha256": hashlib.sha256(payload).hexdigest(),
    }
    (tmp_path / "provenance.json").write_text(json.dumps(metadata), encoding="utf-8")
    return metadata


def test_session_alias_linking_leaves_the_candidate_artifact_exact(tmp_path) -> None:
    """#1718: pytest's session start links the test aliases beside
    `CLUD_TEST_BINARY`. In the installer job that is the candidate binary, so
    linking there put `clud-cmd-scan` etc. into the exact artifact and every
    `ci-full` installer run failed `verify_artifact`."""
    from ci import aliases

    metadata = artifact(tmp_path)
    clud = tmp_path / metadata["filename"]
    env = {"CLUD_CANDIDATE_ARTIFACT": str(tmp_path), "CLUD_TEST_BINARY": str(clud)}
    assert not aliases.links_allowed_beside(clud, env)
    if aliases.links_allowed_beside(clud, env):
        aliases.materialize(clud)
    assert verify_artifact(tmp_path, TARGET, SOURCE_SHA, VERSION) == metadata

    # Outside the candidate artifact, linking stays on: and it is exactly
    # what breaks the artifact when it lands inside it.
    assert aliases.links_allowed_beside(clud, {})
    aliases.materialize(clud)
    with pytest.raises(ValueError, match="unexpected files"):
        verify_artifact(tmp_path, TARGET, SOURCE_SHA, VERSION)


def test_candidate_artifact_is_bound_to_pr_head_and_native_format(tmp_path) -> None:
    metadata = artifact(tmp_path)
    assert verify_artifact(tmp_path, TARGET, SOURCE_SHA, VERSION) == metadata

    (tmp_path / metadata["filename"]).write_bytes(b"changed")
    with pytest.raises(ValueError, match=r"digest|size|format"):
        verify_artifact(tmp_path, TARGET, SOURCE_SHA, VERSION)


def test_candidate_rejects_other_source_or_architecture(tmp_path) -> None:
    artifact(tmp_path, source_sha="b" * 40)
    with pytest.raises(ValueError, match="source"):
        verify_artifact(tmp_path, TARGET, SOURCE_SHA, VERSION)

    artifact(tmp_path, payload=native_payload("elf", "aarch64"))
    with pytest.raises(ValueError, match="architecture"):
        verify_artifact(tmp_path, TARGET, SOURCE_SHA, VERSION)


def evidence(target: str) -> dict:
    return {
        "target": target,
        "source_sha": SOURCE_SHA,
        "version": VERSION,
        "sha256": "c" * 64,
        "host_os": (
            "windows" if "windows" in target else "darwin" if "darwin" in target else "linux"
        ),
        "host_arch": "aarch64" if target.startswith("aarch64") else "x86_64",
        "resolved_path": "/user/bin/clud",
        "version_output": f"clud {VERSION}",
        "result": "success",
    }


def require_rows(rows: list[dict], *args) -> None:
    require_evidence([parse_host_evidence(json.dumps(row)) for row in rows], *args)


def test_aggregate_rejects_missing_skipped_and_mismatched_host_evidence() -> None:
    rows = [evidence(target) for target in REQUIRED_TARGETS]
    require_rows(rows, SOURCE_SHA, VERSION)
    with pytest.raises(ValueError, match="missing"):
        require_rows(rows[:-1], SOURCE_SHA, VERSION)
    with pytest.raises(ValueError, match="did not succeed"):
        require_rows([*rows[:-1], {**rows[-1], "result": "skipped"}], SOURCE_SHA, VERSION)
    with pytest.raises(ValueError, match="source"):
        require_rows([*rows[:-1], {**rows[-1], "source_sha": "b" * 40}], SOURCE_SHA, VERSION)


def test_fixture_binds_all_six_artifacts_and_prior_release(tmp_path, monkeypatch) -> None:
    artifacts = tmp_path / "artifacts"
    rows = []
    for target in REQUIRED_TARGETS:
        directory = artifacts / f"candidate-{target}"
        directory.mkdir(parents=True)
        _os_name, arch, kind, _suffix = TARGETS[target]
        payload = native_payload(kind, arch)
        metadata = {
            "source_sha": SOURCE_SHA,
            "target": target,
            "version": VERSION,
            "profile": "dev",
            "filename": candidate_filename(VERSION, target),
            "size_bytes": len(payload),
            "sha256": hashlib.sha256(payload).hexdigest(),
        }
        (directory / metadata["filename"]).write_bytes(payload)
        (directory / "provenance.json").write_text(json.dumps(metadata), encoding="utf-8")
        rows.append({**evidence(target), "sha256": metadata["sha256"]})
    prior = {
        "$schema": "https://zackees.github.io/manifest.json/v1/manifest.schema.json",
        "online_url": "https://talos-hq.github.io/clud/install/manifest.json",
        "kind": "Catalog",
        "releases": [{"version": "2.8.13", "platforms": [{}] * 6}],
    }
    monkeypatch.setattr(
        "ci.installer_candidate.urlopen",
        lambda *_args, **_kwargs: io.BytesIO(json.dumps(prior).encode()),
    )
    build_fixture(artifacts, tmp_path / "fixture", SOURCE_SHA, VERSION)
    text = (tmp_path / "fixture" / "catalog.json").read_text(encoding="utf-8")
    fixture = json.loads(text)
    assert text == json.dumps(fixture, sort_keys=True, indent=2) + "\n"
    assert fixture["releases"][1] == prior["releases"][0]
    assert len(fixture["releases"][0]["platforms"]) == 6
    assert fixture["releases"][1]["version"] == "2.8.13"
    require_rows(rows, SOURCE_SHA, VERSION, artifacts)
    rows[0]["sha256"] = "f" * 64
    with pytest.raises(ValueError, match="different bytes"):
        require_rows(rows, SOURCE_SHA, VERSION, artifacts)


def test_pr_workflow_declares_every_native_candidate_lane() -> None:
    workflow = (
        Path(__file__).resolve().parent.parent / ".github" / "workflows" / "installer-check.yml"
    ).read_text(encoding="utf-8")
    for target in REQUIRED_TARGETS:
        assert target in workflow
    assert "workflow_dispatch:" in workflow
    assert "candidate-host:" in workflow
    assert "candidate-aggregate:" in workflow
    host = workflow.split("  candidate-host:", 1)[1].split("\n  candidate-", 1)[0]
    assert "CLUD_TEST_REQUIRE_INSTALLER_SHELLS: '1'" in host
    for shell in ("bash", "fish", "zsh"):
        assert f"command -v {shell}" in host
    assert "if: always()" in workflow


def test_pr_workflow_requires_real_nixos_and_linux_distributions() -> None:
    workflow = (
        Path(__file__).resolve().parent.parent / ".github" / "workflows" / "installer-check.yml"
    ).read_text(encoding="utf-8")
    assert "candidate-nixos:" in workflow
    assert "ubuntu-24.04-arm" in workflow
    assert "candidate-distros:" in workflow
    for distribution in ("archlinux", "fedora", "alpine", "debian"):
        assert distribution in workflow
    assert "CANDIDATE_NIXOS" in workflow
    assert "CANDIDATE_DISTROS" in workflow


@pytest.mark.parametrize("job", ["candidate-distros", "public-distros"])
def test_distribution_matrix_runs_every_required_architecture_on_matching_hosts(job: str) -> None:
    workflow = (
        Path(__file__).resolve().parent.parent / ".github" / "workflows" / "installer-check.yml"
    ).read_text(encoding="utf-8")
    block = re.search(rf"(?ms)^  {job}:\n(.*?)(?=^  [a-z][a-z0-9-]*:|\Z)", workflow)
    assert block is not None
    rows = re.findall(
        r"(?m)^          - distro: (\w+)\n"
        r"            arch: (\w+)\n"
        r"            runner: (\S+)\n"
        r"            platform: (\S+)\n"
        r"            target: (\S+)\n"
        r"            image: (\S+)",
        block.group(1),
    )
    assert len(rows) == 8
    assert {(distro, arch) for distro, arch, *_ in rows} == {
        ("archlinux", "x86_64"),
        ("alpine", "x86_64"),
        ("ubuntu", "x86_64"),
        ("ubuntu", "aarch64"),
        ("debian", "x86_64"),
        ("debian", "aarch64"),
        ("fedora", "x86_64"),
        ("fedora", "aarch64"),
    }
    for _distro, arch, runner, docker_platform, target, image in rows:
        assert runner == ("ubuntu-24.04-arm" if arch == "aarch64" else "ubuntu-24.04")
        assert docker_platform == ("linux/arm64" if arch == "aarch64" else "linux/amd64")
        assert target == f"{arch}-unknown-linux-musl"
        assert re.fullmatch(r"[\w/:.-]+@sha256:[0-9a-f]{64}", image)


def test_pr_workflow_gates_on_the_managed_dsh_lane() -> None:
    workflow = (
        Path(__file__).resolve().parent.parent / ".github" / "workflows" / "installer-check.yml"
    ).read_text(encoding="utf-8")
    assert "candidate-dsh:" in workflow
    assert "tests/test_dsh_managed_install.py" in workflow
    assert "DSH_MANAGED_ACCEPTANCE: '1'" in workflow
    assert '"$CANDIDATE_DSH"' in workflow


@pytest.mark.parametrize("job", ["candidate-nixos", "public-nixos"])
def test_nixos_matrix_requires_both_loader_states_on_both_architectures(job: str) -> None:
    workflow = (
        Path(__file__).resolve().parent.parent / ".github" / "workflows" / "installer-check.yml"
    ).read_text(encoding="utf-8")
    block = re.search(rf"(?ms)^  {job}:\n(.*?)(?=^  [a-z][a-z0-9-]*:|\Z)", workflow)
    assert block is not None
    rows = re.findall(
        r"(?m)^          - runner: (\S+)\n"
        r"            target: (\S+)\n"
        r"            nix_ld: (\w+)",
        block.group(1),
    )
    assert len(rows) == 4
    assert set(rows) == {
        (runner, f"{arch}-unknown-linux-musl", state)
        for runner, arch in (("ubuntu-24.04", "x86_64"), ("ubuntu-24.04-arm", "aarch64"))
        for state in ("disabled", "enabled")
    }
    assert '--arg nixLd "${{ matrix.nix_ld' in block.group(1)


def test_candidate_probe_refuses_to_skip_when_the_lane_owes_evidence(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    # A lane the workflow asked for a row must never vanish; a skip emits no row
    # and the acceptance aggregate then rejects a healthy release.
    monkeypatch.setenv(
        "CLUD_CANDIDATE_EVIDENCE", "candidate-evidence/x86_64-unknown-linux-musl.json"
    )
    monkeypatch.delenv("CLUD_CANDIDATE_ARTIFACT", raising=False)
    with pytest.raises(RuntimeError, match="CLUD_CANDIDATE_ARTIFACT"):
        test_native_candidate_installs_by_name_and_writes_host_evidence(None)  # type: ignore[arg-type]


def test_native_candidate_installs_by_name_and_writes_host_evidence(
    installer_target,  # noqa: F811
) -> None:
    artifact_dir = require_evidence_lane_input(
        "CLUD_CANDIDATE_ARTIFACT",
        "CLUD_CANDIDATE_EVIDENCE",
        "native candidate artifact is provided by its host workflow",
    )
    target = os.environ["CLUD_CANDIDATE_TARGET"]
    source_sha = os.environ["CLUD_CANDIDATE_SHA"]
    version = os.environ["CLUD_CANDIDATE_VERSION"]
    metadata = verify_artifact(Path(artifact_dir), target, source_sha, version)
    os_name, arch, _kind, _suffix = TARGETS[target]
    actual_os = "windows" if IS_WINDOWS else "darwin" if IS_MACOS else "linux"
    actual_arch = platform.machine().lower()
    actual_arch = {"amd64": "x86_64", "arm64": "aarch64"}.get(actual_arch, actual_arch)
    assert (actual_os, actual_arch) == (os_name, arch)

    binary = Path(artifact_dir) / metadata["filename"]
    env, destination = installer_target
    if actual_os == "darwin":
        env["SHELL"] = "/bin/zsh"
    env["HTTPS_PROXY"] = "http://127.0.0.1:1"
    env["HTTP_PROXY"] = "http://127.0.0.1:1"
    source_output = run_process(
        [str(binary), "--version"], env=env, capture_output=True, timeout=15, check=False
    )
    assert source_output.returncode == 0
    assert source_output.stdout.strip() == f"clud {version}".encode()
    installed = run_process(
        [str(binary), "--installer", "--install-current", "--yes"],
        env=env,
        capture_output=True,
        timeout=45,
        check=False,
    )
    assert installed.returncode == 0, installed.stderr.decode(errors="replace")
    assert hashlib.sha256(destination.read_bytes()).hexdigest() == metadata["sha256"]
    fixture_asset = (
        Path(os.environ["CLUD_INSTALLER_CI_FIXTURE_DIR"]) / "assets" / metadata["filename"]
    )
    # Removing the fixture asset by rename proves same-version reuse reads the
    # running candidate rather than taking the transport branch.
    hidden_asset = fixture_asset.with_name(fixture_asset.name + ".hidden")
    fixture_asset.rename(hidden_asset)
    try:
        reused = run_process(
            [str(binary), "--installer", "--install-version", version, "--yes"],
            env=env,
            capture_output=True,
            timeout=45,
            check=False,
        )
        assert reused.returncode == 0, reused.stderr.decode(errors="replace")
    finally:
        hidden_asset.rename(fixture_asset)
    assert hashlib.sha256(destination.read_bytes()).hexdigest() == metadata["sha256"]
    selected = run_process(
        [str(binary), "--installer", "--install-version", version, "--yes"],
        env={**env, "CLUD_INSTALLER_CI_FORCE_DOWNLOAD": "1"},
        capture_output=True,
        timeout=45,
        check=False,
    )
    assert selected.returncode == 0, selected.stderr.decode(errors="replace")
    assert hashlib.sha256(destination.read_bytes()).hexdigest() == metadata["sha256"]
    original_asset = fixture_asset.read_bytes()
    try:
        fixture_asset.write_bytes(original_asset + b"tampered")
        rejected = run_process(
            [str(binary), "--installer", "--install-version", version, "--yes"],
            env={**env, "CLUD_INSTALLER_CI_FORCE_DOWNLOAD": "1"},
            capture_output=True,
            timeout=45,
            check=False,
        )
        assert rejected.returncode != 0
        assert hashlib.sha256(destination.read_bytes()).hexdigest() == metadata["sha256"]
    finally:
        fixture_asset.write_bytes(original_asset)

    assert_public_latest_install(
        binary,
        env,
        destination,
        version,
        metadata["sha256"],
        Path(os.environ["CLUD_CANDIDATE_EVIDENCE"]).with_suffix(".latest.terminal.log"),
    )
    if actual_os == "windows":
        shell_evidence = assert_windows_shell_activation(env, destination, version)
        lines = [shell_evidence["powershell-7"], f"clud {version}"]
    else:
        shell = "/bin/zsh" if actual_os == "darwin" else "/bin/bash"
        fresh_env = {**env, "PATH": "/usr/bin:/bin:/usr/sbin:/sbin"}
        fresh_env.pop("BASH_ENV", None)
        lookup = run_process(
            [shell, "-l", "-c", "command -v clud; clud --version"],
            env=fresh_env,
            capture_output=True,
            timeout=25,
            check=False,
        )
        assert lookup.returncode == 0, lookup.stderr.decode(errors="replace")
        lines = lookup.stdout.decode(errors="replace").strip().splitlines()
    assert len(lines) == 2, lines
    assert Path(lines[0]) == destination
    assert lines[1] == f"clud {version}"
    evidence = {
        "target": target,
        "source_sha": source_sha,
        "version": version,
        "sha256": hashlib.sha256(destination.read_bytes()).hexdigest(),
        "host_os": actual_os,
        "host_arch": actual_arch,
        "resolved_path": lines[0],
        "version_output": lines[1],
        "result": "success",
    }
    if actual_os == "windows":
        evidence["shell_lookup"] = shell_evidence
    Path(os.environ["CLUD_CANDIDATE_EVIDENCE"]).write_text(
        json.dumps(evidence, sort_keys=True, indent=2) + "\n", encoding="utf-8"
    )


@pytest.mark.parametrize(
    ("job", "gate", "parent", "plan_field"),
    [
        ("candidate-catalog", "candidate-build-gate", "candidate-build", "allow_candidate_catalog"),
        ("candidate-host", "candidate-catalog-gate", "candidate-catalog", "allow_candidate_hosts"),
        ("candidate-nixos", "candidate-catalog-gate", "candidate-catalog", "allow_candidate_hosts"),
        (
            "candidate-distros",
            "candidate-catalog-gate",
            "candidate-catalog",
            "allow_candidate_hosts",
        ),
        ("candidate-dsh", "candidate-build-gate", "candidate-build", "allow_candidate_dsh"),
    ],
)
def test_candidate_chain_follows_its_parent_result_not_an_inherited_skip(
    job: str, gate: str, parent: str, plan_field: str
) -> None:
    """#1806 / #3548: only `candidate-build` is label-gated. Without `always()` a
    dependent inherits a skipped `needs:` whatever its own `if:` says, so each
    link runs through its Stage-1 gate exactly when its parent succeeded."""
    import yaml

    workflow = yaml.safe_load(
        (
            Path(__file__).resolve().parent.parent / ".github" / "workflows" / "installer-check.yml"
        ).read_text(encoding="utf-8")
    )
    jobs = workflow["jobs"]
    assert parent in jobs[gate]["needs"]
    assert jobs[gate]["if"] == "${{ always() && !cancelled() }}"
    assert jobs[job]["needs"] == gate
    assert (
        jobs[job]["if"] == f"${{{{ always() && !cancelled() && needs.{gate}.result == 'success'"
        f" && fromJSON(needs.{gate}.outputs.plan).{plan_field} }}}}"
    )
