import struct
import zipfile

import pytest

from ci import build_wheel
from ci import platforms as ci_platform
from ci.ci_types import StrIntMap, StrMap
from ci.kitty_wheel import KITTY_BUNDLE_FILES, KITTY_SOURCE_REVISION, add_kitty_bundle


@pytest.mark.parametrize(
    ("help_returncode", "help_output", "expected"),
    [
        (0, "--wait-exit", 0),
        (0, "Usage: wezterm-gui start", 1),
        (1, "--wait-exit", 1),
    ],
)
def test_native_windows_installed_console_help_smoke(
    monkeypatch, tmp_path, help_returncode, help_output, expected
):
    monkeypatch.setattr(ci_platform, "host_system", lambda: "Windows")
    monkeypatch.setattr(ci_platform, "host_machine", lambda: "AMD64")
    monkeypatch.setattr(build_wheel, "_installed_script", lambda name: tmp_path / name)
    calls = []

    class Result:
        def __init__(self, returncode=0, stdout="", stderr=""):
            self.returncode = returncode
            self.stdout = stdout
            self.stderr = stderr

    def fake_run(argv, **kwargs):
        calls.append(argv)
        if argv[-1] == "--version":
            return Result(stdout="wezterm 1.0")
        if argv[-2:] == ["start", "--help"]:
            return Result(help_returncode, help_output)
        if kwargs.get("input") and "bad" + " cmd" in kwargs["input"]:
            return Result(2, '{"permissionDecision":"deny"}')
        return Result()

    monkeypatch.setattr(build_wheel.process, "run", fake_run)
    assert build_wheel._verify_installed_smokes(env={}, target=None) == expected
    assert calls[-1] == [
        str(tmp_path.parent / "clud-kittyterm" / "wezterm.exe"),
        "start",
        "--help",
    ]


def test_windows_soldr_wheel_packages_prebuilt_executables(monkeypatch, tmp_path):
    target_dir = tmp_path / "target"
    binaries = target_dir / "x86_64-pc-windows-msvc" / "release"
    binaries.mkdir(parents=True)
    for name in build_wheel.REQUIRED_SCRIPTS:
        (binaries / f"{name}.exe").write_bytes(f"{name}-binary".encode())
    helper = binaries / "clud-kittyterm-paste.exe"
    helper_data = bytearray(0x46)
    helper_data[:2] = b"MZ"
    struct.pack_into("<I", helper_data, 0x3C, 0x40)
    helper_data[0x40:0x44] = b"PE\0\0"
    struct.pack_into("<H", helper_data, 0x44, 0x8664)
    helper.write_bytes(helper_data)
    bundle = tmp_path / "fork-build"
    for name in KITTY_BUNDLE_FILES:
        file = bundle / name
        file.parent.mkdir(parents=True, exist_ok=True)
        if name.lower().endswith((".exe", ".dll")):
            pe = bytearray(0x46)
            pe[:2] = b"MZ"
            struct.pack_into("<I", pe, 0x3C, 0x40)
            pe[0x40:0x44] = b"PE\0\0"
            struct.pack_into("<H", pe, 0x44, 0x8664)
            if name == "wezterm-gui.exe":
                pe.extend(b"wait-exit\0")
            file.write_bytes(pe)
        else:
            file.write_bytes(name.encode())
    (bundle / "SOURCE_REVISION").write_text(f"zackees/wezterm@{KITTY_SOURCE_REVISION}\n")
    monkeypatch.setenv("CLUD_KITTYTERM_BUNDLE_DIR", str(bundle))

    wheel = build_wheel.build_windows_wheel_from_binaries(
        target="x86_64-pc-windows-msvc",
        profile="release",
        target_dir=target_dir,
        dist_dir=tmp_path / "dist",
        version="2.5.4",
    )

    with zipfile.ZipFile(wheel) as archive:
        members = set(archive.namelist())
        assert "clud/__init__.py" in members
        for name in build_wheel.REQUIRED_SCRIPTS:
            assert f"clud-2.5.4.data/scripts/{name}.exe" in members
        assert "clud-2.5.4.dist-info/METADATA" in members
        assert "clud-2.5.4.dist-info/WHEEL" in members
        assert "clud-2.5.4.dist-info/RECORD" in members
        for name in (*KITTY_BUNDLE_FILES, "clud-kittyterm.lua", "clud-kittyterm-paste.exe"):
            assert f"clud-2.5.4.data/data/clud-kittyterm/{name}" in members


