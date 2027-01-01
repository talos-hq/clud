from __future__ import annotations

import json
from pathlib import Path

import pytest

from bench.context_spam.scan import main
from tests.json_types import JsonValue


def bash_call(call_id: str, command: str, output: JsonValue) -> list[str]:
    use = {"type": "tool_use", "name": "Bash", "id": call_id, "input": {"command": command}}
    result = {"type": "tool_result", "tool_use_id": call_id, "content": output}
    return [json.dumps({"message": {"content": [block]}}) for block in (use, result)]


@pytest.fixture
def transcript(tmp_path: Path) -> Path:
    checks = "gh pr checks 12"
    lines = [
        "not json",
        "[]",
        json.dumps({"message": {"content": "plain text"}}),
        json.dumps({"message": {"content": [{"type": "tool_use", "name": "Read", "id": "x"}, 3]}}),
        *bash_call("a", checks, "one\ntwo\n"),
        *bash_call("b", checks, [{"type": "text", "text": "one\nthree\n"}, "stray"]),
        *bash_call("c", "cd /repo && gh run view 3", "x"),
        *bash_call("d", "ls", "unclassified"),
        *bash_call("e", "git status", None),
    ]
    path = tmp_path / "0123456789abcdef.jsonl"
    path.write_text("\n".join(lines), encoding="utf-8")
    return path


def test_families_report(transcript: Path, capsys: pytest.CaptureFixture[str]) -> None:
    assert main(["families", str(transcript)]) == 0
    assert capsys.readouterr().out.splitlines() == [
        "family             calls      MB  max KB  largest example",
        "gh pr checks           2    0.00     0.0  'gh pr checks 12'",
        "gh run view            1    0.00     0.0  'cd /repo && gh run view 3'",
        "git                    1    0.00     0.0  ''",
    ]


def test_polls_report(transcript: Path, capsys: pytest.CaptureFixture[str]) -> None:
    assert main(["polls", str(transcript), "--min", "2"]) == 0
    assert capsys.readouterr().out.splitlines() == [
        "family             calls       KB  redundant KB",
        "gh pr checks           2        0             0",
        "gh run view            1        0             0",
        "",
        "worst groups repeated >= 2x, by redundant bytes:",
        "0123456789abc gh pr checks   x2    dup= 40% 'gh pr checks 12'",
    ]
