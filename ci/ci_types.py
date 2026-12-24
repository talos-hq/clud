"""Shared wire-boundary and typed-mapping primitives for `ci/` (PY-002)."""

from __future__ import annotations

from typing import Any, TypeAlias

#: Wire-boundary JSON value type recognized by `ci-lint` PY-002.
JsonValue: TypeAlias = Any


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