def test_windows_soldr_wheel_fails_closed_without_bundle(monkeypatch, tmp_path):
    monkeypatch.delenv("CLUD_KITTYTERM_BUNDLE_DIR", raising=False)
    with pytest.raises(RuntimeError, match="CLUD_KITTYTERM_BUNDLE_DIR"):
        build_wheel.build_windows_wheel_from_binaries(
            target="x86_64-pc-windows-msvc",
            profile="release",
            target_dir=tmp_path / "target",
            dist_dir=tmp_path / "dist",
            version="2.5.4",
        )
    assert not (tmp_path / "dist").exists()


def test_windows_soldr_wheel_fails_before_writing_without_paste_helper(monkeypatch, tmp_path):
    monkeypatch.setattr(build_wheel, "resolve_kitty_bundle", lambda: tmp_path)
    with pytest.raises(RuntimeError, match=r"clud-kittyterm-paste\.exe"):
        build_wheel.build_windows_wheel_from_binaries(
            target="x86_64-pc-windows-msvc",
            profile="release",
            target_dir=tmp_path / "target",
            dist_dir=tmp_path / "dist",
            version="2.5.4",
        )
    assert not (tmp_path / "dist").exists()


def test_windows_arm64_wheel_does_not_require_or_ship_x64_gui(monkeypatch, tmp_path):
    monkeypatch.delenv("CLUD_KITTYTERM_BUNDLE_DIR", raising=False)
    target = "aarch64-pc-windows-msvc"
    binaries = tmp_path / "target" / target / "release"
    binaries.mkdir(parents=True)
    for name in build_wheel.REQUIRED_SCRIPTS:
        (binaries / f"{name}.exe").write_bytes(f"{name}-arm64".encode())
    wheel = build_wheel.build_windows_wheel_from_binaries(
        target=target,
        profile="release",
        target_dir=tmp_path / "target",
        dist_dir=tmp_path / "dist",
        version="2.5.4",
    )
    assert wheel.name.endswith("-win_arm64.whl")
    with zipfile.ZipFile(wheel) as archive:
        assert not any("clud-kittyterm/" in name for name in archive.namelist())


def test_wheel_ships_exactly_one_script() -> None:
    """#1551: `clud` is multicall. `clud-cmd-scan`, `clud-block-bad-cmd`,
    `clud-shim` and every shim alias are names it installs itself under at
    launch, so no wheel carries (or can lose, #862 / #1544) a second script."""
    assert build_wheel.REQUIRED_SCRIPTS == ("clud",)


def _zip_modes(wheel) -> StrIntMap:
    """Unix permission bits per entry, as pip reads them from external_attr."""
    with zipfile.ZipFile(wheel) as archive:
        return StrIntMap({i.filename: (i.external_attr >> 16) & 0o7777 for i in archive.infolist()})


def _write_exec_script(archive: zipfile.ZipFile, name: str, data: bytes) -> None:
    info = zipfile.ZipInfo(name)
    info.external_attr = (0o100000 | 0o755) << 16
    archive.writestr(info, data)


def test_prune_preserves_script_exec_bits_from_0755_input(tmp_path) -> None:
    """#1544 end to end: extractall drops modes, so prune must restore them."""
    wheel = tmp_path / "clud-2.8.7-py3-none-manylinux_2_17_x86_64.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        for name in (*build_wheel.REQUIRED_SCRIPTS, "clud-ctrlc-probe"):
            _write_exec_script(archive, f"clud-2.8.7.data/scripts/{name}", b"binary")
        archive.writestr("clud-2.8.7.dist-info/RECORD", "clud-2.8.7.dist-info/RECORD,,\n")
    assert all(
        mode == 0o755 for name, mode in _zip_modes(wheel).items() if ".data/scripts/" in name
    )

    assert build_wheel.prune_nonproduction_scripts(wheel)

    modes = _zip_modes(wheel)
    scripts = {n: m for n, m in modes.items() if ".data/scripts/" in n}
    assert set(scripts) == {f"clud-2.8.7.data/scripts/{n}" for n in build_wheel.REQUIRED_SCRIPTS}
    assert all(mode == 0o755 for mode in scripts.values()), scripts
    # #1545: rewrite_wheel keeps each entry's original mode, RECORD included.
    assert modes["clud-2.8.7.dist-info/RECORD"] == 0o600


