"""Agent-facing local test reports retain failures without success chatter (#2230)."""

import importlib.util
import io
import sys
from pathlib import Path

import pytest

from ci.platforms import IS_WINDOWS

# Tier 1 (#2356): the test_report tool under test spawns the built clud.
pytestmark = pytest.mark.daemon

TOOL = (
    Path(__file__).resolve().parents[1] / "crates/clud-bin/assets/tools/diagnostics/test_report.py"
)


@pytest.fixture(autouse=True)
def _isolate_clud_home_and_state(
    monkeypatch: pytest.MonkeyPatch, tmp_path_factory: pytest.TempPathFactory
) -> None:
    """Keep per-test `clud` state and tool installs isolated under pytest-xdist (#3634).

    Without per-test HOME / CLUD_DAEMON_STATE_DIR isolation, parallel xdist
    workers share `~/.clud/state/crashes/` and `~/.clud/tools/`:
    - Any surfaced crash report in the shared crashes dir causes `clud test
      capture` to print `clud: previous crash report at ...` to stderr, which
      `RunningProcess.run(..., capture_output=True)` merges into stdout and
      breaks JSON parsing in `test_report.py::run_command`.
    - Concurrent `clud tool run` calls race on non-atomic `ensure_installed`
      writes to `~/.clud/tools/diagnostics/test_report.py`.
    """
    root = tmp_path_factory.mktemp("local-test-report-env")
    home = root / "home"
    state = root / "state"
    home.mkdir(mode=0o700)
    state.mkdir(mode=0o700)
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("USERPROFILE", str(home))
    monkeypatch.setenv("CLUD_DAEMON_STATE_DIR", str(state))


@pytest.fixture
def report():
    spec = importlib.util.spec_from_file_location("local_test_report", TOOL)
    assert spec
    assert spec.loader
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def test_many_unittest_subtest_failures_are_grouped_with_traceback(report):
    failures = "".join(
        f"FAIL: test_example (sample.Sample.test_example) (case={i})\n" for i in range(2000)
    )
    raw = (
        failures
        + 'Traceback (most recent call last):\n  File "test_sample.py", line 42\n'
        + "AssertionError: wrong value\nFAILED (failures=2000)\n"
    )
    summary = report.summarize(io.BytesIO(raw.encode()), exit_code=1)
    assert len(summary.encode()) <= 8192
    assert "test_example" in summary
    assert "2000" in summary
    assert "AssertionError: wrong value" in summary
    assert "test_sample.py" in summary
    assert len(summary.encode()) * 10 < len(raw.encode())


def test_pass_chatter_is_suppressed_but_warnings_and_failures_are_not(report):
    raw = "".join(f"test example_{i} ... ok\n" for i in range(5000))
    raw += "warning: deprecated interface\nerror[E0308]: mismatched types\n  --> src/lib.rs:9:5\n"
    summary = report.summarize(io.BytesIO(raw.encode()), exit_code=0)
    assert len(summary.encode()) <= 8192
    assert "example_1" not in summary
    assert "deprecated interface" in summary
    assert "mismatched types" in summary
    assert "anomal" in summary.lower()


PYTEST_WARNING = "test_example.py:9: UserWarning: legacy knob is deprecated\n"


def test_pytest_source_prefixed_warning_kept_beside_failure(report):
    raw = "".join(f"tests/test_x.py::test_{i} PASSED\n" for i in range(100))
    raw += "FAILED tests/test_x.py::test_bad - AssertionError: boom\n"
    raw += "=== warnings summary ===\n" + PYTEST_WARNING
    raw += "=== 1 failed, 100 passed, 1 warning in 0.12s ===\n"
    summary = report.summarize(io.BytesIO(raw.encode()), exit_code=1)
    data = report.json.loads(summary)
    assert data["verdict"] == "failed"
    assert data["exit_code"] == 1
    assert "legacy knob is deprecated" in data["warnings"][0]
    assert {"name": "tests/test_x.py::test_bad", "count": 1} in data["failure_groups"]
    assert "PASSED" not in summary


