"""Unit tests for what `ci/run_bundle.py` leaves behind when a CI lane fails.

Issue #994: the Windows lane exited 1 with no `FAILED` line and no pytest
summary -- "the process died rather than a test failing" -- and the log said
only `Process completed with exit code 1`. A reader cannot tell a crash from a
hang from an ordinary failure, so every occurrence costs a fresh diagnosis.

An exit code carries more than that if it is read. Three records under the
uploaded `logs/*` back it up: the teed stdout log (#1168), pytest's JUnit XML,
and a flushed test-boundary journal that survives an abrupt pytest exit (#1178).
"""

from __future__ import annotations

import json
import os
import sys
from dataclasses import dataclass
from pathlib import Path

from ci import platforms as host_platform
from ci import run_bundle
from ci.bundle import BundleManifest
from ci.ci_types import EnvDict
from ci.run_bundle import (
    _pytest_ok,
    describe_pytest_exit,
    pytest_junit_path,
    pytest_log_path,
    pytest_progress_path,
    run_pytest,
    run_streamed,
)


def test_pytest_own_codes_are_named() -> None:
    """0-5 are pytest's; say which is which rather than echoing the number."""
    assert "all tests passed" in describe_pytest_exit(0)
    assert "abrupt exit" in describe_pytest_exit(1)
    assert "interrupted" in describe_pytest_exit(2)
    assert "internal error" in describe_pytest_exit(3)
    assert "usage error" in describe_pytest_exit(4)
    assert "no tests collected" in describe_pytest_exit(5)


def test_a_posix_signal_is_reported_as_a_crash() -> None:
    """A negative return is a signal, and the missing summary is then expected.

    This is the distinction #994 asks for: a segfault and a failed assertion
    both surface as a non-zero exit, and only one of them means the absent
    summary is a clue worth chasing."""
    described = describe_pytest_exit(-11)
    assert "SIGSEGV" in described
    assert "crashed" in described

    # Named from a fixed table, not the host's `signal.Signals`: Windows has
    # no SIGKILL, so reading a Linux lane's log there would otherwise render
    # the most common CI kill as a bare "signal 9". Caught by the Windows
    # lane doing exactly that.
    assert "SIGKILL" in describe_pytest_exit(-9)
    assert "SIGTERM" in describe_pytest_exit(-15)


def test_a_windows_ntstatus_is_reported_as_a_crash() -> None:
    """Windows reports a crash as a large unsigned code, not a signal.

    A POSIX-shaped `returncode < 0` check sees nothing wrong with
    0xC0000005, which is exactly the platform the issue was filed about."""
    described = describe_pytest_exit(0xC0000005)
    assert "EXCEPTION_ACCESS_VIOLATION" in described
    assert "not a test result" in described

    assert "STATUS_HEAP_CORRUPTION" in describe_pytest_exit(0xC0000374)


def test_an_undocumented_code_says_it_did_not_come_from_pytest() -> None:
    """The most useful thing to say about exit 7 is that pytest cannot produce
    it, so the cause is upstream of pytest's own decision-making."""
    described = describe_pytest_exit(7)
    assert "not one of pytest's documented codes" in described


def test_success_codes_are_unchanged() -> None:
    """The diagnosis is reporting only; it must not redefine success.

    `5` (no tests collected) stays OK because a lane that selects an empty
    marker set is not a failure -- that predates this change and is relied on."""
    assert _pytest_ok(0)
    assert _pytest_ok(5)
    assert not _pytest_ok(1)
    assert not _pytest_ok(-11)


