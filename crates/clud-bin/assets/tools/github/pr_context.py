#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["running-process==4.10.1"]
# ///
# managed-by: clud
"""Read a bounded GitHub pull-request snapshot with explicit offline continuation.

  "$CLUD_EXE" tool run github/pr_context.py -- --repo OWNER/REPO --pr 42
  "$CLUD_EXE" tool run github/pr_context.py -- --artifact PATH --section comments
  "$CLUD_EXE" tool run github/pr_context.py -- --refresh PATH

A review of one busy pull request otherwise runs `gh pr view --json
reviews,comments`, which prints every review body and every inline thread
comment at once. This tool fetches the PR, its reviews, its conversation and
inline review comments, and its check runs once, saves the complete snapshot
outside the checkout, and prints a byte-bounded view with explicit omission
counts and continuation instructions.

Fetching never modifies GitHub. Refresh creates a new snapshot; continuation
reads only the saved snapshot. Windows and macOS private artifacts are not yet
supported.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shlex
import stat
import sys
import tempfile
from collections import Counter
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from datetime import datetime
from enum import Enum
from pathlib import Path
from typing import IO, Required, TypeAlias, TypedDict, TypeVar
from urllib.parse import urlsplit

from running_process import PIPE, RunningProcess, TimeoutExpired


# GitHub's own text, printed back unchanged.
WireSpelling: TypeAlias = str
# `get(path, hostname)` returns one raw response body.
Get: TypeAlias = Callable[[str, str], bytes]


# GitHub and artifact documents are unvalidated: the snapshot keeps every field
# of a record, and readers check each value they use.
class UserWire(TypedDict, total=False):
    login: str


class RefWire(TypedDict, total=False):
    sha: str
    ref: str


class RecordWire(TypedDict, total=False):
    """What reviews, comments and check runs share."""

    id: Required[int]
    user: UserWire | None
    html_url: str | None
    body: str | None
    updated_at: str | None


class ReviewWire(RecordWire, total=False):
    state: WireSpelling | None
    submitted_at: str | None


class CommentWire(RecordWire, total=False):
    path: str | None
    line: int | None


class CheckWire(RecordWire, total=False):
    name: str | None
    status: WireSpelling | None
    conclusion: WireSpelling | None


class CheckPageWire(TypedDict, total=False):
    total_count: int
    check_runs: list[CheckWire]


class PullWire(TypedDict, total=False):
    number: int
    url: str
    title: str | None
    state: WireSpelling | None
    draft: bool | None
    merged: bool | None
    user: UserWire | None
    base: RefWire | None
    head: RefWire | None
    mergeable_state: WireSpelling | None
    changed_files: int | None
    additions: int | None
    deletions: int | None
    comments: int
    updated_at: str | None
    body: str | None


class SnapshotWire(TypedDict):
    schema: int
    repo: str
    pull_number: int
    hostname: str | None
    pull: PullWire
    reviews: list[ReviewWire]
    review_comments: list[CommentWire]
    comments: list[CommentWire]
    checks: list[CheckWire]


class AttributionWire(TypedDict):
    author: str
    url: str | None


class CheckLineWire(TypedDict):
    name: str
    state: WireSpelling


class CheckSummaryWire(TypedDict):
    total: int
    by_state: dict[str, int]
    not_successful: list[CheckLineWire]


class ReviewItemWire(TypedDict):
    id: int | None
    author: str
    state: WireSpelling | None
    submitted_at: str
    body_characters: int


class ThreadItemWire(TypedDict):
    id: int | None
    author: str
    path: str | None
    line: int | None
    updated_at: str
    body_characters: int


class CommentItemWire(TypedDict):
    id: int | None
    author: str
    updated_at: str
    body_characters: int


class CheckItemWire(TypedDict):
    name: str
    state: WireSpelling
    url: str | None


ItemWire: TypeAlias = ReviewItemWire | ThreadItemWire | CommentItemWire | CheckItemWire


class ItemsPageWire(TypedDict, total=False):
    section: str
    count: int
    items: list[ItemWire]
    continuation: str | None


class TextPageWire(TypedDict, total=False):
    """A text section; the overview has the pull fields, a review or comment its attribution."""

    section: str
    id: int | None
    url: str | None
    submitted_at: str
    number: int | None
    title: str
    state: WireSpelling | None
    draft: bool | None
    merged: bool | None
    author: str
    base: str | None
    head: str | None
    mergeable_state: WireSpelling | None
    changed_files: int | None
    additions: int | None
    deletions: int | None
    review_count: int
    reviews_by_state: dict[str, int]
    comment_count: int
    review_comment_count: int
    comments_omitted: int
    checks: CheckSummaryWire
    updated_at: str
    sections: str
    text: str
    remaining_characters: int
    continuation: str | None


class ChangesWire(TypedDict):
    comments_added: int
    comments_deleted: int
    comments_edited: int
    review_comments_added: int
    review_comments_deleted: int
    reviews: int
    pull_changed: bool


T = TypeVar("T")
RecordT = TypeVar("RecordT", bound=RecordWire)


@dataclass(frozen=True)
class PullFacts:
    """What the rest of the fetch must agree with."""

    head_sha: str
    comment_count: int


@dataclass(frozen=True)
class Revision:
    updated_at: str | None
    body: str | None


class SectionKind(Enum):
    OVERVIEW = "overview"
    BODY = "body"
    REVIEWS = "reviews"
    COMMENTS = "comments"
    REVIEW_COMMENTS = "review-comments"
    CHECKS = "checks"
    REVIEW_ITEM = "review_item"
    COMMENT_ITEM = "comment_item"
    INVALID = "invalid"


class CheckOutcome(Enum):
    SUCCESS = "success"
    NEUTRAL = "neutral"
    SKIPPED = "skipped"
    OTHER = "other"


class HostPlatform(Enum):
    DARWIN = "darwin"
    WINDOWS = "windows"
    POSIX = "posix"


_GREEN_CHECK_OUTCOMES = frozenset(
    {CheckOutcome.SUCCESS, CheckOutcome.NEUTRAL, CheckOutcome.SKIPPED}
)


def parse_host_platform() -> HostPlatform:
    if sys.platform == "darwin":
        return HostPlatform.DARWIN
    if os.name == "nt":
        return HostPlatform.WINDOWS
    return HostPlatform.POSIX


def parse_is_https(scheme: str) -> bool:
    return scheme == "https"


def parse_is_github_com(hostname: str) -> bool:
    return hostname.lower() == "github.com"


def parse_is_unknown_timestamp(ts: str) -> bool:
    return ts == "unknown"


def parse_check_outcome(raw: str) -> CheckOutcome:
    if raw == "success":
        return CheckOutcome.SUCCESS
    if raw == "neutral":
        return CheckOutcome.NEUTRAL
    if raw == "skipped":
        return CheckOutcome.SKIPPED
    return CheckOutcome.OTHER


@dataclass(frozen=True)
class ParsedSection:
    kind: SectionKind
    item_id: int | None = None


def parse_pull(raw: bytes) -> PullWire:
    return json.loads(raw)


def parse_reviews(raw: bytes) -> list[ReviewWire]:
    return json.loads(raw)


def parse_comments(raw: bytes) -> list[CommentWire]:
    return json.loads(raw)


def parse_check_page(raw: bytes) -> CheckPageWire:
    return json.loads(raw)


def parse_snapshot(stream: IO[bytes]) -> SnapshotWire:
    snapshot: SnapshotWire = json.load(stream)
    if (
        not isinstance(snapshot, dict)
        or snapshot.get("schema") != 1
        or not isinstance(snapshot.get("pull"), dict)
        or not isinstance(snapshot.get("reviews"), list)
        or not isinstance(snapshot.get("comments"), list)
        or not isinstance(snapshot.get("review_comments"), list)
        or not isinstance(snapshot.get("checks"), list)
    ):
        raise ValueError("invalid snapshot")
    return snapshot


def parse_section(raw: str) -> ParsedSection:
    if raw == "overview":
        return ParsedSection(SectionKind.OVERVIEW)
    if raw == "body":
        return ParsedSection(SectionKind.BODY)
    if raw == "reviews":
        return ParsedSection(SectionKind.REVIEWS)
    if raw == "comments":
        return ParsedSection(SectionKind.COMMENTS)
    if raw == "review-comments":
        return ParsedSection(SectionKind.REVIEW_COMMENTS)
    if raw == "checks":
        return ParsedSection(SectionKind.CHECKS)
    if raw.startswith("review:") and raw[7:].isdigit():
        return ParsedSection(SectionKind.REVIEW_ITEM, int(raw[7:]))
    if raw.startswith("comment:") and raw[8:].isdigit():
        return ParsedSection(SectionKind.COMMENT_ITEM, int(raw[8:]))
    return ParsedSection(SectionKind.INVALID)

MAX_OUTPUT = 8192
MAX_SNAPSHOT = 32 * 1024 * 1024
MAX_PAGES = 1000
MAX_FAILING_CHECKS = 20
REPO = re.compile(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+\Z")
ARTIFACT = re.compile(r"pr-context-[A-Za-z0-9_-]{8}\.json\Z")
SECTIONS = "body, reviews, review:<id>, comments, comment:<id>, review-comments, checks"


MAX_STDERR_BYTES = 4096


def github_get(path: str, hostname: str | None = None) -> bytes:
    try:
        args = [
            "gh",
            "api",
            path,
            "--hostname",
            hostname or "github.com",
            "--allow-escape-sequences",
        ]
        env = os.environ.copy()
        env["CLUD_GH_FRESH"] = "1"
        result = RunningProcess.run(
            args,
            env=env,
            capture_output=True,
            stderr=PIPE,
            text=False,
            timeout=60,
        )
    except (OSError, TimeoutError, TimeoutExpired) as exc:
        raise RuntimeError("GitHub request failed or timed out") from exc
    stdout = result.stdout or b""
    stderr: bytes = (result.stderr or b"")[:MAX_STDERR_BYTES]
    if len(stdout) > MAX_SNAPSHOT:
        raise ValueError("GitHub response exceeds snapshot limit")
    if b"clud: gh read broker: rate-limit reserve" in stderr:
        raise RuntimeError("GitHub broker returned stale data; retry later")
    if result.returncode != 0:
        raise RuntimeError(f"GitHub request failed (exit {result.returncode})")
    return stdout


def safe_display_path(path: Path) -> None:
    text = str(path)
    if len(os.fsencode(text)) > 300 or not all(c.isprintable() for c in text):
        raise ValueError("artifact path is too long or contains control characters")


def quote_path(path: Path, windows: bool | None = None) -> str:
    value = str(path)
    safe_display_path(path)
    if windows is None:
        windows = parse_host_platform() is HostPlatform.WINDOWS
    if windows:
        if any(c in value for c in '%!"&|<>^$`'):
            raise ValueError("artifact path contains unsupported Windows shell characters")
        return f'"{value}"'
    return shlex.quote(value)


def check_ancestor(info: os.stat_result) -> None:
    if not hasattr(os, "getuid"):
        return
    if info.st_uid not in (0, os.getuid()):
        raise ValueError("artifact directory has an untrusted ancestor owner")
    if info.st_mode & 0o022 and not info.st_mode & stat.S_ISVTX:
        raise ValueError("artifact directory has a writable non-sticky ancestor")


def artifact_root() -> Path:
    platform = parse_host_platform()
    if platform is HostPlatform.DARWIN:
        raise ValueError("macOS artifact ACL verification is not available yet")
    if platform is HostPlatform.WINDOWS:
        raise ValueError("Windows artifact privacy verification is not available yet")
    root = Path(os.environ.get("CLUD_TOOL_OUTPUT_DIR") or Path.home() / ".clud/tmp/tool-output")
    safe_display_path(root)
    if len(os.fsencode(root)) > 200:
        raise ValueError("artifact directory path is too long")
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    base = root.resolve(strict=True)
    for directory in (base, *base.parents):
        check_ancestor(directory.stat())
    private = base / "pr-context-private"
    private.mkdir(mode=0o700, exist_ok=True)
    if private.is_symlink():
        raise ValueError("artifact directory must not be a symlink")
    resolved = private.resolve(strict=True)
    safe_display_path(resolved)
    info = resolved.stat()
    if hasattr(os, "getuid") and (info.st_uid != os.getuid() or info.st_mode & 0o077):
        raise ValueError("artifact directory must be private and owned by the current user")
    return resolved


def fetch_pages(
    fetch: Callable[[str], list[RecordT]], path: str, cap: int = MAX_SNAPSHOT
) -> list[RecordT]:
    items: list[RecordT] = []
    size = 0
    separator = "&" if "?" in path else "?"
    for page in range(1, MAX_PAGES + 1):
        data = fetch(f"{path}{separator}per_page=100&page={page}")
        if not isinstance(data, list) or any(not isinstance(item, dict) for item in data):
            raise ValueError("GitHub returned a malformed paginated page")
        size += len(json.dumps(data, ensure_ascii=False).encode())
        if size > cap:
            raise ValueError("a paginated list exceeds the snapshot limit")
        items.extend(data)
        if len(data) < 100:
            return items
    raise ValueError("pagination exceeded the page limit")


def fetch_check_runs(
    fetch: Callable[[str], CheckPageWire], path: str, cap: int = 8 * 1024 * 1024
) -> list[CheckWire]:
    """Check runs page inside `{total_count, check_runs: [...]}`, not a bare list."""
    runs: list[CheckWire] = []
    total = 0
    size = 0
    for page in range(1, MAX_PAGES + 1):
        data = fetch(f"{path}?per_page=100&page={page}")
        page_runs = data.get("check_runs") if isinstance(data, dict) else None
        if not isinstance(page_runs, list) or any(not isinstance(run, dict) for run in page_runs):
            raise ValueError("GitHub returned a malformed check-run page")
        total = data.get("total_count")
        if not isinstance(total, int) or total < 0:
            raise ValueError("check-run count is unavailable")
        size += len(json.dumps(page_runs, ensure_ascii=False).encode())
        if size > cap:
            raise ValueError("check runs exceed the snapshot limit")
        if not page_runs:
            break
        runs.extend(page_runs)
        if len(runs) >= total:
            break
    else:
        raise ValueError("check-run pagination exceeded the page limit")
    if len(runs) != total:
        raise ValueError("check-run pagination was incomplete; retry")
    return runs


def valid_pull_identity(pull: PullWire, repo: str, number: int, hostname: str) -> bool:
    url = pull.get("url")
    if not isinstance(url, str) or len(url) > 1000:
        return False
    parsed = urlsplit(url)
    expected_host = "api.github.com" if parse_is_github_com(hostname) else hostname.lower()
    endpoint = f"/repos/{repo}/pulls/{number}"
    return (
        parse_is_https(parsed.scheme)
        and parsed.netloc.lower() == expected_host
        and parsed.path.lower() in (endpoint.lower(), "/api/v3" + endpoint.lower())
        and not parsed.query
        and not parsed.fragment
    )


def validate_pull(pull: PullWire, repo: str, number: int, hostname: str) -> PullFacts:
    """Accept only the requested pull request, with the fields the snapshot needs."""
    if (
        not isinstance(pull, dict)
        or pull.get("number") != number
        or not valid_pull_identity(pull, repo, number, hostname)
    ):
        raise ValueError("GitHub did not return the requested pull request")
    if parse_is_unknown_timestamp(timestamp(pull.get("updated_at"))):
        raise ValueError("pull request update timestamp is unavailable")
    sha = (pull.get("head") or {}).get("sha")
    if not isinstance(sha, str) or not re.fullmatch(r"[0-9a-f]{40}", sha):
        raise ValueError("pull request head commit is unavailable")
    expected_comments = pull.get("comments")
    if not isinstance(expected_comments, int) or expected_comments < 0:
        raise ValueError("pull request comment count is unavailable")
    return PullFacts(sha, expected_comments)


def ensure_unchanged(
    pull: PullWire, end: PullWire, repo: str, number: int, hostname: str, facts: PullFacts
) -> None:
    if (
        not isinstance(end, dict)
        or not valid_pull_identity(end, repo, number, hostname)
        or end.get("updated_at") != pull.get("updated_at")
        or end.get("comments") != facts.comment_count
        or (end.get("head") or {}).get("sha") != facts.head_sha
    ):
        raise ValueError("pull request changed during retrieval; retry for a consistent snapshot")


def ensure_unique(name: str, items: Sequence[RecordWire]) -> None:
    ids = [item.get("id") for item in items]
    if any(not isinstance(item_id, int) for item_id in ids) or len(set(ids)) != len(ids):
        raise ValueError(f"{name} pagination was incomplete or inconsistent; retry")


def fetch_snapshot(
    repo: str, number: int, hostname: str | None = None, get: Get | None = None
) -> SnapshotWire:
    if not REPO.fullmatch(repo) or number < 1:
        raise ValueError("expected --repo OWNER/REPO and a positive pull request number")
    host = hostname or os.environ.get("GH_HOST") or "github.com"
    if not re.fullmatch(r"[A-Za-z0-9.-]+(?::[0-9]{1,5})?", host):
        raise ValueError("invalid GitHub hostname")
    read = get or github_get
    prefix = f"repos/{repo}/pulls/{number}"

    def fetch(path: str, parse: Callable[[bytes], T]) -> T:
        raw = read(path, host)
        if len(raw) > MAX_SNAPSHOT:
            raise ValueError("GitHub response exceeds snapshot limit")
        try:
            return parse(raw)
        except (ValueError, UnicodeDecodeError) as exc:
            raise ValueError("GitHub returned malformed JSON") from exc

    def comment_page(path: str) -> list[CommentWire]:
        return fetch(path, parse_comments)

    pull = fetch(prefix, parse_pull)
    facts = validate_pull(pull, repo, number, host)
    reviews = fetch_pages(lambda path: fetch(path, parse_reviews), f"{prefix}/reviews")
    review_comments = fetch_pages(comment_page, f"{prefix}/comments")
    comments = fetch_pages(comment_page, f"repos/{repo}/issues/{number}/comments")
    checks = fetch_check_runs(
        lambda path: fetch(path, parse_check_page),
        f"repos/{repo}/commits/{facts.head_sha}/check-runs",
    )
    ensure_unchanged(pull, fetch(prefix, parse_pull), repo, number, host, facts)
    ensure_unique("reviews", reviews)
    ensure_unique("review comments", review_comments)
    ensure_unique("comments", comments)
    ensure_unique("check runs", checks)
    if len(comments) != facts.comment_count:
        raise ValueError("comment pagination was incomplete; retry")
    return {
        "schema": 1,
        "repo": repo,
        "pull_number": number,
        "hostname": host,
        "pull": pull,
        "reviews": reviews,
        "review_comments": review_comments,
        "comments": comments,
        "checks": checks,
    }


def _encoded(value: SnapshotWire | ItemsPageWire | TextPageWire | ChangesWire) -> str:
    return json.dumps(value, ensure_ascii=True, separators=(",", ":"))


def timestamp(value: str | None) -> str:
    if not isinstance(value, str) or len(value) > 40:
        return "unknown"
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError:
        return "unknown"
    return value if parsed.tzinfo is not None else "unknown"


def author_of(record: RecordWire | PullWire) -> str:
    user = record.get("user")
    login = user.get("login") if isinstance(user, dict) else None
    if not isinstance(login, str) or not re.fullmatch(r"[A-Za-z0-9-]{1,100}", login):
        return "unknown"
    return login


def attribution(record: RecordWire) -> AttributionWire:
    url = record.get("html_url")
    if not isinstance(url, str) or len(url) > 300 or not all(c.isprintable() for c in url):
        url = None
    if url is not None:
        parsed = urlsplit(url)
        if not parse_is_https(parsed.scheme) or not parsed.netloc or parsed.username or parsed.password:
            url = None
    return {"author": author_of(record), "url": url}


def body_characters(record: RecordWire) -> int:
    body = record.get("body")
    return len(body) if isinstance(body, str) else 0


def check_state(check: CheckWire) -> str:
    conclusion = check.get("conclusion")
    if not isinstance(conclusion, str) or not conclusion:
        status = check.get("status")
        return status if isinstance(status, str) and status else "unknown"
    return conclusion


def check_summary(checks: Sequence[CheckWire]) -> CheckSummaryWire:
    counts: dict[str, int] = {}
    failing: list[CheckLineWire] = []
    for check in checks:
        state = check_state(check)
        counts[state] = counts.get(state, 0) + 1
        if parse_check_outcome(state) not in _GREEN_CHECK_OUTCOMES:
            name = check.get("name")
            if isinstance(name, str) and 0 < len(name) <= 120 and len(failing) < MAX_FAILING_CHECKS:
                failing.append({"name": name, "state": state})
    return {"total": len(checks), "by_state": counts, "not_successful": failing}


def review_counts(reviews: Sequence[ReviewWire]) -> Counter[str]:
    counts: Counter[str] = Counter()
    for review in reviews:
        state = review.get("state")
        key = state if isinstance(state, str) and state else "UNKNOWN"
        counts[key] += 1
    return counts


def render_items(
    key: str,
    records: Sequence[RecordT],
    offset: int,
    limit: int,
    fields: Callable[[RecordT], ItemWire],
) -> str:
    if offset > len(records):
        raise ValueError("item cursor is past the snapshot")
    items: list[ItemWire] = []
    base: ItemsPageWire = {"section": key, "count": len(records), "items": items}
    for record in records[offset:]:
        item = fields(record)
        trial: ItemsPageWire = {
            **base,
            "items": [*items, item],
            "continuation": f"{key} offset {offset + len(items) + 1}",
        }
        if len(_encoded(trial).encode()) + 1 > limit:
            break
        items.append(item)
    if offset < len(records) and not items:
        raise ValueError("item metadata exceeds the output limit")
    next_index = offset + len(items)
    base["continuation"] = f"{key} offset {next_index}" if next_index < len(records) else None
    return _encoded(base)


def render_text(base: TextPageWire, text: str, section: str, offset: int, limit: int) -> str:
    if offset > len(text):
        raise ValueError("text cursor is past the snapshot")
    parsed_section = parse_section(section)
    is_overview = parsed_section.kind is SectionKind.OVERVIEW
    cont_section = "body" if is_overview else section
    low, high = 0, len(text) - offset
    while low < high:
        mid = (low + high + 1) // 2
        trial: TextPageWire = {
            **base,
            "text": text[offset : offset + mid],
            "remaining_characters": len(text) - offset - mid,
            "continuation": f"{cont_section} offset {offset + mid}",
        }
        if len(_encoded(trial).encode()) + 1 <= limit:
            low = mid
        else:
            high = mid - 1
    end = offset + low
    if end == offset and end < len(text):
        raise ValueError("text metadata leaves no room for continuation")
    base["text"] = text[offset:end]
    base["remaining_characters"] = len(text) - end
    if end < len(text):
        base["continuation"] = f"{cont_section} offset {end}"
    elif not is_overview:
        base["continuation"] = None
    result = _encoded(base)
    if len(result.encode()) + 1 > limit:
        raise ValueError("metadata exceeds output limit")
    return result


def review_item(review: ReviewWire) -> ReviewItemWire:
    return {
        "id": review.get("id"),
        "author": author_of(review),
        "state": review.get("state") if isinstance(review.get("state"), str) else "unknown",
        "submitted_at": timestamp(review.get("submitted_at")),
        "body_characters": body_characters(review),
    }


def thread_item(comment: CommentWire) -> ThreadItemWire:
    path = comment.get("path")
    return {
        "id": comment.get("id"),
        "author": author_of(comment),
        "path": path if isinstance(path, str) and len(path) <= 200 else None,
        "line": comment.get("line") if isinstance(comment.get("line"), int) else None,
        "updated_at": timestamp(comment.get("updated_at")),
        "body_characters": body_characters(comment),
    }


def comment_item(comment: CommentWire) -> CommentItemWire:
    return {
        "id": comment.get("id"),
        "author": author_of(comment),
        "updated_at": timestamp(comment.get("updated_at")),
        "body_characters": body_characters(comment),
    }


def check_item(check: CheckWire) -> CheckItemWire:
    return {
        "name": str(check.get("name") or "")[:120],
        "state": check_state(check),
        "url": check.get("html_url") if isinstance(check.get("html_url"), str) else None,
    }


def find_by_id(records: Sequence[RecordT], wanted: int, label: str) -> RecordT:
    for record in records:
        if record.get("id") == wanted:
            return record
    raise ValueError(f"{label} not found in this snapshot; refresh if it was added or deleted")


def render_snapshot(
    snapshot: SnapshotWire, section: str = "overview", offset: int = 0, limit: int = MAX_OUTPUT
) -> str:
    if not 128 <= limit <= MAX_OUTPUT or offset < 0:
        raise ValueError("insufficient output budget or negative offset")
    pull = snapshot["pull"]
    reviews = snapshot["reviews"]
    parsed_section = parse_section(section)
    section_kind, item_id = parsed_section.kind, parsed_section.item_id
    base: TextPageWire
    if section_kind is SectionKind.OVERVIEW:
        base = {
            "number": pull.get("number"),
            "title": str(pull.get("title") or "").encode("utf-8")[:120].decode("utf-8", "ignore"),
            "state": pull.get("state"),
            "draft": pull.get("draft"),
            "merged": pull.get("merged"),
            "author": author_of(pull),
            "base": (pull.get("base") or {}).get("ref"),
            "head": (pull.get("head") or {}).get("ref"),
            "mergeable_state": pull.get("mergeable_state"),
            "changed_files": pull.get("changed_files"),
            "additions": pull.get("additions"),
            "deletions": pull.get("deletions"),
            "review_count": len(reviews),
            "reviews_by_state": review_counts(reviews),
            "comment_count": len(snapshot["comments"]),
            "review_comment_count": len(snapshot["review_comments"]),
            "comments_omitted": len(snapshot["comments"]),
            "checks": check_summary(snapshot["checks"]),
            "updated_at": timestamp(pull.get("updated_at")),
            "sections": SECTIONS,
        }
        text = str(pull.get("body") or "")
    elif section_kind is SectionKind.BODY:
        base = {"section": "body"}
        text = str(pull.get("body") or "")
    elif section_kind is SectionKind.REVIEWS:
        return render_items("reviews", reviews, offset, limit, review_item)
    elif section_kind is SectionKind.COMMENTS:
        return render_items("comments", snapshot["comments"], offset, limit, comment_item)
    elif section_kind is SectionKind.REVIEW_COMMENTS:
        return render_items(
            "review-comments", snapshot["review_comments"], offset, limit, thread_item
        )
    elif section_kind is SectionKind.CHECKS:
        return render_items("checks", snapshot["checks"], offset, limit, check_item)
    elif section_kind is SectionKind.REVIEW_ITEM and item_id is not None:
        review = find_by_id(reviews, item_id, "review")
        base = {
            "section": section,
            "id": review.get("id"),
            "state": review.get("state"),
            "submitted_at": timestamp(review.get("submitted_at")),
            **attribution(review),
        }
        text = str(review.get("body") or "")
    elif section_kind is SectionKind.COMMENT_ITEM and item_id is not None:
        comment = find_by_id(snapshot["comments"], item_id, "comment")
        base = {
            "section": section,
            "id": comment.get("id"),
            "updated_at": timestamp(comment.get("updated_at")),
            **attribution(comment),
        }
        text = str(comment.get("body") or "")
    else:
        raise ValueError(f"section must be {SECTIONS}")
    return render_text(base, text, section, offset, limit)


def save_snapshot(snapshot: SnapshotWire) -> Path:
    root = artifact_root()
    raw = _encoded(snapshot).encode()
    if len(raw) > MAX_SNAPSHOT:
        raise ValueError("snapshot exceeds artifact limit")
    fd, name = tempfile.mkstemp(prefix="pr-context-", suffix=".json", dir=root)
    try:
        with os.fdopen(fd, "wb") as stream:
            stream.write(raw)
    except OSError as exc:
        raise ValueError("could not save the complete snapshot") from exc
    return Path(name)


def load_snapshot(source: str | Path) -> SnapshotWire:
    path = Path(source)
    safe_display_path(path)
    root = artifact_root()
    if path.parent.resolve(strict=True) != root or not ARTIFACT.fullmatch(path.name):
        raise ValueError("artifact is outside the private pull request snapshot directory")
    fd = os.open(path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
    with os.fdopen(fd, "rb") as stream:
        info = os.fstat(stream.fileno())
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_uid != os.getuid()
            or info.st_mode & 0o077
            or info.st_size > MAX_SNAPSHOT
        ):
            raise ValueError("snapshot is not a private owned regular file")
        return parse_snapshot(stream)


def refresh_changes(old: SnapshotWire, new: SnapshotWire) -> ChangesWire:
    def index(records: Sequence[CommentWire]) -> dict[int, Revision]:
        return {r["id"]: Revision(r.get("updated_at"), r.get("body")) for r in records}

    old_comments, new_comments = index(old["comments"]), index(new["comments"])
    old_threads, new_threads = index(old["review_comments"]), index(new["review_comments"])
    return {
        "comments_added": len(new_comments.keys() - old_comments.keys()),
        "comments_deleted": len(old_comments.keys() - new_comments.keys()),
        "comments_edited": sum(
            old_comments[i] != new_comments[i] for i in old_comments.keys() & new_comments.keys()
        ),
        "review_comments_added": len(new_threads.keys() - old_threads.keys()),
        "review_comments_deleted": len(old_threads.keys() - new_threads.keys()),
        "reviews": len(new["reviews"]) - len(old["reviews"]),
        "pull_changed": any(
            old["pull"].get(key) != new["pull"].get(key)
            for key in ("updated_at", "title", "body", "state", "mergeable_state", "head")
        ),
    }


class BoundedParser(argparse.ArgumentParser):
    def error(self, _message):
        raise ValueError("invalid command arguments; use --help for usage")


def run(parser_args: argparse.Namespace) -> int:
    if not 512 <= parser_args.limit <= MAX_OUTPUT:
        raise ValueError("limit must be 512..8192 bytes")
    if parser_args.artifact and parser_args.refresh:
        raise ValueError("choose either --artifact or --refresh")
    selectors = parser_args.repo or parser_args.pr or parser_args.hostname
    if (parser_args.artifact or parser_args.refresh) and selectors:
        raise ValueError("artifact reads cannot be combined with GitHub selectors")
    if parser_args.refresh:
        old = load_snapshot(parser_args.refresh)
        snapshot = fetch_snapshot(old["repo"], old["pull_number"], old.get("hostname"))
        changes = refresh_changes(old, snapshot)
        artifact = save_snapshot(snapshot)
    elif parser_args.artifact:
        snapshot = load_snapshot(parser_args.artifact)
        artifact = Path(parser_args.artifact)
        changes = None
    else:
        if not parser_args.repo or not parser_args.pr:
            raise ValueError("provide --repo and --pr, --artifact, or --refresh")
        # Verify artifact capability before fetching private data.
        artifact_root()
        snapshot = fetch_snapshot(parser_args.repo, parser_args.pr, parser_args.hostname)
        artifact = save_snapshot(snapshot)
        changes = None
    suffix = f"\nartifact: {quote_path(artifact)}"
    if changes is not None:
        suffix += "\nrefresh: " + _encoded(changes)
    budget = min(parser_args.limit, MAX_OUTPUT) - len(suffix.encode("utf-8")) - 1
    rendered = render_snapshot(snapshot, parser_args.section, parser_args.offset, budget)
    print(rendered + suffix)
    return 0


def main(argv=None):
    parser = BoundedParser(description=__doc__)
    parser.add_argument("--repo")
    parser.add_argument("--pr", type=int)
    parser.add_argument("--hostname")
    parser.add_argument("--artifact")
    parser.add_argument("--refresh")
    parser.add_argument("--section", default="overview")
    parser.add_argument("--offset", type=int, default=0)
    parser.add_argument("--limit", type=int, default=MAX_OUTPUT)
    try:
        return run(parser.parse_args(argv))
    except OSError:
        print("pr_context: private artifact or GitHub I/O failed", file=sys.stderr)
        return 1
    except (ValueError, RuntimeError, KeyError, TypeError) as exc:
        message = "".join(c if c.isprintable() else "?" for c in str(exc))[:500]
        print(f"pr_context: {message}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
