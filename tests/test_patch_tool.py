"""Unit coverage for the bundled `code/patch.py` tool (#1339 item 5)."""

from __future__ import annotations

import importlib.util
import json
import sys
from pathlib import Path
from typing import Any

import pytest

TOOL_PATH = (
    Path(__file__).resolve().parents[1]
    / "crates"
    / "clud-bin"
    / "assets"
    / "tools"
    / "code"
    / "patch.py"
)


def _load() -> Any:
    spec = importlib.util.spec_from_file_location("clud_test_patch_tool", TOOL_PATH)
    assert spec is not None
    assert spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


patch = _load()


def _block(path: str, search: str, replace: str) -> str:
    return f"=== {path}\n<<<<<<< SEARCH\n{search}=======\n{replace}>>>>>>> REPLACE\n"


def test_applies_blocks_across_files_in_order(tmp_path: Path) -> None:
    # Bytes, not write_text: the fixture must stay LF on every host so the
    # SEARCH strings below exercise content matching, not newline translation.
    (tmp_path / "a.rs").write_bytes(b"fn a() {}\nfn b() {}\n")
    text = (
        _block("a.rs", "fn a() {}\n", "fn a2() {}\n")
        + _block("a.rs", "fn a2() {}\n", "fn a3() {}\n")
        + _block("new/b.py", "", "x = 1\n")
    )
    result = patch.plan(patch.parse(text), tmp_path, None)
    assert result[(tmp_path / "a.rs").resolve()] == "fn a3() {}\nfn b() {}\n"
    assert result[(tmp_path / "new/b.py").resolve()] == "x = 1\n"


@pytest.mark.parametrize(
    ("content", "found"),
    [("x\nx\n", "2 matches"), ("y\n", "0 matches")],
)
def test_a_search_must_match_exactly_once(tmp_path: Path, content: str, found: str) -> None:
    (tmp_path / "f.txt").write_bytes(content.encode("utf-8"))
    with pytest.raises(patch.PatchError, match=found) as err:
        patch.plan(patch.parse(_block("f.txt", "x\n", "z\n")), tmp_path, None)
    assert err.value.code == 2


def test_a_file_outside_the_task_refuses_the_whole_patch(tmp_path: Path) -> None:
    (tmp_path / "mine.rs").write_bytes(b"a\n")
    (tmp_path / "theirs.rs").write_bytes(b"a\n")
    facts = {"tasks": [{"worktree": str(tmp_path), "files": ["mine.rs"]}]}
    allowed = patch.task_files(patch.parse_facts(json.dumps(facts)), tmp_path.resolve())
    text = _block("mine.rs", "a\n", "b\n") + _block("theirs.rs", "a\n", "b\n")
    with pytest.raises(patch.PatchError, match=r"theirs\.rs: not in this task's files"):
        patch.plan(patch.parse(text), tmp_path, allowed)


def test_a_line_feed_patch_applies_to_a_crlf_file(tmp_path: Path) -> None:
    """A patch written with LF must land in a CRLF working tree, keeping CRLF."""
    (tmp_path / "crlf.txt").write_bytes(b"keep\r\nold\r\n")
    result = patch.plan(patch.parse(_block("crlf.txt", "old\n", "new\n")), tmp_path, None)
    assert result[(tmp_path / "crlf.txt").resolve()] == "keep\r\nnew\r\n"


def test_a_line_feed_search_still_must_match_once_in_a_crlf_file(tmp_path: Path) -> None:
    (tmp_path / "crlf.txt").write_bytes(b"old\r\nold\r\n")
    with pytest.raises(patch.PatchError, match="2 matches") as err:
        patch.plan(patch.parse(_block("crlf.txt", "old\n", "new\n")), tmp_path, None)
    assert err.value.code == 2


def test_tasks_in_other_checkouts_do_not_restrict(tmp_path: Path) -> None:
    facts = {"repos": [{"tasks": [{"worktree": str(tmp_path / "other"), "files": ["x"]}]}]}
    assert patch.task_files(patch.parse_facts(json.dumps(facts)), tmp_path.resolve()) is None


def test_line_endings_are_kept(tmp_path: Path) -> None:
    (tmp_path / "w.txt").write_bytes(b"keep\r\nold\r\n")
    result = patch.plan(patch.parse(_block("w.txt", "old\r\n", "new\r\n")), tmp_path, None)
    assert result[(tmp_path / "w.txt").resolve()] == "keep\r\nnew\r\n"


def test_malformed_patches_are_usage_errors() -> None:
    for text in ["", "stray line\n", "<<<<<<< SEARCH\nx\n=======\ny\n>>>>>>> REPLACE\n"]:
        with pytest.raises(patch.PatchError) as err:
            patch.parse(text)
        assert err.value.code == 1


def test_parse_patch_args_defaults() -> None:
    assert patch.parse_patch_args([]) == patch.PatchArgs(dry_run=False, patch=None)


def test_parse_patch_args_every_option() -> None:
    assert patch.parse_patch_args(["--dry-run", "edits.txt"]) == patch.PatchArgs(
        dry_run=True, patch=Path("edits.txt")
    )