def test_run_streamed_tees_output_to_the_log_as_it_arrives(tmp_path: Path, capsys) -> None:
    """#1168: the cancelled job's step log was empty, so the tee is the record.

    Both streams land in the file (each in its own order -- running-process
    reads them on separate threads, so cross-stream order is not pinned), the
    file is flushed per line so a process killed later still leaves the
    earlier lines, the echo still reaches the step log, and the exit code is
    the child's."""
    log = tmp_path / "nested" / "pytest-unit.log"
    script = (
        "import sys; print('collected 3 items'); "
        "print('E   AssertionError', file=sys.stderr); print('1 failed'); sys.exit(1)"
    )
    rc = run_streamed([sys.executable, "-c", script], {}, log)
    assert rc == 1
    body = log.read_text(encoding="utf-8")
    lines = body.splitlines()
    assert "collected 3 items" in lines
    assert "E   AssertionError" in lines
    assert "1 failed" in lines
    assert lines.index("collected 3 items") < lines.index("1 failed")
    assert len(lines) == 3, body
    assert "collected 3 items" in capsys.readouterr().out


def test_run_streamed_forces_an_unbuffered_child(tmp_path: Path) -> None:
    """A wedged pytest with a block-buffered stdout tees nothing useful;
    the child must be unbuffered so each `-v` line reaches the file."""
    log = tmp_path / "pytest.log"
    rc = run_streamed(
        [sys.executable, "-c", "import os; print(os.environ.get('PYTHONUNBUFFERED'))"], {}, log
    )
    assert rc == 0
    assert log.read_text(encoding="utf-8") == "1\n"


def test_pytest_log_path_is_under_the_uploaded_logs_dir() -> None:
    """`_run-tests.yml` uploads `logs/*`; the tee has to land there."""
    assert pytest_log_path("integration").parent.name == "logs"
    assert pytest_log_path("unit").name == "pytest-unit.log"


def test_pytest_junit_path_is_under_the_uploaded_logs_dir() -> None:
    """#1178: `_run-tests.yml` already uploads `logs/*`, so a pytest-written
    junit report needs no workflow change to reach the artifact."""
    assert pytest_junit_path("integration").parent.name == "logs"
    assert pytest_junit_path("unit").name == "pytest-unit.xml"


@dataclass(frozen=True)
class _StreamedCall:
    argv: list[str]
    env: EnvDict
    log_path: Path


def test_run_pytest_records_junit_and_progress(monkeypatch) -> None:
    """Ordinary failures get JUnit; abrupt exits leave the progress journal.

    The flags precede caller extras so a caller can override the JUnit options.
    """
    captured: list[_StreamedCall] = []

    def fake(argv: list[str], env: dict[str, str], log_path: Path) -> int:
        captured.append(_StreamedCall(list(argv), EnvDict(env), log_path))
        return 0

    monkeypatch.setattr(run_bundle, "run_streamed", fake)

    env = {"CLUD_INTEGRATION_TESTS": "1"}
    assert run_pytest("integration", env, ["-v"], suite="integration") == 0
    call = captured[0]
    argv, passed_env, log_path = call.argv, call.env, call.log_path

    junit_flag = f"--junitxml={pytest_junit_path('integration')}"
    assert junit_flag in argv
    assert argv[argv.index("-p") + 1] == "ci.pytest_progress"
    assert argv[argv.index("-o") + 1] == "junit_logging=all"

    assert argv.index(junit_flag) < argv.index("-v")
    assert argv.index("-o") < argv.index("-v")
    assert argv.index("--durations=25") < argv.index("-v")

    assert argv[:5] == [sys.executable, "-m", "pytest", "-m", "integration"]
    assert log_path == pytest_log_path("integration")
    assert passed_env == {
        **env,
        "CLUD_PYTEST_PROGRESS_LOG": str(pytest_progress_path("integration")),
    }