def test_maturin_wheel_prunes_the_test_only_ctrlc_probe(tmp_path) -> None:
    wheel = tmp_path / "clud-2.8.7-py3-none-manylinux_2_17_x86_64.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        for name in (*build_wheel.REQUIRED_SCRIPTS, "clud-ctrlc-probe"):
            # maturin stores scripts 0755; the prune must keep that.
            _write_exec_script(archive, f"clud-2.8.7.data/scripts/{name}", b"binary")
        archive.writestr("clud-2.8.7.dist-info/RECORD", "clud-2.8.7.dist-info/RECORD,,\n")

    assert build_wheel.prune_nonproduction_scripts(wheel)
    with zipfile.ZipFile(wheel) as archive:
        assert "clud-2.8.7.data/scripts/clud-ctrlc-probe" not in archive.namelist()
        # pip derives the installed mode from external_attr; 0644 here shipped
        # a non-executable `clud` from `pip install -U clud`.
        for info in archive.infolist():
            if ".data/scripts/" in info.filename:
                assert (info.external_attr >> 16) & 0o111, info.filename
    assert build_wheel.verify_wheel_scripts(wheel) == 0


def test_release_wheel_removes_elf_debug_gdb_metadata(monkeypatch, tmp_path) -> None:
    wheel = tmp_path / "clud-2.8.7-py3-none-manylinux_2_17_x86_64.whl"
    script = "clud-2.8.7.data/scripts/clud"
    with zipfile.ZipFile(wheel, "w") as archive:
        _write_exec_script(archive, script, b"\x7fELFdebug-gdb")
        archive.writestr("clud-2.8.7.dist-info/RECORD", "clud-2.8.7.dist-info/RECORD,,\n")

    class Result:
        returncode = 0

    monkeypatch.setenv("CARGO_BUILD_TARGET", "")
    monkeypatch.delenv("CC", raising=False)
    monkeypatch.delenv("OBJCOPY", raising=False)
    monkeypatch.setattr(
        build_wheel.shutil,
        "which",
        lambda candidate: candidate == "llvm-objcopy",
    )
    calls = []
    monkeypatch.setattr(
        build_wheel.process,
        "run",
        lambda argv, **kwargs: calls.append(argv) or Result(),
    )
    assert build_wheel.remove_elf_debug_metadata(wheel)
    assert calls
    assert calls[0][:2] == ["llvm-objcopy", "--remove-section=.debug_gdb_scripts"]
    # #1544: the repack must keep the script executable.
    assert _zip_modes(wheel)[script] == 0o755


def test_release_wheel_uses_target_prefixed_objcopy_when_llvm_is_absent(
    monkeypatch, tmp_path
) -> None:
    wheel = tmp_path / "clud-2.8.9-py3-none-manylinux_2_17_aarch64.whl"
    script = "clud-2.8.9.data/scripts/clud"
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr(script, b"\x7fELFdebug-gdb")
        archive.writestr("clud-2.8.9.dist-info/RECORD", "clud-2.8.9.dist-info/RECORD,,\n")

    cross_objcopy = "/toolchain/bin/aarch64-conda-linux-gnu-objcopy"
    # `cmd_wheel` builds maturin with a child-only target environment, then
    # strips the completed wheel in this parent process. The explicit target
    # must therefore still find the prepared cross objcopy without ambient
    # CARGO_BUILD_TARGET.
    monkeypatch.delenv("CARGO_BUILD_TARGET", raising=False)
    monkeypatch.setenv(
        "CC_aarch64_unknown_linux_gnu",
        "/toolchain/bin/aarch64-conda-linux-gnu-gcc",
    )
    monkeypatch.setattr(
        build_wheel.shutil,
        "which",
        lambda candidate: (
            candidate
            if candidate.replace("\\", "/").endswith("/aarch64-conda-linux-gnu-objcopy")
            else None
        ),
    )

    class Result:
        returncode = 0

    calls = []
    monkeypatch.setattr(
        build_wheel.process,
        "run",
        lambda argv, **kwargs: calls.append(argv) or Result(),
    )

    assert build_wheel.remove_elf_debug_metadata(wheel, target="aarch64-unknown-linux-gnu")
    assert calls[0][0].replace("\\", "/") == cross_objcopy


