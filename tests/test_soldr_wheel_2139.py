"""Tests for #2139: build wheels through `soldr wheel` and sdist via PEP 517 `soldr` backend."""

from __future__ import annotations

import re
from dataclasses import dataclass
from pathlib import Path

import pytest
import tomllib

from ci import build_wheel, xbuild
from ci import env as ci_env
from ci.ci_types import EnvDict

ROOT = Path(__file__).resolve().parent.parent


def test_soldr_wheel_argv_constructs_dev_and_release_invocations(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(ci_env, "soldr_path", lambda _env=None: "/opt/soldr")
    assert ci_env.soldr_wheel_argv(
        target="x86_64-unknown-linux-gnu",
        release=True,
        maturin_args=("--out", "/tmp/dist"),
    ) == [
        "/opt/soldr",
        "wheel",
        "--release",
        "--target",
        "x86_64-unknown-linux-gnu",
        "--",
        "--out",
        "/tmp/dist",
    ]

    assert ci_env.soldr_wheel_argv(
        target="aarch64-apple-darwin",
        release=False,
        maturin_args=("--out", "/tmp/dist", "--compression-level", "1"),
    ) == [
        "/opt/soldr",
        "wheel",
        "--target",
        "aarch64-apple-darwin",
        "--",
        "--out",
        "/tmp/dist",
        "--compression-level",
        "1",
    ]

    assert ci_env.soldr_wheel_argv(
        release=True,
        host_glibc=True,
        maturin_args=("--out", "/tmp/dist", "--compatibility", "linux"),
        env={"SOLDR_BINARY": "/custom/soldr"},
    ) == [
        "/custom/soldr",
        "wheel",
        "--release",
        "--host-glibc",
        "--",
        "--out",
        "/tmp/dist",
        "--compatibility",
        "linux",
    ]


def test_build_wheel_command_routes_through_soldr_wheel(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(ci_env, "soldr_path", lambda _env=None: "soldr")
    monkeypatch.setattr(build_wheel.host_platform, "host_system", lambda: "Linux")

    dev_cmd = build_wheel.build_command(build_wheel.BuildMode.DEV)
    assert dev_cmd[:2] == ["soldr", "wheel"]
    assert "--release" not in dev_cmd
    assert "--host-glibc" not in dev_cmd
    assert "--compatibility" in dev_cmd
    assert "linux" in dev_cmd

    rel_cmd = build_wheel.build_command(build_wheel.BuildMode.RELEASE)
    assert rel_cmd[:4] == ["soldr", "wheel", "--release", "--host-glibc"]
    assert "--compatibility" in rel_cmd

    monkeypatch.setattr(build_wheel.host_platform, "host_system", lambda: "Darwin")
    mac_cmd = build_wheel.build_command(build_wheel.BuildMode.RELEASE)
    assert mac_cmd[:3] == ["soldr", "wheel", "--release"]
    assert "--host-glibc" not in mac_cmd
    assert "pypi" in mac_cmd


@dataclass(frozen=True)
class _RunCall:
    argv: list[str]
    env: EnvDict


@pytest.mark.parametrize(
    ("target", "strategy", "profile", "expected_flags", "expected_compat"),
    [
        (
            "x86_64-unknown-linux-gnu",
            "native",
            "dev",
            ["wheel", "--target", "x86_64-unknown-linux-gnu"],
            "linux",
        ),
        (
            "x86_64-unknown-linux-gnu",
            "soldr",
            "release",
            ["wheel", "--release", "--target", "x86_64-unknown-linux-gnu"],
            None,
        ),
        (
            "aarch64-unknown-linux-gnu",
            "soldr",
            "release",
            ["wheel", "--release", "--target", "aarch64-unknown-linux-gnu"],
            None,
        ),
        (
            "aarch64-apple-darwin",
            "soldr",
            "release",
            ["wheel", "--release", "--target", "aarch64-apple-darwin"],
            "pypi",
        ),
        (
            "x86_64-apple-darwin",
            "native",
            "dev",
            ["wheel", "--target", "x86_64-apple-darwin"],
            None,
        ),
    ],
)
def test_cmd_wheel_routes_through_soldr_wheel_and_strips_porcelain(
    monkeypatch: pytest.MonkeyPatch,
    target: str,
    strategy: str,
    profile: str,
    expected_flags: list[str],
    expected_compat: str | None,
) -> None:
    monkeypatch.setattr(ci_env, "soldr_path", lambda _env=None: "soldr")
    monkeypatch.setattr(xbuild, "build_env", lambda *_args: {"SOLDR_PORCELAIN": "1", "KEEP": "yes"})
    calls: list[_RunCall] = []

    def fake_run(argv: list[str], env: dict[str, str]) -> int:
        calls.append(_RunCall(argv, EnvDict(env)))
        if argv[:2] == ["soldr", "build"]:
            return 0
        return 1

    monkeypatch.setattr(xbuild, "run", fake_run)
    args = xbuild.XbuildArgs(
        target=target, strategy=xbuild.CrossStrategy(strategy), profile=xbuild.BuildProfile(profile)
    )
    assert xbuild.cmd_wheel(args) == 1

    wheel_calls = [call for call in calls if call.argv[1] == "wheel"]
    assert len(wheel_calls) == 1
    argv, env = wheel_calls[0].argv, wheel_calls[0].env
    assert argv[1 : 1 + len(expected_flags)] == expected_flags
    assert "SOLDR_PORCELAIN" not in env
    assert env["KEEP"] == "yes"
    if expected_compat is None:
        assert "--compatibility" not in argv
    else:
        idx = argv.index("--compatibility")
        assert argv[idx + 1] == expected_compat


def test_no_direct_maturin_invocation_remains_in_ci_or_workflows() -> None:
    assert not hasattr(ci_env, "maturin_argv")
    direct_re = re.compile(r"(?:-m\s+maturin\b|\bmaturin\s+(?:build|develop|sdist)\b)")
    for folder in (ROOT / "ci", ROOT / ".github" / "workflows"):
        for path in sorted(folder.rglob("*")):
            if not path.is_file() or path.suffix not in {".py", ".yml", ".yaml"}:
                continue
            if path.name == "banned_cross_tools.py":
                continue
            for lineno, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
                code = line.split("#", 1)[0]
                assert not direct_re.search(code), (
                    f"{path.relative_to(ROOT)}:{lineno}: direct maturin invocation: {line!r}"
                )


def test_pyproject_dev_group_does_not_pull_maturin_directly() -> None:
    doc = tomllib.loads((ROOT / "pyproject.toml").read_text(encoding="utf-8"))
    assert doc["build-system"]["build-backend"] == "soldr"
    dev_entries = [entry for entry in doc["dependency-groups"]["dev"] if isinstance(entry, str)]
    assert not any("maturin" in entry.lower() for entry in dev_entries), dev_entries


def test_build_target_workflow_builds_sdist_via_pep517_uv_build() -> None:
    wf = (ROOT / ".github" / "workflows" / "_build-target.yml").read_text(encoding="utf-8")
    assert "uv build --sdist --out-dir dist --no-create-gitignore" in wf
    assert "-m maturin sdist" not in wf
