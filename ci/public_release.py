"""Guard prerelease publication, promotion, and rollback with public state checks."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
import time
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from email.message import Message
from enum import Enum
from http import HTTPMethod
from pathlib import Path
from typing import TypedDict
from urllib.error import HTTPError
from urllib.parse import parse_qsl, urlencode, urlsplit, urlunsplit
from urllib.request import Request, urlopen

from ci.release_wire import parse_int, parse_required_int, parse_required_str, parse_str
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


class AssetRecordDict(TypedDict):
    id: int
    size: int
    digest: str


class AssetSnapshotMap(dict[str, AssetRecordDict]):
    """Release asset filename -> AssetRecordDict map (PY-002)."""


class PriorSnapshotDict(TypedDict):
    prior_id: int
    prior_tag: str
    catalog_sha256: str


class PrereleaseSnapshotDict(TypedDict):
    release_id: int
    tag: str
    assets: AssetSnapshotMap


class CandidateSnapshotDict(PriorSnapshotDict, PrereleaseSnapshotDict):
    """`candidate-public-state.json`: prior pointer plus verified candidate."""


class ReleaseUpdate(TypedDict, total=False):
    """GitHub `PATCH /releases/{id}` request body."""

    prerelease: bool
    make_latest: str


class PypiStateDict(TypedDict, total=False):
    error: str
    latest: str | None
    candidate_present: bool | None
    candidate_yanked: bool


class ChannelReportDict(TypedDict):
    prior_version: str
    candidate_version: str
    github_latest: str
    github_candidate_prerelease: bool | None
    pages_install_latest: str
    pages_releases_latest: str
    pypi: PypiStateDict
    in_sync: bool
    disagreements: list[str]
    pypi_warning: str


@dataclass(frozen=True)
class ReleaseAsset:
    """One asset row as GitHub returned it; None marks a missing or mistyped field."""

    name: str | None
    asset_id: int | None
    size: int | None
    digest: str | None
    state: AssetUploadState
    download_url: str | None


@dataclass(frozen=True)
class Release:
    """Fields of a GitHub Release response that the release gates read."""

    release_id: int | None
    tag_name: str | None
    draft: bool
    prerelease: bool | None
    assets: tuple[ReleaseAsset, ...]


@dataclass(frozen=True)
class CatalogChannels:
    """Version pointers in a published installer catalog."""

    latest_stable: str | None
    candidate: str | None


@dataclass(frozen=True)
class AssetRecord:
    """Typed GitHub Release asset metadata snapshot (DCT)."""

    asset_id: int
    size: int
    digest: str

    def to_record_dict(self) -> AssetRecordDict:
        return {"id": self.asset_id, "size": self.size, "digest": self.digest}


@dataclass(frozen=True)
class PriorPointer:
    """The stable GitHub Release that was latest before the new tag."""

    prior_id: int
    prior_tag: str


@dataclass(frozen=True)
class PriorSnapshot:
    """Public stable state captured before promotion."""

    pointer: PriorPointer
    catalog_sha256: str

    def to_record_dict(self) -> PriorSnapshotDict:
        return {
            "prior_id": self.pointer.prior_id,
            "prior_tag": self.pointer.prior_tag,
            "catalog_sha256": self.catalog_sha256,
        }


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
class CandidateSnapshot:
    """Prior pointer and verified candidate, shared by every promotion job."""

    prior: PriorSnapshot
    candidate: PrereleaseSnapshot

    def to_record_dict(self) -> CandidateSnapshotDict:
        return {**self.prior.to_record_dict(), **self.candidate.to_record_dict()}


@dataclass(frozen=True)
class ExpectedAsset:
    size: int
    digest: str


@dataclass(frozen=True)
class HttpMeta:
    """Cache diagnostics of one public fetch; an empty value was not sent."""

    url: str
    age: str = ""
    x_cache: str = ""
    cache_control: str = ""
    etag: str = ""


@dataclass(frozen=True)
class PublicBytes:
    data: bytes
    meta: HttpMeta


@dataclass(frozen=True)
class PublicCatalog:
    channels: CatalogChannels
    sha256: str
    meta: HttpMeta


@dataclass(frozen=True)
class GithubRollbackState:
    candidate: Release
    latest: Release


@dataclass(frozen=True)
class PagesPair:
    install: PublicCatalog
    releases: PublicCatalog


@dataclass(frozen=True)
class PagesDeploy:
    """deploy-pages step outcome; ``raw`` is the workflow text for messages."""

    outcome: PagesDeployOutcome
    raw: str


@dataclass(frozen=True)
class PypiReleaseState:
    """PyPI visibility of one version; None fields were not observed."""

    latest: str | None
    candidate_present: bool | None
    candidate_yanked: bool | None
    error: str | None = None

    def to_wire(self) -> PypiStateDict:
        if self.error is not None:
            return {
                "error": self.error,
                "latest": self.latest,
                "candidate_present": self.candidate_present,
            }
        return {
            "latest": self.latest,
            "candidate_present": self.candidate_present,
            "candidate_yanked": bool(self.candidate_yanked),
        }


@dataclass(frozen=True)
class ChannelReport:
    """Observed release pointers of every public channel (#3116)."""

    prior_version: str
    candidate_version: str
    github_latest: str
    github_candidate_prerelease: bool | None
    pages_install_latest: str
    pages_releases_latest: str
    pypi: PypiReleaseState
    disagreements: tuple[str, ...]
    pypi_warning: str

    @property
    def in_sync(self) -> bool:
        return not self.disagreements

    def to_wire(self) -> ChannelReportDict:
        return {
            "prior_version": self.prior_version,
            "candidate_version": self.candidate_version,
            "github_latest": self.github_latest,
            "github_candidate_prerelease": self.github_candidate_prerelease,
            "pages_install_latest": self.pages_install_latest,
            "pages_releases_latest": self.pages_releases_latest,
            "pypi": self.pypi.to_wire(),
            "in_sync": self.in_sync,
            "disagreements": list(self.disagreements),
            "pypi_warning": self.pypi_warning,
        }


# The repository moved to talos-hq (#2126). One owner for every release URL.
REPO = "talos-hq/clud"
API = f"https://api.github.com/repos/{REPO}"
CANDIDATE_CATALOG = "installer-candidate-manifest.json"
PYPI_JSON_URL = "https://pypi.org/pypi/clud/json"
PYPI_MANAGE_URL = "https://pypi.org/manage/project/clud/release"
_RETRYABLE_API_STATUSES = frozenset({429, 500, 502, 503, 504})


def parse_release_asset(raw: object) -> ReleaseAsset:
    """Decode one asset row, leaving validation to `asset_snapshot`."""
    row = raw if isinstance(raw, Mapping) else {}
    uploaded = row.get("state") == AssetUploadState.UPLOADED.value
    return ReleaseAsset(
        name=parse_str(row.get("name")),
        asset_id=parse_int(row.get("id")),
        size=parse_int(row.get("size")),
        digest=parse_str(row.get("digest")),
        state=AssetUploadState.UPLOADED if uploaded else AssetUploadState.OTHER,
        download_url=parse_str(row.get("browser_download_url")),
    )


def parse_release(raw: str | bytes) -> Release:
    """Decode one GitHub Release API response."""
    doc: object = json.loads(raw)
    if not isinstance(doc, Mapping):
        raise ValueError("release payload must be a mapping")
    prerelease = doc.get("prerelease")
    if prerelease is not None and not isinstance(prerelease, bool):
        raise ValueError("release prerelease flag must be a boolean")
    assets = doc.get("assets")
    return Release(
        release_id=parse_int(doc.get("id")),
        tag_name=parse_str(doc.get("tag_name")),
        draft=bool(doc.get("draft")),
        prerelease=prerelease,
        assets=tuple(map(parse_release_asset, assets)) if isinstance(assets, list) else (),
    )


def parse_catalog(raw: str | bytes) -> CatalogChannels:
    """Decode the channel pointers of an installer or releases catalog."""
    doc: object = json.loads(raw)
    if not isinstance(doc, Mapping):
        raise ValueError("catalog payload must be a mapping")
    channels = doc.get("channels")
    if not isinstance(channels, Mapping):
        return CatalogChannels(latest_stable=None, candidate=None)
    return CatalogChannels(
        latest_stable=parse_str(channels.get("latest-stable")),
        candidate=parse_str(channels.get("candidate")),
    )


def parse_prior_snapshot(raw: str | bytes) -> PriorSnapshot:
    """Decode the prior-pointer fields shared by both snapshot files."""
    doc: object = json.loads(raw)
    if not isinstance(doc, Mapping):
        raise ValueError("snapshot payload must be a mapping")
    return PriorSnapshot(
        pointer=PriorPointer(
            prior_id=parse_required_int(doc.get("prior_id"), "snapshot prior_id"),
            prior_tag=parse_required_str(doc.get("prior_tag"), "snapshot prior_tag"),
        ),
        catalog_sha256=parse_required_str(doc.get("catalog_sha256"), "snapshot catalog_sha256"),
    )


def parse_asset_record(raw: object) -> AssetRecord:
    """Decode one asset row of a saved prerelease snapshot."""
    if not isinstance(raw, Mapping):
        raise ValueError("snapshot asset must be a mapping")
    return AssetRecord(
        asset_id=parse_required_int(raw.get("id"), "snapshot asset id"),
        size=parse_required_int(raw.get("size"), "snapshot asset size"),
        digest=parse_required_str(raw.get("digest"), "snapshot asset digest"),
    )


def parse_candidate_snapshot(raw: str | bytes) -> CandidateSnapshot:
    """Decode a `candidate-public-state.json` document."""
    prior = parse_prior_snapshot(raw)
    doc: object = json.loads(raw)
    assets = doc.get("assets") if isinstance(doc, Mapping) else None
    if not isinstance(doc, Mapping) or not isinstance(assets, Mapping):
        raise ValueError("prerelease snapshot must be a mapping")
    return CandidateSnapshot(
        prior=prior,
        candidate=PrereleaseSnapshot(
            release_id=parse_required_int(doc.get("release_id"), "snapshot release_id"),
            tag=parse_required_str(doc.get("tag"), "snapshot tag"),
            assets={str(name): parse_asset_record(row) for name, row in assets.items()},
        ),
    )


def parse_pages_deploy(raw: str) -> PagesDeploy:
    """Classify the deploy-pages step outcome passed by the workflow."""
    success = raw == PagesDeployOutcome.SUCCESS.value
    return PagesDeploy(
        outcome=PagesDeployOutcome.SUCCESS if success else PagesDeployOutcome.OTHER, raw=raw
    )


def parse_pypi_state(raw: str | bytes, version: str) -> PypiReleaseState:
    """Decode ``version``'s visibility from PyPI's project JSON."""
    doc: object = json.loads(raw)
    if not isinstance(doc, Mapping):
        raise ValueError("PyPI payload must be a mapping")
    releases, info = doc.get("releases"), doc.get("info")
    files = releases.get(version) if isinstance(releases, Mapping) else None
    present = isinstance(files, list) and bool(files)
    return PypiReleaseState(
        latest=parse_str(info.get("version")) if isinstance(info, Mapping) else None,
        candidate_present=present,
        candidate_yanked=isinstance(files, list)
        and present
        and all(isinstance(item, Mapping) and bool(item.get("yanked")) for item in files),
    )


def parse_http_meta(url: str, headers: Message | None) -> HttpMeta:
    """Keep the cache headers that explain a stale Pages response."""
    if headers is None:
        return HttpMeta(url=url)
    return HttpMeta(
        url=url,
        age=str(headers.get("age") or ""),
        x_cache=str(headers.get("x-cache") or ""),
        cache_control=str(headers.get("cache-control") or ""),
        etag=str(headers.get("etag") or ""),
    )


def capture_prior(latest: Release, catalog: CatalogChannels, new_tag: str) -> PriorPointer:
    if latest.draft or latest.prerelease or latest.release_id is None:
        raise ValueError("prior latest release is not published stable")
    if latest.tag_name is None:
        raise ValueError("prior latest release has no tag")
    prior_version = latest.tag_name.removeprefix("v")
    if catalog.latest_stable != prior_version:
        raise ValueError("canonical catalog differs from prior latest release")
    if version_key(new_tag.removeprefix("v")) <= version_key(prior_version):
        raise ValueError("new release must be newer than previous stable")
    return PriorPointer(prior_id=latest.release_id, prior_tag=latest.tag_name)


def asset_snapshot(release: Release) -> dict[str, AssetRecord]:
    if not release.assets:
        raise ValueError("release assets are missing")
    result: dict[str, AssetRecord] = {}
    for asset in release.assets:
        if (
            asset.name is None
            or asset.name in result
            or asset.asset_id is None
            or asset.size is None
            or asset.size <= 0
            or asset.digest is None
            or not asset.digest.startswith("sha256:")
            or len(asset.digest) != 71
            or asset.state is not AssetUploadState.UPLOADED
        ):
            raise ValueError("release asset metadata is incomplete or duplicated")
        result[asset.name] = AssetRecord(
            asset_id=asset.asset_id, size=asset.size, digest=asset.digest
        )
    return result


def require_prerelease(
    release: Release, tag: str, expected: Mapping[str, ExpectedAsset]
) -> PrereleaseSnapshot:
    if release.tag_name != tag or release.draft or release.prerelease is not True:
        raise ValueError("release is not the requested public prerelease")
    if release.release_id is None:
        raise ValueError("public prerelease has no ID")
    assets = asset_snapshot(release)
    for name, spec in expected.items():
        row = assets.get(name)
        if row is None:
            raise ValueError(f"missing final native release asset: {name}")
        if row.size != spec.size or row.digest != f"sha256:{spec.digest}":
            raise ValueError(f"published asset differs from final bytes: {name}")
    return PrereleaseSnapshot(release_id=release.release_id, tag=tag, assets=assets)


def require_promoted(release: Release, snapshot: PrereleaseSnapshot) -> None:
    if (
        release.release_id != snapshot.release_id
        or release.tag_name != snapshot.tag
        or release.draft
        or release.prerelease
    ):
        raise ValueError("release promotion state is wrong")
    if asset_snapshot(release) != snapshot.assets:
        raise ValueError("release assets changed during promotion")


def _format_http_meta(meta: HttpMeta | None) -> str:
    if meta is None:
        return ""
    fields = (
        ("url", meta.url),
        ("age", meta.age),
        ("x-cache", meta.x_cache),
        ("cache-control", meta.cache_control),
        ("etag", meta.etag),
    )
    parts = [f"{key}={value}" for key, value in fields if value]
    return f" ({', '.join(parts)})" if parts else ""


def _github_rollback_failures(bad: Release, latest: Release, prior: PriorPointer) -> list[str]:
    failures: list[str] = []
    bad_label = f"candidate release {bad.tag_name!r} (id={bad.release_id!r})"
    if bad.prerelease is not True:
        failures.append(f"{bad_label} prerelease expected True, observed {bad.prerelease!r}")
    if bad.draft:
        failures.append(f"{bad_label} draft expected False, observed {bad.draft!r}")
    if latest.release_id != prior.prior_id:
        failures.append(
            f"GitHub releases/latest id expected {prior.prior_id!r}, observed {latest.release_id!r}"
        )
    if latest.tag_name != prior.prior_tag:
        failures.append(
            f"GitHub releases/latest tag_name expected {prior.prior_tag!r}, "
            f"observed {latest.tag_name!r}"
        )
    return failures


def _catalog_rollback_failure(
    label: str, catalog: PublicCatalog, expected_version: str
) -> str | None:
    observed = catalog.channels.latest_stable
    if observed == expected_version:
        return None
    return (
        f"Pages {label} channels.latest-stable expected {expected_version!r}, "
        f"observed {observed!r}{_format_http_meta(catalog.meta)}"
    )


def require_rollback(
    bad: Release,
    latest: Release,
    catalog: PublicCatalog,
    prior: PriorPointer,
    *,
    releases_manifest: PublicCatalog | None = None,
) -> None:
    """Verify every rollback invariant with explicit expected/observed diagnostics (#3390)."""
    expected_version = prior.prior_tag.removeprefix("v")
    failures = _github_rollback_failures(bad, latest, prior)
    install_err = _catalog_rollback_failure("install/manifest.json", catalog, expected_version)
    if install_err is not None:
        failures.append(install_err)
    if releases_manifest is not None:
        releases_err = _catalog_rollback_failure(
            "releases/manifest.json", releases_manifest, expected_version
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
    method: HTTPMethod = HTTPMethod.GET,
    body: ReleaseUpdate | None = None,
    max_attempts: int = 5,
    base_delay: float = 2.0,
    max_delay: float = 60.0,
    sleep_fn: Callable[[float], None] = time.sleep,
    now_fn: Callable[[], float] = time.time,
) -> bytes:
    """Return the raw JSON response body for the caller's `parse_*` edge."""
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
                return response.read()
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
        meta = parse_http_meta(target, getattr(response, "headers", None))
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
        channels=parse_catalog(fetched.data),
        sha256=hashlib.sha256(fetched.data).hexdigest(),
        meta=fetched.meta,
    )