def test_pytest_warning_only_success_passes_and_keeps_warning(report):
    raw = "".join(f"tests/test_x.py::test_{i} PASSED\n" for i in range(3))
    raw += "=== warnings summary ===\n" + PYTEST_WARNING
    raw += "=== 3 passed, 1 warning in 0.01s ===\n"
    data = report.json.loads(report.summarize(io.BytesIO(raw.encode()), exit_code=0))
    assert data["verdict"] == "passed"
    assert any("legacy knob is deprecated" in w for w in data["warnings"])
    assert data["diagnostics"] == []


def test_pytest_warning_categories_indent_and_unicode_paths(report):
    raw = (
        "  /tmp/pkg/mod.py:12: RuntimeWarning: coroutine never awaited\n"
        "src/ünïcode/test_ü.py:3: FutureWarning: changed\n"
    )
    data = report.json.loads(report.summarize(io.BytesIO(raw.encode()), exit_code=1))
    assert any("coroutine never awaited" in w for w in data["warnings"])
    unicode_entry = "src/ünïcode/test_ü.py:3: FutureWarning"
    assert any(unicode_entry in w for w in data["warnings"])


def test_long_pytest_warning_is_truncated_within_limit(report):
    raw = "tests/test_long.py:7: UserWarning: " + "x" * 600 + "\n"
    summary = report.summarize(io.BytesIO(raw.encode()), exit_code=1, limit=512)
    data = report.json.loads(summary)
    assert len(summary.encode()) + 1 <= 512
    assert data["warnings"][0].startswith("tests/test_long.py:7: UserWarning")
    assert data["input_truncated"]


def test_pytest_warning_cap_counts_omitted_accurately(report):
    total = report.MAX_DIAGNOSTICS + 5
    raw = "".join(f"tests/t.py:{i}: UserWarning: w{i}\n" for i in range(total))
    data = report.json.loads(report.summarize(io.BytesIO(raw.encode()), exit_code=1))
    assert len(data["warnings"]) + data["omitted"]["warnings"] == total


def test_pytest_warning_count_in_summary_is_not_a_warning(report):
    raw = b"=== 5 passed, 2 warnings in 0.1s ===\n"
    data = report.json.loads(report.summarize(io.BytesIO(raw), exit_code=0))
    assert data["warnings"] == []


def test_unfamiliar_output_is_explicitly_unknown(report):
    summary = report.summarize(io.BytesIO(b"strange non-test output\n"), exit_code=1)
    data = report.json.loads(summary)
    assert data["verdict"] == "failed"
    assert data["diagnostic_state"] == "unknown"


@pytest.mark.skipif(__import__("sys").platform in {"win32", "darwin"}, reason="ACL checks pending")
def test_command_failure_keeps_exact_log_and_exit(report, monkeypatch, tmp_path, capsys):
    import json
    import shlex
    import sys

    monkeypatch.setenv("CLUD_TOOL_OUTPUT_DIR", str(tmp_path))
    command = [
        sys.executable,
        "-c",
        "import sys; sys.stdout.buffer.write(b'error: bad\\r\\n\\xff'); sys.exit(7)",
    ]
    assert report.main(["--", *command]) == 7
    out = capsys.readouterr().out.splitlines()
    result = json.loads(out[0])
    assert result["verdict"] == "failed"
    assert "error: bad" in result["diagnostics"][0]
    artifact = Path(shlex.split(out[1].removeprefix("artifact: "))[0])
    assert artifact.read_bytes() == b"error: bad\r\n\xff"
    assert report.main(["--artifact", str(artifact), "--offset", "12", "--count", "1"]) == 0
    page = json.loads(capsys.readouterr().out)
    assert page["hex"] == "ff"


