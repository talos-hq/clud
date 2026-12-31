"""Acceptance checks for the release-backed installer catalog."""

from __future__ import annotations

import json
import struct
from io import BytesIO
from zipfile import ZipFile

import pytest

from installer import catalog
from installer.catalog import (
    TARGETS,
    candidate_catalog_from_release,
    catalog_from_releases,
    executable_member,
    verify_static_musl_elf,
    version_key,
)
from installer.site import build_site, published_paths, render_page
from installer.verify_site import verify
from installer.wire import (
    CatalogAssetWire,
    GithubRelease,
    PlatformRowWire,
    parse_catalog,
    parse_github_release,
    parse_verified_assets,
)


def wheel(executable: str, data: bytes) -> bytes:
    output = BytesIO()
    with ZipFile(output, "w") as archive:
        archive.writestr(f"clud-2.9.0.data/scripts/{executable}", data)
        if executable == "clud.exe":
            archive.writestr("clud-2.9.0.data/scripts/clud", b"\x7fELFportable-fixture")
    return output.getvalue()


def pe_x64() -> bytes:
    payload = bytearray(160)
    payload[:2] = b"MZ"
    struct.pack_into("<I", payload, 0x3C, 128)
    payload[128:132] = b"PE\0\0"
    struct.pack_into("<H", payload, 132, 0x8664)
    return bytes(payload)


def release(version: str, url: str, payload: bytes) -> dict:
    import hashlib

    return {
        "tag_name": version,
        "published_at": "2026-09-01T00:00:00Z",
        "assets": [
            {
                "name": f"clud-{version}-py3-none-{platform}.whl",
                "browser_download_url": url,
                "digest": "sha256:" + hashlib.sha256(payload).hexdigest(),
                "size": len(payload),
            }
            for platform in TARGETS
        ],
    }


def asset_of(row: PlatformRowWire) -> CatalogAssetWire:
    assert "asset" in row
    return row["asset"]


def flavor_of(row: PlatformRowWire) -> str:
    assert "variant" in row
    assert "flavor" in row["variant"]
    return row["variant"]["flavor"]


def reusable(published: catalog.CatalogWire):
    return parse_verified_assets(json.dumps(published), catalog.ACCEPTED_ONLINE_URLS)


def parsed(*releases: dict) -> list[GithubRelease]:
    return [parse_github_release(release) for release in releases]


def test_semantic_version_sort_and_prerelease_not_latest() -> None:
    data = wheel("clud.exe", b"MZpayload")
    releases = [
        release("2.9.0", "https://example.com/29", data),
        release("2.10.0-rc.1", "https://example.com/210rc", data),
        release("2.10.0", "https://example.com/210", data),
    ]
    catalog = catalog_from_releases(parsed(*releases), lambda _: data)
    assert [entry["version"] for entry in catalog["releases"]] == ["2.10.0", "2.9.0"]
    assert catalog["channels"]["latest-stable"] == "2.10.0"
    assert version_key("2.10.0") > version_key("2.9.0")
    assert version_key("2.10.0-rc.10") > version_key("2.10.0-rc.9")
    assert version_key("2.10.0") > version_key("2.10.0-rc.10")


def test_reject_changed_published_bytes() -> None:
    data = wheel("clud.exe", b"MZpayload")
    with pytest.raises(ValueError, match="digest/size mismatch"):
        catalog_from_releases(
            parsed(release("2.9.0", "https://example.com", data)), lambda _: data + b"changed"
        )


def test_cached_catalog_reuses_only_unchanged_verified_release_assets() -> None:
    old_wheel = wheel("clud.exe", b"MZprevious")
    new_wheel = wheel("clud.exe", b"MZnew-release")
    old_release = release("2.9.0", "https://example.com/29", old_wheel)
    cached = catalog_from_releases(parsed(old_release), lambda _: old_wheel)
    new_release = release("2.10.0", "https://example.com/210", new_wheel)

    catalog = catalog_from_releases(
        parsed(old_release, new_release),
        lambda url: new_wheel if url.endswith("210") else pytest.fail("unchanged asset fetched"),
        verified_assets=reusable(cached),
    )

    assert catalog["channels"]["latest-stable"] == "2.10.0"
    assert [item["version"] for item in catalog["releases"]] == ["2.10.0", "2.9.0"]