def public_catalog() -> PublicCatalog:
    return public_catalog_with_meta()


def release_by_tag(tag: str) -> Release:
    return parse_release(api(f"releases/tags/{tag}"))


def latest_release() -> Release:
    return parse_release(api("releases/latest"))


def update_release(release_id: int, update: ReleaseUpdate) -> Release:
    return parse_release(api(f"releases/{release_id}", method=HTTPMethod.PATCH, body=update))


def load(path: Path) -> CandidateSnapshot:
    return parse_candidate_snapshot(path.read_text(encoding="utf-8"))


def load_prior(path: Path) -> PriorSnapshot:
    return parse_prior_snapshot(path.read_text(encoding="utf-8"))


def save(path: Path, value: PriorSnapshotDict | CandidateSnapshotDict) -> None:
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
    latest = latest_release()
    pub = public_catalog()
    pointer = capture_prior(latest, pub.channels, tag)
    record = PriorSnapshot(pointer=pointer, catalog_sha256=pub.sha256).to_record_dict()
    save(output, record)
    if path := os.environ.get("GITHUB_OUTPUT"):
        with Path(path).open("a", encoding="utf-8") as stream:
            stream.write(f"prior_tag={pointer.prior_tag}\n")
            stream.write(f"prior_id={pointer.prior_id}\n")
    print(json.dumps(record, sort_keys=True))


