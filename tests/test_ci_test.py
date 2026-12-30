"""Tests for CI test-suite selection."""

from __future__ import annotations

from pathlib import Path

from ci import env as ci_env
from ci import platforms as host_platform
from ci import test as ci_test


def test_select_suites_defaults_to_unit_only() -> None:
    assert ci_test._select_suites([]) == ci_test.SuiteSelection(True, False, [])


def test_select_suites_integration_is_integration_only() -> None:
    assert ci_test._select_suites(["--integration", "-k", "daemon"]) == ci_test.SuiteSelection(
        False,
        True,
        ["-k", "daemon"],
    )


def test_select_suites_full_runs_unit_and_integration() -> None:
    assert ci_test._select_suites(["--full", "-x"]) == ci_test.SuiteSelection(True, True, ["-x"])


def test_select_suites_strips_the_installed_clud_flag() -> None:
    # It is ours, not pytest's — leaking it through would make pytest choke.
    assert ci_test._select_suites(["--integration", "--use-installed-clud", "-x"]) == (
        ci_test.SuiteSelection(
            False,
            True,
            ["-x"],
        )
    )


def test_integration_alone_builds_from_source() -> None:
    """Issue #726: the regression this guards.

    `--integration` used to imply "run the installed wheel", which silently
    excluded working-tree changes from the run while still reporting pass/fail.
    """
    assert not ci_test._use_installed_clud(["--integration"])
    assert not ci_test._use_installed_clud(["--full"])
    assert not ci_test._use_installed_clud([])


def test_the_installed_wheel_is_opt_in() -> None:
    assert ci_test._use_installed_clud(["--integration", "--use-installed-clud"])
    assert ci_test._use_installed_clud(["--use-installed-clud"])


def test_test_process_env_is_marked_without_mutating_the_source() -> None:
    source = {"EXISTING": "value"}
    marked = ci_test._marked_test_env(source)

    assert source == {"EXISTING": "value"}
    assert marked == {"EXISTING": "value", "CLUD_INTEGRATION_TESTS": "1"}


def test_prepare_pytest_binaries_reuses_installed_clud(monkeypatch, tmp_path) -> None:
    target_dir = tmp_path / "target" / "debug"
    target_dir.mkdir(parents=True)
    mock_agent = target_dir / ci_test._binary_name("mock-agent")
    mock_agent.write_text("", encoding="utf-8")
    installed_clud = tmp_path / ci_test._binary_name("clud")
    installed_clud.write_text("", encoding="utf-8")
    captured: list[list[str]] = []

    def fake_installed_script(name: str):
        return {"clud": installed_clud}.get(name)

    monkeypatch.setattr(ci_test, "_installed_script", fake_installed_script)
    monkeypatch.setattr(ci_test, "ROOT", tmp_path)
    # Routing is `test_ci_env.py`'s subject, not this test's: pin soldr off so
    # the argv does not depend on what the host PATH happens to hold (the
    # exec runners plant a decoy `soldr` that fails on invocation).
    monkeypatch.setattr(ci_env, "soldr_path", lambda env=None: None)

    def fake_run(cmd: list[str], *, env=None) -> int:
        captured.append(cmd)
        return 0

    monkeypatch.setattr(ci_test, "run", fake_run)

    env = ci_test._prepare_pytest_binaries({}, prefer_installed_clud=True)

    assert env is not None
    assert env["CLUD_TEST_BINARY"] == str(installed_clud)
    # #1551: `clud-block-bad-cmd` is an alias of `clud`, linked beside it.
    guard = Path(env["CLUD_TEST_BLOCK_BAD_CMD_BINARY"])
    assert (
        guard.resolve()
        == installed_clud.with_name(ci_test._binary_name("clud-block-bad-cmd")).resolve()
    )
    assert guard.samefile(installed_clud)
    assert env["CLUD_TEST_MOCK_AGENT_BINARY"] == str(mock_agent)
    assert captured == [["cargo", "build", "-p", "mock-agent"]]


