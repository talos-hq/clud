"""Public promotion must preserve final native assets and the previous pointer."""

from __future__ import annotations

import pytest

from ci import public_release
from ci.public_release import (
    ExpectedAsset,
    capture_prior,
    require_prerelease,
    require_promoted,
    require_rollback,
)


def release(tag: str, *, prerelease: bool, asset_id: int = 17) -> dict:
    return {
        "id": 42,
        "tag_name": tag,
        "draft": False,
        "prerelease": prerelease,
        "assets": [
            {
                "id": asset_id,
                "name": f"clud-{tag}-x86_64-unknown-linux-musl",
                "size": 100,
                "digest": "sha256:" + "a" * 64,
                "state": "uploaded",
                "browser_download_url": f"https://github.com/talos-hq/clud/releases/download/{tag}/clud-{tag}-x86_64-unknown-linux-musl",
            }
        ],
    }


def test_prior_snapshot_requires_public_latest_stable() -> None:
    prior = {"id": 11, "tag_name": "2.8.14", "prerelease": False, "draft": False}
    catalog = {"channels": {"latest-stable": "2.8.14"}}
    assert capture_prior(prior, catalog, "2.8.15") == {"prior_id": 11, "prior_tag": "2.8.14"}
    with pytest.raises(ValueError, match="canonical"):
        capture_prior(prior, {"channels": {"latest-stable": "2.8.13"}}, "2.8.15")
    with pytest.raises(ValueError, match="newer"):
        capture_prior(prior, catalog, "2.8.13")


def test_promotion_preserves_exact_asset_ids_digests_and_size() -> None:
    name = "clud-2.8.15-x86_64-unknown-linux-musl"
    expected = {name: ExpectedAsset(100, "a" * 64)}
    candidate = release("2.8.15", prerelease=True)
    snapshot = require_prerelease(candidate, "2.8.15", expected)
    require_promoted(release("2.8.15", prerelease=False), snapshot)
    with pytest.raises(ValueError, match="prerelease"):
        require_prerelease(release("2.8.15", prerelease=False), "2.8.15", expected)
    with pytest.raises(ValueError, match="changed"):
        require_promoted(release("2.8.15", prerelease=False, asset_id=18), snapshot)
    with pytest.raises(ValueError, match="missing"):
        require_prerelease({**candidate, "assets": []}, "2.8.15", expected)


def test_rollback_requires_bad_release_demoted_and_prior_pointer_restored() -> None:
    prior = {"prior_id": 11, "prior_tag": "2.8.14"}
    demoted = release("2.8.15", prerelease=True)
    latest = {"id": 11, "tag_name": "2.8.14"}
    catalog = {"channels": {"latest-stable": "2.8.14"}}
    require_rollback(demoted, latest, catalog, prior)
    with pytest.raises(ValueError, match="rollback"):
        require_rollback(release("2.8.15", prerelease=False), latest, catalog, prior)
    with pytest.raises(ValueError, match="rollback"):
        require_rollback(demoted, {"id": 42, "tag_name": "2.8.15"}, catalog, prior)


def test_rollback_demotes_exact_release_then_restores_prior_latest(monkeypatch) -> None:
    state = {
        "bad": release("2.8.15", prerelease=False),
        "latest": {"id": 42, "tag_name": "2.8.15"},
    }
    patches = []

    def fake_api(path: str, *, method: str = "GET", body: dict | None = None) -> dict:
        if method == "GET":
            return state["latest"] if path == "releases/latest" else state["bad"]
        patches.append((path, body))
        if path == "releases/42":
            state["bad"] = {**state["bad"], "prerelease": True}
            return state["bad"]
        state["latest"] = {"id": 11, "tag_name": "2.8.14"}
        return state["latest"]

    monkeypatch.setattr(public_release, "api", fake_api)
    snapshot = {"release_id": 42, "tag": "2.8.15", "prior_id": 11, "prior_tag": "2.8.14"}
    public_release.rollback_command(snapshot)
    assert patches == [
        ("releases/42", {"prerelease": True, "make_latest": "false"}),
        ("releases/11", {"make_latest": "true"}),
    ]
    state["latest"] = {"id": 99, "tag_name": "2.9.0"}
    with pytest.raises(ValueError, match="unrelated"):
        public_release.rollback_command(snapshot)