def require_prior_public(snapshot: PriorSnapshot) -> None:
    latest = latest_release()
    pub = public_catalog()
    if (
        latest.release_id != snapshot.pointer.prior_id
        or latest.tag_name != snapshot.pointer.prior_tag
        or pub.channels.latest_stable != snapshot.pointer.prior_tag.removeprefix("v")
        or pub.sha256 != snapshot.catalog_sha256
    ):
        raise ValueError("previous public stable state changed during candidate checks")


def _asset_url(asset: ReleaseAsset) -> str:
    if asset.download_url is None:
        raise ValueError(f"public release asset has no download URL: {asset.name}")
    return asset.download_url


def verify_prerelease_command(tag: str, native_dir: Path, prior_path: Path, output: Path) -> None:
    prior = load_prior(prior_path)
    require_prior_public(prior)
    version = tag.removeprefix("v")
    expected = verify_native_assets(native_dir, version)
    expected_assets = {
        name: ExpectedAsset(size=verified.size_bytes, digest=verified.sha256)
        for name, verified in expected.items()
    }
    release = release_by_tag(tag)
    candidate = require_prerelease(release, tag, expected_assets)
    if CANDIDATE_CATALOG not in candidate.assets:
        raise ValueError("public candidate catalog asset is missing")
    for asset in release.assets:
        verified = expected.get(asset.name) if asset.name is not None else None
        if verified is None:
            continue
        data = public_bytes(_asset_url(asset), verified.size_bytes)
        if len(data) != verified.size_bytes or hashlib.sha256(data).hexdigest() != verified.sha256:
            raise ValueError(f"anonymous public asset differs from final bytes: {asset.name}")
    catalog_url = next(
        _asset_url(asset) for asset in release.assets if asset.name == CANDIDATE_CATALOG
    )
    channels = parse_catalog(public_bytes(catalog_url, 8 * 1024 * 1024))
    if channels.candidate != version or channels.latest_stable != (
        prior.pointer.prior_tag.removeprefix("v")
    ):
        raise ValueError("candidate catalog moved the stable pointer")
    save(output, CandidateSnapshot(prior=prior, candidate=candidate).to_record_dict())
    print(json.dumps(candidate.to_record_dict(), sort_keys=True))