@pytest.mark.skipif(__import__("sys").platform in {"win32", "darwin"}, reason="ACL checks pending")
def test_real_timeout_reports_incomplete_and_unverified_cleanup(
    report, monkeypatch, tmp_path, capsys
):
    import json
    import sys

    monkeypatch.setenv("CLUD_TOOL_OUTPUT_DIR", str(tmp_path))
    status = report.main(
        [
            "--limit",
            "512",
            "--timeout",
            "1",
            "--",
            sys.executable,
            "-c",
            "import time; time.sleep(10)",
        ]
    )
    data = json.loads(capsys.readouterr().out.splitlines()[0])
    assert status == 124
    assert data["verdict"] == "incomplete"
    assert data["capture_state"] == "timeout"
    assert data["tree_cleanup"] == "unverified"


@pytest.mark.skipif(__import__("sys").platform in {"win32", "darwin"}, reason="ACL checks pending")
def test_artifact_failure_prevents_command_execution(report, monkeypatch, capsys):
    calls = []
    monkeypatch.setattr(
        report, "artifact_root", lambda: (_ for _ in ()).throw(OSError("disk full"))
    )
    monkeypatch.setattr(report, "run_command", lambda *_args: calls.append(True))
    assert report.main(["--", "irrelevant"]) != 0
    assert not calls
    assert "disk full" not in capsys.readouterr().err


def test_pytest_rust_and_oversized_unicode_lines(report):
    raw = "FAILED tests/test_file.py::test_example - AssertionError: bad\n"
    raw += "test sample::thing ... FAILED\nerror[E0308]: " + "å" * 100000 + "\n"
    summary = report.summarize(io.BytesIO(raw.encode()), exit_code=1, limit=4096)
    data = report.json.loads(summary)
    assert len(summary.encode()) <= 4096
    assert any("test_example" in item["name"] for item in data["failure_groups"])
    assert any("sample::thing" in item["name"] for item in data["failure_groups"])
    assert any("truncated" in item for item in data["diagnostics"])


def test_thousands_of_passing_tests_emit_concise_success(report):
    raw = "".join(f"test example_{i} ... ok\n" for i in range(5000))
    raw += "warning: material diagnostic\ntest result: ok. 5000 passed; 0 failed\n"
    result = report.json.loads(report.summarize(io.BytesIO(raw.encode()), exit_code=0))
    assert result["verdict"] == "passed"
    assert result["passed_lines"] == 5000
    assert "warning: material diagnostic" in result["warnings"]
    assert len(report.json.dumps(result).encode()) < 2000


def test_tight_budget_never_stalls_on_truncation(report):
    raw = ("warning: " + "x" * 200 + "\n" + "error: " + "x" * 200 + "\n").encode()
    summary = report.summarize(io.BytesIO(raw), exit_code=1, limit=512)
    assert len(summary.encode()) <= 512
    assert "truncated" in summary


def test_soldr_timestamped_diagnostics_are_actionable(report):
    raw = (
        b"    5.32 \x1b[31merror[E0308]: mismatched types\x1b[0m\n    5.32   --> rust/lib.rs:42:9\n"
    )
    result = report.json.loads(report.summarize(io.BytesIO(raw), exit_code=1))
    assert any("mismatched types" in x for x in result["diagnostics"])
    assert any("rust/lib.rs:42:9" in x for x in result["diagnostics"])


def test_unicode_failure_name_fits_small_budget(report):
    raw = ("FAIL: " + "😀" * 300 + "\n").encode()
    output = report.summarize(io.BytesIO(raw), exit_code=1, limit=512)
    assert len(output.encode()) <= 512
    assert "truncated" in output


def test_passing_test_with_panic_is_not_claimed_failed(report):
    raw = (
        b"thread 'tests::expected' panicked at src/lib.rs:3\n"
        b"test tests::expected ... ok\ntest result: ok. 1 passed\n"
    )
    result = report.json.loads(report.summarize(io.BytesIO(raw), exit_code=0))
    assert result["verdict"] == "unknown"
    assert any("panicked" in line for line in result["diagnostics"])


