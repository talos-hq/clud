"""Unit tests for `ci/build_target_plan.py` wheel gating and fast dev wheel packaging (#3635)."""

from __future__ import annotations

import base64
import hashlib
import stat
import zipfile
from pathlib import Path

import pytest

from ci import build_target_plan, build_wheel, xbuild


def _make_plan_input(
    *,
    target: str = "x86_64-unknown-linux-gnu",
    profile: build_target_plan.BuildProfile = build_target_plan.BuildProfile.DEV,
    bundle: bool = True,
    publish_bundle: bool = True,
    wheel_artifact: str = "",
    run_unit_tests: bool = False,
) -> build_target_plan.BuildTargetPlanInput:
    return build_target_plan.BuildTargetPlanInput(
        target=target,
        strategy=build_target_plan.BuildStrategy.SOLDR,
        profile=profile,
        compile_bins=True,
        bundle=bundle,
        publish_bundle=publish_bundle,
        run_unit_tests=run_unit_tests,
        wheel_artifact=wheel_artifact,
        standalone_artifact="",
        candidate_artifact="",
        include_sdist=False,
        sign_windows=False,
        runner_labels='["self-hosted","forge-pool"]',
        save_cache="auto",
        workflow_ref="talos-hq/clud/.github/workflows/ci.yml@refs/heads/main",
        repository="talos-hq/clud",
        ref="refs/heads/main",
        event_name="push",
        runner_os="Linux",
        runner_env="self-hosted",
    )


def test_build_target_plan_skips_wheel_steps_for_inline_unit_only_runs() -> None:
    """#3571: bundle=True + publish_bundle=False (Dell inline unit only) skips wheel build."""
    plan = build_target_plan.compute_build_target_plan(
        _make_plan_input(
            target="x86_64-unknown-linux-gnu",
            bundle=True,
            publish_bundle=False,
            run_unit_tests=True,
        )
    )
    assert plan.run_inline_unit_tests is True
    assert plan.publish_test_bundle is False
    assert plan.build_wheel is False
    assert plan.use_webterm_cache is False
    assert plan.save_webterm_cache_eligible is False

    win_plan = build_target_plan.compute_build_target_plan(
        _make_plan_input(
            target="x86_64-pc-windows-msvc",
            bundle=True,
            publish_bundle=False,
        )
    )
    assert win_plan.build_wheel is False
    assert win_plan.fetch_kitty_bundle is False
    assert win_plan.use_webterm_cache is False
    assert win_plan.save_webterm_cache_eligible is False
    assert win_plan.verify_windows_wheel is False


def test_build_target_plan_enables_wheel_steps_when_publishing_bundle_or_wheel_artifact() -> None:
    pub_plan = build_target_plan.compute_build_target_plan(
        _make_plan_input(
            target="x86_64-pc-windows-msvc",
            bundle=True,
            publish_bundle=True,
        )
    )
    assert pub_plan.build_wheel is True
    assert pub_plan.fetch_kitty_bundle is True
    assert pub_plan.use_webterm_cache is True
    assert pub_plan.save_webterm_cache_eligible is True
    assert pub_plan.verify_windows_wheel is True

    artifact_plan = build_target_plan.compute_build_target_plan(
        _make_plan_input(
            target="aarch64-apple-darwin",
            bundle=False,
            publish_bundle=False,
            wheel_artifact="wheels-macos-arm64",
        )
    )
    assert artifact_plan.build_wheel is True
    assert artifact_plan.use_webterm_cache is True
    assert artifact_plan.save_webterm_cache_eligible is True