def promote_command(snapshot: CandidateSnapshot) -> None:
    require_prior_public(snapshot.prior)
    candidate = snapshot.candidate
    release = release_by_tag(candidate.tag)
    if release.release_id != candidate.release_id or release.prerelease is not True:
        raise ValueError("candidate release changed before promotion")
    if asset_snapshot(release) != candidate.assets:
        raise ValueError("candidate assets changed before promotion")
    update_release(candidate.release_id, {"prerelease": False, "make_latest": "true"})
    require_promoted(release_by_tag(candidate.tag), candidate)
    if latest_release().release_id != candidate.release_id:
        raise ValueError("promoted release is not the latest GitHub release")


def verify_promoted_command(snapshot: CandidateSnapshot) -> None:
    candidate = snapshot.candidate
    require_promoted(release_by_tag(candidate.tag), candidate)
    latest = latest_release()
    pub = public_catalog()
    if (
        latest.release_id != candidate.release_id
        or pub.channels.latest_stable != candidate.tag.removeprefix("v")
    ):
        raise ValueError("public stable pointer has not reached the promoted release")


def _check_pages_before_demote(snapshot: CandidateSnapshot, pages_deploy: PagesDeploy) -> None:
    """Prevent GitHub/Pages split-brain when deploy-pages fails (#3116)."""
    if pages_deploy.outcome is PagesDeployOutcome.SUCCESS:
        return
    prior_version = snapshot.prior.pointer.prior_tag.removeprefix("v")
    nonce = f"pre-demote-{int(time.time())}"
    pages = _fetch_pages_pair(cache_bust=nonce)
    install_version = pages.install.channels.latest_stable
    releases_version = pages.releases.channels.latest_stable
    if install_version == prior_version and releases_version == prior_version:
        print(
            f"::warning::deploy-pages outcome was {pages_deploy.raw!r}, but live Pages "
            f"already serves prior stable {prior_version!r}; proceeding to demote GitHub Release.",
            file=sys.stderr,
            flush=True,
        )
        return
    raise ValueError(
        f"refusing to demote GitHub Release {snapshot.candidate.tag!r} after deploy-pages "
        f"outcome={pages_deploy.raw!r} to avoid split-brain: Pages install/manifest.json="
        f"{install_version!r}{_format_http_meta(pages.install.meta)}, "
        f"Pages releases/manifest.json="
        f"{releases_version!r}{_format_http_meta(pages.releases.meta)}, "
        f"expected prior {prior_version!r}"
    )


