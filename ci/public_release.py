"""Guard prerelease publication, promotion, and rollback with public state checks."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
import time
from collections.abc import Callable, Mapping
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import TypedDict, cast
from urllib.error import HTTPError
from urllib.parse import parse_qsl, urlencode, urlsplit, urlunsplit
from urllib.request import Request, urlopen

from ci.ci_types import JsonValue, StrMap
from installer.catalog import (
    ONLINE_URL,
    is_github_rate_limit_error,
    retry_backoff_seconds,
    version_key,
)
from installer.releases_manifest import RELEASES_MANIFEST_URL
from installer.verify_native_assets import verify as verify_native_assets


class AssetUploadState(Enum):
    UPLOADED = "uploaded"
    OTHER = "other"


class PagesDeployOutcome(Enum):
    SUCCESS = "success"
    OTHER = "other"


# stringly: edge
def _parse_asset_state(raw: object) -> AssetUploadState:
    return (
        AssetUploadState.UPLOADED
        if raw == AssetUploadState.UPLOADED.value
        else AssetUploadState.OTHER
    )


# stringly: edge
def _parse_pages_outcome(raw: str) -> PagesDeployOutcome:
    return (
        PagesDeployOutcome.SUCCESS
        if raw == PagesDeployOutcome.SUCCESS.value
        else PagesDeployOutcome.OTHER
    )


class AssetRecordDict(TypedDict):
    id: int
    size: int
    digest: str


class PriorSnapshotDict(TypedDict):
    prior_id: int
    prior_tag: str


class AssetSnapshotMap(dict[str, AssetRecordDict]):
    """Release asset filename -> AssetRecordDict map (PY-002)."""


class PrereleaseSnapshotDict(TypedDict):
    release_id: int
    tag: str
    assets: AssetSnapshotMap


class ReleaseAssetInputDict(TypedDict, total=False):
    name: str
    id: int
    size: int
    digest: str
    state: str | AssetUploadState


class ReleaseInputDict(TypedDict, total=False):
    id: int
    tag_name: str
    draft: bool
    prerelease: bool
    assets: list[ReleaseAssetInputDict]


class CatalogInputDict(TypedDict, total=False):
    channels: dict[str, str]


class SnapshotTagInputDict(TypedDict):
    prior_tag: str
    tag: str


@dataclass(frozen=True)
class AssetRecord:
    """Typed GitHub Release asset metadata snapshot (DCT)."""

    asset_id: int
    size: int
    digest: str

    def to_record_dict(self) -> AssetRecordDict:
        return {"id": self.asset_id, "size": self.size, "digest": self.digest}


@dataclass(frozen=True)
class PriorReleaseSnapshot:
    """Typed snapshot of the prior stable GitHub Release before promotion (DCT)."""

    prior_id: int
    prior_tag: str

    def to_record_dict(self) -> PriorSnapshotDict:
        return {"prior_id": self.prior_id, "prior_tag": self.prior_tag}


@dataclass(frozen=True)
class PrereleaseSnapshot:
    """Typed snapshot of the prerelease candidate verified before promotion (DCT)."""

    release_id: int
    tag: str
    assets: Mapping[str, AssetRecord]

    def to_record_dict(self) -> PrereleaseSnapshotDict:
        return {
            "release_id": self.release_id,
            "tag": self.tag,
            "assets": AssetSnapshotMap(
                {name: rec.to_record_dict() for name, rec in self.assets.items()}
            ),
        }


@dataclass(frozen=True)
class ExpectedAsset:
    size: int
    digest: str


@dataclass(frozen=True)
class PublicBytes:
    data: bytes
    meta: StrMap


@dataclass(frozen=True)
class PublicCatalog:
    document: dict[str, JsonValue]
    sha256: str
    meta: StrMap = field(default_factory=StrMap)


@dataclass(frozen=True)
class PagesOriginLatest:
    version: str | None
    meta: StrMap


@dataclass(frozen=True)
class GithubRollbackState:
    candidate: dict[str, JsonValue]
    latest: dict[str, JsonValue]


@dataclass(frozen=True)
class PagesPair:
    install_catalog: dict[str, JsonValue]
    install_meta: StrMap
    releases_catalog: dict[str, JsonValue]
    releases_meta: StrMap


# The repository moved to talos-hq (#2126). One owner for every release URL.
REPO = "talos-hq/clud"
API = f"https://api.github.com/repos/{REPO}"
PYPI_JSON_URL = "https://pypi.org/pypi/clud/json"
PYPI_MANAGE_URL = "https://pypi.org/manage/project/clud/release"
_RETRYABLE_API_STATUSES = frozenset({429, 500, 502, 503, 504})


def parse_release_input(raw: object) -> ReleaseInputDict:
    if not isinstance(raw, Mapping):
        raise ValueError("release payload must be a mapping")
    return cast(ReleaseInputDict, raw)


def parse_catalog_input(raw: object) -> CatalogInputDict:
    if not isinstance(raw, Mapping):
        raise ValueError("catalog payload must be a mapping")
    return cast(CatalogInputDict, raw)


def parse_snapshot_tag_input(raw: object) -> SnapshotTagInputDict:
    if not isinstance(raw, Mapping):
        raise ValueError("snapshot payload must be a mapping")
    return cast(SnapshotTagInputDict, raw)


def capture_prior(latest: object, catalog: object, new_tag: str) -> PriorSnapshotDict:
    latest_doc = parse_release_input(latest)
    catalog_doc = parse_catalog_input(catalog)
    latest_id = latest_doc.get("id")
    if latest_doc.get("draft") or latest_doc.get("prerelease") or not isinstance(latest_id, int):
        raise ValueError("prior latest release is not published stable")
    prior_tag = latest_doc.get("tag_name")
    if not isinstance(prior_tag, str):
        raise ValueError("prior latest release has no tag")
    prior_version = prior_tag.removeprefix("v")
    channels = catalog_doc.get("channels")
    if not isinstance(channels, Mapping) or channels.get("latest-stable") != prior_version:
        raise ValueError("canonical catalog differs from prior latest release")
    if version_key(new_tag.removeprefix("v")) <= version_key(prior_version):
        raise ValueError("new release must be newer than previous stable")
    return PriorReleaseSnapshot(prior_id=latest_id, prior_tag=prior_tag).to_record_dict()


def asset_snapshot(release: object) -> AssetSnapshotMap:
    release_doc = parse_release_input(release)
    assets = release_doc.get("assets")
    if not isinstance(assets, list) or not assets:
        raise ValueError("release assets are missing")
    result: dict[str, AssetRecord] = {}
    for asset in assets:
        name = asset.get("name")
        asset_id = asset.get("id")
        size = asset.get("size")
        digest = asset.get("digest")
        if (
            not isinstance(name, str)
            or name in result
            or not isinstance(asset_id, int)
            or not isinstance(size, int)
            or size <= 0
            or not isinstance(digest, str)
            or not digest.startswith("sha256:")
            or len(digest) != 71
            or _parse_asset_state(asset.get("state")) is not AssetUploadState.UPLOADED
        ):
            raise ValueError("release asset metadata is incomplete or duplicated")
        result[name] = AssetRecord(asset_id=asset_id, size=size, digest=digest)
    return AssetSnapshotMap({name: rec.to_record_dict() for name, rec in result.items()})


def require_prerelease(
    release: object, tag: str, expected: Mapping[str, ExpectedAsset]
) -> PrereleaseSnapshotDict:
    release_doc = parse_release_input(release)
    release_id = release_doc.get("id")
    if (
        release_doc.get("tag_name") != tag
        or release_doc.get("draft")
        or release_doc.get("prerelease") is not True
    ):
        raise ValueError("release is not the requested public prerelease")
    if not isinstance(release_id, int):
        raise ValueError("public prerelease has no ID")
    assets = asset_snapshot(release_doc)
    for name, spec in expected.items():
        size, digest = (spec.size, spec.digest) if isinstance(spec, ExpectedAsset) else spec
        row = assets.get(name)
        if row is None:
            raise ValueError(f"missing final native release asset: {name}")
        if row["size"] != size or row["digest"] != f"sha256:{digest}":
            raise ValueError(f"published asset differs from final bytes: {name}")
    records = {
        name: AssetRecord(asset_id=row["id"], size=row["size"], digest=row["digest"])
        for name, row in assets.items()
    }
    return PrereleaseSnapshot(release_id=release_id, tag=tag, assets=records).to_record_dict()


def parse_prerelease_snapshot(raw: object) -> PrereleaseSnapshotDict:
    if not isinstance(raw, Mapping):
        raise ValueError("prerelease snapshot must be a mapping")
    return cast(PrereleaseSnapshotDict, raw)


def require_promoted(release: object, snapshot: object) -> None:
    release_doc = parse_release_input(release)
    snap = parse_prerelease_snapshot(snapshot)
    if (
        release_doc.get("id") != snap["release_id"]
        or release_doc.get("tag_name") != snap["tag"]
        or release_doc.get("draft")
        or release_doc.get("prerelease")
    ):
        raise ValueError("release promotion state is wrong")
    if asset_snapshot(release_doc) != snap["assets"]:
        raise ValueError("release assets changed during promotion")


def _format_http_meta(meta: dict[str, str] | None) -> str:
    if not meta:
        return ""
    keys = ("url", "age", "x-cache", "cache-control", "etag")
    parts = [f"{key}={meta[key]}" for key in keys if meta.get(key)]
    return f" ({', '.join(parts)})" if parts else ""


def _github_rollback_failures(bad: dict, latest: dict, prior: dict) -> list[str]:
    failures: list[str] = []
    bad_label = f"candidate release {bad.get('tag_name')!r} (id={bad.get('id')!r})"
    if bad.get("prerelease") is not True:
        failures.append(f"{bad_label} prerelease expected True, observed {bad.get('prerelease')!r}")
    if bad.get("draft"):
        failures.append(f"{bad_label} draft expected False, observed {bad.get('draft')!r}")
    if latest.get("id") != prior["prior_id"]:
        failures.append(
            f"GitHub releases/latest id expected {prior['prior_id']!r}, "
            f"observed {latest.get('id')!r}"
        )
    if latest.get("tag_name") != prior["prior_tag"]:
        failures.append(
            f"GitHub releases/latest tag_name expected {prior['prior_tag']!r}, "
            f"observed {latest.get('tag_name')!r}"
        )
    return failures


def _catalog_rollback_failure(
    label: str,
    catalog: dict,
    expected_version: str,
    meta: dict[str, str] | None = None,
) -> str | None:
    observed = catalog.get("channels", {}).get("latest-stable")
    if observed == expected_version:
        return None
    return (
        f"Pages {label} channels.latest-stable expected {expected_version!r}, "
        f"observed {observed!r}{_format_http_meta(meta)}"
    )


def require_rollback(
    bad: dict,
    latest: dict,
    catalog: dict,
    prior: dict,
    *,
    catalog_meta: dict[str, str] | None = None,
    releases_manifest: dict | None = None,
    releases_meta: dict[str, str] | None = None,
) -> None:
    """Verify every rollback invariant with explicit expected/observed diagnostics (#3390)."""
    expected_version = prior["prior_tag"].removeprefix("v")
    failures = _github_rollback_failures(bad, latest, prior)
    install_err = _catalog_rollback_failure(
        "install/manifest.json", catalog, expected_version, catalog_meta
    )
    if install_err is not None:
        failures.append(install_err)
    if releases_manifest is not None:
        releases_err = _catalog_rollback_failure(
            "releases/manifest.json", releases_manifest, expected_version, releases_meta
        )
        if releases_err is not None:
            failures.append(releases_err)
    if failures:
        raise ValueError("rollback verification failed: " + "; ".join(failures))


def _read_http_error_body(error: HTTPError) -> str:
    try:
        raw = error.read()
    except Exception:
        return ""
    return raw.decode("utf-8", errors="replace") if isinstance(raw, bytes) else str(raw)


def _should_retry_api_error(error: HTTPError, body: str) -> bool:
    return error.code in _RETRYABLE_API_STATUSES or is_github_rate_limit_error(error, body)


def api(
    path: str,
    *,
    method: str = "GET",
    body: dict | None = None,
    max_attempts: int = 5,
    base_delay: float = 2.0,
    max_delay: float = 60.0,
    sleep_fn: Callable[[float], None] = time.sleep,
    now_fn: Callable[[], float] = time.time,
) -> dict:
    token = os.environ.get("GH_TOKEN")
    if not token:
        raise ValueError("GH_TOKEN is required for release state changes")
    data = json.dumps(body).encode() if body is not None else None
    attempts = max(1, max_attempts)
    for attempt in range(attempts):
        request = Request(
            f"{API}/{path}",
            data=data,
            method=method,
            headers={
                "Accept": "application/vnd.github+json",
                "Authorization": f"Bearer {token}",
                "X-GitHub-Api-Version": "2022-11-28",
                "Content-Type": "application/json",
                "User-Agent": "clud-public-release-gate",
            },
        )
        try:
            with urlopen(request, timeout=60) as response:
                return json.load(response)
        except HTTPError as error:
            err_body = _read_http_error_body(error)
            if attempt + 1 >= attempts or not _should_retry_api_error(error, err_body):
                raise
            delay = retry_backoff_seconds(
                error, attempt, base_delay=base_delay, max_delay=max_delay, now_fn=now_fn
            )
            print(
                f"GitHub API {method} {path} returned HTTP {error.code} "
                f"(attempt {attempt + 1}/{attempts}); retrying in {delay:.1f}s",
                file=sys.stderr,
                flush=True,
            )
            sleep_fn(delay)
    raise AssertionError("unreachable")


# stringly: edge
def _with_cache_buster(url: str, cache_bust: str) -> str:
    parts = urlsplit(url)
    query = [(k, v) for k, v in parse_qsl(parts.query, keep_blank_values=True) if k != "_cb"]
    query.append(("_cb", cache_bust))
    return urlunsplit((parts.scheme, parts.netloc, parts.path, urlencode(query), parts.fragment))


def public_bytes_with_meta(
    url: str,
    limit: int = 200 * 1024 * 1024,
    *,
    cache_bust: str | None = None,
) -> PublicBytes:
    if not url.startswith("https://"):
        raise ValueError("public release URL must use HTTPS")
    target = _with_cache_buster(url, cache_bust) if cache_bust is not None else url
    headers = {"User-Agent": "clud-public-release-gate"}
    if cache_bust is not None:
        headers["Cache-Control"] = "no-cache"
        headers["Pragma"] = "no-cache"
    request = Request(target, headers=headers)
    with urlopen(request, timeout=120) as response:
        if not response.geturl().startswith("https://"):
            raise ValueError("public release redirected away from HTTPS")
        data = response.read(limit + 1)
        resp_headers = getattr(response, "headers", None)
        meta = StrMap({"url": target})
        if resp_headers is not None:
            for key in ("age", "x-cache", "cache-control", "etag"):
                val = resp_headers.get(key)
                if val:
                    meta[key] = str(val)
    if len(data) > limit:
        raise ValueError("public release response exceeds size limit")
    return PublicBytes(data=data, meta=meta)


def public_bytes(url: str, limit: int = 200 * 1024 * 1024) -> bytes:
    return public_bytes_with_meta(url, limit).data


def public_catalog_with_meta(
    *,
    url: str = ONLINE_URL,
    cache_bust: str | None = None,
) -> PublicCatalog:
    fetched = public_bytes_with_meta(url, 8 * 1024 * 1024, cache_bust=cache_bust)
    return PublicCatalog(
        document=json.loads(fetched.data),
        sha256=hashlib.sha256(fetched.data).hexdigest(),
        meta=fetched.meta,
    )


def public_catalog() -> PublicCatalog:
    return public_catalog_with_meta()


def release_by_tag(tag: str) -> dict:
    return api(f"releases/tags/{tag}")


def load(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def save(path: Path, value: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def snapshot_command(tag: str, output: Path) -> None:
    try:
        release_by_tag(tag)
    except HTTPError as error:
        if error.code != 404:
            raise
    else:
        raise ValueError("release tag already exists")
    latest = api("releases/latest")
    pub = public_catalog()
    snapshot = {
        **capture_prior(cast(ReleaseInputDict, latest), cast(CatalogInputDict, pub.document), tag),
        "catalog_sha256": pub.sha256,
    }
    save(output, snapshot)
    if path := os.environ.get("GITHUB_OUTPUT"):
        with Path(path).open("a", encoding="utf-8") as stream:
            stream.write(f"prior_tag={snapshot['prior_tag']}\n")
            stream.write(f"prior_id={snapshot['prior_id']}\n")
    print(json.dumps(snapshot, sort_keys=True))


def require_prior_public(snapshot: dict) -> None:
    latest = api("releases/latest")
    pub = public_catalog()
    if (
        latest.get("id") != snapshot["prior_id"]
        or latest.get("tag_name") != snapshot["prior_tag"]
        or pub.document.get("channels", {}).get("latest-stable")  # type: ignore[union-attr]
        != snapshot["prior_tag"].removeprefix("v")
        or pub.sha256 != snapshot["catalog_sha256"]
    ):
        raise ValueError("previous public stable state changed during candidate checks")


def verify_prerelease_command(tag: str, native_dir: Path, prior_path: Path, output: Path) -> None:
    prior = load(prior_path)
    require_prior_public(prior)
    version = tag.removeprefix("v")
    expected = verify_native_assets(native_dir, version)
    expected_assets = {
        name: ExpectedAsset(size=verified.size_bytes, digest=verified.sha256)
        for name, verified in expected.items()
    }
    release = release_by_tag(tag)
    snapshot = {
        **prior,
        **require_prerelease(cast(ReleaseInputDict, release), tag, expected_assets),
    }
    if "installer-candidate-manifest.json" not in snapshot["assets"]:
        raise ValueError("public candidate catalog asset is missing")
    for asset in release["assets"]:
        if asset["name"] not in expected:
            continue
        verified = expected[asset["name"]]
        data = public_bytes(asset["browser_download_url"], verified.size_bytes)
        if len(data) != verified.size_bytes or hashlib.sha256(data).hexdigest() != verified.sha256:
            raise ValueError(f"anonymous public asset differs from final bytes: {asset['name']}")
    catalog_url = next(
        asset["browser_download_url"]
        for asset in release["assets"]
        if asset["name"] == "installer-candidate-manifest.json"
    )
    candidate_catalog = json.loads(public_bytes(catalog_url, 8 * 1024 * 1024))
    if candidate_catalog["channels"].get("candidate") != version or candidate_catalog[
        "channels"
    ].get("latest-stable") != prior["prior_tag"].removeprefix("v"):
        raise ValueError("candidate catalog moved the stable pointer")
    save(output, snapshot)
    print(
        json.dumps(
            {"tag": tag, "release_id": snapshot["release_id"], "assets": snapshot["assets"]},
            sort_keys=True,
        )
    )


def promote_command(snapshot: dict) -> None:
    require_prior_public(snapshot)
    release = release_by_tag(snapshot["tag"])
    if release.get("id") != snapshot["release_id"] or release.get("prerelease") is not True:
        raise ValueError("candidate release changed before promotion")
    snap = parse_prerelease_snapshot(snapshot)
    if asset_snapshot(release) != snap["assets"]:
        raise ValueError("candidate assets changed before promotion")
    api(
        f"releases/{snapshot['release_id']}",
        method="PATCH",
        body={"prerelease": False, "make_latest": "true"},
    )
    require_promoted(release_by_tag(snapshot["tag"]), snapshot)
    latest = api("releases/latest")
    if latest.get("id") != snapshot["release_id"]:
        raise ValueError("promoted release is not the latest GitHub release")


def verify_promoted_command(snapshot: dict) -> None:
    require_promoted(release_by_tag(snapshot["tag"]), snapshot)
    latest = api("releases/latest")
    pub = public_catalog()
    channels = pub.document.get("channels")
    latest_stable = channels.get("latest-stable") if isinstance(channels, Mapping) else None
    if latest.get("id") != snapshot["release_id"] or latest_stable != snapshot["tag"].removeprefix(
        "v"
    ):
        raise ValueError("public stable pointer has not reached the promoted release")


def _pages_origin_latest(url: str, nonce: str) -> PagesOriginLatest:
    pub = public_catalog_with_meta(url=url, cache_bust=nonce)
    channels = pub.document.get("channels")
    version = channels.get("latest-stable") if isinstance(channels, Mapping) else None
    return PagesOriginLatest(version=str(version) if version is not None else None, meta=pub.meta)


def _check_pages_before_demote(snapshot: object, pages_deploy_outcome: str) -> None:
    """Prevent GitHub/Pages split-brain when deploy-pages fails (#3116)."""
    if _parse_pages_outcome(pages_deploy_outcome) is PagesDeployOutcome.SUCCESS:
        return
    snap = parse_snapshot_tag_input(snapshot)
    prior_version = snap["prior_tag"].removeprefix("v")
    nonce = f"pre-demote-{int(time.time())}"
    install = _pages_origin_latest(ONLINE_URL, nonce)
    releases = _pages_origin_latest(RELEASES_MANIFEST_URL, nonce)
    if install.version == prior_version and releases.version == prior_version:
        print(
            f"::warning::deploy-pages outcome was {pages_deploy_outcome!r}, but live Pages "
            f"already serves prior stable {prior_version!r}; proceeding to demote GitHub Release.",
            file=sys.stderr,
            flush=True,
        )
        return
    raise ValueError(
        f"refusing to demote GitHub Release {snap['tag']!r} after deploy-pages "
        f"outcome={pages_deploy_outcome!r} to avoid split-brain: Pages install/manifest.json="
        f"{install.version!r}{_format_http_meta(install.meta)}, Pages releases/manifest.json="
        f"{releases.version!r}{_format_http_meta(releases.meta)}, expected prior {prior_version!r}"
    )


def rollback_command(snapshot: dict, *, pages_deploy_outcome: str = "success") -> None:
    _check_pages_before_demote(cast(SnapshotTagInputDict, snapshot), pages_deploy_outcome)
    release = release_by_tag(snapshot["tag"])
    if release.get("id") != snapshot["release_id"]:
        raise ValueError("rollback candidate release ID changed")
    latest = api("releases/latest")
    if latest.get("id") not in {snapshot["prior_id"], snapshot["release_id"]}:
        raise ValueError("rollback would overwrite an unrelated latest release")
    if release.get("prerelease") is not True:
        api(
            f"releases/{snapshot['release_id']}",
            method="PATCH",
            body={"prerelease": True, "make_latest": "false"},
        )
    api(f"releases/{snapshot['prior_id']}", method="PATCH", body={"make_latest": "true"})
    if release_by_tag(snapshot["tag"]).get("prerelease") is not True:
        raise ValueError("rollback failed to demote candidate")
    if api("releases/latest").get("id") != snapshot["prior_id"]:
        raise ValueError("rollback failed to restore previous latest release")


def _wait_github_rollback(
    snapshot: dict,
    *,
    deadline: float,
    poll_interval_secs: float,
    sleep_fn: Callable[[float], None],
    monotonic_fn: Callable[[], float],
) -> GithubRollbackState:
    while True:
        bad = release_by_tag(snapshot["tag"])
        latest = api("releases/latest")
        failures = _github_rollback_failures(bad, latest, snapshot)
        if not failures:
            return GithubRollbackState(candidate=bad, latest=latest)
        now = monotonic_fn()
        if now >= deadline:
            raise ValueError("rollback verification failed: " + "; ".join(failures))
        wait = min(poll_interval_secs, max(0.0, deadline - now))
        print(
            f"Waiting for GitHub Releases rollback: {'; '.join(failures)} (retry in {wait:.0f}s)",
            flush=True,
        )
        sleep_fn(wait)


def _fetch_pages_pair(*, cache_bust: str | None = None) -> PagesPair:
    install = public_catalog_with_meta(url=ONLINE_URL, cache_bust=cache_bust)
    releases = public_catalog_with_meta(url=RELEASES_MANIFEST_URL, cache_bust=cache_bust)
    return PagesPair(
        install_catalog=install.document,
        install_meta=install.meta,
        releases_catalog=releases.document,
        releases_meta=releases.meta,
    )


def _wait_pages_rollback(
    bad: dict,
    latest: dict,
    snapshot: dict,
    *,
    label: str,
    cache_bust_prefix: str | None,
    deadline: float,
    poll_interval_secs: float,
    sleep_fn: Callable[[float], None],
    monotonic_fn: Callable[[], float],
) -> None:
    attempt = 0
    while True:
        attempt += 1
        nonce = f"{cache_bust_prefix}-{attempt}" if cache_bust_prefix else None
        pages = _fetch_pages_pair(cache_bust=nonce)
        try:
            require_rollback(
                bad,
                latest,
                pages.install_catalog,
                snapshot,
                catalog_meta=pages.install_meta,
                releases_manifest=pages.releases_catalog,
                releases_meta=pages.releases_meta,
            )
            return
        except ValueError as err:
            now = monotonic_fn()
            if now >= deadline:
                raise
            wait = min(poll_interval_secs, max(0.0, deadline - now))
            print(
                f"Waiting for {label} convergence ({err}); retrying in {wait:.0f}s",
                flush=True,
            )
            sleep_fn(wait)


def verify_rollback_command(
    snapshot: dict,
    *,
    timeout_secs: float = 0.0,
    poll_interval_secs: float = 15.0,
    origin_timeout_secs: float = 90.0,
    sleep_fn: Callable[[float], None] = time.sleep,
    monotonic_fn: Callable[[], float] = time.monotonic,
) -> None:
    """Verify GitHub Releases, Pages origin (cache-busted), and canonical Fastly CDN (#3390)."""
    start = monotonic_fn()
    if timeout_secs <= 0:
        bad = release_by_tag(snapshot["tag"])
        latest = api("releases/latest")
        pages = _fetch_pages_pair()
        require_rollback(
            bad,
            latest,
            pages.install_catalog,
            snapshot,
            catalog_meta=pages.install_meta,
            releases_manifest=pages.releases_catalog,
            releases_meta=pages.releases_meta,
        )
        return

    gh_deadline = start + min(60.0, timeout_secs)
    gh_state = _wait_github_rollback(
        snapshot,
        deadline=gh_deadline,
        poll_interval_secs=poll_interval_secs,
        sleep_fn=sleep_fn,
        monotonic_fn=monotonic_fn,
    )
    origin_deadline = monotonic_fn() + min(origin_timeout_secs, timeout_secs)
    _wait_pages_rollback(
        gh_state.candidate,
        gh_state.latest,
        snapshot,
        label="Pages origin (cache-busted)",
        cache_bust_prefix="rollback-origin",
        deadline=origin_deadline,
        poll_interval_secs=poll_interval_secs,
        sleep_fn=sleep_fn,
        monotonic_fn=monotonic_fn,
    )
    print(
        f"Pages origin restored to {snapshot['prior_tag'].removeprefix('v')}; "
        "verifying canonical Fastly CDN URLs...",
        flush=True,
    )
    cdn_deadline = start + timeout_secs
    _wait_pages_rollback(
        gh_state.candidate,
        gh_state.latest,
        snapshot,
        label="Pages Fastly CDN",
        cache_bust_prefix=None,
        deadline=cdn_deadline,
        poll_interval_secs=poll_interval_secs,
        sleep_fn=sleep_fn,
        monotonic_fn=monotonic_fn,
    )


def pypi_release_state(version: str) -> dict:
    """Inspect PyPI release visibility and yanked status for ``version`` (best-effort)."""
    try:
        data = public_bytes(PYPI_JSON_URL, 16 * 1024 * 1024)
        payload = json.loads(data)
    except Exception as exc:
        return {"error": str(exc), "latest": None, "candidate_present": None}
    files = payload.get("releases", {}).get(version)
    present = isinstance(files, list) and bool(files)
    all_yanked = present and all(bool(item.get("yanked")) for item in files)
    return {
        "latest": payload.get("info", {}).get("version"),
        "candidate_present": present,
        "candidate_yanked": all_yanked,
    }


def _safe_pages_latest(url: str) -> str:
    try:
        pub = public_catalog_with_meta(url=url, cache_bust="channel-report")
        channels = pub.document.get("channels")
        latest_stable = channels.get("latest-stable") if isinstance(channels, Mapping) else None
        return str(latest_stable or "unknown")
    except Exception as exc:
        return f"error: {exc}"


def collect_channel_status(snapshot: dict) -> dict:
    """Collect live GitHub Releases, Pages, and PyPI states and highlight divergence (#3116)."""
    candidate_ver = snapshot["tag"].removeprefix("v")
    latest = api("releases/latest")
    candidate = release_by_tag(snapshot["tag"])
    gh_latest = str(latest.get("tag_name") or "").removeprefix("v")
    pages_install = _safe_pages_latest(ONLINE_URL)
    pages_releases = _safe_pages_latest(RELEASES_MANIFEST_URL)
    pypi = pypi_release_state(candidate_ver)

    disagreements: list[str] = []
    if pages_install != gh_latest:
        disagreements.append(
            f"Pages install/manifest.json ({pages_install}) != GitHub latest ({gh_latest})"
        )
    if pages_releases != gh_latest:
        disagreements.append(
            f"Pages releases/manifest.json ({pages_releases}) != GitHub latest ({gh_latest})"
        )
    pypi_warning = ""
    if pypi.get("candidate_present") and not pypi.get("candidate_yanked"):
        pypi_warning = (
            f"PyPI still serves unyanked {candidate_ver} (PyPI latest={pypi.get('latest')}); "
            f"GITHUB_TOKEN cannot yank PyPI releases — yank manually at "
            f"{PYPI_MANAGE_URL}/{candidate_ver}/ or ship a superseding patch release."
        )
    return {
        "prior_version": snapshot["prior_tag"].removeprefix("v"),
        "candidate_version": candidate_ver,
        "github_latest": gh_latest,
        "github_candidate_prerelease": candidate.get("prerelease"),
        "pages_install_latest": pages_install,
        "pages_releases_latest": pages_releases,
        "pypi": pypi,
        "in_sync": not disagreements,
        "disagreements": disagreements,
        "pypi_warning": pypi_warning,
    }


def _format_channel_summary_markdown(report: dict) -> str:
    pypi = report["pypi"]
    pypi_desc = (
        f"latest={pypi.get('latest')}, candidate_present={pypi.get('candidate_present')}, "
        f"candidate_yanked={pypi.get('candidate_yanked')}"
    )
    lines = [
        "### Release Channel Sync Status",
        "",
        "| Channel | Observed |",
        "| --- | --- |",
        f"| GitHub Releases (`latest`) | `{report['github_latest']}` |",
        f"| GitHub candidate (`{report['candidate_version']}` prerelease) | "
        f"`{report['github_candidate_prerelease']}` |",
        f"| Pages `install/manifest.json` | `{report['pages_install_latest']}` |",
        f"| Pages `releases/manifest.json` | `{report['pages_releases_latest']}` |",
        f"| PyPI (`clud`) | `{pypi_desc}` |",
        "",
    ]
    if report["disagreements"]:
        lines.append("**Channel disagreements detected:**")
        lines.extend(f"- {item}" for item in report["disagreements"])
        lines.append("")
    if report["pypi_warning"]:
        lines.append(f"**PyPI note:** {report['pypi_warning']}")
        lines.append("")
    return "\n".join(lines)


def report_channels_command(snapshot: dict, *, summary_path: Path | None = None) -> dict:
    report = collect_channel_status(snapshot)
    print(json.dumps(report, indent=2, sort_keys=True))
    for item in report["disagreements"]:
        print(f"::warning::Release channel disagreement: {item}", file=sys.stderr)
    if report["pypi_warning"]:
        print(f"::warning::{report['pypi_warning']}", file=sys.stderr)
    target = summary_path
    if target is None and (env_path := os.environ.get("GITHUB_STEP_SUMMARY")):
        target = Path(env_path)
    if target is not None:
        with target.open("a", encoding="utf-8") as stream:
            stream.write(_format_channel_summary_markdown(report))
    return report


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    one = sub.add_parser("snapshot")
    one.add_argument("tag")
    one.add_argument("output", type=Path)
    verify = sub.add_parser("verify-prerelease")
    verify.add_argument("tag")
    verify.add_argument("native_dir", type=Path)
    verify.add_argument("prior", type=Path)
    verify.add_argument("output", type=Path)
    for name in ("verify-prior", "promote", "verify-promoted", "report-channels"):
        command = sub.add_parser(name)
        command.add_argument("snapshot", type=Path)
    rollback = sub.add_parser("rollback")
    rollback.add_argument("snapshot", type=Path)
    rollback.add_argument("--pages-deploy-outcome", default="success")
    verify_rb = sub.add_parser("verify-rollback")
    verify_rb.add_argument("snapshot", type=Path)
    verify_rb.add_argument("--timeout-secs", type=float, default=0.0)
    verify_rb.add_argument("--poll-interval-secs", type=float, default=15.0)
    verify_rb.add_argument("--origin-timeout-secs", type=float, default=90.0)
    return parser


def main() -> None:
    args = _build_parser().parse_args()
    handlers = {
        "snapshot": lambda: snapshot_command(args.tag, args.output),
        "verify-prerelease": lambda: verify_prerelease_command(
            args.tag, args.native_dir, args.prior, args.output
        ),
        "verify-prior": lambda: require_prior_public(load(args.snapshot)),
        "promote": lambda: promote_command(load(args.snapshot)),
        "verify-promoted": lambda: verify_promoted_command(load(args.snapshot)),
        "rollback": lambda: rollback_command(
            load(args.snapshot), pages_deploy_outcome=args.pages_deploy_outcome
        ),
        "verify-rollback": lambda: verify_rollback_command(
            load(args.snapshot),
            timeout_secs=args.timeout_secs,
            poll_interval_secs=args.poll_interval_secs,
            origin_timeout_secs=args.origin_timeout_secs,
        ),
        "report-channels": lambda: report_channels_command(load(args.snapshot)),
    }
    handlers[args.command]()


if __name__ == "__main__":
    main()