def test_cached_catalog_refetches_release_asset_when_digest_changes() -> None:
    old_wheel = wheel("clud.exe", b"MZprevious")
    changed_wheel = wheel("clud.exe", b"MZchanged")
    old_release = release("2.9.0", "https://example.com/29", old_wheel)
    changed_release = release("2.9.0", "https://example.com/29", changed_wheel)
    cached = catalog_from_releases(parsed(old_release), lambda _: old_wheel)

    catalog = catalog_from_releases(
        parsed(changed_release), lambda _: changed_wheel, verified_assets=reusable(cached)
    )

    asset = next(
        asset_of(entry)
        for entry in catalog["releases"][0]["platforms"]
        if entry["platform"]["os"] == "windows" and entry["platform"]["arch"] == "x86_64"
    )
    assert asset["sha256"] != asset_of(cached["releases"][0]["platforms"][0])["sha256"]


def test_reject_wheel_without_real_clud() -> None:
    with pytest.raises(ValueError, match="exactly one"):
        executable_member(wheel("other.exe", b"MZpayload"), "clud.exe")
    with pytest.raises(ValueError, match="not a PE"):
        executable_member(wheel("clud.exe", b"invalid"), "clud.exe")


def test_pages_paths_root_serves_page_and_only_manifest_link(tmp_path) -> None:
    from html.parser import HTMLParser

    data = wheel("clud.exe", b"MZpayload")
    catalog = build_site(
        tmp_path, parsed(release("2.9.0", "https://example.com/29", data)), lambda _: data
    )
    root = (tmp_path / "index.html").read_text(encoding="utf-8")
    page = (tmp_path / "install" / "index.html").read_text(encoding="utf-8")
    public = (tmp_path / "install" / "manifest.json").read_text(encoding="utf-8")

    class Links(HTMLParser):
        def __init__(self):
            super().__init__()
            self.hrefs = []

        def handle_starttag(self, tag, attrs):
            if tag == "a":
                self.hrefs.extend(value for key, value in attrs if key == "href")

    links = Links()
    links.feed(root)
    assert links.hrefs == [
        "/clud/releases/",
        "/clud/releases/manifest.json",
        "/clud/install/manifest.json",
    ]
    assert root == page
    assert "2.9.0" in page
    assert "No native downloads are available for this stable release" in page
    assert "releases/latest/download/clud-installer.exe" not in page
    assert '"latest-stable": "2.9.0"' in public
    assert catalog["online_url"] == "https://talos-hq.github.io/clud/install/manifest.json"
    rendered = {
        path.relative_to(tmp_path).as_posix()
        for path in tmp_path.rglob("*")
        if path.is_file() and path.name != ".nojekyll"
    }
    assert rendered == set(published_paths())


def test_page_links_only_verified_native_asset_from_selected_stable(tmp_path) -> None:
    import hashlib

    data = wheel("clud.exe", b"MZpayload")
    direct = pe_x64()
    item = release("2.9.0", "https://example.com/wheel", data)
    direct_url = "https://example.com/verified-native.exe"
    item["assets"].append(
        {
            "name": "clud-2.9.0-x86_64-pc-windows-msvc.exe",
            "browser_download_url": direct_url,
            "digest": "sha256:" + hashlib.sha256(direct).hexdigest(),
            "size": len(direct),
        }
    )
    build_site(
        tmp_path,
        parsed(item),
        lambda url: direct if url == direct_url else data,
    )
    page = (tmp_path / "install" / "index.html").read_text(encoding="utf-8")
    assert 'href="/clud/downloads/windows/x86_64/clud-2.9.0-x86_64-pc-windows-msvc.exe"' in page
    staged = tmp_path / "downloads/windows/x86_64/clud-2.9.0-x86_64-pc-windows-msvc.exe"
    assert staged.read_bytes() == direct
    assert verify(tmp_path) == "2.9.0"
    assert "https://example.com/wheel" not in page
    assert "releases/latest/download" not in page
    assert "--installer" in page


