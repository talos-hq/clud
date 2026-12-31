"""Install the anonymous public release bytes on each native host."""

from __future__ import annotations

import hashlib
import json
import os
import platform
import re
import sys
from pathlib import Path, PureWindowsPath
from urllib.request import Request, urlopen

import pytest
from running_process import PseudoTerminalProcess

from ci.installer_candidate import TARGETS
from ci.installer_public_catalog import (
    PlatformRow,
    ReleaseEvidenceMode,
    executable_bytes,
    native_row,
    parse_platform_row,
    parse_platform_rows,
    resolve,
)
from ci.installer_public_evidence import (
    ExpectedAssetInfo,
    parse_guest_evidence,
    parse_host_evidence,
    require_evidence,
    require_guest_evidence,
)
from ci.platforms import IS_MACOS, IS_WINDOWS
from installer.catalog import (
    ONLINE_URL,
    verify_direct_executable,
    version_key,
)
from tests._timeouts import scaled
from tests.installer_windows_shells import assert_windows_shell_activation
from tests.process import run as run_process
from tests.test_installer_native_entry import installer_target  # noqa: F401


@pytest.mark.parametrize("os_name", ["darwin", "windows"])
def test_public_executable_flavor_accepts_catalog_rows_without_variant(os_name: str) -> None:
    row = {
        "platform": {"os": os_name},
        "asset": {"media_type": "application/octet-stream"},
    }
    assert public_executable_flavor(parse_platform_row(row)) is None


def test_public_executable_flavor_preserves_linux_static_musl() -> None:
    row = parse_platform_row({"variant": {"flavor": "static-musl"}})
    assert public_executable_flavor(row) == "static-musl"


def _row(os_name: str, arch: str, media: str, variant: dict | None = None) -> PlatformRow:
    row = {"platform": {"os": os_name, "arch": arch}, "asset": {"media_type": media}}
    if variant is not None:
        row["variant"] = variant
    return parse_platform_row(row)


def test_native_row_falls_back_to_the_macos_wheel_only() -> None:
    """#2863: macOS releases ship a universal binary the catalog cannot name."""
    direct = _row("darwin", "aarch64", "application/octet-stream")
    wheel = _row("darwin", "aarch64", "application/zip")
    assert native_row((direct, wheel), "darwin", "aarch64") is direct
    assert native_row((wheel,), "darwin", "aarch64") is wheel
    linux_wheel = _row("linux", "x86_64", "application/zip", {"flavor": "gnu"})
    with pytest.raises(ValueError, match="one exact native asset"):
        native_row((linux_wheel,), "linux", "x86_64")
    with pytest.raises(ValueError, match="one exact native asset"):
        native_row((_row("windows", "x86_64", "application/zip"),), "windows", "x86_64")


def test_executable_bytes_extracts_the_wheel_clud() -> None:
    from io import BytesIO
    from zipfile import ZipFile

    thin = b"\xcf\xfa\xed\xfe" + b"\0" * 60
    data = BytesIO()
    with ZipFile(data, "w") as archive:
        archive.writestr("clud-2.9.0.data/scripts/clud", thin)
    wheel = _row("darwin", "aarch64", "application/zip")
    assert executable_bytes(wheel, data.getvalue()) == thin
    direct = _row("darwin", "aarch64", "application/octet-stream")
    assert executable_bytes(direct, thin) == thin


def test_public_windows_lookup_accepts_mixed_path_separators() -> None:
    destination = PureWindowsPath(r"C:\Users\runneradmin\AppData\Local\Programs\clud\bin\clud.exe")
    found = r"C:\Users\runneradmin\AppData\Local\Programs/clud/bin\clud.exe"
    assert_public_lookup([found, "clud 2.8.19"], destination, "2.8.19", "windows")
    with pytest.raises(AssertionError):
        assert_public_lookup([found, "clud 2.8.18"], destination, "2.8.19", "windows")