def test_release_wheel_falls_back_after_an_incompatible_target_objcopy(
    monkeypatch, tmp_path
) -> None:
    from pathlib import Path

    wheel = tmp_path / "clud-2.8.10-py3-none-manylinux_2_17_aarch64.whl"
    script = "clud-2.8.10.data/scripts/clud"
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr(script, b"\x7fELFdebug-gdb")
        archive.writestr("clud-2.8.10.dist-info/RECORD", "clud-2.8.10.dist-info/RECORD,,\n")

    first = "/toolchain/bin/aarch64-conda-linux-gnu-objcopy"
    fallback = "/toolchain/bin/objcopy"
    monkeypatch.setenv("CARGO_BUILD_TARGET", "aarch64-unknown-linux-gnu")
    monkeypatch.setenv(
        "CC_aarch64_unknown_linux_gnu",
        "/toolchain/bin/aarch64-conda-linux-gnu-gcc",
    )
    monkeypatch.setattr(
        build_wheel.shutil,
        "which",
        lambda candidate: candidate if candidate.replace("\\", "/") in {first, fallback} else None,
    )

    class Result:
        def __init__(self, returncode):
            self.returncode = returncode

    calls = []

    def fake_run(argv, **kwargs):
        calls.append(argv)
        script_path = Path(argv[2])
        if argv[0].replace("\\", "/") == first:
            script_path.write_bytes(b"corrupt")
            return Result(1)
        assert script_path.read_bytes() == b"\x7fELFdebug-gdb"
        return Result(0)

    monkeypatch.setattr(
        build_wheel.process,
        "run",
        fake_run,
    )

    assert build_wheel.remove_elf_debug_metadata(wheel)
    assert [call[0].replace("\\", "/") for call in calls] == [first, fallback]


def test_release_wheel_reports_missing_elf_objcopy(monkeypatch) -> None:
    import pytest

    monkeypatch.setenv("CARGO_BUILD_TARGET", "aarch64-unknown-linux-gnu")
    monkeypatch.delenv("CC", raising=False)
    monkeypatch.delenv("OBJCOPY", raising=False)
    monkeypatch.delenv("OBJCOPY_AARCH64_UNKNOWN_LINUX_GNU", raising=False)
    monkeypatch.delenv("CC_aarch64_unknown_linux_gnu", raising=False)
    monkeypatch.delenv("CC_AARCH64_UNKNOWN_LINUX_GNU", raising=False)
    monkeypatch.delenv("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER", raising=False)
    monkeypatch.setattr(build_wheel.shutil, "which", lambda _candidate: None)

    with pytest.raises(RuntimeError, match="ELF objcopy"):
        build_wheel.resolve_elf_objcopy()


def test_cross_target_does_not_derive_objcopy_from_generic_cc(monkeypatch) -> None:
    import pytest

    from ci import env

    monkeypatch.setenv("CARGO_BUILD_TARGET", "aarch64-unknown-linux-gnu")
    monkeypatch.setenv("CC", "/toolchain/bin/gcc")
    monkeypatch.delenv("OBJCOPY", raising=False)
    monkeypatch.delenv("OBJCOPY_AARCH64_UNKNOWN_LINUX_GNU", raising=False)
    monkeypatch.delenv("CC_aarch64_unknown_linux_gnu", raising=False)
    monkeypatch.delenv("CC_AARCH64_UNKNOWN_LINUX_GNU", raising=False)
    monkeypatch.delenv("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER", raising=False)
    monkeypatch.setattr(env, "host_target_triple", lambda: "x86_64-unknown-linux-gnu")
    attempted = []
    monkeypatch.setattr(
        build_wheel.shutil,
        "which",
        lambda candidate: attempted.append(candidate) or candidate == "/toolchain/bin/objcopy",
    )

    with pytest.raises(RuntimeError, match="ELF objcopy"):
        build_wheel.resolve_elf_objcopy()
    assert "/toolchain/bin/objcopy" not in attempted


def test_native_target_can_use_generic_objcopy(monkeypatch) -> None:
    from ci import env

    target = "x86_64-unknown-linux-gnu"
    monkeypatch.setenv("CARGO_BUILD_TARGET", target)
    monkeypatch.delenv("CC", raising=False)
    monkeypatch.delenv("OBJCOPY", raising=False)
    monkeypatch.delenv("OBJCOPY_X86_64_UNKNOWN_LINUX_GNU", raising=False)
    monkeypatch.delenv("CC_x86_64_unknown_linux_gnu", raising=False)
    monkeypatch.delenv("CC_X86_64_UNKNOWN_LINUX_GNU", raising=False)
    monkeypatch.delenv("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER", raising=False)
    monkeypatch.setattr(env, "host_target_triple", lambda: target)
    monkeypatch.setattr(build_wheel.shutil, "which", lambda candidate: candidate == "objcopy")

    assert build_wheel.resolve_elf_objcopy() == "objcopy"