def test_prepare_pytest_binaries_builds_clud_without_installed_script(
    monkeypatch,
    tmp_path,
) -> None:
    target_dir = tmp_path / "target" / "debug"
    target_dir.mkdir(parents=True)
    clud = target_dir / ci_test._binary_name("clud")
    mock_agent = target_dir / ci_test._binary_name("mock-agent")
    clud.write_text("", encoding="utf-8")
    mock_agent.write_text("", encoding="utf-8")
    captured: list[list[str]] = []

    monkeypatch.setattr(ci_test, "_installed_script", lambda name: None)
    monkeypatch.setattr(ci_test, "ROOT", tmp_path)
    monkeypatch.setattr(ci_env, "soldr_path", lambda env=None: None)

    def fake_run(cmd: list[str], *, env=None) -> int:
        captured.append(cmd)
        return 0

    monkeypatch.setattr(ci_test, "run", fake_run)

    env = ci_test._prepare_pytest_binaries({}, prefer_installed_clud=True)

    assert env is not None
    assert env["CLUD_TEST_BINARY"] == str(clud)
    guard = Path(env["CLUD_TEST_BLOCK_BAD_CMD_BINARY"])
    assert guard.parent.resolve() == target_dir.resolve()
    assert guard.name == ci_test._binary_name("clud-block-bad-cmd")
    assert guard.samefile(clud)
    assert env["CLUD_TEST_MOCK_AGENT_BINARY"] == str(mock_agent)
    assert captured == [["cargo", "build", "-p", "clud", "-p", "mock-agent", "-p", "daemon-stub"]]


def test_run_host_tier_passes_xdist_args_before_caller_args(monkeypatch) -> None:
    """Tier 0 pytest uses shared pytest_xdist_args and lets caller flags override."""
    captured: list[list[str]] = []

    monkeypatch.setattr(ci_test, "_cargo", lambda sub, env=None: ["cargo", *sub])
    monkeypatch.setattr(ci_test.tracked_files, "snapshot", lambda root: None)
    monkeypatch.setattr(ci_test, "run", lambda cmd, env=None: captured.append(list(cmd)) or 0)

    assert ci_test.run_host_tier({"CLUD_PYTEST_WORKERS": "4"}, ["-k", "smoke"]) == 0
    pytest_cmd = captured[-1]
    assert pytest_cmd[pytest_cmd.index("-n") + 1] == "4"
    assert pytest_cmd[pytest_cmd.index("--dist") + 1] == (
        "loadgroup" if host_platform.is_windows() else "worksteal"
    )
    assert pytest_cmd.index("-n") < pytest_cmd.index("-k")

    assert ci_test.run_host_tier({"CLUD_PYTEST_WORKERS": "1"}, ["-k", "smoke"]) == 0
    assert "-n" not in captured[-1]


def test_run_suites_passes_xdist_args_to_unit_and_integration(monkeypatch) -> None:
    """Unit and integration pytest lanes in ci/test.py both apply pytest_xdist_args."""
    unit_cmds: list[list[str]] = []
    int_cmds: list[list[str]] = []

    monkeypatch.setattr(ci_test, "_prepare_pytest_binaries", lambda env, **kw: dict(env))
    monkeypatch.setattr(ci_test, "_cargo", lambda sub, env=None: ["cargo", *sub])
    monkeypatch.setattr(ci_test.tracked_files, "snapshot", lambda root: None)
    monkeypatch.setattr(ci_test, "run", lambda cmd, env=None: unit_cmds.append(list(cmd)) or 0)

    class _Done:
        returncode = 0

    def fake_process_run(cmd: list[str], **_kwargs: object) -> _Done:
        int_cmds.append(list(cmd))
        return _Done()

    monkeypatch.setattr(ci_test.process, "run", fake_process_run)

    assert ci_test._run_suites({"CLUD_PYTEST_WORKERS": "3"}, ["--full", "-k", "fast"]) == 0
    unit_pytest = next(cmd for cmd in unit_cmds if "pytest" in cmd)
    assert unit_pytest[unit_pytest.index("-n") + 1] == "3"
    assert unit_pytest[unit_pytest.index("--dist") + 1] == (
        "loadgroup" if host_platform.is_windows() else "worksteal"
    )
    assert unit_pytest.index("-n") < unit_pytest.index("-k")

    int_pytest = int_cmds[-1]
    assert int_pytest[int_pytest.index("-n") + 1] == "3"
    assert int_pytest[int_pytest.index("--dist") + 1] == (
        "loadgroup" if host_platform.is_windows() else "worksteal"
    )
    assert int_pytest.index("-n") < int_pytest.index("-k")


def test_main_preserves_pytest_workers_override_across_suite_env(monkeypatch) -> None:
    """CLUD_PYTEST_WORKERS survives ci/test.py::main()'s suite_env() scrubbing."""
    seen: list[dict[str, str]] = []
    monkeypatch.setenv("CLUD_PYTEST_WORKERS", "2")
    monkeypatch.setattr(ci_env, "activate", lambda: None)
    monkeypatch.setattr(ci_env, "suite_env", lambda: ci_test.EnvDict({}))
    monkeypatch.setattr(ci_test, "run_host_tier", lambda env, _args: seen.append(dict(env)) or 0)

    assert ci_test.main(["--host"]) == 0
    assert seen == [{"CLUD_PYTEST_WORKERS": "2"}]
