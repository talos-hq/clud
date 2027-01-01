"""Typed view of `cargo --message-format=json` output (#1726).

`ci/xbuild.py` captures `cargo test --no-run --message-format=json` to learn
where each harness landed. With JSON output the compiler's diagnostics are
records on stdout, not text on stderr, so a failed build printed nothing
unless they are rendered back out. This module parses the stream once into
the two things xbuild needs: the harness executables and the rendered errors.
"""

from __future__ import annotations

import json
from dataclasses import dataclass, field

from ci.ci_types import JsonObject, parse_object


@dataclass(frozen=True)
class HarnessArtifact:
    executable: str


@dataclass(frozen=True)
class RenderedError:
    text: str


@dataclass(frozen=True)
class CargoMessages:
    """Harness executables (test profile, deduplicated, in order) and rendered errors."""

    harnesses: list[str] = field(default_factory=list)
    errors: list[str] = field(default_factory=list)


def parse_artifact(record: JsonObject) -> HarnessArtifact | None:
    executable = record.text("executable")
    if executable and record.child("profile").members.get("test") is True:
        return HarnessArtifact(executable)
    return None


def parse_diagnostic(record: JsonObject) -> RenderedError | None:
    message = record.child("message")
    rendered = message.text("rendered")
    if rendered is not None and (message.text("level") or "").startswith("error"):
        return RenderedError(rendered)
    return None


def parse_message(line: str) -> HarnessArtifact | RenderedError | None:
    """Parse one stream line; None for every record xbuild has no use for."""
    try:
        record = parse_object(json.loads(line))
    except json.JSONDecodeError:
        return None
    reason = record.text("reason")
    if reason == "compiler-artifact":
        return parse_artifact(record)
    if reason == "compiler-message":
        return parse_diagnostic(record)
    return None


def parse(stdout: str) -> CargoMessages:
    """Parse cargo's JSON lines; lines that are not JSON objects are skipped."""
    harnesses: list[str] = []
    errors: list[str] = []
    for line in stdout.splitlines():
        message = parse_message(line)
        if isinstance(message, HarnessArtifact):
            if message.executable not in harnesses:
                harnesses.append(message.executable)
        elif isinstance(message, RenderedError):
            errors.append(message.text)
    return CargoMessages(harnesses=harnesses, errors=errors)
