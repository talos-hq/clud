import base64
import hashlib
import struct
import zipfile

from ci.webterm_wheel import (
    add_companion,
    companion_name,
    desktop_target,
    restore_cached_companion,
    store_cached_companion,
    webterm_input_digest,
    wheel_has_companion,
)


def _minimal_pe_x64() -> bytes:
    pe_offset = 0x80
    buf = bytearray(pe_offset + 6)
    buf[0:2] = b"MZ"
    struct.pack_into("<I", buf, 0x3C, pe_offset)
    buf[pe_offset : pe_offset + 4] = b"PE\x00\x00"
    struct.pack_into("<H", buf, pe_offset + 4, 0x8664)
    return bytes(buf)


def test_desktop_target_recognizes_only_desktop_wheels() -> None:
    assert desktop_target("x86_64-pc-windows-msvc")
    assert desktop_target("aarch64-apple-darwin")
    assert not desktop_target("x86_64-unknown-linux-gnu")


def test_add_companion_updates_record_and_replaces_old_binary(tmp_path) -> None:
    wheel = tmp_path / "clud-2.7.1-py3-none-win_amd64.whl"
    companion = tmp_path / companion_name("x86_64-pc-windows-msvc")
    companion.write_bytes(b"new-webterm")
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr("clud-2.7.1.dist-info/WHEEL", "Wheel-Version: 1.0\n")
        archive.writestr("clud-2.7.1.data/scripts/clud-webterm.exe", b"old-webterm")
        archive.writestr("clud-2.7.1.dist-info/RECORD", "stale")

    add_companion(wheel, companion, "x86_64-pc-windows-msvc")

    with zipfile.ZipFile(wheel) as archive:
        script = "clud-2.7.1.data/scripts/clud-webterm.exe"
        assert archive.read(script) == b"new-webterm"
        record = archive.read("clud-2.7.1.dist-info/RECORD").decode()
    digest = base64.urlsafe_b64encode(hashlib.sha256(b"new-webterm").digest()).rstrip(b"=").decode()
    assert f"{script},sha256={digest},11" in record
    assert wheel_has_companion(wheel, "x86_64-pc-windows-msvc")


def test_add_companion_keeps_large_members_compressed_and_record_valid(tmp_path) -> None:
    wheel = tmp_path / "clud-2.7.1-py3-none-win_amd64.whl"
    companion = tmp_path / "clud-webterm.exe"
    companion.write_bytes(b"MZ" + b"w" * 1_000_000)
    runtime = "clud-2.7.1.data/data/clud-kittyterm/wezterm-gui.exe"
    runtime_data = b"MZ" + b"r" * 2_000_000
    with zipfile.ZipFile(wheel, "w", compression=zipfile.ZIP_DEFLATED) as archive:
        info = zipfile.ZipInfo(runtime)
        info.compress_type = zipfile.ZIP_DEFLATED
        info.external_attr = 0o755 << 16
        archive.writestr(info, runtime_data)
        archive.writestr("clud-2.7.1.dist-info/WHEEL", "Wheel-Version: 1.0\n")
        archive.writestr("clud-2.7.1.dist-info/RECORD", "stale")

    add_companion(wheel, companion, "x86_64-pc-windows-msvc")

    with zipfile.ZipFile(wheel) as archive:
        script = "clud-2.7.1.data/scripts/clud-webterm.exe"
        assert archive.getinfo(runtime).compress_type == zipfile.ZIP_DEFLATED
        assert archive.getinfo(runtime).external_attr == 0o755 << 16
        assert archive.getinfo(script).compress_type == zipfile.ZIP_DEFLATED
        assert archive.read(runtime) == runtime_data
        record = archive.read("clud-2.7.1.dist-info/RECORD").decode()
        for name, data in ((runtime, runtime_data), (script, companion.read_bytes())):
            digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode()
            assert f"{name},sha256={digest},{len(data)}" in record
    assert wheel.stat().st_size < 50_000


def test_webterm_input_digest_tracks_source_and_ignores_target_dir(tmp_path) -> None:
    src = tmp_path / "clud-webterm"
    (src / "src").mkdir(parents=True)
    (src / "Cargo.toml").write_text("[package]\nname = 'clud-webterm'\n", encoding="utf-8")
    (src / "src" / "main.rs").write_text("fn main() {}\n", encoding="utf-8")

    d1 = webterm_input_digest(src, "x86_64-pc-windows-msvc", "debug", "rustc 1.98.1")
    # Build outputs inside clud-webterm/target/ must not perturb the input digest.
    (src / "target" / "debug").mkdir(parents=True)
    (src / "target" / "debug" / "scratch.o").write_bytes(b"transient")
    d2 = webterm_input_digest(src, "x86_64-pc-windows-msvc", "debug", "rustc 1.98.1")
    assert d1 == d2

    # Any change in source, target, profile, or rustc version must change the digest.
    (src / "src" / "main.rs").write_text("fn main() { println!(\"hi\"); }\n", encoding="utf-8")
    assert webterm_input_digest(src, "x86_64-pc-windows-msvc", "debug", "rustc 1.98.1") != d1
    assert webterm_input_digest(src, "aarch64-pc-windows-msvc", "debug", "rustc 1.98.1") != d1
    assert webterm_input_digest(src, "x86_64-pc-windows-msvc", "release", "rustc 1.98.1") != d1
    assert webterm_input_digest(src, "x86_64-pc-windows-msvc", "debug", "rustc 1.99.0") != d1


def test_webterm_cache_stores_valid_binary_and_rejects_corrupt_entries(tmp_path) -> None:
    cache_dir = tmp_path / "cache"
    built = tmp_path / "built" / "clud-webterm.exe"
    built.parent.mkdir()
    pe_bytes = _minimal_pe_x64()
    built.write_bytes(pe_bytes)

    stored = store_cached_companion(
        cache_dir,
        built,
        target="x86_64-pc-windows-msvc",
        profile="debug",
        digest="abc123",
    )
    assert stored is not None
    assert stored.is_file()

    dest = tmp_path / "restored" / "clud-webterm.exe"
    assert restore_cached_companion(
        cache_dir,
        dest,
        target="x86_64-pc-windows-msvc",
        profile="debug",
        digest="abc123",
    )
    assert dest.read_bytes() == pe_bytes

    # Corrupting the cached entry must fail closed (miss) instead of reusing bad bytes.
    stored.write_bytes(b"not-a-pe-binary")
    dest2 = tmp_path / "restored2" / "clud-webterm.exe"
    assert not restore_cached_companion(
        cache_dir,
        dest2,
        target="x86_64-pc-windows-msvc",
        profile="debug",
        digest="abc123",
    )
    assert not dest2.exists()