@pytest.mark.parametrize(
    ("bad_override", "latest_override", "catalog_override", "expected_fragments"),
    [
        (
            {"prerelease": False},
            {},
            {},
            ("prerelease", "True", "False"),
        ),
        (
            {"draft": True},
            {},
            {},
            ("draft", "False", "True"),
        ),
        (
            {},
            {"id": 42},
            {},
            ("releases/latest id", "11", "42"),
        ),
        (
            {},
            {"tag_name": "2.8.15"},
            {},
            ("releases/latest tag_name", "2.8.14", "2.8.15"),
        ),
        (
            {},
            {},
            {"channels": {"latest-stable": "2.8.15"}},
            ("install/manifest.json", "2.8.14", "2.8.15", "age=120", "x-cache=HIT"),
        ),
    ],
)
def test_require_rollback_reports_exact_failing_pointer_and_headers(
    bad_override: dict,
    latest_override: dict,
    catalog_override: dict,
    expected_fragments: tuple[str, ...],
) -> None:
    """#3390: each of the 5 rollback checks must name its pointer, expected, and observed values."""
    prior = {"prior_id": 11, "prior_tag": "2.8.14"}
    bad = {**release("2.8.15", prerelease=True), **bad_override}
    latest = {"id": 11, "tag_name": "2.8.14", **latest_override}
    catalog = {"channels": {"latest-stable": "2.8.14"}, **catalog_override}
    meta = {
        "url": "https://talos-hq.github.io/clud/install/manifest.json",
        "age": "120",
        "x-cache": "HIT",
        "cache-control": "max-age=600",
    }
    with pytest.raises(ValueError, match="rollback") as exc_info:
        require_rollback(bad, latest, catalog, prior, catalog_meta=meta)
    message = str(exc_info.value)
    for fragment in expected_fragments:
        assert fragment in message, message


def test_verify_rollback_waits_out_fastly_cdn_ttl_after_origin_converges(monkeypatch) -> None:
    """#3390: verify-rollback verifies cache-busted origin fast, then waits out 600s Fastly TTL."""
    now = [0.0]
    sleeps: list[float] = []

    def fake_monotonic() -> float:
        return now[0]

    def fake_sleep(seconds: float) -> None:
        sleeps.append(seconds)
        now[0] += seconds

    demoted = release("2.8.86", prerelease=True)
    latest = {"id": 11, "tag_name": "2.8.78"}
    monkeypatch.setattr(public_release, "release_by_tag", lambda _tag: demoted)
    monkeypatch.setattr(public_release, "api", lambda _path, **_kw: latest)

    def fake_catalog_with_meta(
        *, url: str = public_release.ONLINE_URL, cache_bust: str | None = None
    ):
        # Cache-busted origin already reflects restored 2.8.78 immediately.
        if cache_bust is not None:
            return public_release.PublicCatalog(
                document={"channels": {"latest-stable": "2.8.78"}},
                sha256="origin-sha",
                meta=public_release.StrMap(
                    {"url": f"{url}?_cb={cache_bust}", "age": "0", "x-cache": "MISS"}
                ),
            )
        # Canonical CDN URL serves stale 2.8.86 for 180s (Fastly max-age=600), then flips.
        if now[0] < 180.0:
            return public_release.PublicCatalog(
                document={"channels": {"latest-stable": "2.8.86"}},
                sha256="stale-sha",
                meta=public_release.StrMap(
                    {
                        "url": url,
                        "age": str(int(420 + now[0])),
                        "x-cache": "HIT",
                        "cache-control": "max-age=600",
                    }
                ),
            )
        return public_release.PublicCatalog(
            document={"channels": {"latest-stable": "2.8.78"}},
            sha256="fresh-sha",
            meta=public_release.StrMap(
                {"url": url, "age": "0", "x-cache": "MISS", "cache-control": "max-age=600"}
            ),
        )

    monkeypatch.setattr(public_release, "public_catalog_with_meta", fake_catalog_with_meta)
    snapshot = {"release_id": 42, "tag": "2.8.86", "prior_id": 11, "prior_tag": "2.8.78"}
    public_release.verify_rollback_command(
        snapshot,
        timeout_secs=660.0,
        poll_interval_secs=30.0,
        sleep_fn=fake_sleep,
        monotonic_fn=fake_monotonic,
    )
    assert now[0] == 180.0
    assert len(sleeps) == 6