def rollback_command(
    snapshot: CandidateSnapshot, *, pages_deploy: PagesDeploy | None = None
) -> None:
    if pages_deploy is not None:
        _check_pages_before_demote(snapshot, pages_deploy)
    candidate, prior = snapshot.candidate, snapshot.prior.pointer
    release = release_by_tag(candidate.tag)
    if release.release_id != candidate.release_id:
        raise ValueError("rollback candidate release ID changed")
    if latest_release().release_id not in {prior.prior_id, candidate.release_id}:
        raise ValueError("rollback would overwrite an unrelated latest release")
    if release.prerelease is not True:
        update_release(candidate.release_id, {"prerelease": True, "make_latest": "false"})
    update_release(prior.prior_id, {"make_latest": "true"})
    if release_by_tag(candidate.tag).prerelease is not True:
        raise ValueError("rollback failed to demote candidate")
    if latest_release().release_id != prior.prior_id:
        raise ValueError("rollback failed to restore previous latest release")


def _wait_github_rollback(
    snapshot: CandidateSnapshot,
    *,
    deadline: float,
    poll_interval_secs: float,
    sleep_fn: Callable[[float], None],
    monotonic_fn: Callable[[], float],
) -> GithubRollbackState:
    while True:
        bad = release_by_tag(snapshot.candidate.tag)
        latest = latest_release()
        failures = _github_rollback_failures(bad, latest, snapshot.prior.pointer)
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
    return PagesPair(
        install=public_catalog_with_meta(url=ONLINE_URL, cache_bust=cache_bust),
        releases=public_catalog_with_meta(url=RELEASES_MANIFEST_URL, cache_bust=cache_bust),
    )


