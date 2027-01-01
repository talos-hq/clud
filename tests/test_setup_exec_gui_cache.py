"""Unit tests for the Linux GUI runtime package cache in setup-exec (#3032).

Ubuntu 26.04 self-hosted runners do not set GitHub's hosted `ImageOS` or
`ImageVersion` variables, and an overly broad `gui-debs-Linux-X64-` restore
prefix previously restored incompatible Ubuntu 24.04 `.deb` archives onto
Ubuntu 26.04 containers. These tests pin distro-scoped image identity,
non-overlapping restore-keys, the preinstalled fast-path, bounded APT phases,
and phase timing instrumentation.
"""

from __future__ import annotations

import os
import re
import stat
from pathlib import Path

import pytest
import yaml

from ci import process
from ci.ci_types import StrMap
from ci.platforms import IS_LINUX
from tests.json_types import JsonValue

ROOT = Path(__file__).resolve().parent.parent
ACTION_YML = ROOT / ".github" / "actions" / "setup-exec" / "action.yml"
REQUIRED_GUI_PKGS = (
    "xvfb",
    "xauth",
    "xfonts-base",
    "xdotool",
    "weston",
    "libgl1-mesa-dri",
    "libegl1",
    "libgles2",
    "libxkbcommon-x11-0",
    "libxi6",
    "libxcursor1",
    "libxinerama1",
)
PHASE_LABELS = (
    "offline-install-cached",
    "apt-index-refresh",
    "apt-acquire",
    "offline-install-fetched",
)


def _load_steps() -> list[dict[str, JsonValue]]:
    data = yaml.safe_load(ACTION_YML.read_text(encoding="utf-8"))
    return list(data["runs"]["steps"])


def _step_by_id(step_id: str) -> dict[str, JsonValue]:
    for step in _load_steps():
        if step.get("id") == step_id:
            return step
    raise AssertionError(f"step with id={step_id!r} not found in {ACTION_YML}")


def _step_by_name(name: str) -> dict[str, JsonValue]:
    for step in _load_steps():
        if step.get("name") == name:
            return step
    raise AssertionError(f"step with name={name!r} not found in {ACTION_YML}")


def _render_cache_expr(
    template: str, *, runner_os: str, runner_arch: str, image_id: str, distro: str
) -> str:
    replacements = {
        "${{ runner.os }}": runner_os,
        "${{ runner.arch }}": runner_arch,
        "${{ steps.runner-image.outputs.id }}": image_id,
        "${{ steps.runner-image.outputs.distro }}": distro,
        "${{ steps.runner-image.outputs.day }}": "20261231",
    }
    rendered = template
    for needle, value in replacements.items():
        rendered = rendered.replace(needle, value)
    return rendered


def _parse_github_output(path: Path) -> StrMap:
    outputs = StrMap()
    for line in path.read_text(encoding="utf-8").splitlines():
        if "=" in line:
            key, value = line.split("=", 1)
            outputs[key] = value
    return outputs


def _run_resolve_image(
    tmp_path: Path,
    name: str,
    os_release_body: str | None,
    extra_env: dict[str, str] | None = None,
) -> StrMap:
    step = _step_by_id("runner-image")
    out_file = tmp_path / f"{name}.out"
    out_file.touch()
    os_release = tmp_path / f"{name}.os-release"
    if os_release_body is not None:
        os_release.write_text(os_release_body, encoding="utf-8")
    env = {
        k: v
        for k, v in os.environ.items()
        if k not in ("ImageOS", "ImageVersion", "OS_RELEASE_PATH")
    }
    env["GITHUB_OUTPUT"] = str(out_file)
    env["OS_RELEASE_PATH"] = str(os_release)
    if extra_env:
        env.update(extra_env)
    step_run = step["run"]
    assert isinstance(step_run, str)
    process.run(["bash", "-c", step_run], check=True, env=env)
    return _parse_github_output(out_file)


