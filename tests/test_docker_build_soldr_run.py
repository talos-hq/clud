"""Command-routing regression coverage for the soldr Docker stack."""

from __future__ import annotations

import importlib.util
import sys
from dataclasses import dataclass
from pathlib import Path
from types import SimpleNamespace

from tests.json_types import JsonValue

SCRIPT = (
    Path(__file__).resolve().parents[1]
    / "crates"
    / "clud-bin"
    / "assets"
    / "tools"
    / "docker"
    / "docker_build_soldr.py"
)


def _load_module():
    name = "clud_test_docker_build_soldr_run"
    spec = importlib.util.spec_from_file_location(name, SCRIPT)
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


def test_raw_cargo_commands_route_through_soldr() -> None:
    module = _load_module()

    assert module.managed_run_command(["cargo", "test", "-p", "clud"]) == [
        "soldr",
        "cargo",
        "test",
        "-p",
        "clud",
    ]
    assert module.managed_run_command(["/usr/local/bin/cargo", "check"]) == [
        "soldr",
        "cargo",
        "check",
    ]


def test_non_cargo_commands_are_unchanged() -> None:
    module = _load_module()

    assert module.managed_run_command(["cmake", "--version"]) == [
        "cmake",
        "--version",
    ]
    assert module.managed_run_command(["soldr", "cargo", "test"]) == [
        "soldr",
        "cargo",
        "test",
    ]


def test_run_uses_running_process_with_inherited_output(monkeypatch, tmp_path: Path) -> None:
    @dataclass(frozen=True)
    class _ObservedCall:
        argv: list[str]
        kwargs: dict[str, JsonValue]

    module = _load_module()
    observed: list[_ObservedCall] = []

    monkeypatch.setattr(module, "cmd_up", lambda _path: 0)

    def fake_run(argv: list[str], **kwargs):
        observed.append(_ObservedCall(argv=argv, kwargs=kwargs))
        return SimpleNamespace(returncode=0, stdout=None, stderr=None)

    monkeypatch.setattr(module.RunningProcess, "run", fake_run)

    name = module._container_name(tmp_path)
    assert module.cmd_run(tmp_path, ["sh", "-c", "work"]) == 0
    assert observed == [
        _ObservedCall(
            argv=["docker", "exec", "-w", "/src", name, "sh", "-c", "work"],
            kwargs={"check": False, "capture_output": False, "text": True, "timeout": 3600},
        )
    ]