def _wait_pages_rollback(
    state: GithubRollbackState,
    prior: PriorPointer,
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
                state.candidate,
                state.latest,
                pages.install,
                prior,
                releases_manifest=pages.releases,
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
    snapshot: CandidateSnapshot,
    *,
    timeout_secs: float = 0.0,
    poll_interval_secs: float = 15.0,
    origin_timeout_secs: float = 90.0,
    sleep_fn: Callable[[float], None] = time.sleep,
    monotonic_fn: Callable[[], float] = time.monotonic,
) -> None:
    """Verify GitHub Releases, Pages origin (cache-busted), and canonical Fastly CDN (#3390)."""
    start = monotonic_fn()
    prior = snapshot.prior.pointer
    if timeout_secs <= 0:
        bad = release_by_tag(snapshot.candidate.tag)
        latest = latest_release()
        pages = _fetch_pages_pair()
        require_rollback(bad, latest, pages.install, prior, releases_manifest=pages.releases)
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
        gh_state,
        prior,
        label="Pages origin (cache-busted)",
        cache_bust_prefix="rollback-origin",
        deadline=origin_deadline,
        poll_interval_secs=poll_interval_secs,
        sleep_fn=sleep_fn,
        monotonic_fn=monotonic_fn,
    )
    print(
        f"Pages origin restored to {prior.prior_tag.removeprefix('v')}; "
        "verifying canonical Fastly CDN URLs...",
        flush=True,
    )
    cdn_deadline = start + timeout_secs
    _wait_pages_rollback(
        gh_state,
        prior,
        label="Pages Fastly CDN",
        cache_bust_prefix=None,
        deadline=cdn_deadline,
        poll_interval_secs=poll_interval_secs,
        sleep_fn=sleep_fn,
        monotonic_fn=monotonic_fn,
    )