def test_abrupt_pytest_exit_leaves_the_active_test_in_progress_log(
    tmp_path: Path, monkeypatch
) -> None:
    """An os._exit during a test leaves no pytest summary or JUnit sessionfinish.

    The uploaded progress record must still identify the test that was active.
    """
    monkeypatch.setattr(run_bundle, "LOG_DIR", tmp_path / "logs")
    victim = tmp_path / "test_abrupt_exit.py"
    victim.write_text(
        "import os\n\ndef test_abrupt_exit():\n    os._exit(1)\n",
        encoding="utf-8",
    )

    # This child exercises only our explicit plugin. Autoloading unrelated
    # plugins can fail during Windows runner teardown before the test starts.
    assert (
        run_pytest(
            "not integration",
            {"PYTEST_DISABLE_PLUGIN_AUTOLOAD": "1"},
            ["-v", f"--confcutdir={tmp_path}", str(victim)],
            suite="unit",
        )
        == 1
    )
    entries = [
        json.loads(line)
        for line in pytest_progress_path("unit").read_text(encoding="utf-8").splitlines()
    ]
    assert [entry["event"] for entry in entries] == ["start"]
    # pytest may omit the external temp file's path from a Windows node ID;
    # the test function remains the stable active-test identifier.
    assert entries[0]["nodeid"].endswith("::test_abrupt_exit")
    assert "short test summary info" not in pytest_log_path("unit").read_text(encoding="utf-8")


def test_progress_journal_survives_the_repo_conftest_scrub(tmp_path: Path, monkeypatch) -> None:
    """#1625: `tests/conftest.py` scrubs `CLUD_*` from `os.environ` at import.

    The journal must still be written by the pytest session itself, while the
    tests, and every child process they spawn (children inherit `os.environ`),
    must not see the variable. `-p tests.conftest` loads the repo conftest,
    scrub included, for a test file that lives outside `tests/`.
    """
    monkeypatch.setattr(run_bundle, "LOG_DIR", tmp_path / "logs")
    victim = tmp_path / "test_scrubbed_child_env.py"
    victim.write_text(
        "import os\n\n"
        "def test_child_env_is_scrubbed():\n"
        "    assert 'CLUD_PYTEST_PROGRESS_LOG' not in os.environ\n",
        encoding="utf-8",
    )

    # `run_pytest` replaces the child environment wholesale, and the repo
    # conftest spawns `git` at session start. Without the parent's PATH and
    # SYSTEMROOT, Windows cannot find it ("program not found", #1654).
    assert (
        run_pytest(
            "not integration",
            {**os.environ, "PYTEST_DISABLE_PLUGIN_AUTOLOAD": "1"},
            ["-v", "-p", "tests.conftest", f"--confcutdir={tmp_path}", str(victim)],
            suite="unit",
        )
        == 0
    )
    journal = pytest_progress_path("unit")
    assert journal.is_file(), "the repo conftest scrub swallowed the journal path (#1625)"
    entries = [json.loads(line) for line in journal.read_text(encoding="utf-8").splitlines()]
    assert [entry["event"] for entry in entries] == ["start", "finish"]
    assert all(entry["nodeid"].endswith("::test_child_env_is_scrubbed") for entry in entries)


def test_required_harness_rejects_empty_and_wholly_skipped_results(tmp_path: Path) -> None:
    report = tmp_path / "harness.xml"
    assert not run_bundle.required_harness_result(5, report)
    assert not run_bundle.required_harness_result(0, report)
    for content in [
        "invalid XML",
        "<testsuites/>",
        "<testsuite><testcase><skipped/></testcase></testsuite>",
    ]:
        report.write_text(content, encoding="utf-8")
        assert not run_bundle.required_harness_result(0, report)
    report.write_text("<testsuite><testcase/><testcase><skipped/></testcase></testsuite>")
    assert run_bundle.required_harness_result(0, report)
    assert not run_bundle.required_harness_result(1, report)
    assert run_bundle.report_pytest_exit(5), "optional empty shards retain their contract"