def test_prior_discovery_version_ignores_binaries_that_cannot_reach_the_catalog() -> None:
    catalog = {
        "releases": [
            {"version": "2.8.48"},
            {"version": "2.8.56"},
            {"version": "2.8.59"},
        ]
    }
    assert prior_discovery_version(catalog, "2.8.60") == "2.8.59"
    # The first release that fetches the catalog's domain has nothing it can
    # reach behind it (2.8.56's picker defaults to the previous stable), so discovery is
    # unprovable rather than broken.
    assert prior_discovery_version(catalog, "2.8.59") is None
    assert prior_discovery_version(catalog, "2.8.56") is None


def test_older_installer_discovery_records_an_unreachable_prior(tmp_path: Path) -> None:
    # A skipped test produces no evidence row, and the acceptance aggregate then
    # rejects the whole release with "missing public host evidence". Record the
    # gap in the row instead so every host still reports.
    catalog = {"releases": [{"version": "2.8.47"}]}
    evidence = assert_older_installer_discovery(
        catalog,
        "linux",
        "x86_64",
        {},
        tmp_path / "clud",
        "2.8.37",
        "0" * 64,
        tmp_path,
    )
    assert evidence == {
        "unavailable": "no catalog-aware prior release",
        "catalog_move_version": CATALOG_MOVE_VERSION,
        "legacy_host": LEGACY_ONLINE_HOST,
    }


def require_evidence_lane_input(input_var: str, output_var: str, skip_reason: str) -> str:
    """Refuse to let a lane that owes an evidence row vanish.

    A lane whose workflow declared an evidence *output* (`output_var` is set)
    must always emit its row: a skip produces no row, and the acceptance
    aggregate rejects the whole release with "missing public host evidence"
    (run 40478241694 rolled 2.8.37 back to 2.8.31 for exactly that). A missing
    input in such a lane is a workflow defect, so this raises. With no evidence
    output at all there is no row to emit and a skip stays honest.
    """
    value = os.environ.get(input_var)
    if value:
        return value
    if os.environ.get(output_var):
        raise RuntimeError(
            f"{output_var} is set but {input_var} is not: this lane was asked for a host "
            "evidence row and cannot produce one"
        )
    # Raised rather than called: `pytest.skip()` only raises this exception, and
    # a bare call would leave the declared return type unsatisfied.
    raise pytest.skip.Exception(f"no {output_var}: {skip_reason}")