def test_verify_rollback_fails_fast_when_origin_itself_is_wrong(monkeypatch) -> None:
    """#3390: do not burn 660s waiting on CDN if cache-busted origin never reverted."""
    now = [0.0]

    def fake_monotonic() -> float:
        return now[0]

    def fake_sleep(seconds: float) -> None:
        now[0] += seconds

    demoted = release("2.8.86", prerelease=True)
    latest = {"id": 11, "tag_name": "2.8.78"}
    monkeypatch.setattr(public_release, "release_by_tag", lambda _tag: demoted)
    monkeypatch.setattr(public_release, "api", lambda _path, **_kw: latest)
    monkeypatch.setattr(
        public_release,
        "public_catalog_with_meta",
        lambda *, url=public_release.ONLINE_URL, cache_bust=None: public_release.PublicCatalog(
            document={"channels": {"latest-stable": "2.8.86"}},
            sha256="wrong-origin",
            meta=public_release.StrMap({"url": url, "age": "0", "x-cache": "MISS"}),
        ),
    )
    snapshot = {"release_id": 42, "tag": "2.8.86", "prior_id": 11, "prior_tag": "2.8.78"}
    with pytest.raises(ValueError, match=r"2\.8\.78") as exc_info:
        public_release.verify_rollback_command(
            snapshot,
            timeout_secs=660.0,
            poll_interval_secs=15.0,
            origin_timeout_secs=45.0,
            sleep_fn=fake_sleep,
            monotonic_fn=fake_monotonic,
        )
    assert "2.8.86" in str(exc_info.value)
    assert now[0] <= 60.0


def test_rollback_refuses_to_demote_github_when_pages_deploy_failed_and_pages_still_new(
    monkeypatch,
) -> None:
    """#3116: if deploy-pages failed while Pages still serves candidate, do not demote GitHub."""
    patches = []

    def fake_api(path: str, *, method: str = "GET", body: dict | None = None) -> dict:
        if method != "GET":
            patches.append((path, body))
        return release("2.8.77", prerelease=False)

    monkeypatch.setattr(public_release, "api", fake_api)
    monkeypatch.setattr(
        public_release,
        "public_catalog_with_meta",
        lambda *, url=public_release.ONLINE_URL, cache_bust=None: public_release.PublicCatalog(
            document={"channels": {"latest-stable": "2.8.77"}},
            sha256="sha",
            meta=public_release.StrMap({"url": url, "age": "0", "x-cache": "MISS"}),
        ),
    )
    snapshot = {"release_id": 42, "tag": "2.8.77", "prior_id": 11, "prior_tag": "2.8.75"}
    with pytest.raises(ValueError, match=r"split-brain|Pages"):
        public_release.rollback_command(snapshot, pages_deploy_outcome="failure")
    assert patches == []


def test_rollback_demotes_github_when_pages_deploy_failed_but_pages_already_on_prior(
    monkeypatch,
) -> None:
    """#3116: if deploy-pages failed but live Pages already serves prior, still demote GitHub."""
    state = {
        "bad": release("2.8.77", prerelease=False),
        "latest": {"id": 42, "tag_name": "2.8.77"},
    }
    patches = []

    def fake_api(path: str, *, method: str = "GET", body: dict | None = None) -> dict:
        if method == "GET":
            return state["latest"] if path == "releases/latest" else state["bad"]
        patches.append((path, body))
        if path == "releases/42":
            state["bad"] = {**state["bad"], "prerelease": True}
            return state["bad"]
        state["latest"] = {"id": 11, "tag_name": "2.8.75"}
        return state["latest"]

    monkeypatch.setattr(public_release, "api", fake_api)
    monkeypatch.setattr(
        public_release,
        "public_catalog_with_meta",
        lambda *, url=public_release.ONLINE_URL, cache_bust=None: public_release.PublicCatalog(
            document={"channels": {"latest-stable": "2.8.75"}},
            sha256="sha",
            meta=public_release.StrMap({"url": url, "age": "0", "x-cache": "MISS"}),
        ),
    )
    snapshot = {"release_id": 42, "tag": "2.8.77", "prior_id": 11, "prior_tag": "2.8.75"}
    public_release.rollback_command(snapshot, pages_deploy_outcome="failure")
    assert patches == [
        ("releases/42", {"prerelease": True, "make_latest": "false"}),
        ("releases/11", {"make_latest": "true"}),
    ]


