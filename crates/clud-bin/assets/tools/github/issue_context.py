#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["running-process==4.10.1"]
# ///
# managed-by: clud
"""Read a bounded GitHub issue snapshot with explicit offline continuation.

  "$CLUD_EXE" tool run github/issue_context.py -- --repo OWNER/REPO --issue 42
  "$CLUD_EXE" tool run github/issue_context.py -- --artifact PATH --section comment:123
  "$CLUD_EXE" tool run github/issue_context.py -- --refresh PATH

Fetching never modifies GitHub. Refresh creates a new snapshot; continuation
reads only the saved snapshot. Windows private artifacts are not yet supported.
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
from collections.abc import Callable
from dataclasses import dataclass
from datetime import datetime
from enum import Enum
from pathlib import Path
from typing import IO, Required, TypeAlias, TypedDict, TypeVar
from urllib.parse import urlsplit

from running_process import PIPE, RunningProcess, TimeoutExpired

MAX_OUTPUT = 8192
MAX_SNAPSHOT = 32 * 1024 * 1024
MAX_PAGES = 1000
REPO = re.compile(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+\Z")
ARTIFACT = re.compile(r"issue-context-[A-Za-z0-9_-]{8}\.json\Z")


MAX_STDERR_BYTES = 4096

# GitHub's own text, printed back unchanged.
WireSpelling: TypeAlias = str
# `get(path, hostname)` returns one raw response body.
Get: TypeAlias = Callable[[str, str], bytes]
T = TypeVar("T")


# GitHub and artifact documents are unvalidated: the snapshot keeps every field
# of a record, and readers check each value they use.
class UserWire(TypedDict, total=False):
    login: str


class CommentWire(TypedDict, total=False):
    id: Required[int]
    updated_at: str | None
    body: str | None
    user: UserWire | None
    html_url: str | None


class IssueWire(TypedDict, total=False):
    number: int
    url: str
    title: str | None
    state: WireSpelling | None
    updated_at: str | None
    body: str | None
    comments: int


class SnapshotWire(TypedDict):
    schema: int
    repo: str
    issue_number: int
    hostname: str | None
    issue: IssueWire
    comments: list[CommentWire]


class AttributionWire(TypedDict):
    author: str
    url: str | None


class CommentItemWire(TypedDict):
    id: int
    updated_at: str
    author: str
    url: str | None


class CommentsPageWire(TypedDict, total=False):
    section: str
    count: int
    items: list[CommentItemWire]
    continuation: str | None


class TextPageWire(TypedDict, total=False):
    """A text section; the overview has the issue fields, a comment its attribution."""

    section: str
    id: int
    author: str
    url: str | None
    number: int | None
    title: str
    state: WireSpelling | None
    updated_at: str
    comment_count: int
    comments_omitted: int
    sections: str
    text: str
    remaining_characters: int
    continuation: str | None


class ChangesWire(TypedDict):
    added: int
    deleted: int
    edited: int
    issue_changed: bool


@dataclass(frozen=True)
class Revision:
    updated_at: str | None
    body: str | None


class HostPlatform(Enum):
    DARWIN = "darwin"
    WINDOWS = "windows"
    POSIX = "posix"


class SectionKind(Enum):
    OVERVIEW = "overview"
    BODY = "body"
    COMMENTS = "comments"
    COMMENT_ITEM = "comment_item"
    INVALID = "invalid"


@dataclass(frozen=True)
class ParsedSection:
    kind: SectionKind
    comment_id: int | None = None


def parse_host_platform() -> HostPlatform:
    if sys.platform == "darwin":
        return HostPlatform.DARWIN
    if os.name == "nt":
        return HostPlatform.WINDOWS
    return HostPlatform.POSIX


def parse_section(raw: str) -> ParsedSection:
    if raw == "overview":
        return ParsedSection(SectionKind.OVERVIEW)
    if raw == "body":
        return ParsedSection(SectionKind.BODY)
    if raw == "comments":
        return ParsedSection(SectionKind.COMMENTS)
    if raw.startswith("comment:") and raw[8:].isdigit():
        return ParsedSection(SectionKind.COMMENT_ITEM, int(raw[8:]))
    return ParsedSection(SectionKind.INVALID)


def parse_is_https(scheme: str) -> bool:
    return scheme == "https"


def parse_api_host(hostname: str) -> str:
    """The host GitHub's API names in the `url` of its own records."""
    host = hostname.lower()
    return "api.github.com" if host == "github.com" else host