def test_public_release_probe_refuses_to_skip_when_the_lane_owes_evidence(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    # The workflow declares the evidence row it expects from this host. With that
    # row owed but no input to build it, the lane must fail loudly rather than
    # skip: a skip emits no row and the aggregate rejects a healthy release.
    monkeypatch.setenv("CLUD_PUBLIC_EVIDENCE", "public-evidence/x86_64-unknown-linux-musl.json")
    monkeypatch.delenv("CLUD_PUBLIC_RELEASE_TAG", raising=False)
    with pytest.raises(RuntimeError, match="CLUD_PUBLIC_RELEASE_TAG"):
        test_public_release_installs_by_name(None, tmp_path)  # type: ignore[arg-type]


def test_public_release_probe_still_skips_a_local_run_that_owes_no_row(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    monkeypatch.delenv("CLUD_PUBLIC_EVIDENCE", raising=False)
    monkeypatch.delenv("CLUD_PUBLIC_RELEASE_TAG", raising=False)
    with pytest.raises(pytest.skip.Exception):
        test_public_release_installs_by_name(None, tmp_path)  # type: ignore[arg-type]


def public_executable_flavor(row: PlatformRow) -> str | None:
    return row.flavor


def assert_public_lookup(
    lines: list[str], destination: Path | PureWindowsPath, version: str, os_name: str
) -> None:
    assert len(lines) == 2, lines
    if os_name == "windows":
        assert PureWindowsPath(lines[0]) == PureWindowsPath(destination)
    else:
        assert Path(lines[0]) == destination
    assert lines[1] == f"clud {version}"


def public_bytes(url: str, limit: int = 200 * 1024 * 1024) -> bytes:
    if not url.startswith("https://"):
        raise ValueError("public installer URL must use HTTPS")
    request = Request(url, headers={"User-Agent": "clud-public-installer-gate"})
    with urlopen(request, timeout=120) as response:
        if not response.geturl().startswith("https://"):
            raise ValueError("public installer redirected away from HTTPS")
        data = response.read(limit + 1)
    if len(data) > limit:
        raise ValueError("public installer response exceeds size limit")
    return data


def installer_prompt_failure(process: PseudoTerminalProcess, reason: str) -> AssertionError:
    code = process.poll()
    status = "None (still running)" if code is None else str(code)
    # A PTY merges stdout and stderr. Keep the full stream in the evidence artifact.
    return AssertionError(
        f"{reason}; exit_code={status}; stdout/stderr terminal tail:\n{process.output_text[-8192:]}"
    )


def expect_installer_prompt(
    process: PseudoTerminalProcess,
    pattern: str | re.Pattern[str],
    timeout: float = 30,
) -> None:
    try:
        process.expect(pattern, timeout=scaled(timeout))
    except (EOFError, TimeoutError) as error:
        raise installer_prompt_failure(process, f"Missing installer prompt {pattern!r}") from error


# A confirmation title after the release list, with or without the colour
# escapes around it; the group is the selected version.
CONFIRMATION = re.compile(r"Choose a clud release.*Install clud ([0-9][0-9A-Za-z.+-]*)", re.DOTALL)

# Releases before the installer redesign report verification in log form.
INSTALLED = re.compile(r"verified fresh name-based lookup|is installed and on your PATH")


def expect_install_confirmation(
    process: PseudoTerminalProcess,
    version: str,
    timeout: float = 30,
) -> None:
    # Match any selected version first: a stale catalog must fail immediately,
    # rather than waiting for a confirmation for a version that was not selected.
    # Only a title drawn after the release list counts; the first screen also
    # names a version. Installers before the redesign ask
    # "Install clud X at this destination?".
    expect_installer_prompt(process, CONFIRMATION, timeout)
    selected = CONFIRMATION.findall(process.output_text)[-1]
    if selected != version:
        raise installer_prompt_failure(
            process,
            f"Installer selected a different release; expected {version!r}, got {selected!r}",
        )


@pytest.mark.parametrize("exits", [True, False])
def test_missing_installer_prompt_reports_terminal_tail_and_exit_code(
    monkeypatch: pytest.MonkeyPatch, exits: bool
) -> None:
    script = (
        "import sys; print('catalog fetch started', flush=True); "
        "print('catalog unavailable: HTTP 503', file=sys.stderr, flush=True)"
    )
    script += "; sys.exit(7)" if exits else "; input()"
    process = PseudoTerminalProcess([sys.executable, "-c", script], capture=True)
    try:
        # Wait for the child's output first (a loaded runner can take seconds to
        # start Python); only then is a short wait for the absent prompt enough.
        process.expect("catalog unavailable: HTTP 503", timeout=60)
        if exits:
            # The PTY can deliver the final line before Python finishes shutdown (#3670).
            assert process.wait(timeout=scaled(10)) == 7, process.output_text
        monkeypatch.setenv("CLUD_TEST_TIMEOUT_SCALE", "1")
        with pytest.raises(AssertionError) as error:
            expect_installer_prompt(process, "Choose a clud release", timeout=0.25)
        message = str(error.value)
        assert "catalog unavailable: HTTP 503" in message
        assert "catalog fetch started" in message
        assert "Choose a clud release" in message
        assert f"exit_code={7 if exits else 'None (still running)'}" in message
    finally:
        if process.poll() is None:
            process.kill()
        process.close()


def test_wrong_installer_selection_fails_at_the_actual_confirmation() -> None:
    script = (
        "print('Choose a clud release', flush=True); "
        "print('Install clud 2.8.56 at this destination?', flush=True); input()"
    )
    process = PseudoTerminalProcess([sys.executable, "-c", script], capture=True)
    try:
        with pytest.raises(AssertionError) as error:
            expect_install_confirmation(process, "2.8.59", timeout=5)
        message = str(error.value)
        assert "selected a different release" in message
        assert "2.8.56" in message
        assert "2.8.59" in message
    finally:
        if process.poll() is None:
            process.kill()
        process.close()


def assert_public_latest_install(
    binary: Path,
    env: dict[str, str],
    destination: Path,
    version: str,
    digest: str,
    transcript: Path,
) -> None:
    """Choose the latest-default release in the shipped interactive picker."""
    process = PseudoTerminalProcess([str(binary), "--installer"], env=env, capture=True)
    try:
        expect_installer_prompt(process, "Install clud", timeout=30)
        process.write("\x1b[B\r")
        expect_installer_prompt(process, "Choose a clud release", timeout=120)
        process.write("\r")
        expect_install_confirmation(process, version, timeout=30)
        process.write("\x1b[A\r")
        try:
            process.expect("Setup for:", timeout=scaled(120))
        except EOFError:
            # Releases before #2219's installer chaining exit after activation.
            pass
        else:
            process.write("\x1b[B\r")  # Claude: subscription, no key needed
        assert process.wait(timeout=120) == 0, process.output_text
        assert INSTALLED.search(process.output_text), process.output_text
    except (EOFError, TimeoutError) as error:
        raise installer_prompt_failure(process, f"Installer interaction failed: {error}") from error
    finally:
        if process.poll() is None:
            process.kill()
        transcript.parent.mkdir(parents=True, exist_ok=True)
        transcript.write_text(process.output_text, encoding="utf-8")
        process.close()
    assert hashlib.sha256(destination.read_bytes()).hexdigest() == digest
    installed = run_process(
        [str(destination), "--version"],
        env=env,
        capture_output=True,
        timeout=15,
        check=False,
    )
    assert installed.returncode == 0, installed.stderr.decode(errors="replace")
    assert installed.stdout.strip() == f"clud {version}".encode()


# The oldest public release whose installer defaults to the newest release.
# 2.8.59 is the first to read the Pages catalog. 2.8.48-2.8.56 fetch the retired
# talosbot.ai and fall back to the GitHub release manifest (#2449). It lists the
# new release, but it was written before promotion, so it names the previous
# stable as latest and the picker's default stays there; those binaries can
# still choose the new release by hand. Legacy hosts are unsupported (#2648).
CATALOG_MOVE_VERSION = "2.8.59"
LEGACY_ONLINE_HOST = "talosbot.ai"


def prior_discovery_version(catalog: dict, version: str) -> str | None:
    """Newest public release old enough to be older, new enough to reach today's catalog."""
    eligible = [
        row["version"]
        for row in catalog["releases"]
        if version_key(CATALOG_MOVE_VERSION) <= version_key(row["version"]) < version_key(version)
    ]
    return max(eligible, key=version_key, default=None)


def assert_older_installer_discovery(
    catalog: dict,
    os_name: str,
    arch: str,
    env: dict[str, str],
    destination: Path,
    version: str,
    digest: str,
    directory: Path,
) -> dict:
    """A fixed older public executable must discover and install today's stable."""
    prior_version = prior_discovery_version(catalog, version)
    if prior_version is None:
        # No stable-catalog release is both new enough to reach today's catalog
        # URL and older than this release, so cross-version discovery has nothing
        # it can download from. Record that gap in the evidence instead of
        # skipping: the acceptance aggregate requires one row per host, and a
        # skipped test would silently drop this host from it.
        return {
            "unavailable": "no catalog-aware prior release",
            "catalog_move_version": CATALOG_MOVE_VERSION,
            "legacy_host": LEGACY_ONLINE_HOST,
        }
    assert version_key(prior_version) < version_key(version)
    release = next(row for row in catalog["releases"] if row["version"] == prior_version)
    row = native_row(parse_platform_rows(release["platforms"]), os_name, arch)
    asset = row.asset
    payload = public_bytes(asset.urls[0])
    assert len(payload) == asset.size_bytes
    assert hashlib.sha256(payload).hexdigest() == asset.sha256
    executable = executable_bytes(row, payload)
    verify_direct_executable(executable, os_name, arch, public_executable_flavor(row))
    binary = directory / f"clud-{prior_version}-prior"
    binary.write_bytes(executable)
    binary.chmod(0o755)
    source = run_process(
        [str(binary), "--version"], env=env, capture_output=True, timeout=15, check=False
    )
    assert source.returncode == 0, source.stderr.decode(errors="replace")
    assert source.stdout.strip() == f"clud {prior_version}".encode()
    transcript = Path(os.environ["CLUD_PUBLIC_EVIDENCE"]).with_suffix(".older.terminal.log")
    assert_public_latest_install(binary, env, destination, version, digest, transcript)
    return {
        "source_version": prior_version,
        "source_sha256": asset.sha256,
        "source_url": asset.urls[0],
        "selected_version": version,
        "installed_sha256": digest,
        "transcript": transcript.name,
    }


def require_hosts(rows: list[dict], *args) -> None:
    require_evidence([parse_host_evidence(row) for row in rows], *args)


def require_guests(nixos: list[dict], distros: list[dict], *args) -> None:
    require_guest_evidence(
        [parse_guest_evidence(row) for row in nixos],
        [parse_guest_evidence(row) for row in distros],
        *args,
    )


def test_resolve_checks_channels_url_and_wire_shape(monkeypatch) -> None:
    """The workflow passes raw mode text and indexes the returned dict."""
    from io import BytesIO

    from ci import installer_public_catalog

    name = "clud-2.9.0-x86_64-unknown-linux-musl"
    url = f"https://github.com/talos-hq/clud/releases/download/v2.9.0/{name}"
    channels = {"latest-stable": "2.9.0"}
    row = {
        "platform": {"os": "linux", "arch": "x86_64"},
        "variant": {"flavor": "static-musl"},
        "asset": {
            "filename": name,
            "media_type": "application/octet-stream",
            "size_bytes": 100,
            "sha256": "a" * 64,
            "urls": [url],
        },
    }
    catalog = {"channels": channels, "releases": [{"version": "2.9.0", "platforms": [row]}]}

    class Response(BytesIO):
        def geturl(self) -> str:
            return ONLINE_URL

    monkeypatch.setattr(
        installer_public_catalog,
        "urlopen",
        lambda *_args, **_kwargs: Response(json.dumps(catalog).encode()),
    )
    expected = {
        "version": "2.9.0",
        "sha256": "a" * 64,
        "size_bytes": 100,
        "url": url,
        "filename": name,
    }
    assert resolve("released", "v2.9.0", "linux", "x86_64") == expected
    with pytest.raises(ValueError, match="invalid public installer mode"):
        resolve("other", "v2.9.0", "linux", "x86_64")
    with pytest.raises(ValueError, match="different version"):
        resolve("candidate", "v2.9.0", "linux", "x86_64")
    channels["candidate"] = "2.9.0"
    with pytest.raises(ValueError, match="became latest stable"):
        resolve("candidate", "v2.9.0", "linux", "x86_64")
    with pytest.raises(ValueError, match="exposes a candidate channel"):
        resolve("released", "v2.9.0", "linux", "x86_64")
    del channels["candidate"]
    row["asset"]["urls"] = [url + "?x"]
    with pytest.raises(ValueError, match="not fixed to the release tag"):
        resolve("released", "v2.9.0", "linux", "x86_64")


def test_public_aggregate_rejects_missing_and_changed_host_bytes() -> None:
    from ci.installer_public_evidence import REQUIRED_PUBLIC_HOST_TARGETS

    tag = "2.10.0"
    expected = {}
    all_rows = {}
    for target, (os_name, arch, _kind, _suffix) in TARGETS.items():
        url = f"https://github.com/talos-hq/clud/releases/download/{tag}/clud-{tag}-{target}"
        digest = "c" * 64 if target == "aarch64-unknown-linux-musl" else "a" * 64
        expected[target] = ExpectedAssetInfo(tag, digest, 100, url)
        all_rows[target] = {
            "mode": "candidate",
            "tag": tag,
            "version": tag,
            "os": os_name,
            "arch": arch,
            "sha256": digest,
            "size_bytes": 100,
            "asset_url": url,
            "resolved_path": "/user/bin/clud",
        }

    for mode in ReleaseEvidenceMode:
        rows = [{**all_rows[t], "mode": mode.value} for t in REQUIRED_PUBLIC_HOST_TARGETS[mode]]
        require_hosts(rows, expected, mode, tag)
        with pytest.raises(ValueError, match="missing"):
            require_hosts(rows[:-1], expected, mode, tag)
        with pytest.raises(ValueError, match="differs"):
            require_hosts([*rows[:-1], {**rows[-1], "sha256": "b" * 64}], expected, mode, tag)

    nixos = [
        {
            "mode": "candidate",
            "tag": tag,
            "version": tag,
            "host_arch": arch,
            "nix_ld": state,
            "sha256": expected[f"{arch}-unknown-linux-musl"].sha256,
            "resolved_path": "/home/alice/.local/bin/clud",
        }
        for arch in ("x86_64", "aarch64")
        for state in ("disabled", "enabled")
    ]
    distros = [
        {
            "mode": "candidate",
            "tag": tag,
            "version": tag,
            "host_arch": arch,
            "distro": distro,
            "sha256": expected[f"{arch}-unknown-linux-musl"].sha256,
            "resolved_path": "/home/alice/.local/bin/clud",
        }
        for distro, arch in (
            ("archlinux", "x86_64"),
            ("alpine", "x86_64"),
            ("ubuntu", "x86_64"),
            ("ubuntu", "aarch64"),
            ("debian", "x86_64"),
            ("debian", "aarch64"),
            ("fedora", "x86_64"),
            ("fedora", "aarch64"),
        )
    ]
    require_guests(nixos, distros, expected, ReleaseEvidenceMode.CANDIDATE, tag)
    for index in range(len(nixos)):
        with pytest.raises(ValueError, match="missing"):
            require_guests(nixos[:index] + nixos[index + 1 :], distros, expected, "candidate", tag)
    with pytest.raises(ValueError, match="missing"):
        require_guests(
            [*nixos[:-1], nixos[0]], distros, expected, ReleaseEvidenceMode.CANDIDATE, tag
        )
    for index in range(len(distros)):
        with pytest.raises(ValueError, match="missing"):
            require_guests(
                nixos,
                distros[:index] + distros[index + 1 :],
                expected,
                ReleaseEvidenceMode.CANDIDATE,
                tag,
            )
    with pytest.raises(ValueError, match="missing"):
        require_guests(
            nixos, [*distros[:-1], distros[0]], expected, ReleaseEvidenceMode.CANDIDATE, tag
        )
    wrong_arch = {**distros[-1], "sha256": expected["x86_64-unknown-linux-musl"].sha256}
    with pytest.raises(ValueError, match="differs"):
        require_guests(
            nixos,
            [*distros[:-1], wrong_arch],
            expected,
            ReleaseEvidenceMode.CANDIDATE,
            tag,
        )
    with pytest.raises(ValueError, match="missing"):
        require_guests(
            nixos,
            [row for row in distros if row["distro"] != "debian"],
            expected,
            ReleaseEvidenceMode.CANDIDATE,
            tag,
        )
    with pytest.raises(ValueError, match="missing"):
        require_guests(nixos[:-1], distros, expected, ReleaseEvidenceMode.CANDIDATE, tag)
    with pytest.raises(ValueError, match="differs"):
        require_guests(
            nixos,
            [*distros[:-1], {**distros[-1], "sha256": "b" * 64}],
            expected,
            ReleaseEvidenceMode.CANDIDATE,
            tag,
        )


def test_public_release_installs_by_name(installer_target, tmp_path: Path) -> None:  # noqa: F811
    tag = require_evidence_lane_input(
        "CLUD_PUBLIC_RELEASE_TAG",
        "CLUD_PUBLIC_EVIDENCE",
        "public release tag is provided by the release workflow",
    )
    mode = os.environ["CLUD_PUBLIC_MODE"]
    if mode not in {"candidate", "released"}:
        raise ValueError("invalid public release mode")
    version = tag.removeprefix("v")
    catalog_url = (
        f"https://github.com/talos-hq/clud/releases/download/{tag}/installer-candidate-manifest.json"
        if mode == "candidate"
        else ONLINE_URL
    )
    catalog = json.loads(public_bytes(catalog_url, 8 * 1024 * 1024))
    channel = "candidate" if mode == "candidate" else "latest-stable"
    assert catalog["channels"][channel] == version
    if mode == "candidate":
        assert catalog["channels"]["latest-stable"] != version
    else:
        assert "candidate" not in catalog["channels"]

    os_name = "windows" if IS_WINDOWS else "darwin" if IS_MACOS else "linux"
    arch = platform.machine().lower()
    arch = {"amd64": "x86_64", "arm64": "aarch64"}.get(arch, arch)
    release = next(row for row in catalog["releases"] if row["version"] == version)
    row = native_row(parse_platform_rows(release["platforms"]), os_name, arch)
    asset = row.asset
    payload = public_bytes(asset.urls[0])
    assert len(payload) == asset.size_bytes
    assert hashlib.sha256(payload).hexdigest() == asset.sha256
    # macOS rows are wheels since #2863; the installer extracts their clud.
    executable = executable_bytes(row, payload)
    digest = hashlib.sha256(executable).hexdigest()
    verify_direct_executable(executable, os_name, arch, public_executable_flavor(row))
    binary = tmp_path / f"clud-{version}-public"
    binary.write_bytes(executable)
    binary.chmod(0o755)

    env, destination = installer_target
    if os_name == "darwin":
        env["SHELL"] = "/bin/zsh"
    if mode == "candidate":
        env["CLUD_INSTALLER_CANDIDATE_TAG"] = tag
    else:
        env.pop("CLUD_INSTALLER_CANDIDATE_TAG", None)
    source = run_process(
        [str(binary), "--version"], env=env, capture_output=True, timeout=15, check=False
    )
    assert source.returncode == 0
    assert source.stdout.strip() == f"clud {version}".encode()
    result = run_process(
        [str(binary), "--installer", "--install-version", version, "--yes"],
        env=env,
        capture_output=True,
        timeout=120,
        check=False,
    )
    assert result.returncode == 0, result.stderr.decode(errors="replace")
    assert hashlib.sha256(destination.read_bytes()).hexdigest() == digest
    older_installer = {}
    if mode == "released":
        assert_public_latest_install(
            binary,
            env,
            destination,
            version,
            digest,
            Path(os.environ["CLUD_PUBLIC_EVIDENCE"]).with_suffix(".latest.terminal.log"),
        )
        older_installer = assert_older_installer_discovery(
            catalog, os_name, arch, env, destination, version, digest, tmp_path
        )

    if os_name == "windows":
        shell_evidence = assert_windows_shell_activation(env, destination, version)
        lines = [shell_evidence["powershell-7"], f"clud {version}"]
    else:
        shell = "/bin/zsh" if os_name == "darwin" else "/bin/bash"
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
    assert_public_lookup(lines, destination, version, os_name)
    evidence = {
        "mode": mode,
        "tag": tag,
        "version": version,
        "os": os_name,
        "arch": arch,
        "sha256": asset.sha256,
        "size_bytes": len(payload),
        "asset_url": asset.urls[0],
        "resolved_path": lines[0],
        "older_installer": older_installer,
    }
    if os_name == "windows":
        evidence["shell_lookup"] = shell_evidence
    output = Path(os.environ["CLUD_PUBLIC_EVIDENCE"])
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(evidence, sort_keys=True) + "\n", encoding="utf-8")
    print("PUBLIC_EVIDENCE " + json.dumps(evidence, sort_keys=True))
