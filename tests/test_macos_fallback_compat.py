"""macOS 11.0+ compatibility guardrails for `claude_js_fallback` and `clud` (#3529).

- Always runs cross-platform source-pin checks ensuring `claude_js_fallback.rs`
  stays pinned on a macOS 11.0-compatible Node LTS major (<= 22, since Node 24+
  requires macOS 13.5+) and on pure-JS `@anthropic-ai/claude-code@2.1.112`, and
  that `macho_compat.rs` excludes `libicucore.A.dylib`.
- On native macOS (`ci-macos`), inspects the built `clud` binary with `otool -l`
  and `otool -L` to verify its `minos` floor (`<= 11.0` arm64, `<= 10.15` x64)
  and absence of `libicucore.A.dylib`.
- When `CLUD_TEST_AUDIT_MACOS_TARBALLS=1` is set, downloads the SHA-256
  pinned Node.js `darwin-arm64`/`darwin-x64` and `@anthropic-ai/claude-code`
  tarballs and audits every Mach-O binary (`bin/node`, `vendor/ripgrep/*/rg`)
  for `minos <= 11.0.0` and baseline macOS 11.0 system dylibs only.
"""

from __future__ import annotations

import hashlib
import io
import json
import os
import re
import struct
import tarfile
import urllib.request
from dataclasses import dataclass
from pathlib import Path

import pytest

from ci.platforms import IS_MACOS, host_machine
from tests import process

ROOT = Path(__file__).resolve().parent.parent
FALLBACK_RS = ROOT / "crates" / "clud-bin" / "src" / "claude_js_fallback.rs"
MACHO_RS = ROOT / "crates" / "clud-bin" / "src" / "macho_compat.rs"

BASELINE_MACOS_11_DYLIBS = frozenset(
    {
        "/usr/lib/libSystem.B.dylib",
        "/usr/lib/libc++.1.dylib",
        "/usr/lib/libiconv.2.dylib",
        "/System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation",
        "/System/Library/Frameworks/Security.framework/Versions/A/Security",
    }
)


def _extract_const(text: str, name: str) -> str:
    match = re.search(rf'pub const {name}: &str =\s+"([^"]+)";', text)
    assert match is not None, f"missing constant {name}"
    return match.group(1)


@dataclass(frozen=True, order=True)
class _MachoVersion:
    major: int
    minor: int
    patch: int


@dataclass(frozen=True)
class _MachoInfo:
    minos: _MachoVersion | None
    dylibs: list[str]


def _parse_macho64(data: bytes) -> _MachoInfo:
    magic = struct.unpack_from("<I", data, 0)[0]
    assert magic == 0xFEEDFACF, f"expected 64-bit Mach-O, got {hex(magic)}"
    ncmds = struct.unpack_from("<I", data, 16)[0]
    off = 32
    minos: _MachoVersion | None = None
    dylibs: list[str] = []
    for _ in range(ncmds):
        cmd, cmdsize = struct.unpack_from("<II", data, off)
        if cmd == 0x32:
            mo = struct.unpack_from("<I", data, off + 12)[0]
            minos = _MachoVersion(mo >> 16, (mo >> 8) & 0xFF, mo & 0xFF)
        elif cmd == 0x24:
            mo = struct.unpack_from("<I", data, off + 8)[0]
            minos = _MachoVersion(mo >> 16, (mo >> 8) & 0xFF, mo & 0xFF)
        elif cmd in (0x0C, 0x80000018, 0x8000001F, 0x80000023, 0x20):
            str_off = struct.unpack_from("<I", data, off + 8)[0]
            raw = data[off + str_off : off + cmdsize].split(b"\x00", 1)[0]
            path = raw.decode("utf-8", "replace")
            if path:
                dylibs.append(path)
        off += cmdsize
    return _MachoInfo(minos=minos, dylibs=dylibs)


def test_pinned_node_and_claude_js_constants_preserve_macos_11_floor() -> None:
    fallback_text = FALLBACK_RS.read_text(encoding="utf-8")
    macho_text = MACHO_RS.read_text(encoding="utf-8")

    node_ver = _extract_const(fallback_text, "NODE_VERSION")
    legacy_intel_ver = _extract_const(fallback_text, "LEGACY_INTEL_MACOS_NODE_VERSION")
    claude_ver = _extract_const(fallback_text, "CLAUDE_JS_VERSION")
    major = int(node_ver.split(".")[0])
    assert 18 <= major <= 22, (
        f"NODE_VERSION={node_ver!r} must stay on a macOS 11.0-compatible Node LTS major (<= 22); "
        "Node 24+ raises minos to macOS 13.5"
    )
    assert int(legacy_intel_ver.split(".")[0]) <= 20, (
        f"LEGACY_INTEL_MACOS_NODE_VERSION={legacy_intel_ver!r} "
        "must preserve macOS 10.15 Catalina floor"
    )
    assert claude_ver == "2.1.112", f"unexpected CLAUDE_JS_VERSION={claude_ver!r}"
    allowlist_block = macho_text.split("BASELINE_MACOS_11_DYLIBS")[1].split("];")[0]
    assert "libicucore.A.dylib" not in allowlist_block