def test_release_wheel_rejects_a_remaining_elf_debug_section(monkeypatch, tmp_path) -> None:
    import pytest

    wheel = tmp_path / "clud-2.8.7-py3-none-manylinux_2_17_x86_64.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr("clud-2.8.7.data/scripts/clud", b"\x7fELF")

    class Result:
        returncode = 0
        stdout = "  [1] .debug_info PROGBITS"

    monkeypatch.setattr(build_wheel.process, "run", lambda *args, **kwargs: Result())
    with pytest.raises(RuntimeError, match="retains debug"):
        build_wheel.verify_no_elf_debug_sections(wheel)


def test_local_webterm_companion_uses_the_configured_target_directory(
    monkeypatch, tmp_path
) -> None:
    target = "x86_64-pc-windows-msvc"
    companion = tmp_path / "clud-webterm" / "target" / target / "debug" / "clud-webterm.exe"
    companion.parent.mkdir(parents=True)
    companion.write_bytes(b"webterm")
    monkeypatch.setattr(build_wheel, "ROOT", tmp_path)

    class Result:
        returncode = 0

    monkeypatch.setattr(build_wheel.process, "run", lambda *args, **kwargs: Result())

    assert (
        build_wheel.build_local_webterm_companion(
            mode=build_wheel.BuildMode.DEV, target=target, env={}
        )
        == companion
    )


def test_local_windows_build_explicitly_builds_paste_helper(monkeypatch, tmp_path) -> None:
    monkeypatch.setattr(build_wheel, "ROOT", tmp_path)
    helper = (
        tmp_path
        / "custom-target"
        / "x86_64-pc-windows-msvc"
        / "release"
        / "clud-kittyterm-paste.exe"
    )
    helper.parent.mkdir(parents=True)
    data = bytearray(0x46)
    data[:2] = b"MZ"
    struct.pack_into("<I", data, 0x3C, 0x40)
    data[0x40:0x44] = b"PE\0\0"
    struct.pack_into("<H", data, 0x44, 0x8664)
    helper.write_bytes(data)
    calls = []

    class Result:
        returncode = 0

    monkeypatch.setattr(
        build_wheel.process,
        "run",
        lambda argv, **kwargs: calls.append((argv, kwargs)) or Result(),
    )
    env = {"CARGO_TARGET_DIR": "custom-target"}
    assert (
        build_wheel.build_local_kitty_paste_helper(mode=build_wheel.BuildMode.RELEASE, env=env)
        == helper
    )
    assert calls[0][0] == [
        "soldr",
        "build",
        "--manifest-path",
        str(tmp_path / "crates" / "clud-bin" / "Cargo.toml"),
        "--bin",
        "clud-kittyterm-paste",
        "--target",
        "x86_64-pc-windows-msvc",
        "--release",
    ]


@pytest.mark.parametrize("bundle_state", ["absent", "stale"])
def test_local_windows_build_rejects_bundle_before_maturin(
    monkeypatch, tmp_path, bundle_state
) -> None:
    from ci import env as build_env_module

    monkeypatch.setattr(build_wheel, "DIST", tmp_path / "dist")
    monkeypatch.setattr(build_wheel, "local_webterm_target", lambda: build_wheel.KITTY_TARGET)
    monkeypatch.setattr(build_env_module, "build_env", lambda: {})
    if bundle_state == "absent":
        monkeypatch.delenv("CLUD_KITTYTERM_BUNDLE_DIR", raising=False)
    else:
        bundle = tmp_path / "stale-bundle"
        for name in KITTY_BUNDLE_FILES:
            file = bundle / name
            file.parent.mkdir(parents=True, exist_ok=True)
            if name.lower().endswith((".exe", ".dll")):
                data = bytearray(0x46)
                data[:2] = b"MZ"
                struct.pack_into("<I", data, 0x3C, 0x40)
                data[0x40:0x44] = b"PE\0\0"
                struct.pack_into("<H", data, 0x44, 0x8664)
                if name == "wezterm-gui.exe":
                    data.extend(b"wait-exit")
                file.write_bytes(data)
            else:
                file.write_text(name)
        (bundle / "SOURCE_REVISION").write_text("zackees/wezterm@stale\n")
        monkeypatch.setenv("CLUD_KITTYTERM_BUNDLE_DIR", str(bundle))

    calls = []
    monkeypatch.setattr(build_wheel.process, "run", lambda *args, **kwargs: calls.append(args))

    with pytest.raises(RuntimeError, match=r"CLUD_KITTYTERM_BUNDLE_DIR|SOURCE_REVISION"):
        build_wheel.run_build(build_wheel.BuildMode.RELEASE)
    assert calls == []
    assert not build_wheel.DIST.exists()


