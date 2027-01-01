"""End-to-end output of the shell-AST oracle producer (#1962)."""

from __future__ import annotations

import json
from pathlib import Path

from ci import refresh_shell_ast_oracle as producer


def _write_jsonl(path: Path, rows: list) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("not json\n" + "".join(json.dumps(row) + "\n" for row in rows), "utf-8")


def _shim(ts_ms: int, argv: list[str], **extra: str) -> dict:
    return {"ts_ms": ts_ms, "session_id": "s1", "parent": "bash", "tool": "git", "argv": argv} | (
        extra
    )


def _entry(second: int, content: list) -> dict:
    return {
        "timestamp": f"1970-01-01T00:00:{second:02}Z",
        "cwd": "/home/alice",
        "sessionId": "claude",
        "message": {"content": content},
    }


def test_a_bash_call_is_paired_scrubbed_and_written(tmp_path: Path) -> None:
    logs = tmp_path / "logs"
    _write_jsonl(
        logs / "git-gh.jsonl",
        [
            _shim(500, ["status"]),
            _shim(1500, ["push", "origin", "-q", "alice"]),
            _shim(1600, ["fetch", "origin"]),
            _shim(1700, ["push"], parent="python"),
            _shim(30_000, ["status"]),
        ],
    )
    use = {"type": "tool_use", "name": "Bash", "id": "u1"}
    _write_jsonl(
        tmp_path / "projects/p/session.jsonl",
        [
            _entry(1, [use | {"input": {"command": "git push origin feature"}}, "text"]),
            _entry(2, [{"type": "tool_result", "tool_use_id": "u1"}]),
            {"message": {"content": [use]}},
        ],
    )
    out = tmp_path / "fixture.json"

    argv = ["--projects", str(tmp_path / "projects"), "--shim-logs", str(logs), "--out", str(out)]
    assert producer.main(argv) == 0

    # `fetch` never appears in the command text and the `python` parent is a
    # script; names outside the vocabulary become `tN`, calls first.
    record = {
        "command": "git push origin t2",
        "cwd": "/home/t1",
        "calls": [{"tool": "git", "argv": ["push", "origin", "-q", "t1"]}],
    }
    assert out.read_text(encoding="utf-8") == (
        f'{{"floor": 0.835, "records": [\n{json.dumps(record)}\n]}}\n'
    )