def test_verbose_pytest_and_go_failures_keep_test_identity(report):
    raw = b"tests/test_file.py::test_bad FAILED [ 10%]\n--- FAIL: TestBroken (0.00s)\n"
    result = report.json.loads(report.summarize(io.BytesIO(raw), exit_code=1))
    names = [item["name"] for item in result["failure_groups"]]
    assert "tests/test_file.py::test_bad" in names
    assert "TestBroken" in names


def test_escape_sequences_and_unicode_controls_do_not_reach_terminal(report):
    raw = b"\x1b[31merror: hidden\x1b[0m\n" + "warning: \u202econfusing\n".encode()
    summary = report.summarize(io.BytesIO(raw), exit_code=1)
    assert "\x1b" not in summary
    assert "\u202e" not in summary
    assert "error: hidden" in summary


@pytest.mark.skipif(__import__("sys").platform in {"win32", "darwin"}, reason="ACL checks pending")
def test_timeout_metadata_is_never_a_green_result(report, monkeypatch, tmp_path, capsys):
    import os
    import tempfile

    monkeypatch.setenv("CLUD_TOOL_OUTPUT_DIR", str(tmp_path))
    root = report.artifact_root()
    fd, name = tempfile.mkstemp(prefix="local-test-", suffix=".log", dir=root)
    with os.fdopen(fd, "wb") as stream:
        stream.write(b"test one ... ok\n")
    monkeypatch.setattr(
        report,
        "run_command",
        lambda *_: _capture(
            report,
            {
                "artifact": name,
                "state": "timeout",
                "exit_code": 0,
                "bytes": 16,
                "pipe_eof": False,
                "child_exited": True,
                "termination_requested": True,
            },
        ),
    )
    assert report.main(["--", "unused"]) == 124
    result = report.json.loads(capsys.readouterr().out.splitlines()[0])
    assert result["verdict"] == "incomplete"
    assert result["capture_state"] == "timeout"
    assert result["tree_cleanup"] == "unverified"


@pytest.mark.skipif(__import__("sys").platform in {"win32", "darwin"}, reason="ACL checks pending")
def test_missing_eof_cannot_claim_complete(report, monkeypatch, tmp_path, capsys):
    import os
    import tempfile

    monkeypatch.setenv("CLUD_TOOL_OUTPUT_DIR", str(tmp_path))
    root = report.artifact_root()
    fd, name = tempfile.mkstemp(prefix="local-test-", suffix=".log", dir=root)
    os.close(fd)
    monkeypatch.setattr(
        report,
        "run_command",
        lambda *_: _capture(
            report,
            {
                "artifact": name,
                "state": "complete",
                "exit_code": 0,
                "bytes": 0,
                "pipe_eof": False,
                "child_exited": True,
            },
        ),
    )
    assert report.main(["--", "unused"]) == 1
    assert "complete safe report" in capsys.readouterr().err


def test_individual_pass_is_not_proof_of_suite_success(report):
    raw = b"test x ... ok\nFAIL test_y\n"
    data = report.json.loads(report.summarize(io.BytesIO(raw), exit_code=0))
    assert data["verdict"] != "passed"
    assert any("FAIL test_y" in item for item in data["diagnostics"])


def test_individual_pass_without_summary_is_unknown(report):
    data = report.json.loads(report.summarize(io.BytesIO(b"test x ... ok\n"), exit_code=0))
    assert data["verdict"] == "unknown"


def test_contradictory_summary_does_not_claim_success(report):
    raw = b"=== 1 passed, 1 failed in 0.1s ===\n"
    data = report.json.loads(report.summarize(io.BytesIO(raw), exit_code=0))
    assert data["verdict"] == "anomalous"
    assert "1 failed" in data["diagnostics"][0]