def test_gui_debs_cache_keys_are_scoped_to_distro_release() -> None:
    restore_step = _step_by_id("gui-debs")
    restore_with = restore_step["with"]
    assert isinstance(restore_with, dict)
    primary_key = str(restore_with["key"]).strip()
    restore_keys = [
        line.strip() for line in str(restore_with["restore-keys"]).splitlines() if line.strip()
    ]

    assert "${{ runner.os }}" in primary_key
    assert "${{ runner.arch }}" in primary_key
    assert "${{ steps.runner-image.outputs.id }}" in primary_key
    assert "-v3-" in primary_key, f"expected version bump to -v3, got {primary_key!r}"

    assert restore_keys, "restore-keys must not be empty"
    for prefix in restore_keys:
        assert prefix != "gui-debs-${{ runner.os }}-${{ runner.arch }}-", (
            "overly broad restore-key allows cross-release Ubuntu .deb restores"
        )
        # `outputs.id` starts with the distro, so it scopes a prefix at least as narrowly.
        assert (
            "${{ steps.runner-image.outputs.distro }}" in prefix
            or "${{ steps.runner-image.outputs.id }}" in prefix
        ), f"restore-key must scope to distro release: {prefix!r}"

    u24_key = _render_cache_expr(
        primary_key,
        runner_os="Linux",
        runner_arch="X64",
        image_id="ubuntu24.04-ubuntu24-20261115.1.0",
        distro="ubuntu24.04",
    )
    u26_key = _render_cache_expr(
        primary_key,
        runner_os="Linux",
        runner_arch="X64",
        image_id="ubuntu26.04-selfhosted-unknown",
        distro="ubuntu26.04",
    )
    u26_restore = [
        _render_cache_expr(
            prefix,
            runner_os="Linux",
            runner_arch="X64",
            image_id="ubuntu26.04-selfhosted-unknown",
            distro="ubuntu26.04",
        )
        for prefix in restore_keys
    ]
    u24_restore = [
        _render_cache_expr(
            prefix,
            runner_os="Linux",
            runner_arch="X64",
            image_id="ubuntu24.04-ubuntu24-20261115.1.0",
            distro="ubuntu24.04",
        )
        for prefix in restore_keys
    ]

    assert any(u26_key.startswith(prefix) for prefix in u26_restore)
    assert any(u24_key.startswith(prefix) for prefix in u24_restore)
    assert not any(u24_key.startswith(prefix) for prefix in u26_restore)
    assert not any(u26_key.startswith(prefix) for prefix in u24_restore)
    legacy_u24_v1 = "gui-debs-Linux-X64-ubuntu24-20261115.1.0-v1"
    assert not any(legacy_u24_v1.startswith(prefix) for prefix in u26_restore)

    save_step = _step_by_name("Save Linux native window runtime packages")
    save_with = save_step["with"]
    assert isinstance(save_with, dict)
    assert save_with["key"] == "${{ steps.gui-debs.outputs.cache-primary-key }}"
    assert "github.event_name == 'merge_group'" in str(save_step["if"])
    # Any run on main (push, nightly, dispatch) may publish: other refs can read it.
    assert "github.ref == 'refs/heads/main'" in str(save_step["if"])
    # The restored entry is immutable, so a repaired set needs a new key.
    assert "cache-hit" not in str(save_step["if"])
    # Not a run id: that would save one entry per run (ci-lint CACHE-002).
    restore_with = str(_step_by_id("gui-debs")["with"])
    assert "-v3-${{ steps.runner-image.outputs.day }}" in restore_with
    assert "github.run_id" not in restore_with

    inline_action = ROOT / ".github" / "actions" / "setup-linux-gui-runtime" / "action.yml"
    inline_steps = yaml.safe_load(inline_action.read_text(encoding="utf-8"))["runs"]["steps"]
    inline_save = next(
        step
        for step in inline_steps
        if step.get("name") == "Save Linux native window runtime packages"
    )
    inline_if = str(inline_save["if"])
    assert "github.event_name == 'merge_group'" in inline_if
    assert "github.ref == 'refs/heads/main'" in inline_if
    assert "cache-hit" not in inline_if

    unpack_step = _step_by_name("Unpack bundle")
    unpack_script = str(unpack_step["run"])
    assert "bundle-archive/bundle.tar.zst" in unpack_script
    assert "Windows" in unpack_script
    assert "macOS" in unpack_script
    assert "Linux" in unpack_script