def parse_known_timestamp(value: str | None) -> str | None:
    """The timestamp itself when it is a zoned ISO date, else None."""
    if not isinstance(value, str) or len(value) > 40:
        return None
    try:
        parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError:
        return None
    return value if parsed.tzinfo is not None else None


def parse_issue(raw: bytes) -> IssueWire:
    return json.loads(raw)


def parse_is_pull_request(issue: IssueWire) -> bool:
    """The issues API also answers for pull requests, which carry this key."""
    return "pull_request" in issue


def parse_comment_page(raw: bytes) -> list[CommentWire]:
    return json.loads(raw)


def parse_snapshot(stream: IO[bytes]) -> SnapshotWire:
    snapshot: SnapshotWire = json.load(stream)
    if (
        not isinstance(snapshot, dict)
        or snapshot.get("schema") != 1
        or not isinstance(snapshot.get("issue"), dict)
        or not isinstance(snapshot.get("comments"), list)
    ):
        raise ValueError("invalid snapshot")
    return snapshot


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
    private = base / "issue-context-private"
    private.mkdir(mode=0o700, exist_ok=True)
    if private.is_symlink():
        raise ValueError("artifact directory must not be a symlink")
    resolved = private.resolve(strict=True)
    safe_display_path(resolved)
    info = resolved.stat()
    if hasattr(os, "getuid") and (info.st_uid != os.getuid() or info.st_mode & 0o077):
        raise ValueError("artifact directory must be private and owned by the current user")
    return resolved


def fetch_comments(fetch: Callable[[str], list[CommentWire]], prefix: str) -> list[CommentWire]:
    comments: list[CommentWire] = []
    size = 0
    for page in range(1, MAX_PAGES + 1):
        data = fetch(f"{prefix}/comments?per_page=100&page={page}")
        if not isinstance(data, list) or any(not isinstance(c, dict) for c in data):
            raise ValueError("GitHub returned a malformed comment page")
        size += len(json.dumps(data, ensure_ascii=False).encode())
        if size > MAX_SNAPSHOT:
            raise ValueError("comments exceed snapshot limit")
        comments.extend(data)
        if len(data) < 100:
            break
    else:
        raise ValueError("comment pagination exceeded the page limit")
    return comments


def valid_issue_identity(issue: IssueWire, repo: str, number: int, hostname: str) -> bool:
    url = issue.get("url")
    if not isinstance(url, str) or len(url) > 1000:
        return False
    parsed = urlsplit(url)
    endpoint = f"/repos/{repo}/issues/{number}"
    return (
        parse_is_https(parsed.scheme)
        and parsed.netloc.lower() == parse_api_host(hostname)
        and parsed.path.lower() in (endpoint.lower(), "/api/v3" + endpoint.lower())
        and not parsed.query
        and not parsed.fragment
    )


def required_issue_timestamp(issue: IssueWire) -> None:
    if parse_known_timestamp(issue.get("updated_at")) is None:
        raise ValueError("issue update timestamp is unavailable")


def fetch_snapshot(
    repo: str, number: int, hostname: str | None = None, get: Get | None = None
) -> SnapshotWire:
    if not REPO.fullmatch(repo) or number < 1:
        raise ValueError("expected --repo OWNER/REPO and a positive issue number")
    host = hostname or os.environ.get("GH_HOST") or "github.com"
    if not re.fullmatch(r"[A-Za-z0-9.-]+(?::[0-9]{1,5})?", host):
        raise ValueError("invalid GitHub hostname")
    read = get or github_get
    prefix = f"repos/{repo}/issues/{number}"

    def fetch(path: str, parse: Callable[[bytes], T]) -> T:
        raw = read(path, host)
        if len(raw) > MAX_SNAPSHOT:
            raise ValueError("GitHub response exceeds snapshot limit")
        try:
            return parse(raw)
        except (ValueError, UnicodeDecodeError) as exc:
            raise ValueError("GitHub returned malformed JSON") from exc

    issue = fetch(prefix, parse_issue)
    if (
        not isinstance(issue, dict)
        or issue.get("number") != number
        or parse_is_pull_request(issue)
        or not valid_issue_identity(issue, repo, number, host)
    ):
        raise ValueError("GitHub did not return the requested issue")
    required_issue_timestamp(issue)
    expected = issue.get("comments")
    if not isinstance(expected, int) or expected < 0:
        raise ValueError("issue comment count is unavailable")
    comments = fetch_comments(lambda path: fetch(path, parse_comment_page), prefix)
    end = fetch(prefix, parse_issue)
    if (
        not isinstance(end, dict)
        or not valid_issue_identity(end, repo, number, host)
        or end.get("updated_at") != issue.get("updated_at")
        or end.get("comments") != expected
    ):
        raise ValueError("issue changed during retrieval; retry to obtain a consistent snapshot")
    ids = [c.get("id") for c in comments]
    if (
        len(comments) != expected
        or any(not isinstance(i, int) for i in ids)
        or len(set(ids)) != len(ids)
    ):
        raise ValueError("comment pagination was incomplete or inconsistent; retry")
    return {
        "schema": 1,
        "repo": repo,
        "issue_number": number,
        "hostname": host,
        "issue": issue,
        "comments": comments,
    }