def test_pass_chatter_does_not_diagnose_a_failure(report):
    raw = b"test x ... ok\nopaque crash\n"
    data = report.json.loads(report.summarize(io.BytesIO(raw), exit_code=1))
    assert data["verdict"] == "failed"
    assert data["diagnostic_state"] == "unknown"


@pytest.mark.skipif(__import__("sys").platform in {"win32", "darwin"}, reason="ACL checks pending")
def test_sigkill_is_preserved_by_tool_entrypoint(monkeypatch, tmp_path):
    import os
    import signal
    import sys

    from running_process import RunningProcess

    monkeypatch.setenv("CLUD_TOOL_OUTPUT_DIR", str(tmp_path))
    result = RunningProcess.run(
        [
            sys.executable,
            str(TOOL),
            "--",
            sys.executable,
            "-c",
            "import os, signal; os.kill(os.getpid(), signal.SIGKILL)",
        ],
        capture_output=True,
        encoding="utf-8",
        errors="replace",
        env=os.environ.copy(),
    )
    assert result.returncode == -signal.SIGKILL


@pytest.mark.skipif(__import__("sys").platform in {"win32", "darwin"}, reason="ACL checks pending")
def test_real_unittest_subtests_group_failures(report, monkeypatch, tmp_path, capsys):
    import json
    import shlex
    import sys

    monkeypatch.setenv("CLUD_TOOL_OUTPUT_DIR", str(tmp_path))
    program = """import unittest
class Example(unittest.TestCase):
    def test_cases(self):
        for i in range(300):
            with self.subTest(i=i):
                self.assertEqual(i, -1, 'actionable assertion')
unittest.main()
"""
    assert report.main(["--", sys.executable, "-c", program]) == 1
    output = capsys.readouterr().out
    lines = output.splitlines()
    data = json.loads(lines[0])
    artifact = Path(shlex.split(lines[1].removeprefix("artifact: "))[0])
    assert data["verdict"] == "failed"
    assert any(group["count"] == 300 for group in data["failure_groups"])
    assert any("AssertionError" in line for line in data["diagnostics"])
    assert len(output.encode()) * 10 < artifact.stat().st_size


def test_truncated_success_output_is_not_reported_as_passed(report):
    raw = b"x" * 9000 + b"\ntest result: ok. 1 passed\n"
    result = report.json.loads(report.summarize(io.BytesIO(raw), exit_code=0))
    assert result["verdict"] == "unknown"
    assert result["input_truncated"] is True
    assert result["diagnostic_state"] == "unknown"


@pytest.mark.skipif(__import__("sys").platform in {"win32", "darwin"}, reason="ACL checks pending")
def test_small_budget_with_long_path_preserves_failure(report, monkeypatch, tmp_path, capsys):
    import json
    import sys

    # Root plus the tool's private directory remains under the native 200-byte cap.
    base = tmp_path / ("x" * max(1, 165 - len(str(tmp_path))))
    monkeypatch.setenv("CLUD_TOOL_OUTPUT_DIR", str(base))
    status = report.main(["--limit", "512", "--", sys.executable, "-c", "import sys; sys.exit(7)"])
    output = capsys.readouterr().out
    result = json.loads(output.splitlines()[0])
    assert status == 7
    assert result["verdict"] == "failed"
    assert "artifact: " in output
    assert len(output.encode()) <= 512


@pytest.mark.skipif(__import__("sys").platform in {"win32", "darwin"}, reason="ACL checks pending")
def test_small_budget_with_many_diagnostics_keeps_result(report, monkeypatch, tmp_path, capsys):
    import json
    import sys

    monkeypatch.setenv("CLUD_TOOL_OUTPUT_DIR", str(tmp_path))
    body = "FAIL: test_" + "x" * 100 + "\nwarning: " + "w" * 100 + "\nerror: " + "e" * 100 + "\n"
    program = "import sys; sys.stderr.write(" + repr(body) + "); sys.exit(7)"
    status = report.main(["--limit", "512", "--", sys.executable, "-c", program])
    output = capsys.readouterr().out
    assert status == 7
    assert json.loads(output.splitlines()[0])["verdict"] == "failed"
    assert "artifact: " in output
    assert len(output.encode()) <= 512