def test_local_windows_build_rejects_paste_helper_before_maturin(monkeypatch, tmp_path):
    from ci import env as build_env_module

    monkeypatch.setattr(build_wheel, "DIST", tmp_path / "dist")
    monkeypatch.setattr(build_wheel, "local_webterm_target", lambda: build_wheel.KITTY_TARGET)
    monkeypatch.setattr(build_wheel, "resolve_kitty_bundle", lambda: tmp_path)
    monkeypatch.setattr(build_env_module, "build_env", lambda: {})
    calls = []

    class FailedBuild:
        returncode = 1

    monkeypatch.setattr(
        build_wheel.process,
        "run",
        lambda argv, **kwargs: calls.append(argv) or FailedBuild(),
    )

    with pytest.raises(RuntimeError, match="failed to build clud-kittyterm-paste"):
        build_wheel.run_build(build_wheel.BuildMode.RELEASE)
    assert len(calls) == 1
    assert calls[0][:2] == ["soldr", "build"]
    assert not build_wheel.DIST.exists()


def test_hook_rollout_target_is_a_dispatch_alias() -> None:
    """Whatever command the rollout migrates hook configs to must be a name
    `clud` answers to and the launcher materializes (#1551). Reads NEW_COMMAND
    from the rollout source so a rename cannot leave configs pointing at a name
    nothing serves (the #862 failure, now spelled as a missing alias)."""
    import re

    crate = build_wheel.ROOT / "crates" / "clud-bin" / "src"
    rollout = (crate / "block_bad_cmd_rollout.rs").read_text(encoding="utf-8")
    match = re.search(r'const NEW_COMMAND: &str = "([^"]+)"', rollout)
    assert match, "NEW_COMMAND not found in block_bad_cmd_rollout.rs"
    multicall = (crate / "multicall.rs").read_text(encoding="utf-8")
    assert f'pub const CMD_SCAN: &str = "{match.group(1)}";' in multicall, (
        f"hook rollout targets `{match.group(1)}` but clud does not dispatch that name"
    )
    assert "CMD_SCAN," in rollout, "the rollout must expose the alias it migrates to"


#: `[[bin]]` targets that never ship as wheel scripts: the Windows-only Kitty
#: paste helper (packed into the Kitty bundle), and the test-only probe that
#: `prune_nonproduction_scripts` strips. Feature-gated benches are exempt too.
NON_SHIPPED_BINS = {"clud-kittyterm-paste", "clud-ctrlc-probe"}


def _declared_bins() -> StrMap:
    """`[[bin]]` name -> its block text, from clud-bin's Cargo.toml."""
    import re

    cargo = (build_wheel.ROOT / "crates" / "clud-bin" / "Cargo.toml").read_text(encoding="utf-8")
    blocks = re.split(r"^\[\[bin\]\]\s*$", cargo, flags=re.MULTILINE)[1:]
    bins = StrMap()
    for block in blocks:
        block = re.split(r"^\[", block, maxsplit=1, flags=re.MULTILINE)[0]
        name = re.search(r'^name = "([^"]+)"', block, re.MULTILINE)
        assert name, block
        bins[name.group(1)] = block
    return bins


def test_cargo_toml_has_no_second_shipped_bin() -> None:
    """#1551: a new helper gets a dispatch name in `clud`
    (`crates/clud-bin/src/multicall.rs`), never a `[[bin]]`. Only `clud`,
    feature-gated benchmarks and the named non-shipped binaries may exist."""
    shipped = [
        name
        for name, block in _declared_bins().items()
        if name not in NON_SHIPPED_BINS and "required-features" not in block
    ]
    assert shipped == ["clud"], (
        f"crates/clud-bin/Cargo.toml declares shipped [[bin]] targets {shipped}; "
        "give a new helper a dispatch name in `clud` instead (#1551)"
    )