def test_page_prefers_static_musl_and_escapes_catalog_urls() -> None:
    version = "2.10.0"
    base = {
        "platform": {"os": "linux", "arch": "x86_64"},
        "asset": {
            "filename": "clud-2.10.0-x86_64-unknown-linux-musl",
            "media_type": "application/octet-stream",
            "urls": ["https://example.com/static?a=1&b=2"],
        },
        "variant": {"flavor": "static-musl"},
    }
    gnu = {
        "platform": {"os": "linux", "arch": "x86_64", "libc": "glibc"},
        "asset": {
            "filename": "clud-2.10.0-x86_64-unknown-linux-gnu",
            "media_type": "application/octet-stream",
            "urls": ["https://example.com/gnu"],
        },
        "variant": {"flavor": "gnu"},
    }
    catalog = {
        "channels": {"latest-stable": version},
        "releases": [
            {
                "version": version,
                "platforms": [
                    gnu,
                    base,
                    {
                        "platform": {"os": "darwin", "arch": "aarch64"},
                        "asset": {
                            "filename": "clud-2.10.0-aarch64-apple-darwin",
                            "media_type": "application/octet-stream",
                            "urls": ["https://example.com/macos"],
                        },
                    },
                ],
            }
        ],
    }
    page = render_page(parse_catalog(json.dumps(catalog)))
    assert 'value="https://example.com/static?a=1&amp;b=2"' in page
    assert 'href="/clud/downloads/linux/x86_64/clud-2.10.0-x86_64-unknown-linux-musl"' in page
    assert "https://example.com/gnu" not in page
    assert "chmod +x" in page
    assert "Open Anyway" in page


def test_issue_1480_site_inventory_covers_added_asset(tmp_path, monkeypatch) -> None:
    from installer import site

    monkeypatch.setattr(site, "STATIC_ASSETS", {"install/site.css": b"body {}"})
    data = wheel("clud.exe", b"MZpayload")
    build_site(tmp_path, parsed(release("2.9.0", "https://example.com/29", data)), lambda _: data)
    rendered = {
        path.relative_to(tmp_path).as_posix()
        for path in tmp_path.rglob("*")
        if path.is_file() and path.name != ".nojekyll"
    }
    assert rendered == set(published_paths())
    assert (tmp_path / "install" / "site.css").read_bytes() == b"body {}"


def test_direct_binary_wins_over_wheel_for_same_target() -> None:
    import hashlib

    data = wheel("clud.exe", b"MZwheel")
    direct = pe_x64()
    item = release("2.9.0", "https://example.com/wheel", data)
    item["assets"].append(
        {
            "name": "clud-2.9.0-x86_64-pc-windows-msvc.exe",
            "browser_download_url": "https://example.com/direct",
            "digest": "sha256:" + hashlib.sha256(direct).hexdigest(),
            "size": len(direct),
        }
    )
    catalog = catalog_from_releases(
        parsed(item), lambda url: direct if url.endswith("direct") else data
    )
    asset = next(
        asset_of(entry)
        for entry in catalog["releases"][0]["platforms"]
        if entry["platform"]["os"] == "windows" and entry["platform"]["arch"] == "x86_64"
    )
    assert asset["filename"].endswith("msvc.exe")
    assert asset["sha256"] == hashlib.sha256(direct).hexdigest()


def test_direct_binary_rejects_wrong_architecture() -> None:
    import hashlib

    payload = bytearray(pe_x64())
    struct.pack_into("<H", payload, 132, 0xAA64)
    direct = bytes(payload)
    data = wheel("clud.exe", b"MZwheel")
    item = release("2.9.0", "https://example.com/wheel", data)
    item["assets"].append(
        {
            "name": "clud-2.9.0-x86_64-pc-windows-msvc.exe",
            "browser_download_url": "https://example.com/direct",
            "digest": "sha256:" + hashlib.sha256(direct).hexdigest(),
            "size": len(direct),
        }
    )
    with pytest.raises(ValueError, match="PE architecture mismatch"):
        catalog_from_releases(parsed(item), lambda url: direct if url.endswith("direct") else data)


def test_published_prerelease_flag_cannot_displace_stable() -> None:
    data = wheel("clud.exe", b"MZpayload")
    stable = release("2.9.0", "https://example.com/stable", data)
    candidate = release("2.10.0", "https://example.com/candidate", data)
    candidate["prerelease"] = True
    catalog = catalog_from_releases(parsed(candidate, stable), lambda _: data)
    assert catalog["channels"]["latest-stable"] == "2.9.0"
    assert [entry["version"] for entry in catalog["releases"]] == ["2.9.0"]