def test_macos_fails_closed_before_command(report, monkeypatch, tmp_path, capsys):
    calls = []
    monkeypatch.setattr(report.sys, "platform", "darwin")
    monkeypatch.setenv("CLUD_TOOL_OUTPUT_DIR", str(tmp_path / "not-created"))
    monkeypatch.setattr(report, "run_command", lambda *_args: calls.append(True))
    assert report.main(["--", "irrelevant"]) == 1
    assert not calls
    assert "not-created" not in capsys.readouterr().err
    assert not (tmp_path / "not-created").exists()


@pytest.mark.skipif(__import__("sys").platform in {"win32", "darwin"}, reason="ACL checks pending")
def test_redirected_stdin_reaches_test_command(monkeypatch, tmp_path):
    import json
    import sys

    from running_process import RunningProcess

    monkeypatch.setenv("CLUD_TOOL_OUTPUT_DIR", str(tmp_path))
    program = (
        "import sys; data=sys.stdin.buffer.read(); "
        "sys.stdout.buffer.write(b'error: ' + data); sys.exit(7)"
    )
    result = RunningProcess.run(
        [sys.executable, str(TOOL), "--", sys.executable, "-c", program],
        input=b"redirected-input",
        capture_output=True,
        text=False,
        timeout=10,
    )
    assert result.returncode == 7
    summary = json.loads(result.stdout.splitlines()[0])
    assert any("redirected-input" in line for line in summary["diagnostics"])


def _capture(report, fields):
    return report.parse_capture(report.json.dumps({"schema_version": 1, **fields}).encode())


def _render(report, fields, limit):
    rendered = report.render_capture(_capture(report, fields), limit)
    return rendered.text, rendered.exit_status


@pytest.mark.parametrize(
    ("change", "message"),
    [
        ({"state": "napping"}, "unknown state"),
        ({"state": "artifact_read_error"}, "unknown state"),
        ({"evidence_state": "timeout"}, "unknown evidence state"),
        ({"exit_code": 256}, "invalid exit status"),
        ({"exit_code": True}, "invalid exit status"),
        ({"exit_code": None}, "incomplete completion metadata"),
        ({"pipe_eof": 1}, "incomplete completion metadata"),
    ],
)
def test_untrusted_capture_metadata_is_refused(report, tmp_path, change, message):
    fields = {
        "artifact": str(tmp_path / "a.log"),
        "state": "complete",
        "exit_code": 0,
        "pipe_eof": True,
        "child_exited": True,
    }
    with pytest.raises(ValueError, match=message):
        _render(report, {**fields, **change}, 8192)


@pytest.mark.parametrize("timeout", [None, 1, 86400])
def test_reporter_deadline_is_only_explicit(report, monkeypatch, tmp_path, timeout):
    from types import SimpleNamespace

    calls = []

    def run(argv, **kwargs):
        calls.append((argv, kwargs))
        return SimpleNamespace(returncode=0, stdout=b'{"schema_version":1}')

    monkeypatch.setattr(report.RunningProcess, "run", run)
    report.run_command(tmp_path, timeout, ["validation"])
    argv, kwargs = calls[0]
    assert kwargs.get("timeout") == (None if timeout is None else timeout + 30)
    assert ("--timeout-secs" in argv) == (timeout is not None)


