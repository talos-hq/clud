"""Unit tests for ci/python_process_timeouts.py (#3554)."""

from __future__ import annotations

from ci import python_process_timeouts as guard


def test_flags_untimed_running_process_and_ci_process() -> None:
    src = (
        "from running_process import RunningProcess\n"
        "from ci import process\n"
        "RunningProcess.run(['echo', 'hi'])\n"
        "process.run(['echo', 'hi'])\n"
        "process.check_output(['echo', 'hi'])\n"
    )
    hits = guard.scan_source("ci/example.py", src)
    assert [h.line for h in hits] == [3, 4, 5]
    assert all(h.rule == "missing-timeout" for h in hits)


def test_accepts_explicit_timeout_and_marker() -> None:
    src = (
        "from running_process import RunningProcess\n"
        "from ci import process\n"
        "RunningProcess.run(['echo', 'hi'], timeout=30)\n"
        "process.run(['echo', 'hi'], timeout=60)\n"
        "RunningProcess.run(['srv'])  # timeout-ok: interactive server\n"
    )
    assert guard.scan_source("ci/example.py", src) == []


def test_flags_unbounded_asyncio_communicate_and_accepts_wait_for() -> None:
    bad = "async def f(proc):\n    return await proc.communicate()\n"
    hits = guard.scan_source("src/clud/mcp_server.py", bad)
    assert len(hits) == 1
    assert hits[0].rule == "unbounded-communicate"

    good = (
        "import asyncio\n"
        "async def f(proc):\n"
        "    return await asyncio.wait_for(proc.communicate(), timeout=30)\n"
    )
    assert guard.scan_source("src/clud/mcp_server.py", good) == []


def test_flags_serve_mcp_stderr_discard() -> None:
    bad = "def f(self, stderr):\n    self._discard(stderr)\n"
    hits = guard.scan_source("src/clud/serve_mcp.py", bad)
    assert len(hits) == 1
    assert hits[0].rule == "discarded-stderr"