def test_versioned_candidate_catalog_preserves_prior_stable() -> None:
    data = wheel("clud.exe", b"MZpayload")
    stable = catalog_from_releases(
        parsed(release("2.9.0", "https://example.com/stable", data)), lambda _: data
    )
    candidate = release("2.10.0", "https://example.com/candidate", data)
    candidate["prerelease"] = True
    result = candidate_catalog_from_release(parse_github_release(candidate), stable, lambda _: data)
    assert result["channels"] == {"latest-stable": "2.9.0", "candidate": "2.10.0"}
    assert [row["version"] for row in result["releases"]] == ["2.10.0", "2.9.0"]
    with pytest.raises(ValueError, match="complete"):
        candidate_catalog_from_release(
            parse_github_release({**candidate, "assets": candidate["assets"][:-1]}),
            stable,
            lambda _: data,
        )
    with pytest.raises(ValueError, match="prerelease"):
        candidate_catalog_from_release(
            parse_github_release({**candidate, "prerelease": False}), stable, lambda _: data
        )


def test_incomplete_newer_release_cannot_displace_complete_stable() -> None:
    data = wheel("clud.exe", b"MZpayload")
    stable = release("2.9.0", "https://example.com/stable", data)
    incomplete = release("2.10.0", "https://example.com/incomplete", data)
    incomplete["assets"].pop()
    catalog = catalog_from_releases(parsed(incomplete, stable), lambda _: data)
    assert catalog["channels"]["latest-stable"] == "2.9.0"
    assert catalog["releases"][0]["version"] == "2.10.0"


def test_linux_gnu_history_is_classified_as_host_specific() -> None:
    import hashlib

    payload = bytearray(68)
    payload[:6] = b"\x7fELF\x02\x01"
    struct.pack_into("<H", payload, 18, 62)
    payload = bytes(payload)
    windows_wheel = wheel("clud.exe", b"MZpayload")
    item = release("2.9.0", "https://example.com/windows", windows_wheel)
    item["assets"].append(
        {
            "name": "clud-2.9.0-x86_64-unknown-linux-gnu",
            "browser_download_url": "https://example.com/linux",
            "digest": "sha256:" + hashlib.sha256(payload).hexdigest(),
            "size": len(payload),
        }
    )
    catalog = catalog_from_releases(
        parsed(item),
        lambda url: payload if url.endswith("linux") else windows_wheel,
    )
    linux = next(
        entry for entry in catalog["releases"][0]["platforms"] if entry["platform"]["os"] == "linux"
    )
    assert "libc" in linux["platform"]
    assert linux["platform"]["libc"] == "glibc"
    assert flavor_of(linux) == "gnu"


def test_linux_musl_and_gnu_variants_remain_distinct() -> None:
    import hashlib
    import struct

    payload = bytearray(128)
    payload[:6] = b"\x7fELF\x02\x01"
    struct.pack_into("<H", payload, 16, 2)
    struct.pack_into("<H", payload, 18, 62)
    struct.pack_into("<Q", payload, 32, 64)
    struct.pack_into("<HH", payload, 54, 56, 1)
    struct.pack_into("<I", payload, 64, 1)  # PT_LOAD, no loader or dependencies
    payload = bytes(payload)
    item = release("2.9.0", "https://example.com/windows", wheel("clud.exe", b"MZpayload"))
    for flavor in ("musl", "gnu"):
        item["assets"].append(
            {
                "name": f"clud-2.9.0-x86_64-unknown-linux-{flavor}",
                "browser_download_url": f"https://example.com/{flavor}",
                "digest": "sha256:" + hashlib.sha256(payload).hexdigest(),
                "size": len(payload),
            }
        )
    catalog = catalog_from_releases(
        parsed(item),
        lambda url: payload if url.endswith(("musl", "gnu")) else wheel("clud.exe", b"MZpayload"),
    )
    linux = [
        entry
        for entry in catalog["releases"][0]["platforms"]
        if entry["platform"]["os"] == "linux" and entry["platform"]["arch"] == "x86_64"
    ]
    assert len(linux) == 2
    assert {flavor_of(entry) for entry in linux} == {"static-musl", "gnu"}
    musl = next(entry for entry in linux if flavor_of(entry) == "static-musl")
    assert musl["platform"] == {"os": "linux", "arch": "x86_64"}


