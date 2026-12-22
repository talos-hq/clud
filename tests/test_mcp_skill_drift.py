"""Drift guard for #3362: clud-mcp skill and guide tools must match clud.mcp_server."""

from __future__ import annotations

import ast
import asyncio
import re
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
MCP_SERVER_PY = REPO_ROOT / "src" / "clud" / "mcp_server.py"
SKILL_MD = REPO_ROOT / "crates" / "clud-bin" / "assets" / "skills" / "clud-mcp" / "SKILL.md"
GUIDE_MD = REPO_ROOT / "docs" / "mcp-chief-of-staff.md"

TOOL_TABLE_RE = re.compile(r"^\|\s*`([a-z][a-z0-9_]*)`\s*\|", re.MULTILINE)


def _ast_mcp_tool_names() -> set[str]:
    tree = ast.parse(MCP_SERVER_PY.read_text(encoding="utf-8"))
    names: set[str] = set()
    for node in tree.body:
        if not isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            continue
        for dec in node.decorator_list:
            if (
                isinstance(dec, ast.Call)
                and isinstance(dec.func, ast.Attribute)
                and dec.func.attr == "tool"
            ):
                names.add(node.name)
    return names


def test_clud_mcp_skill_and_guide_match_ast_registry() -> None:
    assert SKILL_MD.is_file(), f"missing bundled skill: {SKILL_MD}"
    assert GUIDE_MD.is_file(), f"missing chief-of-staff MCP guide: {GUIDE_MD}"

    live_tools = _ast_mcp_tool_names()
    assert live_tools, "expected src/clud/mcp_server.py to register @server.tool() handlers"

    for doc_path in (SKILL_MD, GUIDE_MD):
        text = doc_path.read_text(encoding="utf-8")
        assert "clud mcp serve --stdio" in text, (
            f"{doc_path.name} must name `clud mcp serve --stdio`"
        )
        documented = set(TOOL_TABLE_RE.findall(text))
        assert documented, f"{doc_path.name} must include a Markdown table of MCP tools"
        unknown = documented - live_tools
        assert not unknown, f"{doc_path.name} documents unknown MCP tools: {sorted(unknown)}"
        missing = live_tools - documented
        assert not missing, f"{doc_path.name} is missing live MCP tools: {sorted(missing)}"


def test_clud_mcp_skill_matches_live_fastmcp_registry(bridge) -> None:
    live_tools = {tool.name for tool in asyncio.run(bridge.server.list_tools())}
    assert live_tools == _ast_mcp_tool_names()
    for doc_path in (SKILL_MD, GUIDE_MD):
        documented = set(TOOL_TABLE_RE.findall(doc_path.read_text(encoding="utf-8")))
        assert documented == live_tools
