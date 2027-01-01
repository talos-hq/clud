"""`bash lint` and `soldr lint` type-check every declared target (#1441, #2370, ci.yml#623)."""

from __future__ import annotations

import re
from pathlib import Path

import pytest
import tomllib

from ci import lint

ROOT = Path(lint.__file__).resolve().parent.parent


def _cargo() -> dict:
    with (ROOT / "Cargo.toml").open("rb") as fh:
        return tomllib.load(fh)


def _soldr_metadata() -> dict:
    return _cargo()["workspace"]["metadata"]["soldr"]


def test_declared_targets_cover_all_shipped_lanes() -> None:
    targets = set(_soldr_metadata()["targets"])
    expected = {
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc",
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
    }
    assert expected <= targets


def test_soldr_lint_runs_the_dylint_libraries() -> None:
    lint_meta = _soldr_metadata()["lint"]
    assert lint_meta["steps"] == ["python", "shell", "fmt", "clippy", "dylint"]
    assert lint_meta["dylint_targets"] == ["all-targets"]


def test_soldr_lint_extra_runs_the_static_checks() -> None:
    assert _soldr_metadata()["lint"]["extra"] == [
        ["bash", "lint", "--static-only", "--within-soldr-lint"]
    ]


def test_dev_and_test_dependency_profiles_match_rust_035() -> None:
    """Keep dev/test profiles aligned with RUST-035/RUST-041 for cross-repo zccache sharing."""
    profiles = _cargo()["profile"]
    dev = profiles["dev"]
    assert dev["opt-level"] == 0
    assert dev["debug"] == "line-tables-only"
    assert dev["debug-assertions"] is True
    assert dev["overflow-checks"] is True
    assert dev["build-override"] == {"opt-level": 3, "debug": False}
    assert dev["package"]["*"] == {"debug": False, "opt-level": 0, "codegen-units": 256}
    for hot in ("blake3", "constant_time_eq", "arrayvec", "sha2", "cpufeatures"):
        assert dev["package"][hot] == {"opt-level": 3}, hot
    for hot_opt2 in ("rusqlite", "flate2", "regex", "tree-sitter"):
        assert dev["package"][hot_opt2] == {"opt-level": 2}, hot_opt2
    # RUST-041: `[profile.test]` inherits `[profile.dev]` with no redundant overrides.
    assert "test" not in profiles


def test_nextest_ci_profile_is_configured() -> None:
    """CMP-05 (#3602): `.config/nextest.toml` defines compact CI output and JUnit."""
    cfg = tomllib.loads((ROOT / ".config" / "nextest.toml").read_text(encoding="utf-8"))
    ci_profile = cfg["profile"]["ci"]
    assert ci_profile["status-level"] == "fail"
    assert ci_profile["final-status-level"] == "slow"
    assert ci_profile["junit"]["path"] == "junit-ci.xml"


def test_standalone_ci_attestations_replaces_retired_local_gate_toml() -> None:
    assert not (ROOT / "local-gate.toml").exists()
    assert (ROOT / "ci-attestations.yml").is_file()


def test_rust_lints_go_through_soldr_lint_for_every_target() -> None:
    argv = ["/bin/soldr", "lint", "rust", "--check"]
    assert lint.rust_lint_argv("/bin/soldr", host_only=False) == [*argv, "--cross-dylint"]
    assert lint.rust_lint_argv("/bin/soldr", host_only=True) == [*argv, "--host-only"]


STATIC = ["lint", "--check"]
TOOLS = [
    *("--only", "python: ruff format"),
    *("--only", "python: ruff check"),
    *("--only", "shell: shellcheck"),
]