def test_static_musl_rejects_loader_dependency_and_wrong_architecture() -> None:
    import struct

    payload = bytearray(128)
    payload[:6] = b"\x7fELF\x02\x01"
    struct.pack_into("<H", payload, 16, 2)
    struct.pack_into("<H", payload, 18, 62)
    struct.pack_into("<Q", payload, 32, 64)
    struct.pack_into("<HH", payload, 54, 56, 1)
    struct.pack_into("<I", payload, 64, 1)
    verify_static_musl_elf(bytes(payload), "x86_64")
    with pytest.raises(ValueError, match="architecture"):
        verify_static_musl_elf(bytes(payload), "aarch64")
    struct.pack_into("<I", payload, 64, 3)
    with pytest.raises(ValueError, match="PT_INTERP"):
        verify_static_musl_elf(bytes(payload), "x86_64")
    struct.pack_into("<I", payload, 64, 2)
    struct.pack_into("<Q", payload, 72, 120)
    struct.pack_into("<Q", payload, 96, 16)
    payload.extend(b"\x00" * 16)
    struct.pack_into("<q", payload, 120, 1)
    with pytest.raises(ValueError, match="DT_NEEDED"):
        verify_static_musl_elf(bytes(payload), "x86_64")


def test_public_site_rejects_incomplete_latest(tmp_path) -> None:
    import json

    data = wheel("clud.exe", b"MZpayload")
    build_site(tmp_path, parsed(release("2.9.0", "https://example.com/29", data)), lambda _: data)
    manifest = tmp_path / "install" / "manifest.json"
    catalog = json.loads(manifest.read_text(encoding="utf-8"))
    catalog["releases"][0]["platforms"].pop()
    manifest.write_text(json.dumps(catalog), encoding="utf-8")
    with pytest.raises(ValueError, match="incomplete"):
        verify(tmp_path)


def test_page_does_not_link_unverified_installer_asset(tmp_path) -> None:
    data = wheel("clud.exe", b"MZpayload")
    item = release("2.9.0", "https://example.com/29", data)
    item["assets"].append({"name": "clud-installer.exe"})
    build_site(tmp_path, parsed(item), lambda _: data)
    page = (tmp_path / "install" / "index.html").read_text(encoding="utf-8")
    assert "releases/latest/download/clud-installer.exe" not in page
    assert "No native downloads are available" in page


def test_site_refuses_changed_native_bytes(tmp_path) -> None:
    import hashlib

    from installer.site import publish_downloads

    name = "clud-2.9.0-x86_64-pc-windows-msvc.exe"
    catalog = {
        "channels": {"latest-stable": "2.9.0"},
        "releases": [
            {
                "version": "2.9.0",
                "platforms": [
                    {
                        "platform": {"os": "windows", "arch": "x86_64"},
                        "asset": {
                            "filename": name,
                            "media_type": "application/octet-stream",
                            "urls": ["https://example.com/native"],
                            "sha256": hashlib.sha256(b"verified").hexdigest(),
                        },
                    }
                ],
            }
        ],
    }
    with pytest.raises(ValueError, match="download checksum changed"):
        publish_downloads(tmp_path, parse_catalog(json.dumps(catalog)), lambda _: b"changed")
    assert not (tmp_path / "downloads").exists()


# ------------------------------------------- authenticated GitHub API (2.8.63)


class _Response:
    def __init__(self, body: bytes) -> None:
        self.body = body

    def __enter__(self):
        return self

    def __exit__(self, *_exc) -> None:
        return None

    def read(self) -> bytes:
        return self.body


def _capture_fetch(monkeypatch, url: str, env: dict[str, str]):
    seen = []
    for name in ("GH_TOKEN", "GITHUB_TOKEN"):
        monkeypatch.delenv(name, raising=False)
    for name, value in env.items():
        monkeypatch.setenv(name, value)
    monkeypatch.setattr(
        catalog, "urlopen", lambda request, timeout: seen.append(request) or _Response(b"[]")
    )
    assert catalog.fetch(url) == b"[]"
    return seen[0]


def test_fetch_sends_the_token_only_to_the_github_api(monkeypatch) -> None:
    request = _capture_fetch(monkeypatch, f"{catalog.REPO_API}?page=1", {"GH_TOKEN": "t0k"})
    assert request.unredirected_hdrs["Authorization"] == "Bearer t0k"
    # Unredirected: never forwarded if the API redirects to another host.
    assert "Authorization" not in request.headers


