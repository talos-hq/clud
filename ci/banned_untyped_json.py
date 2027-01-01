"""Ratchet explicit dynamic Rust JSON decodes at the input boundary, including tests."""

import json
import re
import sys
from collections import Counter
from pathlib import Path

import tree_sitter_rust
from tree_sitter import Language, Node, Parser, Query, QueryCursor

ROOT = Path(__file__).resolve().parents[1]
BASELINE = Path(__file__).with_suffix(".json")
RUST = Language(tree_sitter_rust.language())
CALLS = Query(RUST, "(call_expression function: [(generic_function) (scoped_identifier)] @callee)")
DECODE = re.compile(rb"serde_json::from_(?:str|slice|reader|value)(?:::<(.+)>)?$")
DYNAMIC = re.compile(rb"(?:^|[<,])(?:serde_json::)?Value(?:$|[>,])")


def _text(node: Node) -> bytes:
    return b"".join((node.text or b"").split())


# stringly: edge
def _owner(node: Node, explicit: bytes | None) -> str | None:
    parent = node.parent
    while parent is not None:
        if parent.type == "let_declaration" and explicit is None:
            annotation = parent.child_by_field_name("type")
            if annotation is not None:
                explicit = _text(annotation)
        if parent.type == "function_item":
            name = parent.child_by_field_name("name")
            if name is not None and DYNAMIC.search(explicit or b""):
                return _text(name).decode()
            break
        parent = parent.parent
    return None


def violations(source: bytes) -> Counter[str]:
    counts: Counter[str] = Counter()
    if b"serde_json" not in source or b"from_" not in source or b"Value" not in source:
        return counts
    tree = Parser(RUST).parse(source)
    for callee in QueryCursor(CALLS).captures(tree.root_node).get("callee", []):
        match = DECODE.fullmatch(_text(callee))
        if match and (name := _owner(callee, match[1])):
            counts[name] += 1
    return counts


TARGET_DIR = "target"


def inventory() -> Counter[str]:
    result: Counter[str] = Counter()
    for directory in ("crates", "testbins", "dylints"):
        for file in (ROOT / directory).rglob("*.rs"):
            if TARGET_DIR in file.parts:
                continue
            for name, count in violations(file.read_bytes()).items():
                result[f"{file.relative_to(ROOT).as_posix()}::{name}"] = count
    return result


def parse_budget(text: str) -> Counter[str]:
    return Counter(json.loads(text))


def main() -> int:
    budget = parse_budget(BASELINE.read_text(encoding="utf-8"))
    failures = inventory() - budget
    for location, count in sorted(failures.items()):
        print(
            f"{location}: {count} new untyped JSON decode(s); "
            "deserialize into a struct/enum at the boundary",
            file=sys.stderr,
        )
    return int(bool(failures))
