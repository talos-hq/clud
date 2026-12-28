"""Unit tests for ci/swallowed_stdio_ratchet.py (#3554)."""

from __future__ import annotations

from ci import swallowed_stdio_ratchet as ratchet


def test_python_devnull_stdout_stderr_flagged_stdin_exempt() -> None:
    src = (
        "from running_process import DEVNULL, RunningProcess\n"
        "RunningProcess.run(['echo'], stdin=DEVNULL, timeout=5)\n"
        "RunningProcess.run(['echo'], stdout=DEVNULL, timeout=5)\n"
        "RunningProcess.run(['echo'], stderr=DEVNULL, timeout=5)\n"
        "RunningProcess.run(['echo'], stderr=DEVNULL, timeout=5)  # stdio-ok: justified\n"
    )
    hits = ratchet.python_hits("ci/example.py", src)
    assert [h.line for h in hits] == [3, 4]


def test_shell_and_workflow_devnull_ratchet_exempts_presence_checks() -> None:
    sh = (
        "#!/usr/bin/env bash\n"
        "command -v git >/dev/null 2>&1\n"
        "uv sync 2>/dev/null\n"
        "foo >/dev/null # stdio-ok: intentional probe\n"
    )
    hits = ratchet.shell_hits("ci/example.sh", sh)
    assert [h.line for h in hits] == [3]

    wf = (
        "jobs:\n"
        "  test:\n"
        "    steps:\n"
        "      - run: |\n"
        "          command -v rg >/dev/null 2>&1\n"
        "          ls dist/*.whl > /dev/null\n"
    )
    wf_hits = ratchet.workflow_hits(".github/workflows/example.yml", wf)
    assert [h.line for h in wf_hits] == [6]


def test_rust_allow_requires_reason_comment() -> None:
    bad = '#[cfg_attr(dylint_lib = "clud_dylints", allow(ban_swallowed_child_stdio))]\nfn f() {}\n'
    assert len(ratchet.rust_hits("crates/clud-bin/src/a.rs", bad)) == 1

    good = (
        "// reason: secret hygiene\n"
        '#[cfg_attr(dylint_lib = "clud_dylints", allow(ban_swallowed_child_stdio))]\n'
        "fn f() {}\n"
    )
    assert ratchet.rust_hits("crates/clud-bin/src/a.rs", good) == []


def test_repo_inventory_passes_ratchet() -> None:
    assert ratchet.main([]) == 0