def test_reporter_main_requests_no_default_deadline(report, monkeypatch, tmp_path):
    timeouts = []
    monkeypatch.setattr(report, "artifact_root", lambda: tmp_path)
    monkeypatch.setattr(report, "run_command", lambda _, timeout, command: timeouts.append(timeout))
    monkeypatch.setattr(report, "render_capture", lambda *_: report.Rendered("ok", 0))
    assert report.main(["--", "validation"]) == 0
    assert timeouts == [None]


@pytest.mark.parametrize("state", ["output_limit", "write_error"])
@pytest.mark.parametrize(("exit_code", "status"), [(0, 1), (7, 7), (-15, -15)])
@pytest.mark.parametrize("limit", [512, 8192])
def test_incomplete_evidence_preserves_observed_failure(
    report, monkeypatch, tmp_path, state, exit_code, status, limit
):
    import json

    artifact = tmp_path / "evidence.log"
    artifact.write_bytes(b"1 passed in 0.1s\n")
    monkeypatch.setattr(report, "open_artifact", lambda path: path.open("rb"))
    result = {
        "artifact": str(artifact),
        "state": state,
        "exit_code": exit_code,
        "bytes": artifact.stat().st_size,
        "pipe_eof": True,
        "child_exited": True,
        "termination_requested": None,
    }
    if IS_WINDOWS and exit_code < 0:
        with pytest.raises(ValueError, match="invalid exit status"):
            _render(report, result, limit)
        return
    text, actual = _render(report, result, limit)
    summary = json.loads(text.splitlines()[0])
    assert actual == status
    assert summary["verdict"] == "incomplete"
    assert summary["capture_state"] == state
    assert summary["exit_code"] == exit_code
    assert summary["input_truncated"] is True
    assert summary["termination_requested"] is False
    assert len(text.encode()) + 1 <= limit


@pytest.mark.parametrize("value", ["0", "-1", "86401", "invalid"])
def test_invalid_explicit_deadline_never_starts_command(report, monkeypatch, value):
    calls = []
    monkeypatch.setattr(report, "run_command", lambda *_: calls.append(True))
    assert report.main(["--timeout", value, "--", "validation"]) == 1
    assert not calls


@pytest.mark.skipif(__import__("sys").platform in {"win32", "darwin"}, reason="ACL checks pending")
@pytest.mark.parametrize("exit_code", [0, 7])
def test_default_tool_runner_reports_validation(monkeypatch, tmp_path, exit_code):
    import json
    import os
    import shlex
    import sys

    from running_process import RunningProcess

    binary = os.environ.get("CLUD_TEST_BINARY") or str(TOOL.parents[5] / "target/debug/clud")
    monkeypatch.setenv("CLUD_TOOL_OUTPUT_DIR", str(tmp_path))
    # Exercise tool dispatch and native capture using the test environment's
    # installed dependencies. A cold uv cache must not require the network.
    uv = tmp_path / "uv"
    uv.write_text(
        "#!/bin/sh\n"
        'test "$1 $2 $3" = "run --no-project --script" || exit 97\n'
        "shift 3\n"
        f'exec {shlex.quote(sys.executable)} "$@"\n',
        encoding="utf-8",
    )
    uv.chmod(0o700)
    monkeypatch.setenv("PATH", str(tmp_path), prepend=os.pathsep)
    result = RunningProcess.run(
        [
            binary,
            "tool",
            "run",
            "diagnostics/test_report.py",
            "--",
            "--",
            sys.executable,
            "-c",
            "import unittest; unittest.TextTestRunner().run("
            "unittest.TestSuite([unittest.FunctionTestCase(lambda: None)])); "
            f"raise SystemExit({exit_code})",
        ],
        capture_output=True,
        encoding="utf-8",
        errors="replace",
        timeout=30,
    )
    assert result.returncode == exit_code
    records = [line for line in result.stdout.splitlines() if line.startswith("{")]
    assert len(records) == 1
    summary = json.loads(records[0])
    assert summary["verdict"] == ("passed" if exit_code == 0 else "failed")
    assert summary["exit_code"] == exit_code