def pypi_release_state(version: str) -> PypiReleaseState:
    """Inspect PyPI release visibility and yanked status for ``version`` (best-effort)."""
    try:
        return parse_pypi_state(public_bytes(PYPI_JSON_URL, 16 * 1024 * 1024), version)
    except Exception as exc:
        return PypiReleaseState(
            latest=None, candidate_present=None, candidate_yanked=None, error=str(exc)
        )


def _safe_pages_latest(url: str) -> str:
    try:
        pub = public_catalog_with_meta(url=url, cache_bust="channel-report")
        return pub.channels.latest_stable or "unknown"
    except Exception as exc:
        return f"error: {exc}"


def collect_channel_status(snapshot: CandidateSnapshot) -> ChannelReport:
    """Collect live GitHub Releases, Pages, and PyPI states and highlight divergence (#3116)."""
    candidate_ver = snapshot.candidate.tag.removeprefix("v")
    latest = latest_release()
    candidate = release_by_tag(snapshot.candidate.tag)
    gh_latest = (latest.tag_name or "").removeprefix("v")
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
    if pypi.candidate_present and not pypi.candidate_yanked:
        pypi_warning = (
            f"PyPI still serves unyanked {candidate_ver} (PyPI latest={pypi.latest}); "
            f"GITHUB_TOKEN cannot yank PyPI releases — yank manually at "
            f"{PYPI_MANAGE_URL}/{candidate_ver}/ or ship a superseding patch release."
        )
    return ChannelReport(
        prior_version=snapshot.prior.pointer.prior_tag.removeprefix("v"),
        candidate_version=candidate_ver,
        github_latest=gh_latest,
        github_candidate_prerelease=candidate.prerelease,
        pages_install_latest=pages_install,
        pages_releases_latest=pages_releases,
        pypi=pypi,
        disagreements=tuple(disagreements),
        pypi_warning=pypi_warning,
    )


