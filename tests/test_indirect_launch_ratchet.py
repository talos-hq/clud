"""Unit tests for ci/indirect_launch_ratchet.py (#3554)."""

from __future__ import annotations

from ci import indirect_launch_ratchet as ratchet


def test_python_flags_shell_true_os_system_and_indirect_shell_argv() -> None:
    src = (
        "import os\n"
        "from running_process import RunningProcess\n"
        "os.system('echo hi')\n"
        "RunningProcess.run(['echo'], shell=True, timeout=5)\n"
        "RunningProcess.run(['bash', '-c', 'echo hi'], timeout=5)\n"
        "RunningProcess.run(['gh', 'api', 'repos/o/r'], timeout=5)\n"
    )
    findings = ratchet.scan_python_source("ci/example.py", src)
    kinds = [(f.line, f.kind) for f in findings]
    assert kinds == [
        (3, ratchet.FindingKind.PY_OS_SYSTEM),
        (4, ratchet.FindingKind.PY_SHELL_TRUE),
        (5, ratchet.FindingKind.PY_INDIRECT_ARGV),
    ]


def test_rust_flags_shell_launches_outside_cfg_test_and_exempt_owners() -> None:
    src = (
        "fn prod() {\n"
        '    let _ = CommandSpec::Argv(vec!["bash".into(), "-c".into()]);\n'
        "}\n"
        "#[cfg(test)]\n"
        "mod tests {\n"
        '    fn t() { let _ = CommandSpec::Argv(vec!["sh".into()]); }\n'
        "}\n"
    )
    findings = ratchet.scan_rust_source("crates/clud-bin/src/demo.rs", src)
    assert len(findings) == 1
    assert findings[0].line == 2
    assert ratchet.scan_rust_source("crates/clud-bin/src/clud_hooks_run.rs", src) == []


def test_repo_ratchet_and_tool_manifest_boundary_pass() -> None:
    assert ratchet.main([]) == 0