@pytest.mark.skipif(__import__("sys").platform in {"win32", "darwin"}, reason="ACL checks pending")
def test_native_no_deadline_can_be_cancelled(tmp_path):
    import os
    import sys

    import psutil
    from running_process import RunningProcess, TimeoutExpired

    binary = os.environ.get("CLUD_TEST_BINARY") or str(TOOL.parents[5] / "target/debug/clud")
    private = tmp_path / "capture"
    private.mkdir(mode=0o700)
    marker = tmp_path / "child.pid"
    program = (
        "import os, pathlib, threading; "
        f"pathlib.Path({str(marker)!r}).write_text(str(os.getpid())); "
        "threading.Event().wait(10)"
    )
    with pytest.raises(TimeoutExpired):
        RunningProcess.run(
            [
                binary,
                "test",
                "capture",
                "--output-dir",
                str(private),
                "--",
                sys.executable,
                "-c",
                program,
            ],
            capture_output=True,
            encoding="utf-8",
            errors="replace",
            timeout=1,
        )
    assert marker.exists(), "the cancellation must reach a running validation"
    pid = int(marker.read_text())
    try:
        child = psutil.Process(pid)
    except psutil.NoSuchProcess:
        return
    _, alive = psutil.wait_procs([child], timeout=2)
    assert not alive, "explicit cancellation left the owned validation running"


@pytest.mark.parametrize("state", ["write_error", "complete"])
@pytest.mark.parametrize(("exit_code", "status"), [(0, 1), (7, 7), (-15, -15)])
def test_unreadable_artifact_keeps_incomplete_reason_and_status(
    report, monkeypatch, state, exit_code, status
):
    def unavailable(_):
        raise OSError("injected storage failure")

    monkeypatch.setattr(report, "open_artifact", unavailable)
    result = {
        "artifact": "/tmp/local-test-unreadable.log",
        "state": state,
        "exit_code": exit_code,
        "pipe_eof": True,
        "child_exited": True,
    }
    if IS_WINDOWS and exit_code < 0:
        with pytest.raises(ValueError, match="invalid exit status"):
            _render(report, result, 512)
        return
    text, actual = _render(report, result, 512)
    summary = report.json.loads(text.splitlines()[0])
    assert actual == status
    assert summary["verdict"] == "incomplete"
    assert summary["capture_state"] == ("artifact_read_error" if state == "complete" else state)
    assert summary["exit_code"] == exit_code
    assert "artifact unavailable:" in text


@pytest.mark.parametrize("state", ["output_limit", "write_error", "artifact_metadata_error"])
@pytest.mark.parametrize("available", [True, False])
def test_tight_report_budget_preserves_status_with_quoted_path(
    report, monkeypatch, capsys, state, available
):
    import tempfile

    exit_code = 7 if IS_WINDOWS else -15
    root = Path("/tmp/" + "'" * 30 + "a" * 136)
    monkeypatch.setattr(report, "artifact_root", lambda: root)
    with tempfile.TemporaryFile() as stream:

        def open_evidence(_):
            if not available:
                raise OSError("injected unreadable artifact")
            return stream

        monkeypatch.setattr(report, "open_artifact", open_evidence)
        monkeypatch.setattr(
            report,
            "run_command",
            lambda *_: _capture(
                report,
                {
                    "artifact": str(root / "local-test-abcd1234.log"),
                    "state": state,
                    "exit_code": exit_code,
                    "bytes": 0,
                    "pipe_eof": True,
                    "child_exited": True,
                },
            ),
        )
        assert report.main(["--limit", "512", "--", "validation"]) == exit_code
    text = capsys.readouterr().out
    summary = report.json.loads(text.splitlines()[0])
    assert summary["verdict"] == "incomplete"
    assert summary["capture_state"] == state
    assert len(text.encode()) <= 512