def _format_channel_summary_markdown(report: ChannelReport) -> str:
    pypi = report.pypi
    pypi_desc = (
        f"latest={pypi.latest}, candidate_present={pypi.candidate_present}, "
        f"candidate_yanked={pypi.candidate_yanked}"
    )
    lines = [
        "### Release Channel Sync Status",
        "",
        "| Channel | Observed |",
        "| --- | --- |",
        f"| GitHub Releases (`latest`) | `{report.github_latest}` |",
        f"| GitHub candidate (`{report.candidate_version}` prerelease) | "
        f"`{report.github_candidate_prerelease}` |",
        f"| Pages `install/manifest.json` | `{report.pages_install_latest}` |",
        f"| Pages `releases/manifest.json` | `{report.pages_releases_latest}` |",
        f"| PyPI (`clud`) | `{pypi_desc}` |",
        "",
    ]
    if report.disagreements:
        lines.append("**Channel disagreements detected:**")
        lines.extend(f"- {item}" for item in report.disagreements)
        lines.append("")
    if report.pypi_warning:
        lines.append(f"**PyPI note:** {report.pypi_warning}")
        lines.append("")
    return "\n".join(lines)


def report_channels_command(
    snapshot: CandidateSnapshot, *, summary_path: Path | None = None
) -> ChannelReport:
    report = collect_channel_status(snapshot)
    print(json.dumps(report.to_wire(), indent=2, sort_keys=True))
    for item in report.disagreements:
        print(f"::warning::Release channel disagreement: {item}", file=sys.stderr)
    if report.pypi_warning:
        print(f"::warning::{report.pypi_warning}", file=sys.stderr)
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
        "verify-prior": lambda: require_prior_public(load_prior(args.snapshot)),
        "promote": lambda: promote_command(load(args.snapshot)),
        "verify-promoted": lambda: verify_promoted_command(load(args.snapshot)),
        "rollback": lambda: rollback_command(
            load(args.snapshot), pages_deploy=parse_pages_deploy(args.pages_deploy_outcome)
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