def test_required_scripts_are_declared_crate_binaries() -> None:
    """Every shipped script must be a real `[[bin]]` — a typo here would make
    the Windows packer fail at release time instead of test time."""
    declared = _declared_bins()
    for name in build_wheel.REQUIRED_SCRIPTS:
        assert name in declared, f"{name} is not a declared [[bin]] in clud-bin"


def test_every_dispatch_alias_is_materialized_by_the_launcher() -> None:
    """The alias list the test harness links (`ci.aliases.TEST_ALIASES`) names
    only aliases the binary dispatches."""
    from ci.aliases import TEST_ALIASES

    multicall = (build_wheel.ROOT / "crates" / "clud-bin" / "src" / "multicall.rs").read_text(
        encoding="utf-8"
    )
    for name in TEST_ALIASES:
        assert f'"{name}"' in multicall, f"{name} is not a multicall dispatch name"


def test_verify_windows_wheel_scripts_uses_target_not_host(monkeypatch, tmp_path):
    monkeypatch.setattr(ci_platform, "host_system", lambda: "Linux")
    wheel = tmp_path / "clud-2.3.0-py3-none-win_amd64.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        for name in build_wheel.REQUIRED_SCRIPTS:
            archive.writestr(f"clud-2.3.0.data/scripts/{name}.exe", b"")
        archive.writestr("clud-2.3.0.data/scripts/clud-webterm.exe", b"")
        archive.writestr("clud-2.3.0.dist-info/WHEEL", "Wheel-Version: 1.0\n")
    bundle = tmp_path / "fork-build"
    for name in KITTY_BUNDLE_FILES:
        file = bundle / name
        file.parent.mkdir(parents=True, exist_ok=True)
        if name.lower().endswith((".exe", ".dll")):
            pe = bytearray(0x46)
            pe[:2] = b"MZ"
            struct.pack_into("<I", pe, 0x3C, 0x40)
            pe[0x40:0x44] = b"PE\0\0"
            struct.pack_into("<H", pe, 0x44, 0x8664)
            if name == "wezterm-gui.exe":
                pe.extend(b"wait-exit\0")
            file.write_bytes(pe)
        else:
            file.write_bytes(name.encode())
    (bundle / "SOURCE_REVISION").write_text(f"zackees/wezterm@{KITTY_SOURCE_REVISION}\n")
    config = tmp_path / "clud-kittyterm.lua"
    config.write_text("return {}\n")
    helper = tmp_path / "clud-kittyterm-paste.exe"
    helper_data = bytearray(0x46)
    helper_data[:2] = b"MZ"
    struct.pack_into("<I", helper_data, 0x3C, 0x40)
    helper_data[0x40:0x44] = b"PE\0\0"
    struct.pack_into("<H", helper_data, 0x44, 0x8664)
    helper.write_bytes(helper_data)
    add_kitty_bundle(wheel, bundle, config, "x86_64-pc-windows-msvc", helper)

    assert build_wheel.verify_wheel_scripts(wheel) == 0


def test_verify_windows_wheel_scripts_requires_the_webterm_companion(monkeypatch, tmp_path):
    monkeypatch.setattr(ci_platform, "host_system", lambda: "Linux")
    wheel = tmp_path / "clud-2.3.0-py3-none-win_amd64.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        for name in build_wheel.REQUIRED_SCRIPTS:
            archive.writestr(f"clud-2.3.0.data/scripts/{name}.exe", b"")

    assert build_wheel.verify_wheel_scripts(wheel) == 1


def test_verify_macos_wheel_scripts_requires_the_webterm_companion(monkeypatch, tmp_path):
    monkeypatch.setattr(ci_platform, "host_system", lambda: "Linux")
    wheel = tmp_path / "clud-2.3.0-py3-none-macosx_11_0_arm64.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        for name in build_wheel.REQUIRED_SCRIPTS:
            archive.writestr(f"clud-2.3.0.data/scripts/{name}", b"")

    assert build_wheel.verify_wheel_scripts(wheel) == 1