@pytest.mark.skipif(not IS_LINUX, reason="Linux runner bash contract")
def test_resolve_runner_image_emits_distinct_distro_and_id(tmp_path: Path) -> None:
    u24 = _run_resolve_image(
        tmp_path,
        "u24",
        'NAME="Ubuntu"\nID=ubuntu\nVERSION_ID="24.04"\n',
        {"ImageOS": "ubuntu24", "ImageVersion": "20261115.1.0"},
    )
    u26_dell = _run_resolve_image(
        tmp_path,
        "u26",
        'NAME="Ubuntu"\nID=ubuntu\nVERSION_ID="26.04"\n',
    )
    fallback = _run_resolve_image(
        tmp_path,
        "missing",
        None,
        {"ImageOS": "ubuntu24", "ImageVersion": "20261115.1.0"},
    )

    assert u24["distro"] == "ubuntu24.04"
    assert len(u24["day"]) == 8
    assert u24["day"].isdigit()
    assert u24["id"].startswith("ubuntu24.04-")
    assert "20261115.1.0" in u24["id"]

    assert u26_dell["distro"] == "ubuntu26.04"
    assert u26_dell["distro"] != "unknown"
    assert u26_dell["id"].startswith("ubuntu26.04-")

    assert fallback["distro"] == "ubuntu24"
    assert fallback["id"].startswith("ubuntu24-")

    restore_with = _step_by_id("gui-debs")["with"]
    assert isinstance(restore_with, dict)
    primary_key = str(restore_with["key"]).strip()
    restore_prefixes = [
        line.strip() for line in str(restore_with["restore-keys"]).splitlines() if line.strip()
    ]
    u24_key = _render_cache_expr(
        primary_key,
        runner_os="Linux",
        runner_arch="X64",
        image_id=u24["id"],
        distro=u24["distro"],
    )
    u26_prefixes = [
        _render_cache_expr(
            prefix,
            runner_os="Linux",
            runner_arch="X64",
            image_id=u26_dell["id"],
            distro=u26_dell["distro"],
        )
        for prefix in restore_prefixes
    ]
    assert not any(u24_key.startswith(prefix) for prefix in u26_prefixes)


@pytest.mark.skipif(not IS_LINUX, reason="requires Linux bash")
def test_all_bash_steps_pass_bash_syntax_check(tmp_path: Path) -> None:
    bash_steps = [step for step in _load_steps() if step.get("shell") == "bash"]
    assert bash_steps, "expected bash steps in setup-exec/action.yml"
    for index, step in enumerate(bash_steps):
        script_text = re.sub(r"\$\{\{[^}]+\}\}", "placeholder", str(step["run"]))
        script_path = tmp_path / f"step_{index}.sh"
        script_path.write_text(script_text, encoding="utf-8")
        result = process.run(
            ["bash", "-n", str(script_path)],
            capture_output=True,
            text=True,
            check=False,
        )
        assert result.returncode == 0, (
            f"bash -n failed for step {step.get('name')!r}: {result.stderr}"
        )


def test_install_gui_runtime_has_preinstalled_fast_path_bounded_timeouts_and_phase_logs() -> None:
    script = str(_step_by_id("gui-install")["run"])

    for pkg in REQUIRED_GUI_PKGS:
        assert pkg in script, f"missing required GUI package {pkg!r}"

    # Preinstalled fast-path via dpkg-query runs before any apt-get invocation.
    assert "dpkg-query -W -f='${Status}\\n'" in script
    assert "install ok installed" in script
    assert script.index("dpkg-query") < script.index("apt-get")

    # Separate bounded timeouts: index refresh (240s), acquire (300s), offline install (300s).
    assert re.search(r"timeout 240 apt-get[^\n]*\bupdate\b", script)
    assert re.search(r"timeout 300 apt-get[^\n]*--download-only", script)
    assert re.search(r"timeout 300 apt-get[^\n]*--no-download", script)

    # Explicit phase instrumentation for every APT / install phase.
    assert "gui-apt-phase:" in script
    assert "exit=" in script
    assert "elapsed=" in script
    for label in PHASE_LABELS:
        assert label in script, f"missing phase label {label!r}"

    # Failed cached offline install must purge stale .debs before falling back to mirror.
    assert "rm -f /var/cache/apt/archives/*.deb" in script
    assert 'rm -f "$debs"/*.deb' in script


@pytest.mark.skipif(not IS_LINUX, reason="Linux runner bash contract")
def test_install_gui_runtime_preinstalled_fast_path_skips_apt(tmp_path: Path) -> None:
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()

    fake_dpkg = bin_dir / "dpkg-query"
    fake_dpkg.write_text(
        '#!/usr/bin/env bash\nshift 2\nfor _pkg in "$@"; do\n  echo "install ok installed"\ndone\n',
        encoding="utf-8",
    )
    fake_dpkg.chmod(fake_dpkg.stat().st_mode | stat.S_IXUSR)

    fake_sudo = bin_dir / "sudo"
    fake_sudo.write_text(
        '#!/usr/bin/env bash\necho "unexpected sudo call: $*" >&2\nexit 99\n',
        encoding="utf-8",
    )
    fake_sudo.chmod(fake_sudo.stat().st_mode | stat.S_IXUSR)

    out_file = tmp_path / "github_output"
    out_file.touch()
    home_dir = tmp_path / "home"
    home_dir.mkdir()

    env = dict(os.environ)
    env["HOME"] = str(home_dir)
    env["GITHUB_OUTPUT"] = str(out_file)
    env["PATH"] = f"{bin_dir}:{env.get('PATH', '')}"

    script = str(_step_by_id("gui-install")["run"])
    result = process.run(
        ["bash", "-c", script],
        capture_output=True,
        text=True,
        env=env,
        check=False,
    )
    assert result.returncode == 0, result.stderr
    assert "gui-apt-phase:" in result.stdout
    assert "preinstalled" in result.stdout.lower()
    assert out_file.read_text(encoding="utf-8") == ""


