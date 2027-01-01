"""Typed environment access for clud's Python tooling (#3552, GEN-035 / ENV-002).

Every read or write of the process environment, and every child environment
handed to ``running_process``, goes through :class:`clud._env_keys.EnvKey`. The
key set is generated from ``docs/env.json`` -- the same registry the Rust
``EnvKey`` exports -- so both languages agree on spelling and ownership.

This module is the reviewed adapter: it is the only Python file where
``ci/env_access_ratchet.py`` and ``ci/env_flag_boundary.py`` permit raw
``os.environ`` access and canonical boolean flag parsing.
"""

from __future__ import annotations

import os
from collections.abc import Iterable, Mapping
from enum import Enum
from typing import TypeVar, overload

from ._env_keys import EnvKey

_T = TypeVar("_T")

__all__ = [
    "EnvKey",
    "EnvMap",
    "child_env",
    "delete",
    "flag",
    "flag_value",
    "foreign_flag",
    "foreign_flag_value",
    "get",
    "is_disabled",
    "is_off_value",
    "is_set",
    "patch",
    "require",
    "set_value",
    "snapshot",
    "unset",
]

# Canonical boolean environment-flag spellings, matching
# `crates/clud-bin/src/env_flag.rs` byte-for-byte (#3552).
_OWNED_ON: frozenset[str] = frozenset({"1", "true", "yes", "on"})
_EXPLICIT_OFF: frozenset[str] = frozenset({"0", "false", "no", "off"})


@overload
def get(key: EnvKey) -> str | None: ...


@overload
def get(key: EnvKey, default: str) -> str: ...


@overload
def get(key: EnvKey, default: None) -> str | None: ...


@overload
def get(key: EnvKey, default: _T) -> str | _T: ...


def get(key: EnvKey, default: _T | None = None) -> str | _T | None:
    """``os.environ.get(key, default)``."""
    return os.environ.get(key.value, default)


def require(key: EnvKey) -> str:
    """``os.environ[key]``: raises ``KeyError`` when unset."""
    return os.environ[key.value]


def is_set(key: EnvKey) -> bool:
    """``key in os.environ``."""
    return key.value in os.environ


class _FlagSetting(Enum):
    ON = "on"
    OFF = "off"
    UNRECOGNIZED = "unrecognized"


def _parse_flag_setting(value: str) -> _FlagSetting:
    spelling = value.strip().lower()
    if spelling in _OWNED_ON:
        return _FlagSetting.ON
    return _FlagSetting.OFF if spelling in _EXPLICIT_OFF else _FlagSetting.UNRECOGNIZED


def flag_value(value: str) -> bool:
    """True iff ``value`` is an owned-switch 'on' spelling (#3552).

    Mirrors ``clud::env_flag::flag_value``: trimmed, ASCII case-insensitive,
    allowlist of ``{"1", "true", "yes", "on"}``. Unrecognized values default off.
    """
    return _parse_flag_setting(value) is _FlagSetting.ON


def is_off_value(value: str) -> bool:
    """True iff ``value`` is an explicit 'off' spelling (#3552).

    Mirrors ``clud::env_flag::is_off_value``: trimmed, ASCII case-insensitive,
    ``{"0", "false", "no", "off"}``. Empty is absent, not explicitly off.
    """
    return _parse_flag_setting(value) is _FlagSetting.OFF


def foreign_flag_value(value: str) -> bool:
    """True iff ``value`` enables a foreign env var (#3552).

    Mirrors ``clud::env_flag::foreign_flag_value``: non-empty and not an
    explicit off spelling.
    """
    return bool(value.strip()) and not is_off_value(value)


def flag(key: EnvKey, env: Mapping[str, str] | None = None) -> bool:
    """Read a clud-owned boolean switch (absent or unrecognized is off)."""
    raw = os.environ.get(key.value) if env is None else env.get(key.value)
    return raw is not None and flag_value(raw)


def is_disabled(key: EnvKey, env: Mapping[str, str] | None = None) -> bool:
    """Read a default-on clud-owned boolean switch; True only on explicit off."""
    raw = os.environ.get(key.value) if env is None else env.get(key.value)
    return raw is not None and is_off_value(raw)


def foreign_flag(key: EnvKey, env: Mapping[str, str] | None = None) -> bool:
    """Read a foreign boolean switch (absent/empty is off; unrecognized is on)."""
    raw = os.environ.get(key.value) if env is None else env.get(key.value)
    return raw is not None and foreign_flag_value(raw)


def set_value(key: EnvKey, value: str) -> None:
    """``os.environ[key] = value``."""
    os.environ[key.value] = value


def unset(key: EnvKey) -> str | None:
    """``os.environ.pop(key, None)``: returns the removed value, if any."""
    return os.environ.pop(key.value, None)


def delete(key: EnvKey) -> None:
    """``del os.environ[key]``: raises ``KeyError`` when unset."""
    del os.environ[key.value]


class EnvMap(dict[str, str]):
    """A process environment: a mutable name -> value map."""

    @overload
    def get_key(self, key: EnvKey) -> str | None: ...

    @overload
    def get_key(self, key: EnvKey, default: str) -> str: ...

    @overload
    def get_key(self, key: EnvKey, default: None) -> str | None: ...

    @overload
    def get_key(self, key: EnvKey, default: _T) -> str | _T: ...

    def get_key(self, key: EnvKey, default: _T | None = None) -> str | _T | None:
        """Read ``key`` from this environment snapshot."""
        return self.get(key.value, default)

    def set_key(self, key: EnvKey, value: str) -> None:
        """Write ``key`` in this environment snapshot."""
        self[key.value] = value

    def flag(self, key: EnvKey) -> bool:
        """Read a clud-owned boolean switch from this snapshot."""
        return flag(key, self)

    def foreign_flag(self, key: EnvKey) -> bool:
        """Read a foreign boolean switch from this snapshot."""
        return foreign_flag(key, self)

    def as_process_env(self) -> EnvMap:
        """Return a detached environment mapping for the subprocess edge."""
        return EnvMap(self)


def snapshot() -> EnvMap:
    """A mutable copy of the whole process environment."""
    return EnvMap(os.environ)


def child_env(
    base: Mapping[str, str] | None = None,
    *,
    values: Mapping[EnvKey, str] | None = None,
    remove: Iterable[EnvKey] = (),
) -> EnvMap:
    """A child-process environment: ``base`` (default: this process's
    environment) with typed ``values`` set and typed ``remove`` keys dropped."""
    env = EnvMap(os.environ if base is None else base)
    for key, value in (values or {}).items():
        env[key.value] = value
    for key in remove:
        env.pop(key.value, None)
    return env


def patch(
    values: Mapping[EnvKey, str] | None = None,
    *,
    remove: Iterable[EnvKey] = (),
    clear: bool = False,
):
    """Patch test inputs temporarily, restoring even mutations made by the test."""
    from unittest import mock

    removed = tuple(remove)
    if removed:
        changes = child_env({} if clear else None, values=values, remove=removed)
        return mock.patch.dict(os.environ, changes, clear=True)
    return mock.patch.dict(os.environ, child_env({}, values=values), clear=clear)