def test_ci_marker_selects_real_harness_tests_without_running_them() -> None:
    from tests.process import run as run_process

    result = run_process(
        [
            sys.executable,
            "-m",
            "pytest",
            "--collect-only",
            "-q",
            "-m",
            "real_claude",
            "tests/harness/test_smoke.py",
            "tests/test_run_bundle_exit.py",
        ],
        cwd=Path(__file__).resolve().parents[1],
        capture_output=True,
        timeout=30,
        check=False,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    output = result.stdout.decode()
    assert "test_scripted_bash_call_runs_and_is_recorded" in output
    assert "test_command_guard_denies_are_visible_to_the_script" in output
    assert "test_success_codes_are_unchanged" not in output


_MANIFEST: BundleManifest = {
    "target": "x86_64-unknown-linux-gnu",
    "profile": "dev",
    "profile_dir": "debug",
    "sha": "0" * 40,
    "binaries": [],
    "harnesses": [],
    "wheels": [],
}


def _make_fake_harness(path: Path, body: str) -> Path:
    """Create a runnable script that mimics a Rust libtest harness."""
    if host_platform.is_windows():
        script = path.parent.parent / f"{path.name}.py"
        script.write_text(body, encoding="utf-8")
        wrapper = path.with_suffix(".cmd")
        wrapper.write_text(f'@"{sys.executable}" "{script}" %*\n', encoding="utf-8")
        return wrapper
    path.write_text(f"#!{sys.executable}\n{body}", encoding="utf-8")
    path.chmod(0o755)
    return path


def test_run_harnesses_names_failed_tests_despite_interleaved_fixture_output(
    tmp_path: Path, monkeypatch, capsys
) -> None:
    """#3195: interleaved fixture-child output and missing summary must not hide failed tests."""
    monkeypatch.setattr(run_bundle, "LOG_DIR", tmp_path / "logs")
    bundle = tmp_path / "bundle"
    tests_dir = bundle / "tests"
    tests_dir.mkdir(parents=True)
    harness = _make_fake_harness(
        tests_dir / "clud-fake1234",
        (
            "import sys\n"
            "print('running 3 tests')\n"
            "print('test alpha::passes ... ok')\n"
            "print('test daemon::gc_service::a_real_tick ... FAILED')\n"
            "print('running 1 test')\n"
            "print('test tool_run::buffered_progress_fixture_child ... ok')\n"
            "print('test result: ok. 1 passed; 0 failed; 6559 filtered out')\n"
            "print('test beta::also_fails ... FAILED')\n"
            "sys.exit(101)\n"
        ),
    )

    rc = run_bundle.run_harnesses(bundle, _MANIFEST, os.environ.copy())
    assert rc == 1
    captured = capsys.readouterr()
    assert "daemon::gc_service::a_real_tick" in captured.err
    assert "beta::also_fails" in captured.err
    assert "buffered_progress_fixture_child" not in captured.err
    log_path = run_bundle.rust_harness_log_path(harness.name)
    assert log_path.is_file()
    log_text = log_path.read_text(encoding="utf-8")
    assert "daemon::gc_service::a_real_tick ... FAILED" in log_text


def test_run_harnesses_reports_log_and_exit_when_no_failed_line_was_printed(
    tmp_path: Path, monkeypatch, capsys
) -> None:
    """#3195: an abrupt harness exit with no FAILED line still names the harness, exit, and log."""
    monkeypatch.setattr(run_bundle, "LOG_DIR", tmp_path / "logs")
    bundle = tmp_path / "bundle"
    tests_dir = bundle / "tests"
    tests_dir.mkdir(parents=True)
    harness = _make_fake_harness(
        tests_dir / "clud-crash9999",
        "import sys\nprint('running 1 test')\nsys.exit(42)\n",
    )

    rc = run_bundle.run_harnesses(bundle, _MANIFEST, os.environ.copy())
    assert rc == 1
    captured = capsys.readouterr()
    assert harness.name in captured.err
    assert "42" in captured.err
    log_path = run_bundle.rust_harness_log_path(harness.name)
    assert log_path.is_file()
    assert log_path.name in captured.err


def test_run_harnesses_passes_quiet_flag_to_libtest(tmp_path: Path, monkeypatch) -> None:
    """CMP-06 (#3602): pass `--quiet` to Rust libtest harnesses to cut CI log volume."""
    monkeypatch.setattr(run_bundle, "LOG_DIR", tmp_path / "logs")
    bundle = tmp_path / "bundle"
    tests_dir = bundle / "tests"
    tests_dir.mkdir(parents=True)
    args_file = tmp_path / "argv.json"
    _make_fake_harness(
        tests_dir / "clud-quiet1234",
        (
            "import json, sys\n"
            f"open({str(args_file)!r}, 'w').write(json.dumps(sys.argv[1:]))\n"
            "print('test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out')\n"
        ),
    )

    rc = run_bundle.run_harnesses(bundle, _MANIFEST, os.environ.copy())
    assert rc == 0
    assert "--quiet" in json.loads(args_file.read_text(encoding="utf-8"))


def test_run_pytest_scales_timeout_and_faulthandler_with_timeout_scale(monkeypatch) -> None:
    """CLUD_TEST_TIMEOUT_SCALE>1 must scale pytest-timeout and faulthandler_timeout too."""
    captured: list[list[str]] = []

    def fake(argv: list[str], env: dict[str, str], log_path: Path) -> int:
        captured.append(list(argv))
        return 0

    monkeypatch.setattr(run_bundle, "run_streamed", fake)

    run_pytest("integration", {"CLUD_TEST_TIMEOUT_SCALE": "6"}, ["-v"], suite="integration")
    argv6 = captured[-1]
    assert argv6[argv6.index("--timeout") + 1] == "540"
    assert "faulthandler_timeout=480" in argv6
    assert argv6.index("--timeout") < argv6.index("-v")

    run_pytest("integration", {"CLUD_TEST_TIMEOUT_SCALE": "3"}, ["-v"], suite="integration")
    argv3 = captured[-1]
    assert argv3[argv3.index("--timeout") + 1] == "270"
    assert "faulthandler_timeout=240" in argv3

    run_pytest("integration", {"CLUD_TEST_TIMEOUT_SCALE": "1"}, ["-v"], suite="integration")
    argv1 = captured[-1]
    assert "--timeout" not in argv1
    assert not any(arg.startswith("faulthandler_timeout=") for arg in argv1)


def test_run_pytest_skips_timeout_flag_when_plugin_autoload_disabled(monkeypatch) -> None:
    """PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 disables pytest-timeout, so --timeout must be omitted."""
    captured: list[list[str]] = []

    def fake(argv: list[str], env: dict[str, str], log_path: Path) -> int:
        captured.append(list(argv))
        return 0

    monkeypatch.setattr(run_bundle, "run_streamed", fake)

    run_pytest(
        "not integration",
        {"CLUD_TEST_TIMEOUT_SCALE": "6", "PYTEST_DISABLE_PLUGIN_AUTOLOAD": "1"},
        ["-v"],
        suite="unit",
    )
    argv = captured[-1]
    assert "--timeout" not in argv


def test_run_bundle_base_timeouts_match_pyproject() -> None:
    """Keep ci/run_bundle.py base timeout constants in lockstep with pyproject.toml."""
    import tomllib

    pyproject = Path(__file__).resolve().parents[1] / "pyproject.toml"
    ini = tomllib.loads(pyproject.read_text(encoding="utf-8"))["tool"]["pytest"]["ini_options"]
    assert run_bundle.BASE_PYTEST_TIMEOUT_SECS == ini["timeout"]
    assert run_bundle.BASE_FAULTHANDLER_TIMEOUT_SECS == ini["faulthandler_timeout"]


def test_pytest_xdist_args_defaults_by_platform(monkeypatch) -> None:
    """Linux caps default workers at 8; non-Linux caps at 4; 1 CPU stays serial."""
    monkeypatch.setattr(run_bundle.importlib.util, "find_spec", lambda name: object())

    monkeypatch.setattr(run_bundle.host_platform, "is_linux", lambda: True)
    monkeypatch.setattr(run_bundle, "_available_cpus", lambda: 64)
    assert run_bundle.pytest_xdist_args({}, []) == [
        "-n",
        "8",
        "--dist",
        ("loadgroup" if host_platform.is_windows() else "worksteal"),
    ]

    monkeypatch.setattr(run_bundle, "_available_cpus", lambda: 4)
    assert run_bundle.pytest_xdist_args({}, []) == [
        "-n",
        "4",
        "--dist",
        ("loadgroup" if host_platform.is_windows() else "worksteal"),
    ]

    monkeypatch.setattr(run_bundle, "_available_cpus", lambda: 1)
    assert run_bundle.pytest_xdist_args({}, []) == []

    monkeypatch.setattr(run_bundle.host_platform, "is_linux", lambda: False)
    monkeypatch.setattr(run_bundle, "_available_cpus", lambda: 16)
    assert run_bundle.pytest_xdist_args({}, []) == [
        "-n",
        "4",
        "--dist",
        ("loadgroup" if host_platform.is_windows() else "worksteal"),
    ]

    monkeypatch.setattr(run_bundle, "_available_cpus", lambda: 2)
    assert run_bundle.pytest_xdist_args({}, []) == [
        "-n",
        "2",
        "--dist",
        ("loadgroup" if host_platform.is_windows() else "worksteal"),
    ]

    monkeypatch.setattr(run_bundle, "_available_cpus", lambda: 1)
    assert run_bundle.pytest_xdist_args({}, []) == []


def test_pytest_xdist_args_honors_workers_env_override(monkeypatch) -> None:
    """CLUD_PYTEST_WORKERS overrides defaults (disable, auto, N, or invalid fallback)."""
    monkeypatch.setattr(run_bundle.importlib.util, "find_spec", lambda name: object())
    monkeypatch.setattr(run_bundle.host_platform, "is_linux", lambda: True)
    monkeypatch.setattr(run_bundle, "_available_cpus", lambda: 16)

    for disabled in ("0", "1", "off", "OFF", "false", "no", "none", " 0 "):
        assert run_bundle.pytest_xdist_args({"CLUD_PYTEST_WORKERS": disabled}, []) == []

    assert run_bundle.pytest_xdist_args({"CLUD_PYTEST_WORKERS": "auto"}, []) == [
        "-n",
        "auto",
        "--dist",
        ("loadgroup" if host_platform.is_windows() else "worksteal"),
    ]
    assert run_bundle.pytest_xdist_args({"CLUD_PYTEST_WORKERS": "6"}, []) == [
        "-n",
        "6",
        "--dist",
        ("loadgroup" if host_platform.is_windows() else "worksteal"),
    ]
    # Invalid values fall back to the platform default.
    for invalid in ("bogus", "-2", ""):
        assert run_bundle.pytest_xdist_args({"CLUD_PYTEST_WORKERS": invalid}, []) == [
            "-n",
            "8",
            "--dist",
            ("loadgroup" if host_platform.is_windows() else "worksteal"),
        ]


def test_pytest_xdist_args_respects_opt_outs_and_caller_flags(monkeypatch) -> None:
    """Skip xdist when plugin autoload is off, xdist is absent, or caller passes -n."""
    monkeypatch.setattr(run_bundle.host_platform, "is_linux", lambda: True)
    monkeypatch.setattr(run_bundle, "_available_cpus", lambda: 8)
    monkeypatch.setattr(run_bundle.importlib.util, "find_spec", lambda name: object())

    assert run_bundle.pytest_xdist_args({"PYTEST_DISABLE_PLUGIN_AUTOLOAD": "1"}, []) == []

    for extra in (
        ["-n", "2"],
        ["-n2"],
        ["-nauto"],
        ["--numprocesses", "3"],
        ["--numprocesses=0"],
    ):
        assert run_bundle.pytest_xdist_args({}, extra) == []

    monkeypatch.setattr(run_bundle.importlib.util, "find_spec", lambda name: None)
    assert run_bundle.pytest_xdist_args({}, []) == []


def test_windows_integration_defaults_to_one_process(monkeypatch) -> None:
    monkeypatch.setattr(run_bundle.importlib.util, "find_spec", lambda name: object())
    monkeypatch.setattr(host_platform, "is_windows", lambda: True)
    monkeypatch.setattr(run_bundle, "_available_cpus", lambda: 8)
    assert run_bundle.pytest_xdist_args({}, serial_on_windows=True) == []
    assert run_bundle.pytest_xdist_args({})[-1] == "loadgroup"
    assert run_bundle.pytest_xdist_args({"CLUD_PYTEST_WORKERS": "2"}, serial_on_windows=True) == [
        "-n",
        "2",
        "--dist",
        "loadgroup",
    ]


def test_run_pytest_places_xdist_args_after_durations_and_before_extra(monkeypatch) -> None:
    """run_pytest injects xdist args after --durations=25 and before caller extras."""
    captured: list[list[str]] = []

    def fake(argv: list[str], env: dict[str, str], log_path: Path) -> int:
        captured.append(list(argv))
        return 0

    monkeypatch.setattr(run_bundle, "run_streamed", fake)
    monkeypatch.setattr(run_bundle.importlib.util, "find_spec", lambda name: object())

    run_pytest("not integration", {"CLUD_PYTEST_WORKERS": "4"}, ["-v"], suite="unit")
    argv = captured[-1]
    assert argv[:5] == [sys.executable, "-m", "pytest", "-m", "not integration"]
    assert argv[argv.index("-n") + 1] == "4"
    assert argv[argv.index("--dist") + 1] == (
        "loadgroup" if host_platform.is_windows() else "worksteal"
    )
    assert argv.index("--durations=25") < argv.index("-n") < argv.index("-v")

    run_pytest("not integration", {"CLUD_PYTEST_WORKERS": "4"}, ["-n", "2", "-v"], suite="unit")
    argv_override = captured[-1]
    assert argv_override.count("-n") == 1
    assert argv_override[argv_override.index("-n") + 1] == "2"


def test_progress_journal_under_xdist_records_once_and_catches_worker_crash(
    tmp_path: Path, monkeypatch
) -> None:
    """#3565: controller-only progress journal avoids duplicates and tracks worker crashes."""
    from src.clud import _env as clud_env

    monkeypatch.setattr(run_bundle, "LOG_DIR", tmp_path / "logs")

    # On Windows the fixture can be on a different drive from pytest's root.
    # Keep both workers from collecting ancestors in the shared temp directory
    # where unrelated files can disappear between scandir and lstat.
    worker_args = ["-n", "2", "--dist", "worksteal", "-o", "addopts=", f"--confcutdir={tmp_path}"]
    passing = tmp_path / "test_xdist_pass.py"
    passing.write_text(
        "def test_one():\n    assert True\n\n"
        "def test_two():\n    assert True\n\n"
        "def test_three():\n    assert True\n",
        encoding="utf-8",
    )
    assert (
        run_pytest(
            "not integration",
            clud_env.snapshot(),
            [*worker_args, str(passing)],
            suite="unit",
        )
        == 0
    )
    entries = [
        json.loads(line)
        for line in pytest_progress_path("unit").read_text(encoding="utf-8").splitlines()
    ]
    by_test: dict[str, list[str]] = {}
    for entry in entries:
        short = entry["nodeid"].split("::", 1)[-1]
        by_test.setdefault(short, []).append(entry["event"])
    assert by_test == {
        "test_one": ["start", "finish"],
        "test_two": ["start", "finish"],
        "test_three": ["start", "finish"],
    }

    crashing = tmp_path / "test_xdist_crash.py"
    crashing.write_text(
        "import os\n\ndef test_worker_abrupt_exit():\n    os._exit(1)\n",
        encoding="utf-8",
    )
    assert (
        run_pytest(
            "not integration",
            clud_env.snapshot(),
            [*worker_args, str(crashing)],
            suite="crash",
        )
        != 0
    )
    crash_entries = [
        json.loads(line)
        for line in pytest_progress_path("crash").read_text(encoding="utf-8").splitlines()
    ]
    starts = [
        e
        for e in crash_entries
        if e["event"] == "start" and e["nodeid"].endswith("::test_worker_abrupt_exit")
    ]
    finishes = [
        e
        for e in crash_entries
        if e["event"] == "finish" and e["nodeid"].endswith("::test_worker_abrupt_exit")
    ]
    assert len(starts) == 1
    assert finishes == []