def test_verify_windows_wheel_scripts_rejects_a_second_helper_binary(monkeypatch, tmp_path):
    """A wheel carrying `clud-shim.exe` beside `clud.exe` is a #1551 regression."""
    monkeypatch.setattr(ci_platform, "host_system", lambda: "Linux")
    wheel = tmp_path / "clud-2.3.0-py3-none-win_amd64.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr("clud-2.3.0.data/scripts/clud.exe", b"")
        archive.writestr("clud-2.3.0.data/scripts/clud-webterm.exe", b"")
        archive.writestr("clud-2.3.0.data/scripts/clud-shim.exe", b"")

    assert build_wheel.verify_wheel_scripts(wheel) == 1


def test_wheels_changed_since_ignores_stale_wheels(monkeypatch, tmp_path):
    monkeypatch.setattr(build_wheel, "DIST", tmp_path)
    stale = tmp_path / "clud-2.2.0-py3-none-any.whl"
    stale.write_bytes(b"old")
    before = build_wheel.wheel_snapshot()

    fresh = tmp_path / "clud-2.3.0-py3-none-any.whl"
    fresh.write_bytes(b"new")

    assert build_wheel.wheels_changed_since(before) == [fresh]


@pytest.mark.parametrize(
    ("target", "expected_tag"),
    [
        ("x86_64-unknown-linux-gnu", "linux_x86_64"),
        ("aarch64-unknown-linux-gnu", "linux_aarch64"),
        ("x86_64-apple-darwin", "macosx_10_15_x86_64"),
        ("aarch64-apple-darwin", "macosx_11_0_arm64"),
    ],
)
def test_build_wheel_from_binaries_packages_non_windows_targets(
    tmp_path, target: str, expected_tag: str
) -> None:
    """#3571: dev CI builds pack prebuilt binaries directly with 0755 modes and valid RECORD."""
    import base64
    import hashlib
    import stat

    from ci import check_wheel_modes

    target_dir = tmp_path / "target"
    binaries = target_dir / target / "debug"
    binaries.mkdir(parents=True)
    payload = b"\x7fELF-fake-clud-binary" if "linux" in target else b"\xcf\xfa\xed\xfe-fake-macho"
    (binaries / "clud").write_bytes(payload)

    wheel = build_wheel.build_wheel_from_binaries(
        target=target,
        profile="debug",
        target_dir=target_dir,
        dist_dir=tmp_path / "dist",
        version="2.8.90",
        compresslevel=1,
    )

    assert wheel.name == f"clud-2.8.90-py3-none-{expected_tag}.whl"
    script_member = "clud-2.8.90.data/scripts/clud"
    with zipfile.ZipFile(wheel) as archive:
        members = set(archive.namelist())
        assert "clud/__init__.py" in members
        assert script_member in members
        assert archive.read(script_member) == payload
        script_info = archive.getinfo(script_member)
        assert script_info.external_attr >> 16 == (stat.S_IFREG | 0o755)
        wheel_meta = archive.read("clud-2.8.90.dist-info/WHEEL").decode()
        assert f"Tag: py3-none-{expected_tag}\n" in wheel_meta
        metadata = archive.read("clud-2.8.90.dist-info/METADATA").decode()
        assert "Version: 2.8.90\n" in metadata
        record = archive.read("clud-2.8.90.dist-info/RECORD").decode()
        digest = base64.urlsafe_b64encode(hashlib.sha256(payload).digest()).rstrip(b"=").decode()
        assert f"{script_member},sha256={digest},{len(payload)}" in record
    assert check_wheel_modes.check_wheel(wheel) == []
    if "linux" in target:
        assert build_wheel.verify_wheel_scripts(wheel) == 0


@pytest.mark.parametrize("target", ["x86_64-unknown-linux-gnu", "aarch64-apple-darwin"])
def test_build_wheel_from_binaries_fails_closed_when_binary_missing(tmp_path, target: str) -> None:
    with pytest.raises(RuntimeError, match="missing"):
        build_wheel.build_wheel_from_binaries(
            target=target,
            profile="debug",
            target_dir=tmp_path / "target",
            dist_dir=tmp_path / "dist",
            version="2.8.90",
            compresslevel=1,
        )
    assert not (tmp_path / "dist").exists()


def test_build_wheel_from_binaries_rejects_unsupported_target(tmp_path) -> None:
    with pytest.raises(ValueError, match="unsupported wheel target"):
        build_wheel.build_wheel_from_binaries(
            target="sparc-unknown-none",
            profile="debug",
            target_dir=tmp_path / "target",
            dist_dir=tmp_path / "dist",
            version="2.8.90",
        )