def _encoded(value: SnapshotWire | CommentsPageWire | TextPageWire | ChangesWire) -> str:
    return json.dumps(value, ensure_ascii=True, separators=(",", ":"))


def timestamp(value: str | None) -> str:
    known = parse_known_timestamp(value)
    return "unknown" if known is None else known


def attribution(comment: CommentWire) -> AttributionWire:
    user = comment.get("user")
    author = user.get("login") if isinstance(user, dict) else None
    if not isinstance(author, str) or not re.fullmatch(r"[A-Za-z0-9-]{1,100}", author):
        author = "unknown"
    url = comment.get("html_url")
    if not isinstance(url, str) or len(url) > 300 or not all(c.isprintable() for c in url):
        url = None
    if url is not None:
        parsed = urlsplit(url)
        if not parse_is_https(parsed.scheme) or not parsed.netloc or parsed.username or parsed.password:
            url = None
    return {"author": author, "url": url}


def render_comments(comments: list[CommentWire], offset: int, limit: int) -> str:
    if offset > len(comments):
        raise ValueError("comment cursor is past the snapshot")
    items: list[CommentItemWire] = []
    base: CommentsPageWire = {"section": "comments", "count": len(comments), "items": items}
    for comment in comments[offset:]:
        item: CommentItemWire = {
            "id": comment["id"],
            "updated_at": timestamp(comment.get("updated_at")),
            **attribution(comment),
        }
        trial: CommentsPageWire = {
            **base,
            "items": [*items, item],
            "continuation": f"comments offset {offset + len(items) + 1}",
        }
        if len(_encoded(trial).encode()) + 1 > limit:
            break
        items.append(item)
    if offset < len(comments) and not items:
        raise ValueError("comment metadata exceeds the output limit")
    next_index = offset + len(items)
    base["continuation"] = f"comments offset {next_index}" if next_index < len(comments) else None
    return _encoded(base)


