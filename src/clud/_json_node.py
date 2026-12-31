# pyright: strict
"""Opaque JSON documents the MCP bridge relays without owning their schema."""

from __future__ import annotations

import json
from collections.abc import ItemsView, Iterator
from dataclasses import dataclass
from enum import Enum
from typing import Protocol, runtime_checkable


@dataclass(frozen=True)
class JsonNode:
    """One node of a daemon or provider document the bridge does not own.

    Exactly one of ``items`` and ``members`` is set for an array or object;
    otherwise the node is the scalar. ``str`` and ``repr`` render the node as
    the equivalent Python value, which tool error messages embed. Only
    ``parse_*`` functions read members, through :func:`parse_member`.
    """

    scalar: str | int | float | bool | None = None
    items: tuple[JsonNode, ...] | None = None
    members: dict[str, JsonNode] | None = None

    @property
    def is_object(self) -> bool:
        return self.members is not None

    @property
    def is_null(self) -> bool:
        return self.scalar is None and self.items is None and self.members is None

    def merged(self, extra: JsonNode) -> JsonNode:
        """This object with ``extra``'s members replacing or following its own."""
        return JsonNode(members={**(self.members or {}), **(extra.members or {})})

    def __bool__(self) -> bool:
        """Python truthiness of the equivalent JSON value."""
        if self.members is not None:
            return bool(self.members)
        if self.items is not None:
            return bool(self.items)
        return bool(self.scalar)

    def __repr__(self) -> str:
        if self.members is not None:
            return "{" + ", ".join(f"{k!r}: {v!r}" for k, v in self.members.items()) + "}"
        if self.items is not None:
            return "[" + ", ".join(map(repr, self.items)) + "]"
        return repr(self.scalar)

    def __str__(self) -> str:
        return self.scalar if isinstance(self.scalar, str) else repr(self)


# isinstance against dict or list would leave the element types unknown to pyright.
@runtime_checkable
class _JsonObject(Protocol):
    def items(self) -> ItemsView[object, object]: ...


@runtime_checkable
class _JsonArray(Protocol):
    def __getitem__(self, index: int, /) -> object: ...
    def __iter__(self) -> Iterator[object]: ...


def parse_json_tree(value: object) -> JsonNode:
    """Turn a decoded JSON value or a typed payload into a :class:`JsonNode`."""
    if isinstance(value, JsonNode):
        return value
    if isinstance(value, Enum):
        return parse_json_tree(value.value)
    if value is None or isinstance(value, (str, int, float)):
        return JsonNode(value)
    if isinstance(value, _JsonObject):
        return JsonNode(members={str(k): parse_json_tree(v) for k, v in value.items()})
    if isinstance(value, _JsonArray):
        return JsonNode(items=tuple(map(parse_json_tree, value)))
    return JsonNode(str(value))


def parse_member(node: JsonNode, key: str) -> JsonNode | None:
    """The member named ``key``; ``None`` when absent or not an object."""
    return None if node.members is None else node.members.get(key)


def parse_text_member(node: JsonNode, key: str) -> str | None:
    """The member named ``key`` when it is a string."""
    member = parse_member(node, key)
    return member.scalar if member is not None and isinstance(member.scalar, str) else None


def parse_json_text(text: str) -> JsonNode:
    """Decode a JSON document; raises ``json.JSONDecodeError`` when malformed."""
    return parse_json_tree(json.loads(text))


def _node_children(
    node: JsonNode,
) -> dict[str, JsonNode] | list[JsonNode] | str | int | float | bool | None:
    if node.members is not None:
        return node.members
    if node.items is not None:
        return list(node.items)
    return node.scalar


def encode_json(node: JsonNode, *, indent: int | None = None, compact: bool = False) -> str:
    return json.dumps(
        node,
        indent=indent,
        separators=(",", ":") if compact else None,
        default=_node_children,
    )