@pytest.mark.parametrize(
    "url",
    [
        "https://github.com/talos-hq/clud/releases/download/2.8.63/clud-2.8.63-x86_64-unknown-linux-musl",
        "https://objects.githubusercontent.com/release-asset",
        "https://talos-hq.github.io/clud/install/manifest.json",
        "https://api.github.com.evil.example/repos/talos-hq/clud/releases",
    ],
)
def test_fetch_keeps_asset_and_foreign_downloads_anonymous(monkeypatch, url) -> None:
    request = _capture_fetch(monkeypatch, url, {"GH_TOKEN": "t0k"})
    assert "Authorization" not in request.unredirected_hdrs
    assert "Authorization" not in request.headers


def test_fetch_is_anonymous_without_a_token(monkeypatch) -> None:
    request = _capture_fetch(monkeypatch, catalog.REPO_API, {"GH_TOKEN": "  "})
    assert "Authorization" not in request.unredirected_hdrs


def test_fetch_falls_back_to_github_token(monkeypatch) -> None:
    request = _capture_fetch(monkeypatch, catalog.REPO_API, {"GITHUB_TOKEN": "gh"})
    assert request.unredirected_hdrs["Authorization"] == "Bearer gh"


def test_published_releases_drops_drafts_an_authenticated_listing_shows() -> None:
    page_one = [{"tag_name": f"1.0.{n}", "draft": False} for n in range(99)]
    page_one.append({"tag_name": "9.9.9", "draft": True})
    pages = {1: page_one, 2: [{"tag_name": "0.1.0"}, {"tag_name": "0.0.9", "draft": True}]}

    def fake_fetch(url: str) -> bytes:
        return json.dumps(pages[int(url.rsplit("page=", 1)[1])]).encode()

    tags = [release.tag for release in catalog.published_releases(fake_fetch)]
    assert "9.9.9" not in tags
    assert "0.0.9" not in tags
    assert tags[-1] == "0.1.0"
    assert len(tags) == 100


def test_fetch_retries_github_403_rate_limit_with_backoff_and_fails_fast_on_auth_403(
    monkeypatch,
) -> None:
    """#2773: catalog.fetch retries transient GitHub API 403 rate limits with backoff."""
    from email.message import Message
    from urllib.error import HTTPError

    monkeypatch.setenv("GH_TOKEN", "t0k")
    sleeps: list[float] = []
    calls = [0]

    def fake_urlopen(request, timeout):
        del request, timeout
        calls[0] += 1
        if calls[0] <= 2:
            hdrs = Message()
            hdrs["X-RateLimit-Remaining"] = "0"
            hdrs["Retry-After"] = "3"
            raise HTTPError(
                catalog.REPO_API,
                403,
                "Forbidden",
                hdrs,
                BytesIO(b'{"message":"API rate limit exceeded"}'),
            )
        return _Response(b"[]")

    monkeypatch.setattr(catalog, "urlopen", fake_urlopen)
    assert catalog.fetch(catalog.REPO_API, sleep_fn=sleeps.append) == b"[]"
    assert calls[0] == 3
    assert sleeps == [3.0, 3.0]

    # Non-rate-limit 403 fails fast on the first attempt.
    calls[0] = 0
    sleeps.clear()

    def fake_auth_403(request, timeout):
        del request, timeout
        calls[0] += 1
        raise HTTPError(
            catalog.REPO_API,
            403,
            "Forbidden",
            Message(),
            BytesIO(b'{"message":"Resource not accessible by integration"}'),
        )

    monkeypatch.setattr(catalog, "urlopen", fake_auth_403)
    with pytest.raises(HTTPError) as exc_info:
        catalog.fetch(catalog.REPO_API, sleep_fn=sleeps.append)
    assert exc_info.value.code == 403
    assert calls[0] == 1
    assert sleeps == []


def test_filter_excluded_tag_omits_candidate_release_for_rollback_site() -> None:
    """#3116: rollback Pages can be built before demoting GitHub Releases via --exclude-tag."""
    from installer.site import filter_excluded_tag

    releases = [
        {"tag_name": "2.8.77", "prerelease": False},
        {"tag_name": "v2.8.76", "prerelease": False},
        {"tag_name": "2.8.75", "prerelease": False},
    ]
    filtered = filter_excluded_tag(parsed(*releases), "2.8.77")
    assert [r.tag for r in filtered] == ["v2.8.76", "2.8.75"]
    assert [r.tag for r in filter_excluded_tag(parsed(*releases), "2.8.76")] == [
        "2.8.77",
        "2.8.75",
    ]
