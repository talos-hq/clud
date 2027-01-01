# pyright: strict
"""Shared wire-boundary and typed-mapping primitives for `ci/` (PY-002)."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass, field
from types import MappingProxyType
from typing import cast


class EnvDict(dict[str, str]):
    """Mutable process-environment mapping (`os.environ`-compatible)."""


class StrMap(dict[str, str]):
    """Flat string-to-string mapping."""


class StrIntMap(dict[str, int]):
    """Flat string-to-int mapping (counts, sizes, shard assignments)."""


class StrFloatMap(dict[str, float]):
    """Flat string-to-float mapping (timings, weights)."""


class StrBytesMap(dict[str, bytes]):
    """Flat string-to-bytes mapping (named binary payloads)."""


class IntBytesMap(dict[int, bytes]):
    """Flat int-to-bytes mapping (indexed binary payloads)."""


@dataclass(frozen=True)
class JsonObject:
    """Narrowing reads over one decoded JSON object, for use inside `parse_*` edges.

    A member of the wrong shape reads the same as a missing one.
    """

    members: MappingProxyType[object, object] = field(
        default_factory=lambda: MappingProxyType[object, object]({})
    )

    def text(self, key: str) -> str | None:
        return parse_text(self.members.get(key))

    def integer(self, key: str) -> int | None:
        return parse_integer(self.members.get(key))

    def child(self, key: str) -> JsonObject:
        return parse_object(self.members.get(key))

    def rows(self, key: str) -> tuple[JsonObject, ...] | None:
        """The object members of a list (a non-object row is skipped), or None."""
        raw = self.members.get(key)
        if not isinstance(raw, list):
            return None
        items = cast(list[object], raw)
        return tuple(
            JsonObject(MappingProxyType(cast(Mapping[object, object], item)))
            for item in items
            if isinstance(item, Mapping)
        )


def parse_text(raw: object) -> str | None:
    return raw if isinstance(raw, str) else None


def parse_integer(raw: object) -> int | None:
    """An integer; JSON true/false is not one."""
    return raw if isinstance(raw, int) and not isinstance(raw, bool) else None


def parse_object(raw: object) -> JsonObject:
    """`raw` when it is a JSON object, else an empty one."""
    if isinstance(raw, Mapping):
        return JsonObject(MappingProxyType(cast(Mapping[object, object], raw)))
    return JsonObject()