@pytest.mark.skipif(not IS_LINUX, reason="Linux runner bash contract")
@pytest.mark.parametrize("repair", ["stale-lists-ok", "old-lists", "broken"])
def test_install_gui_runtime_repairs_partial_cache_before_purging_stale_debs(
    tmp_path: Path,
    repair: str,
) -> None:
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    state_dir = tmp_path / "state"
    state_dir.mkdir()
    sudo_log = state_dir / "sudo.log"

    fake_dpkg = bin_dir / "dpkg-query"
    fake_dpkg.write_text("#!/usr/bin/env bash\nexit 1\n", encoding="utf-8")
    fake_dpkg.chmod(fake_dpkg.stat().st_mode | stat.S_IXUSR)

    fake_sudo = bin_dir / "sudo"
    fake_sudo.write_text(
        "#!/usr/bin/env bash\n"
        f'printf "%s\\n" "$*" >> "{sudo_log}"\n'
        'case "$*" in\n'
        '  *"--no-download"*)\n'
        f'    if [ ! -f "{state_dir}/offline_failed_once" ]; then\n'
        f'      touch "{state_dir}/offline_failed_once"\n'
        "      exit 100\n"
        "    fi\n"
        "    exit 0\n"
        "    ;;\n"
        '  *"update -qq"*)\n'
        f'    touch "{state_dir}/updated"\n'
        "    exit 0\n"
        "    ;;\n"
        '  *"--download-only"*)\n'
        f'    if [ -f "{state_dir}/broken" ] && [ ! -f "{state_dir}/purged" ]; then\n'
        "      exit 100\n"
        "    fi\n"
        f'    if [ ! -f "{state_dir}/updated" ]; then\n'
        "      exit 100\n"
        "    fi\n"
        "    exit 0\n"
        "    ;;\n"
        '  *"rm -f /var/cache/apt/archives/"*)\n'
        f'    touch "{state_dir}/purged"\n'
        "    ;;\n"
        "  *)\n"
        "    exit 0\n"
        "    ;;\n"
        "esac\n",
        encoding="utf-8",
    )
    fake_sudo.chmod(fake_sudo.stat().st_mode | stat.S_IXUSR)

    out_file = tmp_path / "github_output"
    out_file.touch()
    home_dir = tmp_path / "home"
    debs_dir = home_dir / "gui-runtime-debs"
    debs_dir.mkdir(parents=True)
    stale_deb = debs_dir / "stale-ubuntu24.deb"
    stale_deb.write_bytes(b"stale")
    if repair == "stale-lists-ok":
        (state_dir / "updated").touch()
    if repair == "broken":
        (state_dir / "broken").touch()

    env = dict(os.environ)
    env["HOME"] = str(home_dir)
    env["GITHUB_OUTPUT"] = str(out_file)
    env["PATH"] = f"{bin_dir}:{env.get('PATH', '')}"

    script = str(_step_by_id("gui-install")["run"])
    result = process.run(
        ["bash", "-c", script],
        capture_output=True,
        text=True,
        env=env,
        check=False,
    )
    assert result.returncode == 0, result.stderr
    if repair == "stale-lists-ok":
        assert "gui-apt-phase: offline-install-repaired exit=0" in result.stdout
        assert "apt-index-refresh" not in result.stdout
        assert stale_deb.exists()
        return
    if repair == "old-lists":
        # 404 from old lists: refresh and keep the cached archives, then republish.
        assert "gui-apt-phase: apt-index-refresh exit=0" in result.stdout
        assert "gui-apt-phase: offline-install-refreshed exit=0" in result.stdout
        assert "rm -f /var/cache/apt/archives/" not in sudo_log.read_text(encoding="utf-8")
        assert "apt-acquire" not in result.stdout
        return
    assert not stale_deb.exists(), "stale cached .deb must be removed after failed offline install"
    assert "rm -f /var/cache/apt/archives/" in sudo_log.read_text(encoding="utf-8")
    assert "gui-apt-phase: offline-install-cached exit=100" in result.stdout
    assert "gui-apt-phase: apt-repair exit=100" in result.stdout
    assert "gui-apt-phase: apt-index-refresh exit=0" in result.stdout
    assert "gui-apt-phase: apt-acquire exit=0" in result.stdout
    assert "gui-apt-phase: offline-install-fetched exit=0" in result.stdout
