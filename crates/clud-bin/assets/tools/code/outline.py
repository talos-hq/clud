#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "tree-sitter==0.26.0",
#   "tree-sitter-rust==0.24.2",
#   "tree-sitter-python==0.25.0",
#   "tree-sitter-javascript==0.25.0",
#   "tree-sitter-typescript==0.23.2",
#   "tree-sitter-c==0.24.2",
#   "tree-sitter-cpp==0.23.4",
# ]
# ///
# managed-by: clud
"""outline.py — a file's definitions with their line ranges (#1339 item 4).

Usage:
  outline.py [--json] <file>...

/grind agents page through files with offset reads and `sed -n` to find one
function, or read a 70 KB document whole to find one section. This prints
each file's functions, types, `impl` blocks, classes, tests and Markdown
headings with `start-end` line ranges, nested by containment, so a follow-up
read can target exactly the range it needs:

  src/main.rs
    3-9      struct Config
    11-40    impl Config
    12-25      fn load
    43-60    test parses_args

Languages: Rust, Python, JavaScript, TypeScript/TSX, C, C++ (tree-sitter),
and Markdown (ATX headings outside fenced code). Other files are reported as
unsupported.

Run through clud's `tool run` subcommand:
  "$CLUD_EXE" tool run code/outline.py src/main.rs docs/ARCHITECTURE.md

Exit codes:
  0  every file was outlined
  1  usage error
  2  a file was missing, unreadable or unsupported (the others still print)
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import NewType, TYPE_CHECKING, TypedDict

if TYPE_CHECKING:
    from tree_sitter import Language, Node


KindTag = NewType("KindTag", str)


class OutlineKind(Enum):
    FN = "fn"
    TEST = "test"
    STRUCT = "struct"
    ENUM = "enum"
    UNION = "union"
    TRAIT = "trait"
    IMPL = "impl"
    MOD = "mod"
    MACRO = "macro"
    CONST = "const"
    STATIC = "static"
    TYPE = "type"
    DEF = "def"
    CLASS = "class"
    FUNCTION = "function"
    METHOD = "method"
    INTERFACE = "interface"
    NAMESPACE = "namespace"
    H1 = "h1"
    H2 = "h2"
    H3 = "h3"
    H4 = "h4"
    H5 = "h5"
    H6 = "h6"

    # stringly: edge
    def to_wire(self) -> KindTag:
        return KindTag(self.value)

    # stringly: edge
    @classmethod
    def from_wire(cls, value: str) -> OutlineKind:
        return cls(value)


class ItemWire(TypedDict):
    """One item of the ``outline --json`` output."""

    kind: KindTag
    name: str
    start: int
    end: int
    children: list[ItemWire]


class FileWire(TypedDict):
    """The object ``outline --json`` prints per file."""

    path: str
    items: list[ItemWire]


@dataclass
class Item:
    kind: OutlineKind
    name: str
    start: int
    end: int
    children: list[Item] = field(default_factory=list)

    def to_dict(self) -> ItemWire:
        return {
            "kind": self.kind.to_wire(),
            "name": self.name,
            "start": self.start,
            "end": self.end,
            "children": [child.to_dict() for child in self.children],
        }


@dataclass(frozen=True)
class _MarkdownHeading:
    level: int
    start: int
    title: str


@dataclass(frozen=True)
class _StackEntry:
    level: int
    item: Item


class SourceLang(Enum):
    RUST = "rust"
    PYTHON = "python"
    JAVASCRIPT = "javascript"
    TYPESCRIPT = "typescript"
    TSX = "tsx"
    C = "c"
    CPP = "cpp"
    MARKDOWN = "markdown"


class TsNodeKind(Enum):
    IDENTIFIER = "identifier"
    FIELD_IDENTIFIER = "field_identifier"
    QUALIFIED_IDENTIFIER = "qualified_identifier"
    DESTRUCTOR_NAME = "destructor_name"
    OPERATOR_NAME = "operator_name"
    ATTRIBUTE_ITEM = "attribute_item"
    IMPL_ITEM = "impl_item"
    FUNCTION_DEFINITION = "function_definition"
    LEXICAL_DECLARATION = "lexical_declaration"
    VARIABLE_DECLARATION = "variable_declaration"
    ARROW_FUNCTION = "arrow_function"
    FUNCTION_EXPRESSION = "function_expression"
    FUNCTION = "function"
    DECORATED_DEFINITION = "decorated_definition"
    OTHER = "other"


_DECLARATOR_KINDS = frozenset(
    {
        TsNodeKind.IDENTIFIER,
        TsNodeKind.FIELD_IDENTIFIER,
        TsNodeKind.QUALIFIED_IDENTIFIER,
        TsNodeKind.DESTRUCTOR_NAME,
        TsNodeKind.OPERATOR_NAME,
    }
)
_VAR_DECL_KINDS = frozenset({TsNodeKind.LEXICAL_DECLARATION, TsNodeKind.VARIABLE_DECLARATION})
_FN_EXPR_KINDS = frozenset(
    {TsNodeKind.ARROW_FUNCTION, TsNodeKind.FUNCTION_EXPRESSION, TsNodeKind.FUNCTION}
)
_C_FAMILY = frozenset({SourceLang.C, SourceLang.CPP})
_JS_FAMILY = frozenset({SourceLang.JAVASCRIPT, SourceLang.TYPESCRIPT, SourceLang.TSX})


def parse_source_lang(raw: SourceLang | str) -> SourceLang:
    if isinstance(raw, SourceLang):
        return raw
    for member in SourceLang:
        if member.value == raw:
            return member
    return SourceLang.CPP


def parse_ts_node_kind(raw: str) -> TsNodeKind:
    for member in TsNodeKind:
        if member is not TsNodeKind.OTHER and member.value == raw:
            return member
    return TsNodeKind.OTHER


# Node type -> outline kind, per language.
class KindMap(dict[str, OutlineKind]):
    """Tree-sitter node type -> outline kind map for one language."""


KINDS: dict[SourceLang, KindMap] = {
    SourceLang.RUST: KindMap(
        {
            "function_item": OutlineKind.FN,
            "function_signature_item": OutlineKind.FN,
            "struct_item": OutlineKind.STRUCT,
            "enum_item": OutlineKind.ENUM,
            "union_item": OutlineKind.UNION,
            "trait_item": OutlineKind.TRAIT,
            "impl_item": OutlineKind.IMPL,
            "mod_item": OutlineKind.MOD,
            "macro_definition": OutlineKind.MACRO,
            "const_item": OutlineKind.CONST,
            "static_item": OutlineKind.STATIC,
            "type_item": OutlineKind.TYPE,
        }
    ),
    SourceLang.PYTHON: KindMap(
        {"function_definition": OutlineKind.DEF, "class_definition": OutlineKind.CLASS}
    ),
    SourceLang.JAVASCRIPT: KindMap(
        {
            "function_declaration": OutlineKind.FUNCTION,
            "generator_function_declaration": OutlineKind.FUNCTION,
            "class_declaration": OutlineKind.CLASS,
            "method_definition": OutlineKind.METHOD,
        }
    ),
    SourceLang.C: KindMap(
        {
            "function_definition": OutlineKind.FN,
            "struct_specifier": OutlineKind.STRUCT,
            "enum_specifier": OutlineKind.ENUM,
            "union_specifier": OutlineKind.UNION,
        }
    ),
}
KINDS[SourceLang.TYPESCRIPT] = KindMap(
    {
        **KINDS[SourceLang.JAVASCRIPT],
        "interface_declaration": OutlineKind.INTERFACE,
        "type_alias_declaration": OutlineKind.TYPE,
        "enum_declaration": OutlineKind.ENUM,
        "abstract_class_declaration": OutlineKind.CLASS,
        "module": OutlineKind.NAMESPACE,
        "internal_module": OutlineKind.NAMESPACE,
    }
)
KINDS[SourceLang.CPP] = KindMap(
    {
        **KINDS[SourceLang.C],
        "class_specifier": OutlineKind.CLASS,
        "namespace_definition": OutlineKind.NAMESPACE,
    }
)

SUFFIXES: dict[str, SourceLang] = {
    ".rs": SourceLang.RUST,
    ".py": SourceLang.PYTHON,
    ".pyi": SourceLang.PYTHON,
    ".js": SourceLang.JAVASCRIPT,
    ".mjs": SourceLang.JAVASCRIPT,
    ".cjs": SourceLang.JAVASCRIPT,
    ".jsx": SourceLang.JAVASCRIPT,
    ".ts": SourceLang.TYPESCRIPT,
    ".mts": SourceLang.TYPESCRIPT,
    ".cts": SourceLang.TYPESCRIPT,
    ".tsx": SourceLang.TSX,
    ".c": SourceLang.C,
    ".h": SourceLang.CPP,
    ".cc": SourceLang.CPP,
    ".cpp": SourceLang.CPP,
    ".cxx": SourceLang.CPP,
    ".hpp": SourceLang.CPP,
    ".hh": SourceLang.CPP,
    ".md": SourceLang.MARKDOWN,
    ".markdown": SourceLang.MARKDOWN,
}


def language(name: SourceLang | str) -> Language:
    from tree_sitter import Language

    lang = parse_source_lang(name)
    if lang is SourceLang.RUST:
        import tree_sitter_rust as mod

        return Language(mod.language())
    if lang is SourceLang.PYTHON:
        import tree_sitter_python as mod

        return Language(mod.language())
    if lang is SourceLang.JAVASCRIPT:
        import tree_sitter_javascript as mod

        return Language(mod.language())
    if lang in (SourceLang.TYPESCRIPT, SourceLang.TSX):
        import tree_sitter_typescript as mod

        return Language(mod.language_tsx() if lang is SourceLang.TSX else mod.language_typescript())
    if lang is SourceLang.C:
        import tree_sitter_c as mod

        return Language(mod.language())
    import tree_sitter_cpp as mod

    return Language(mod.language())


def text(node: Node | None) -> str:
    return node.text.decode("utf-8", errors="replace") if node and node.text else ""


def declarator_name(node: Node | None) -> str:
    """The identifier at the bottom of a C/C++ declarator chain."""
    while node is not None:
        if parse_ts_node_kind(node.type) in _DECLARATOR_KINDS:
            return text(node)
        node = node.child_by_field_name("declarator")
    return ""


def is_rust_test(node: Node) -> bool:
    prev = node.prev_named_sibling
    while prev is not None and parse_ts_node_kind(prev.type) is TsNodeKind.ATTRIBUTE_ITEM:
        if re.fullmatch(r"#\[(\w+::)*test\]", text(prev).replace(" ", "")):
            return True
        prev = prev.prev_named_sibling
    return False


def name_of(node: Node, lang: SourceLang) -> str:
    node_kind = parse_ts_node_kind(node.type)
    if node_kind is TsNodeKind.IMPL_ITEM:
        kind = text(node.child_by_field_name("type"))
        trait = text(node.child_by_field_name("trait"))
        return f"{trait} for {kind}" if trait else kind
    if node_kind is TsNodeKind.FUNCTION_DEFINITION and lang in _C_FAMILY:
        return declarator_name(node.child_by_field_name("declarator"))
    return text(node.child_by_field_name("name"))


def arrow_binding(node: Node) -> str | None:
    """`const f = () => …` / `= function …`: the bound name, else None."""
    if parse_ts_node_kind(node.type) not in _VAR_DECL_KINDS:
        return None
    for decl in node.named_children:
        value = decl.child_by_field_name("value")
        if value is not None and parse_ts_node_kind(value.type) in _FN_EXPR_KINDS:
            return text(decl.child_by_field_name("name"))
    return None


def walk(node: Node, lang: SourceLang, kinds: KindMap) -> list[Item]:
    items: list[Item] = []
    for child in node.named_children:
        kind: OutlineKind | None = kinds.get(child.type)
        name = None
        if kind is not None:
            name = name_of(child, lang)
            # A struct/enum reference (`struct foo x;`) has no body: not a definition.
            if (
                lang in _C_FAMILY
                and child.type.endswith("_specifier")
                and child.child_by_field_name("body") is None
            ):
                kind = None
            elif lang is SourceLang.RUST and kind is OutlineKind.FN and is_rust_test(child):
                kind = OutlineKind.TEST
        elif lang in _JS_FAMILY:
            name = arrow_binding(child)
            kind = OutlineKind.FUNCTION if name else None
        if kind is None:
            items.extend(walk(child, lang, kinds))
            continue
        # Python decorators belong to the definition's range.
        outer = (
            child.parent
            if child.parent is not None
            and parse_ts_node_kind(child.parent.type) is TsNodeKind.DECORATED_DEFINITION
            else child
        )
        item = Item(
            kind,
            name or "<anonymous>",
            outer.start_point[0] + 1,
            outer.end_point[0] + 1,
        )
        item.children = walk(child, lang, kinds)
        items.append(item)
    return items


FENCE = re.compile(r"^\s{0,3}(`{3,}|~{3,})")
HEADING = re.compile(r"^\s{0,3}(#{1,6})\s+(.*?)\s*#*\s*$")


def markdown(source: str) -> list[Item]:
    """ATX headings, each spanning to the line before the next heading of the same or higher level."""
    lines = source.splitlines()
    flat: list[_MarkdownHeading] = []
    fence = ""
    for number, line in enumerate(lines, 1):
        if m := FENCE.match(line):
            mark = m.group(1)
            if not fence:
                fence = mark[0] * len(mark)
            elif mark.startswith(fence):
                fence = ""
            continue
        if not fence and (m := HEADING.match(line)):
            flat.append(_MarkdownHeading(len(m.group(1)), number, m.group(2)))
    root: list[Item] = []
    stack: list[_StackEntry] = []
    for i, heading in enumerate(flat):
        end = next((h.start - 1 for h in flat[i + 1 :] if h.level <= heading.level), len(lines))
        item = Item(OutlineKind.from_wire(f"h{heading.level}"), heading.title, heading.start, end)
        while stack and stack[-1].level >= heading.level:
            stack.pop()
        (stack[-1].item.children if stack else root).append(item)
        stack.append(_StackEntry(heading.level, item))
    return root


def outline(path: Path) -> list[Item]:
    lang = SUFFIXES.get(path.suffix.lower())
    if lang is None:
        raise ValueError(f"unsupported file type: {path.suffix or path.name}")
    source = path.read_bytes()
    if lang is SourceLang.MARKDOWN:
        return markdown(source.decode("utf-8", errors="replace"))
    from tree_sitter import Parser

    tree = Parser(language(lang)).parse(source)
    kinds = KINDS[SourceLang.TYPESCRIPT if lang is SourceLang.TSX else lang]
    return walk(tree.root_node, lang, kinds)


def render(items: list[Item], depth: int = 1) -> list[str]:
    out: list[str] = []
    for item in items:
        span = f"{item.start}-{item.end}"
        out.append(f"{'  ' * depth}{span:<9}{'  ' * (depth - 1)}{item.kind.to_wire()} {item.name}")
        out.extend(render(item.children, depth + 1))
    return out


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(prog="outline.py", description=(__doc__ or "").split("\n")[0])
    parser.add_argument("--json", action="store_true", help="print one JSON object per file")
    parser.add_argument("files", nargs="+", type=Path)
    args = parser.parse_args(argv)
    status = 0
    for path in args.files:
        try:
            items = outline(path)
        except (OSError, ValueError) as exc:
            print(f"{path}: {exc}", file=sys.stderr)
            status = 2
            continue
        if args.json:
            wire: FileWire = {"path": str(path), "items": [i.to_dict() for i in items]}
            print(json.dumps(wire))
        else:
            print(path)
            print("\n".join(render(items)))
    return status


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