@pytest.mark.parametrize(
    ("args", "expected"),
    [
        ([], [["lint", "rust", "--check", "--cross-dylint"]]),
        (["--host-only"], [["lint", "rust", "--check", "--host-only"]]),
        (["--static-only"], [[*STATIC, *TOOLS, "--only", "fmt"]]),
        # The `rust` attestation lane covers rustfmt for the `py-static` lane.
        (["--static-only", "--attested-rustfmt"], [[*STATIC, *TOOLS]]),
        # An enclosing or following `soldr lint` runs every tool.
        (["--static-only", "--within-soldr-lint"], []),
    ],
)
def test_every_mode_runs_the_tools_through_soldr_lint(
    monkeypatch: pytest.MonkeyPatch, args: list[str], expected: list[list[str]]
) -> None:
    ran: list[list[str]] = []
    direct: list[list[str]] = []
    py_lint_calls: list[int] = []
    guard_calls: list[int] = []
    monkeypatch.setattr("ci.env.activate", lambda: None)
    monkeypatch.setattr("ci.env.soldr_path", lambda: "soldr")
    monkeypatch.setattr(lint, "fp_check", lambda *_a, **_kw: None)
    type_checks: list[list[str]] = []
    monkeypatch.setattr(lint, "run", lambda argv: direct.append(argv[1:]) or 0)
    monkeypatch.setattr(
        lint, "run_captured", lambda argv: type_checks.append(argv[1:]) or lint.Captured(0, "")
    )
    monkeypatch.setattr(lint, "run_py_lint", lambda: py_lint_calls.append(1) or 0)
    monkeypatch.setattr(lint, "_run_repo_guards", lambda: guard_calls.append(1) or 0)
    monkeypatch.setattr(lint, "run_soldr_lint", lambda argv: ran.append(argv[1:]) or 0)
    assert lint.main(args) == 0
    assert ran == expected
    assert direct == [[".github/scripts/lint_stringly.py"]]
    assert type_checks == [
        [
            "-m",
            "pyrighter",
            "--threads",
            str(lint.basedpyright_threads()),
            "--baselinemode",
            "lock",
        ]
    ]
    assert py_lint_calls == [1]
    assert guard_calls == [1]
    monkeypatch.setattr(lint, "run_soldr_lint", lambda _argv: 1)
    assert lint.main(args) == (1 if expected else 0)


def test_ruff_and_shellcheck_are_pinned_once_in_the_soldr_lint_table() -> None:
    table = _soldr_metadata()["lint"]
    assert re.fullmatch(r"\d+\.\d+\.\d+", table["python"]["ruff"]["version"])
    assert re.fullmatch(r"[\d.]+", table["shell"]["version"])
    assert table["shell"]["severity"] == "info"
    # pyrighter needs `.venv`; ci/lint.py runs it (DD-257).
    assert table["python"]["basedpyright"] == {"mode": "off"}
    assert "paths" not in table["python"], "C901 covers every tracked Python file"
    pyproject = (ROOT / "pyproject.toml").read_text(encoding="utf-8")
    assert "ruff>=" not in pyproject
    assert "shellcheck-py" not in pyproject


def test_zccache_fp_cache_hit_miss_and_no_cache_bypass(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Client-side `zccache fp` skips unchanged full lint runs and supports `--no-cache`."""
    marks: list[bool] = []
    ran: list[list[str]] = []
    monkeypatch.setattr("ci.env.activate", lambda: None)
    monkeypatch.setattr("ci.env.soldr_path", lambda: "soldr")
    monkeypatch.setattr(lint, "run", lambda _argv: 0)
    monkeypatch.setattr(lint, "run_captured", lambda _argv: lint.Captured(0, ""))
    monkeypatch.setattr(lint, "run_py_lint", lambda: 0)
    monkeypatch.setattr(lint, "_run_repo_guards", lambda: 0)
    monkeypatch.setattr(lint, "run_soldr_lint", lambda argv: ran.append(argv[1:]) or 0)
    monkeypatch.setattr(lint, "fp_mark", lambda success, *_a, **_kw: marks.append(success))

    # Cache hit (rc == 1) skips lint completely.
    monkeypatch.setattr(lint, "fp_check", lambda *_a, **_kw: 1)
    assert lint.main([]) == 0
    assert ran == []
    assert marks == []

    # `--no-cache` bypasses fp_check even when cache would hit.
    assert lint.main(["--no-cache"]) == 0
    assert ran == [["lint", "rust", "--check", "--cross-dylint"]]
    assert marks == []

    # Cache miss (rc == 0) runs lint and records mark-success.
    ran.clear()
    monkeypatch.setattr(lint, "fp_check", lambda *_a, **_kw: 0)
    assert lint.main([]) == 0
    assert ran == [["lint", "rust", "--check", "--cross-dylint"]]
    assert marks == [True]

    # Failed run on cache miss records mark-failure.
    marks.clear()
    monkeypatch.setattr(lint, "run_soldr_lint", lambda _argv: 1)
    assert lint.main([]) == 1
    assert marks == [False]

    gitignore = (ROOT / ".gitignore").read_text(encoding="utf-8")
    assert ".cache/" in gitignore