@pytest.mark.skipif(not IS_MACOS, reason="native macOS Mach-O check")
def test_built_clud_binary_honors_macos_deployment_target_without_libicucore() -> None:
    from test_hello import CLUD

    otool_libs = process.run(
        ["otool", "-L", CLUD],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert otool_libs.returncode == 0, otool_libs.stderr
    assert "libicucore" not in otool_libs.stdout, otool_libs.stdout

    otool_load = process.run(
        ["otool", "-l", CLUD],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert otool_load.returncode == 0, otool_load.stderr
    minos_match = re.search(r"minos\s+(\d+)\.(\d+)", otool_load.stdout)
    assert minos_match is not None, otool_load.stdout
    minos = (int(minos_match.group(1)), int(minos_match.group(2)))
    max_floor = (11, 0) if host_machine() == "arm64" else (10, 15)
    assert minos <= max_floor, f"clud Mach-O minos {minos} exceeds floor {max_floor}"


@pytest.mark.skipif(
    os.environ.get("CLUD_TEST_AUDIT_MACOS_TARBALLS") != "1",
    reason="set CLUD_TEST_AUDIT_MACOS_TARBALLS=1 to download and audit upstream macOS tarballs",
)
def test_pinned_upstream_macos_fallback_tarballs_pass_full_macho_audit() -> None:
    fallback_text = FALLBACK_RS.read_text(encoding="utf-8")
    node_ver = _extract_const(fallback_text, "NODE_VERSION")
    legacy_intel_ver = _extract_const(fallback_text, "LEGACY_INTEL_MACOS_NODE_VERSION")
    legacy_intel_sha = _extract_const(fallback_text, "LEGACY_INTEL_MACOS_NODE_SHA256")
    claude_ver = _extract_const(fallback_text, "CLAUDE_JS_VERSION")

    node_targets = [
        (
            node_ver,
            "darwin-arm64",
            re.search(
                r'platform_tag:\s*"darwin-arm64",\s*sha256:\s*"([0-9a-f]{64})"', fallback_text
            ),
            _MachoVersion(11, 0, 0),
        ),
        (
            node_ver,
            "darwin-x64",
            re.search(r'platform_tag:\s*"darwin-x64",\s*sha256:\s*"([0-9a-f]{64})"', fallback_text),
            _MachoVersion(11, 0, 0),
        ),
    ]
    for ver, tag, sha_match, max_minos in node_targets:
        assert sha_match is not None, f"missing sha256 for {tag}"
        url = f"https://nodejs.org/dist/v{ver}/node-v{ver}-{tag}.tar.gz"
        raw = urllib.request.urlopen(url, timeout=60).read()
        assert hashlib.sha256(raw).hexdigest() == sha_match.group(1)
        with tarfile.open(fileobj=io.BytesIO(raw), mode="r:gz") as tf:
            node_member = next(
                m for m in tf.getmembers() if m.isfile() and m.name.endswith("/bin/node")
            )
            extracted = tf.extractfile(node_member)
            assert extracted is not None
            data = extracted.read()
        info = _parse_macho64(data)
        assert info.minos is not None, f"node {ver} {tag} missing minos"
        assert info.minos <= max_minos, f"node {ver} {tag} minos={info.minos}"
        assert set(info.dylibs) <= BASELINE_MACOS_11_DYLIBS, (
            f"node {ver} {tag} unexpected: {info.dylibs}"
        )
        assert b"_ubrk_clone" not in data

    # Verify 2017 Intel Mac Catalina (10.15.0) Node archive.
    legacy_url = (
        f"https://nodejs.org/dist/v{legacy_intel_ver}/node-v{legacy_intel_ver}-darwin-x64.tar.gz"
    )
    legacy_raw = urllib.request.urlopen(legacy_url, timeout=60).read()
    assert hashlib.sha256(legacy_raw).hexdigest() == legacy_intel_sha
    with tarfile.open(fileobj=io.BytesIO(legacy_raw), mode="r:gz") as tf:
        node_member = next(
            m for m in tf.getmembers() if m.isfile() and m.name.endswith("/bin/node")
        )
        extracted = tf.extractfile(node_member)
        assert extracted is not None
        legacy_data = extracted.read()
    legacy_info = _parse_macho64(legacy_data)
    assert legacy_info.minos is not None, "legacy intel node missing minos"
    assert legacy_info.minos <= _MachoVersion(10, 15, 0), (
        f"legacy intel node minos={legacy_info.minos}"
    )
    assert set(legacy_info.dylibs) <= BASELINE_MACOS_11_DYLIBS, (
        f"legacy intel node dylibs: {legacy_info.dylibs}"
    )
    assert b"_ubrk_clone" not in legacy_data

    meta = json.loads(
        urllib.request.urlopen(
            f"https://registry.npmjs.org/@anthropic-ai/claude-code/{claude_ver}", timeout=30
        ).read()
    )
    pkg_raw = urllib.request.urlopen(meta["dist"]["tarball"], timeout=60).read()
    with tarfile.open(fileobj=io.BytesIO(pkg_raw), mode="r:gz") as tf:
        for member in tf.getmembers():
            if not member.isfile() or "darwin" not in member.name or "audio-capture" in member.name:
                continue
            extracted = tf.extractfile(member)
            assert extracted is not None
            data = extracted.read()
            if data[:4] == b"\xcf\xfa\xed\xfe":
                pkg_info = _parse_macho64(data)
                assert pkg_info.minos is not None, f"{member.name} missing minos"
                assert pkg_info.minos <= _MachoVersion(11, 0, 0), (
                    f"{member.name} minos={pkg_info.minos}"
                )
                assert set(pkg_info.dylibs) <= BASELINE_MACOS_11_DYLIBS, (
                    f"{member.name} unexpected dylibs: {pkg_info.dylibs}"
                )
                assert b"_ubrk_clone" not in data