def render_text(base: TextPageWire, text: str, section: str, offset: int, limit: int) -> str:
    if offset > len(text):
        raise ValueError("text cursor is past the snapshot")
    is_overview = parse_section(section).kind is SectionKind.OVERVIEW
    resume = "body" if is_overview else section
    low, high = 0, len(text) - offset
    while low < high:
        mid = (low + high + 1) // 2
        trial: TextPageWire = {
            **base,
            "text": text[offset : offset + mid],
            "remaining_characters": len(text) - offset - mid,
            "continuation": f"{resume} offset {offset + mid}",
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
        base["continuation"] = f"{resume} offset {end}"
    elif not is_overview:
        base["continuation"] = None
    result = _encoded(base)
    if len(result.encode()) + 1 > limit:
        raise ValueError("metadata exceeds output limit")
    return result


def render_snapshot(
    snapshot: SnapshotWire, section: str = "overview", offset: int = 0, limit: int = MAX_OUTPUT
) -> str:
    if not 128 <= limit <= MAX_OUTPUT or offset < 0:
        raise ValueError("insufficient output budget or negative offset")
    issue, comments = snapshot["issue"], snapshot["comments"]
    parsed_section = parse_section(section)
    comment_id = parsed_section.comment_id
    base: TextPageWire
    if parsed_section.kind is SectionKind.OVERVIEW:
        base = {
            "number": issue.get("number"),
            "title": str(issue.get("title") or "").encode("utf-8")[:120].decode("utf-8", "ignore"),
            "state": issue.get("state"),
            "updated_at": timestamp(issue.get("updated_at")),
            "comment_count": len(comments),
            "comments_omitted": len(comments),
            "sections": "body, comments, comment:<id>",
        }
        text = str(issue.get("body") or "")
    elif parsed_section.kind is SectionKind.BODY:
        base = {"section": "body"}
        text = str(issue.get("body") or "")
    elif parsed_section.kind is SectionKind.COMMENTS:
        return render_comments(comments, offset, limit)
    elif comment_id is not None:
        comment = next((c for c in comments if c.get("id") == comment_id), None)
        if comment is None:
            raise ValueError(
                "comment not found in this snapshot; refresh if it was added or deleted"
            )
        base = {
            "section": section,
            "id": comment_id,
            "updated_at": timestamp(comment.get("updated_at")),
            **attribution(comment),
        }
        text = str(comment.get("body") or "")
    else:
        raise ValueError("section must be overview, body, comments, or comment:<id>")
    return render_text(base, text, section, offset, limit)


def save_snapshot(snapshot: SnapshotWire) -> Path:
    root = artifact_root()
    raw = _encoded(snapshot).encode()
    if len(raw) > MAX_SNAPSHOT:
        raise ValueError("snapshot exceeds artifact limit")
    fd, name = tempfile.mkstemp(prefix="issue-context-", suffix=".json", dir=root)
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
        raise ValueError("artifact is outside the private issue snapshot directory")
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


def revisions(comments: list[CommentWire]) -> dict[int, Revision]:
    return {c["id"]: Revision(c.get("updated_at"), c.get("body")) for c in comments}


def refresh_changes(old: SnapshotWire, new: SnapshotWire) -> ChangesWire:
    before, after = revisions(old["comments"]), revisions(new["comments"])
    return {
        "added": len(after.keys() - before.keys()),
        "deleted": len(before.keys() - after.keys()),
        "edited": sum(before[i] != after[i] for i in before.keys() & after.keys()),
        "issue_changed": any(
            old["issue"].get(k) != new["issue"].get(k)
            for k in ("updated_at", "title", "body", "state")
        ),
    }


class BoundedParser(argparse.ArgumentParser):
    def error(self, _message):
        raise ValueError("invalid command arguments; use --help for usage")


def main(argv=None):
    parser = BoundedParser(description=__doc__)
    parser.add_argument("--repo")
    parser.add_argument("--issue", type=int)
    parser.add_argument("--hostname")
    parser.add_argument("--artifact")
    parser.add_argument("--refresh")
    parser.add_argument("--section", default="overview")
    parser.add_argument("--offset", type=int, default=0)
    parser.add_argument("--limit", type=int, default=MAX_OUTPUT)
    try:
        args = parser.parse_args(argv)
        if not 512 <= args.limit <= MAX_OUTPUT:
            raise ValueError("limit must be 512..8192 bytes")
        if args.artifact and args.refresh:
            raise ValueError("choose either --artifact or --refresh")
        if (args.artifact or args.refresh) and (args.repo or args.issue or args.hostname):
            raise ValueError("artifact reads cannot be combined with GitHub selectors")
        if args.refresh:
            old = load_snapshot(args.refresh)
            snapshot = fetch_snapshot(old["repo"], old["issue_number"], old.get("hostname"))
            changes = refresh_changes(old, snapshot)
            artifact = save_snapshot(snapshot)
        elif args.artifact:
            snapshot = load_snapshot(args.artifact)
            artifact = Path(args.artifact)
            changes = None
        else:
            if not args.repo or not args.issue:
                raise ValueError("provide --repo and --issue, --artifact, or --refresh")
            # Verify artifact capability before fetching private data.
            artifact_root()
            snapshot = fetch_snapshot(args.repo, args.issue, args.hostname)
            artifact = save_snapshot(snapshot)
            changes = None
        suffix = f"\nartifact: {quote_path(artifact)}"
        if changes is not None:
            suffix += "\nrefresh: " + _encoded(changes)
        budget = min(args.limit, MAX_OUTPUT) - len(suffix.encode("utf-8")) - 1
        rendered = render_snapshot(snapshot, args.section, args.offset, budget)
        print(rendered + suffix)
        return 0
    except OSError:
        print("issue_context: private artifact or GitHub I/O failed", file=sys.stderr)
        return 1
    except (ValueError, RuntimeError, KeyError, TypeError) as exc:
        message = "".join(c if c.isprintable() else "?" for c in str(exc))[:500]
        print(f"issue_context: {message}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
