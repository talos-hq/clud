"""Narrow decoded JSON and TOML scalars at release parsing edges."""

from __future__ import annotations

from enum import Enum


class WorkflowEvent(Enum):
    """GitHub Actions trigger events that can start a release."""

    PUSH = "push"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    OTHER = "other"


def parse_workflow_event(raw: object) -> WorkflowEvent:
    """Classify an event name from the API or `GITHUB_EVENT_NAME`."""
    return next((item for item in WorkflowEvent if item.value == raw), WorkflowEvent.OTHER)


def parse_str(raw: object) -> str | None:
    """Return ``raw`` when it is text, else None."""
    return raw if isinstance(raw, str) else None


def parse_int(raw: object) -> int | None:
    """Return ``raw`` when it is an integer, else None."""
    return raw if isinstance(raw, int) else None


def parse_required_str(raw: object, label: str) -> str:
    """Return ``raw`` as text or fail naming ``label``."""
    if not isinstance(raw, str):
        raise ValueError(f"{label} must be a string")
    return raw


def parse_required_int(raw: object, label: str) -> int:
    """Return ``raw`` as an integer or fail naming ``label``."""
    if not isinstance(raw, int):
        raise ValueError(f"{label} must be an integer")
    return raw