@pytest.mark.parametrize(
    ("target", "expected_tag", "needs_webterm"),
    [
        ("x86_64-unknown-linux-gnu", "linux_x86_64", False),
        ("aarch64-unknown-linux-gnu", "linux_aarch64", False),
        ("x86_64-apple-darwin", "macosx_10_15_x86_64", True),
        ("aarch64-apple-darwin", "macosx_11_0_arm64", True),
    ],
)
def test_cmd_wheel_dev_soldr_packages_prebuilt_binaries_without_soldr_wheel(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    target: str,
    expected_tag: str,
    needs_webterm: bool,
) -> None:
    """#3571: dev soldr builds pack prebuilt debug binaries without invoking soldr wheel."""
    binary = tmp_path / "target" / target / "debug" / "clud"
    binary.parent.mkdir(parents=True)
    payload = b"\x7fELF-dev-clud" if "linux" in target else b"\xcf\xfa\xed\xfe-dev-clud"
    binary.write_bytes(payload)

    companion = tmp_path / "clud-webterm" / "target" / target / "debug" / "clud-webterm"
    webterm_payload = b"\xcf\xfa\xed\xfe-dev-webterm"
    commands: list[list[str]] = []

    def fake_run(argv: list[str], _env: dict[str, str]) -> int:
        commands.append(argv)
        if argv[:2] == ["soldr", "build"] and any("clud-webterm" in arg for arg in argv):
            companion.parent.mkdir(parents=True, exist_ok=True)
            companion.write_bytes(webterm_payload)
            return 0
        pytest.fail(f"unexpected xbuild.run invocation during dev wheel packaging: {argv}")

    monkeypatch.setattr(xbuild, "ROOT", tmp_path)
    monkeypatch.setattr(xbuild, "build_env", lambda *_args: {})
    monkeypatch.setattr(xbuild, "_project_version", lambda: "2.8.90")
    monkeypatch.setattr(xbuild, "run", fake_run)

    args = xbuild.XbuildArgs(
        target=target, strategy=xbuild.CrossStrategy.SOLDR, profile=xbuild.BuildProfile.DEV
    )
    assert xbuild.cmd_wheel(args) == 0

    assert not any(len(argv) > 1 and argv[1] == "wheel" for argv in commands)
    if not needs_webterm:
        assert commands == []

    wheel = tmp_path / "dist" / f"clud-2.8.90-py3-none-{expected_tag}.whl"
    assert wheel.is_file()
    assert build_wheel.verify_wheel_scripts(wheel) == 0
    assert xbuild.verify_wheel_modes(wheel) == 0
    with zipfile.ZipFile(wheel) as archive:
        clud_entry = "clud-2.8.90.data/scripts/clud"
        assert archive.read(clud_entry) == payload
        assert archive.getinfo(clud_entry).external_attr >> 16 == (stat.S_IFREG | 0o755)
        record = archive.read("clud-2.8.90.dist-info/RECORD").decode()
        digest = base64.urlsafe_b64encode(hashlib.sha256(payload).digest()).rstrip(b"=").decode()
        assert f"{clud_entry},sha256={digest},{len(payload)}" in record
        if needs_webterm:
            wt_entry = "clud-2.8.90.data/scripts/clud-webterm"
            assert archive.read(wt_entry) == webterm_payload
            assert archive.getinfo(wt_entry).external_attr >> 16 == (stat.S_IFREG | 0o755)


def test_cmd_wheel_dev_soldr_fails_closed_when_prebuilt_binary_missing(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    calls: list[list[str]] = []
    monkeypatch.setattr(xbuild, "ROOT", tmp_path)
    monkeypatch.setattr(xbuild, "build_env", lambda *_args: {})
    monkeypatch.setattr(xbuild, "_project_version", lambda: "2.8.90")
    monkeypatch.setattr(xbuild, "run", lambda argv, _env: calls.append(argv) or 0)

    args = xbuild.XbuildArgs(
        target="x86_64-unknown-linux-gnu",
        strategy=xbuild.CrossStrategy.SOLDR,
        profile=xbuild.BuildProfile.DEV,
    )
    assert xbuild.cmd_wheel(args) == 1
    assert calls == []
    assert not (tmp_path / "dist").exists()