def test_report_channels_surfaces_disagreements_and_unyanked_pypi(monkeypatch, tmp_path) -> None:
    """#3116: report-channels prints exact GitHub, Pages, and PyPI sync state + yank warning."""
    monkeypatch.setattr(
        public_release,
        "api",
        lambda path, **_kw: (
            {"id": 11, "tag_name": "2.8.75"}
            if path == "releases/latest"
            else release("2.8.77", prerelease=True)
        ),
    )
    monkeypatch.setattr(
        public_release,
        "public_catalog_with_meta",
        lambda *, url=public_release.ONLINE_URL, cache_bust=None: public_release.PublicCatalog(
            document={"channels": {"latest-stable": "2.8.77" if "install" in url else "2.8.75"}},
            sha256="sha",
            meta=public_release.StrMap({"url": url, "age": "10", "x-cache": "HIT"}),
        ),
    )
    monkeypatch.setattr(
        public_release,
        "pypi_release_state",
        lambda version: {
            "latest": version,
            "candidate_present": True,
            "candidate_yanked": False,
        },
    )
    summary = tmp_path / "summary.md"
    snapshot = {"release_id": 42, "tag": "2.8.77", "prior_id": 11, "prior_tag": "2.8.75"}
    report = public_release.report_channels_command(snapshot, summary_path=summary)
    assert report["in_sync"] is False
    assert any("install/manifest.json" in item for item in report["disagreements"])
    assert "pypi.org/manage/project/clud/release/2.8.77" in report["pypi_warning"]
    text = summary.read_text(encoding="utf-8")
    assert "2.8.75" in text
    assert "2.8.77" in text


def test_api_retries_transient_github_403_rate_limit_and_fails_fast_on_auth_403(
    monkeypatch,
) -> None:
    """#2773: public_release.api retries GitHub 403 rate limits with backoff, not auth errors."""
    import io
    from email.message import Message
    from urllib.error import HTTPError

    monkeypatch.setenv("GH_TOKEN", "tok")
    sleeps: list[float] = []
    calls = [0]

    class _JsonResp:
        def __init__(self, payload: bytes) -> None:
            self._payload = payload

        def __enter__(self):
            return io.BytesIO(self._payload)

        def __exit__(self, *_exc) -> None:
            return None

    def fake_urlopen(request, timeout):
        del request, timeout
        calls[0] += 1
        if calls[0] == 1:
            hdrs = Message()
            hdrs["X-RateLimit-Remaining"] = "0"
            hdrs["Retry-After"] = "2"
            raise HTTPError(
                "https://api.github.com/repos/talos-hq/clud/releases/latest",
                403,
                "Forbidden",
                hdrs,
                io.BytesIO(b'{"message":"API rate limit exceeded"}'),
            )
        return _JsonResp(b'{"id": 11, "tag_name": "2.8.78"}')

    monkeypatch.setattr(public_release, "urlopen", fake_urlopen)
    result = public_release.api("releases/latest", sleep_fn=sleeps.append)
    assert result == {"id": 11, "tag_name": "2.8.78"}
    assert calls[0] == 2
    assert sleeps == [2.0]

    # Genuine permission 403 must NOT be retried.
    calls[0] = 0
    sleeps.clear()

    def fake_auth_403(request, timeout):
        del request, timeout
        calls[0] += 1
        raise HTTPError(
            "https://api.github.com/repos/talos-hq/clud/releases/latest",
            403,
            "Forbidden",
            Message(),
            io.BytesIO(b'{"message":"Resource not accessible by integration"}'),
        )

    monkeypatch.setattr(public_release, "urlopen", fake_auth_403)
    with pytest.raises(HTTPError) as exc_info:
        public_release.api("releases/latest", sleep_fn=sleeps.append)
    assert exc_info.value.code == 403
    assert calls[0] == 1
    assert sleeps == []
