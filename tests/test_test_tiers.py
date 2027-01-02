"""Tier 0 / Tier 1 test split (#2356).

This module must stay Tier 0, so it names the binary variables only through
`ci.test`: spelling one out here would classify the module `daemon`.
"""

from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path

import pytest

from ci import test as ci_test
from ci.ci_types import EnvDict
from tests import conftest


def test_host_tier_points_every_binary_variable_at_a_missing_file() -> None:
    tier0 = ci_test.host_tier_env({"PATH": "/bin"})
    assert tier0["PATH"] == "/bin"
    for name in ci_test._BINARY_ENV_VARS:
        path = Path(tier0[name])
        assert path.name == ci_test.TIER0_ABSENT_BINARY
        assert not path.exists()


def test_host_tier_does_not_mutate_the_caller_env() -> None:
    env = {"PATH": "/bin"}
    ci_test.host_tier_env(env)
    assert env == {"PATH": "/bin"}


def test_host_flag_dispatches_to_the_host_tier(monkeypatch: pytest.MonkeyPatch) -> None:
    seen: list[list[str]] = []
    monkeypatch.setattr(ci_test, "run_host_tier", lambda env, args: seen.append(args) or 0)
    monkeypatch.setattr("ci.env.activate", lambda: None)
    monkeypatch.setattr("ci.env.suite_env", dict)
    assert ci_test.main(["--host", "-k", "tiers"]) == 0
    assert seen == [["-k", "tiers"]]


def test_queue_python_runs_without_rust(monkeypatch: pytest.MonkeyPatch) -> None:
    seen: list[list[str]] = []
    monkeypatch.setattr(ci_test, "run_host_python", lambda env, args: seen.append(args) or 0)
    monkeypatch.setattr("ci.env.activate", lambda: None)
    monkeypatch.setattr("ci.env.suite_env", dict)
    assert ci_test.main(["--host-python", "-q"]) == 0
    assert seen == [["-q"]]


@dataclass(frozen=True)
class _Spawned:
    cmd: list[str]
    env: EnvDict


@dataclass(frozen=True)
class _HostTierRun:
    returncode: int
    spawned: list[_Spawned]


def _host_tier_commands(
    monkeypatch: pytest.MonkeyPatch, *, fail_on: str | None = None
) -> _HostTierRun:
    """Run the host tier with every command recorded instead of spawned."""
    seen: list[_Spawned] = []

    def fake_run(cmd: list[str], *, env: dict[str, str]) -> int:
        seen.append(_Spawned(list(cmd), EnvDict(env)))
        return 101 if fail_on is not None and fail_on in cmd else 0

    monkeypatch.setattr(ci_test, "_cargo", lambda sub, env=None: ["cargo", *sub])
    monkeypatch.setattr(ci_test.tracked_files, "snapshot", lambda root: None)
    monkeypatch.setattr(ci_test, "run", fake_run)
    return _HostTierRun(ci_test.run_host_tier({"PATH": "/bin"}, []), seen)


def test_host_tier_runs_only_the_guards_of_the_integration_harness(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """#3714: a stale ratchet ceiling fails before a push, not in hosted CI."""
    tier = _host_tier_commands(monkeypatch)
    assert tier.returncode == 0
    harness = [step for step in tier.spawned if "integration" in step.cmd]
    assert [step.cmd for step in harness] == [
        ["cargo", "test", "--workspace", "--test", "integration", "--", "guards::"]
    ]
    # The guards read source files; one that runs a binary must fail loudly.
    for name in ci_test._BINARY_ENV_VARS:
        assert Path(harness[0].env[name]).name == ci_test.TIER0_ABSENT_BINARY


def test_host_tier_fails_when_a_guard_fails(monkeypatch: pytest.MonkeyPatch) -> None:
    assert _host_tier_commands(monkeypatch, fail_on="guards::").returncode == 1


def test_every_guard_module_is_compiled_under_the_host_tier_filter() -> None:
    """A filter that matches no test passes, so a rename must fail here."""
    harness = ci_test.ROOT / "crates" / "clud-bin" / "tests" / "integration"
    assert "mod guards;" in (harness / "main.rs").read_text(encoding="utf-8").splitlines()
    declared = (harness / "guards" / "mod.rs").read_text(encoding="utf-8")
    modules = {path.stem for path in (harness / "guards").glob("*.rs")} - {"mod"}
    assert modules
    assert {name for name in modules if f"mod {name};" not in declared} == set()


class _Item:
    def __init__(self, path: Path) -> None:
        self.path = path
        self.markers: list[str] = []

    def add_marker(self, marker: pytest.MarkDecorator) -> None:
        self.markers.append(marker.name)


@pytest.mark.parametrize("windows", [False, True])
def test_modules_that_name_a_built_binary_are_marked_daemon(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, windows: bool
) -> None:
    monkeypatch.setattr(conftest, "IS_WINDOWS", windows)
    binary = tmp_path / "test_runs_binary.py"
    binary.write_text(f"BIN = {ci_test._BINARY_ENV_VARS[0]!r}\n", encoding="utf-8")
    pure = tmp_path / "test_pure.py"
    pure.write_text("def test_x():\n    assert True\n", encoding="utf-8")
    items = [_Item(binary), _Item(pure)]
    conftest.mark_binary_tests_daemon(items)  # type: ignore[arg-type]
    assert items[0].markers == (["daemon", "xdist_group"] if windows else ["daemon"])
    assert items[1].markers == []


def test_this_module_stays_tier0() -> None:
    assert not conftest._runs_built_binary(Path(__file__))


def test_a_module_importing_a_binary_module_is_tier1(tmp_path: Path) -> None:
    helper = tmp_path / "zz_tier_helper.py"
    helper.write_text(f"BIN = {ci_test._BINARY_ENV_VARS[0]!r}\n", encoding="utf-8")
    user = tmp_path / "test_zz_tier_user.py"
    user.write_text("from zz_tier_helper import BIN\n", encoding="utf-8")
    assert conftest._runs_built_binary(user)
