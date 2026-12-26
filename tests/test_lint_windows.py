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
    assert lint_meta["steps"] == ["shell", "fmt", "clippy", "dylint"]
    assert lint_meta["dylint_targets"] == ["all-targets"]


def test_soldr_lint_extra_runs_the_static_checks() -> None:
    assert _soldr_metadata()["lint"]["extra"] == [
        ["bash", "lint", "--static-only", "--within-soldr-lint"]
    ]


def test_dev_and_test_dependency_profiles_match_rust_035() -> None:
    """Keep third-party dep profiles aligned with RUST-035 for cross-repo zccache sharing."""
    profiles = _cargo()["profile"]
    canonical = {"debug": False, "opt-level": 0, "codegen-units": 256}
    assert profiles["dev"]["package"]["*"] == canonical
    assert profiles["test"]["package"]["*"] == canonical
    assert profiles["dev"]["package"]["blake3"] == {"opt-level": 3}
    assert profiles["test"]["package"]["blake3"] == {"opt-level": 3}


def test_standalone_ci_attestations_replaces_retired_local_gate_toml() -> None:
    assert not (ROOT / "local-gate.toml").exists()
    assert (ROOT / "ci-attestations.yml").is_file()


def test_rust_lints_go_through_soldr_lint_for_every_target() -> None:
    argv = ["/bin/soldr", "lint", "rust", "--check"]
    assert lint.rust_lint_argv("/bin/soldr", host_only=False) == argv
    assert lint.rust_lint_argv("/bin/soldr", host_only=True) == [*argv, "--host-only"]


SHELL = ["lint", "rust", "--check", "--host-only", "--only", "shell: shellcheck"]


@pytest.mark.parametrize(
    ("args", "expected"),
    [
        ([], [["lint", "rust", "--check"]]),
        (["--host-only"], [["lint", "rust", "--check", "--host-only"]]),
        (["--static-only"], [[*SHELL, "--only", "fmt"]]),
        # The `rust` attestation lane covers rustfmt for the `py-static` lane.
        (["--static-only", "--attested-rustfmt"], [SHELL]),
        # An enclosing or following `soldr lint` runs both.
        (["--static-only", "--within-soldr-lint"], []),
    ],
)
def test_every_mode_checks_shell_and_formatting_through_soldr_lint(
    monkeypatch: pytest.MonkeyPatch, args: list[str], expected: list[list[str]]
) -> None:
    ran: list[list[str]] = []
    monkeypatch.setattr("ci.env.activate", lambda: None)
    monkeypatch.setattr("ci.env.soldr_path", lambda: "soldr")
    monkeypatch.setattr(lint, "run", lambda _argv: 0)
    monkeypatch.setattr(lint, "run_soldr_lint", lambda argv: ran.append(argv[1:]) or 0)
    assert lint.main(args) == 0
    assert ran == expected
    monkeypatch.setattr(lint, "run_soldr_lint", lambda _argv: 1)
    assert lint.main(args) == (1 if expected else 0)


def test_shellcheck_is_pinned_once_in_the_soldr_lint_table() -> None:
    shell = _soldr_metadata()["lint"]["shell"]
    assert re.fullmatch(r"[\d.]+", shell["version"])
    assert shell["severity"] == "info"
    assert "shellcheck" not in (ROOT / "pyproject.toml").read_text(encoding="utf-8")
