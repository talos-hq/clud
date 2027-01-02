"""prooft attestation for the unified `soldr lint` job (forge-ci/ci.yml#621, #623).

Three layers, each with its own failure mode:

- the policy (`ci-attestations.yml`) and the local producer (`ci/attest.py`)
  agree on the `py-static` and `rust` lanes, which together run everything
  `ci.yml:lint` runs;
- prooft, driven through clud's real policy in a scratch repository, stamps
  only a passing lane and rejects a changed tree, a rebase with changed
  inputs, an edited trailer, stale evidence and untrusted heads (fallback: CI runs it);
- ci.yml verifies `ci-attestations.yml` via pinned `forge-ci/ci.yml` `local-gate
  verify --trust --github-output` and skips `lint` at the job level only when
  `skip_lint == 'true'`, while unattested heads cleanly run `lint` on leased
  Dell self-hosted (`lint-pool` -> `clud-linux-x64`) runners.
"""

from __future__ import annotations

import json
import re
import shlex
import shutil
import sys
import time
from pathlib import Path
from typing import TypedDict

import pytest
from prooft import Repo
from prooft.attestation import Trailers
from prooft.policy import Policy
from prooft.repo import LaneFailed

from ci import attest
from ci.ci_types import StrMap
from tests import process


class _SkipMap(dict[str, bool]):
    """Job name -> skip flag mapping."""


ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = ROOT / ".github" / "workflows"
CI_YML = (WORKFLOWS / "ci.yml").read_text(encoding="utf-8")
BUILD_YML = (WORKFLOWS / "_build-target.yml").read_text(encoding="utf-8")
POLICY_TEXT = attest.POLICY.read_text(encoding="utf-8")
LINT_JOB = "ci.yml:lint"
LINT_GATE = "rust/all/lint"
SHIPPED_TARGETS = (
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
)
RUST_GATES = (
    LINT_GATE,
    *(f"rust/{target}/{check}" for target in SHIPPED_TARGETS for check in ("clippy", "dylint")),
)
PY_GATES = (
    "python/all/pyrighter",
    "python/all/ruff-check",
    "python/all/ruff-format",
)
# The rest of the static half: shellcheck and `ci/lint.py`'s repo guards.
STATIC_GATES = ("general/all/shellcheck", "general/all/repo-guards")
ALL_LINT_GATES = (*RUST_GATES, *PY_GATES, *STATIC_GATES)


def _policy() -> Policy:
    return Policy.parse(POLICY_TEXT)


# ── policy <-> producer <-> workflows ───────────────────────────────────────


def test_policy_lanes_are_exactly_the_producer_lanes() -> None:
    assert set(_policy().lanes) == set(attest.lanes())
    assert set(attest.lanes()) == {"py-static", "rust"}
    assert list(attest.lanes()) == ["py-static", "rust"]


EXPECTED_LINT_ARGV = (
    "soldr",
    "lint",
    "rust",
    "--check",
    "--cross-dylint",
)


def test_policy_covers_only_the_unified_lint_job() -> None:
    policy = _policy()
    assert policy.jobs == {LINT_JOB: ALL_LINT_GATES}
    assert policy.runs["rust"] == ("bash", "lint", "--attest-lane", "rust")
    assert policy.stages["rust"] == "lint"
    assert policy.stages["py-static"] == "lint"


def test_rust_lane_matches_the_hosted_lint_job() -> None:
    steps = attest.lanes()["rust"]
    assert steps[0].argv == EXPECTED_LINT_ARGV
    assert steps[0].dylint_guard
    lint_job = CI_YML.split("\n  lint:\n", 1)[1].split("\n  # ---", 1)[0]
    assert shlex.join(EXPECTED_LINT_ARGV) in lint_job
    assert f"dylint-toolchain: {attest.DYLINT_TOOLCHAIN}" in lint_job
    assert "SOLDR_DYLINT_TOOLCHAIN:" not in lint_job
    assert 'SOLDR_FORCE_MANAGED_CARGO_SUBCOMMANDS: "1"' in lint_job
    assert "fromJSON(needs.pre-lint-gate.outputs.plan).allow_lint" in lint_job


def _hosted_lint_job() -> str:
    return CI_YML.split("\n  lint:\n", 1)[1].split("\n  # ---", 1)[0]


def test_rust_lane_formats_the_dylint_crates_the_hosted_job_formats() -> None:
    """`dylints/*` is outside the workspace, so `soldr lint`'s fmt never sees it."""
    lint_job = _hosted_lint_job()
    add, *fmt = attest.lanes()["rust"][1:]
    assert shlex.join(add.argv) in lint_job
    assert "for manifest in dylints/*/Cargo.toml; do" in lint_job
    assert {step.cwd for step in fmt} == {f"dylints/{name}" for name in attest.dylint_libraries()}
    for step in fmt:
        assert shlex.join(step.argv) == "soldr lint rust --check --host-only --only fmt"
        assert shlex.join(step.argv) in lint_job
        # Each crate's rust-toolchain.toml picks the nightly.
        assert "RUSTUP_TOOLCHAIN" in step.unset


class StepRow(TypedDict, total=False):
    tool: str
    target: str
    gate: str
    args: list[str]
    status: str
    exit_code: int


def _report_args(tool: str, target: str) -> list[str]:
    scope = ["--workspace", "--all-targets"]
    if target != SHIPPED_TARGETS[0]:
        scope.extend(["--target", target])
    if tool == "clippy":
        return ["clippy", *scope, "--", "-D", "warnings"]
    return ["dylint", "--all", "--", *scope]


def _step_report() -> list[StepRow]:
    return [
        {
            "tool": "fmt",
            "target": SHIPPED_TARGETS[0],
            "args": ["fmt", "--all", "--", "--check"],
            "status": "passed",
            "exit_code": 0,
        },
        *[
            {
                "tool": tool,
                "target": target,
                "gate": f"rust/{target}/{tool}",
                "args": _report_args(tool, target),
                "status": "passed",
                "exit_code": 0,
            }
            for target in SHIPPED_TARGETS
            for tool in ("clippy", "dylint")
        ],
    ]


@pytest.mark.parametrize(
    ("index", "args"),
    [
        (0, ["fmt", "--all", "--package", "partial", "--", "--check"]),
        (
            1,
            ["clippy", "--workspace", "--all-targets", "--exclude", "clud", "--", "-D", "warnings"],
        ),
        (1, ["clippy", "--workspace", "--all-targets", "--", "-A", "warnings"]),
        (2, ["dylint", "--", "--workspace", "--all-targets"]),
        (2, ["dylint", "--all", "--", "--workspace", "--all-targets", "-p", "partial"]),
        (3, _report_args("clippy", SHIPPED_TARGETS[0])),
        (4, _report_args("dylint", SHIPPED_TARGETS[0])),
        (3, _report_args("clippy", SHIPPED_TARGETS[2])),
        (4, _report_args("dylint", SHIPPED_TARGETS[2])),
        (4, [*_report_args("dylint", SHIPPED_TARGETS[1]), "--target=bogus"]),
    ],
)
def test_rust_report_rejects_contradictory_or_partial_commands(
    tmp_path: Path, index: int, args: list[str]
) -> None:
    report = _step_report()
    report[index]["args"] = args
    path = tmp_path / "steps.json"
    path.write_text(json.dumps(report), encoding="utf-8")
    with pytest.raises(ValueError, match=r"expected|target arguments"):
        attest.verified_gates(path, attest.POLICY)


def test_rust_report_accepts_batched_targets_with_formatting_last(tmp_path: Path) -> None:
    report = _step_report()
    for index in (3, 5):
        report[index]["args"] = [
            "clippy",
            "--workspace",
            "--all-targets",
            "--target",
            SHIPPED_TARGETS[1],
            f"--target={SHIPPED_TARGETS[2]}",
            "--",
            "-D",
            "warnings",
        ]
    report.append(report.pop(0))
    path = tmp_path / "steps.json"
    path.write_text(json.dumps(report), encoding="utf-8")
    assert attest.verified_gates(path, attest.POLICY)


def _combined_args(target: str) -> list[str]:
    """One Soldr pass for both lint families (forge-ci/soldr#6015)."""
    dylint = _report_args("dylint", target)
    return ["dylint", "--with-clippy", *dylint[1:]]


def _combine(report: list[StepRow], *targets: str) -> list[StepRow]:
    """Soldr reports a combined pass as a Dylint row, then a Clippy row."""
    rows = [row for row in report if row.get("tool") == "fmt" or row.get("target") not in targets]
    for target in targets:
        for tool in ("dylint", "clippy"):
            rows.append(
                {
                    "tool": tool,
                    "target": target,
                    "gate": f"rust/{target}/{tool}",
                    "args": _combined_args(target),
                    "status": "passed",
                    "exit_code": 0,
                }
            )
    return rows


def _write_report(tmp_path: Path, report: list[StepRow]) -> Path:
    path = tmp_path / "steps.json"
    path.write_text(json.dumps(report), encoding="utf-8")
    return path


@pytest.mark.parametrize("combined", [SHIPPED_TARGETS, SHIPPED_TARGETS[:1], SHIPPED_TARGETS[1:2]])
def test_a_combined_pass_proves_its_clippy_and_dylint_gates(
    tmp_path: Path, combined: tuple[str, ...]
) -> None:
    path = _write_report(tmp_path, _combine(_step_report(), *combined))
    gates = attest.verified_gates(path, attest.POLICY)
    assert set(gates) == {"fmt", *RUST_GATES} - {LINT_GATE}


@pytest.mark.parametrize("target", SHIPPED_TARGETS[:2])
@pytest.mark.parametrize(
    "args",
    [
        pytest.param(["dylint", "--with-clippy=lib,bins", "--all", "--"], id="libraries"),
        pytest.param(["dylint", "--with-clippy", "--"], id="not-all-libraries"),
        pytest.param(["dylint", "--all", "--with-clippy", "--"], id="order"),
        pytest.param(["dylint", "--all", "--", "--with-clippy"], id="after-separator"),
        pytest.param(["dylint", "--with-clippy", "--with-clippy", "--all", "--"], id="repeated"),
    ],
)
def test_a_combined_pass_with_narrow_libraries_proves_neither_gate(
    tmp_path: Path, target: str, args: list[str]
) -> None:
    _assert_combined_rejected(tmp_path, target, [*args, *_report_args("dylint", target)[3:]])


@pytest.mark.parametrize("target", SHIPPED_TARGETS[:2])
@pytest.mark.parametrize(
    "scope",
    [
        ["--workspace"],
        ["--workspace", "--lib"],
        ["--package", "clud", "--all-targets"],
        ["--workspace", "--all-targets", "--exclude", "clud"],
        ["--workspace", "--all-targets", "--target", SHIPPED_TARGETS[2]],
        ["--workspace", "--all-targets", "--", "-A", "warnings"],
    ],
)
def test_a_combined_pass_with_a_narrow_scope_proves_neither_gate(
    tmp_path: Path, target: str, scope: list[str]
) -> None:
    _assert_combined_rejected(tmp_path, target, ["dylint", "--with-clippy", "--all", "--", *scope])


def _assert_combined_rejected(tmp_path: Path, target: str, args: list[str]) -> None:
    """Each half is rejected by itself, with a good separate step beside it."""
    for tools in (("clippy", "dylint"), ("clippy",), ("dylint",)):
        report = _step_report()
        for row in report:
            if row.get("target") == target and row.get("tool") in tools:
                row["args"] = args
        with pytest.raises(ValueError, match=r"expected|target arguments|scope argument"):
            attest.verified_gates(_write_report(tmp_path, report), attest.POLICY)


@pytest.mark.parametrize("tool", ["clippy", "dylint"])
def test_half_of_a_combined_pass_is_not_evidence(tmp_path: Path, tool: str) -> None:
    target = SHIPPED_TARGETS[1]
    report = _combine(_step_report(), target)
    partner = next(row for row in report if row.get("target") == target and row.get("tool") == tool)
    partner["args"] = _report_args(tool, target)
    with pytest.raises(ValueError, match="only one gate"):
        attest.verified_gates(_write_report(tmp_path, report), attest.POLICY)


@pytest.mark.parametrize(("status", "code"), [("failed", 1), ("skipped", 0), ("passed", 1)])
@pytest.mark.parametrize("tools", [("clippy", "dylint"), ("clippy",), ("dylint",)])
def test_a_combined_pass_that_did_not_pass_proves_neither_gate(
    tmp_path: Path, status: str, code: int, tools: tuple[str, ...]
) -> None:
    report = _combine(_step_report(), SHIPPED_TARGETS[1])
    for row in report:
        if row.get("target") == SHIPPED_TARGETS[1] and row.get("tool") in tools:
            row["status"] = status
            row["exit_code"] = code
    with pytest.raises(ValueError, match="did not pass"):
        attest.verified_gates(_write_report(tmp_path, report), attest.POLICY)


def test_a_separate_step_beside_a_combined_pass_is_a_duplicate(tmp_path: Path) -> None:
    report = _combine(_step_report(), SHIPPED_TARGETS[1])
    report.append(_step_report()[3])
    with pytest.raises(ValueError, match="duplicate step"):
        attest.verified_gates(_write_report(tmp_path, report), attest.POLICY)


@pytest.mark.parametrize(
    "problem",
    [
        "missing",
        "partial",
        "duplicate",
        "wrong-target",
        "narrow",
        "skipped",
        "no-fmt",
        "exit",
        "ok",
    ],
)
def test_rust_requires_a_fresh_complete_report(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, problem: str
) -> None:
    report = _step_report()
    report.insert(
        1,
        {
            "tool": "bash",
            "args": ["lint", "--static-only", "--within-soldr-lint"],
            "status": "passed",
            "exit_code": 0,
        },
    )
    inherited = tmp_path / "stale.json"
    inherited.write_text(json.dumps(_step_report()), encoding="utf-8")
    if problem == "partial":
        report.pop()
    elif problem == "duplicate":
        report.append(report[-1])
    elif problem == "wrong-target":
        report[-1]["target"] = SHIPPED_TARGETS[0]
    elif problem == "narrow":
        report[-1]["args"] = ["dylint", "--lib"]
    elif problem == "skipped":
        report[-1]["status"] = "skipped"
    elif problem == "no-fmt":
        report.pop(0)
    elif problem == "exit":
        report[-1]["exit_code"] = 1

    def fake_run(_step: attest.Step, env: dict[str, str]) -> attest.StepRun:
        assert "SOLDR_REMOTE_BUILD" not in env
        if problem != "missing":
            Path(env["SOLDR_LINT_STEP_REPORT_PATH"]).write_text(
                json.dumps(report), encoding="utf-8"
            )
        return _porcelain(tmp_path)

    monkeypatch.setattr(attest, "_run_step", fake_run)
    env = {
        "SOLDR_LINT_STEP_REPORT_PATH": str(inherited),
        "SOLDR_REMOTE_BUILD": "1",
        "SOLDR_CACHE_DIR": str(tmp_path),
    }
    result = attest.exec_lane("rust", attest.lanes()["rust"][:1], environ=env, libraries=LIBS)
    assert result == (0 if problem == "ok" else 1)
    assert json.loads(inherited.read_text(encoding="utf-8")) == _step_report()


@pytest.mark.parametrize("fmt_code", [0, 1, None])
def test_a_paired_remote_lint_still_checks_dylint_formatting(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, fmt_code: int | None
) -> None:
    class Remote:
        def __init__(self, *_args: object, env: dict[str, str], **_kwargs: object) -> None:
            if fmt_code is not None and "SOLDR_LINT_STEP_REPORT_PATH" in env:
                Path(env["SOLDR_LINT_STEP_REPORT_PATH"]).write_text(
                    json.dumps(_step_report()), encoding="utf-8"
                )

        def line_iter(self, timeout: float | None) -> list[str]:
            return (
                ["Forge CI lint attestation: ok"]
                if fmt_code is None
                else _porcelain(tmp_path).lines
            )

        def wait(self) -> int:
            return 0

    ran: list[tuple[attest.Step, ...]] = []

    def finish(_name: str, steps: tuple[attest.Step, ...]) -> int:
        ran.append(steps)
        return fmt_code or 0

    monkeypatch.setenv("SOLDR_CACHE_DIR", str(tmp_path))
    monkeypatch.setattr(attest, "RunningProcess", Remote)
    monkeypatch.setattr(attest, "exec_lane", finish)
    batch = attest.run_remote_soldr_host_lint(["rust"], tmp_path)
    if fmt_code is None:
        assert batch.remaining == ["rust"]
        assert batch.results == []
        assert not ran
        return
    assert batch.remaining == []
    assert [result.code for result in batch.results] == [fmt_code]
    assert ran == [attest.lanes()["rust"][1:]]


def test_py_static_lane_runs_every_static_check_the_hosted_lint_job_runs() -> None:
    """An attested skip is honest only if the lane covers the whole static half."""
    (step,) = attest.lanes("python")["py-static"]
    assert step.argv == ("python", "-m", "ci.lint", "--static-only", "--attested-rustfmt")
    # The hosted job leaves Ruff and shellcheck to its `soldr lint` step; this
    # lane has no such step, so it must run them itself.
    assert "--within-soldr-lint" not in step.argv
    lint_job = _hosted_lint_job()
    guards = lint_job.index("ci/lint.py --static-only --within-soldr-lint")
    assert guards < lint_job.index("soldr lint rust --check --cross-dylint")
    assert not re.search(r"-m (ruff|basedpyright|pyrighter)|shellcheck -S", lint_job)


def test_driver_path_follows_soldr_precedence(tmp_path: Path) -> None:
    explicit = {"DYLINT_DRIVER_PATH": "/x", "SOLDR_HOME": "/s"}
    assert attest.dylint_driver_path(explicit) == Path("/x")
    assert attest.dylint_driver_path({"SOLDR_HOME": "/s"}) == Path("/s/dylint/drivers")
    assert attest.dylint_driver_path({}) == Path.home() / ".soldr" / "dylint" / "drivers"


def test_driver_check_needs_the_short_channel_name(tmp_path: Path) -> None:
    env = {"DYLINT_DRIVER_PATH": str(tmp_path)}
    assert attest.check_dylint_driver(env) == 1
    driver = tmp_path / attest.DYLINT_TOOLCHAIN / "dylint-driver"
    driver.parent.mkdir()
    driver.write_bytes(b"")
    assert attest.check_dylint_driver(env) == 0


# ── the producer's lane runner ───────────────────────────────────────────────


def test_exec_lane_stops_at_the_first_failure(tmp_path: Path) -> None:
    marker = tmp_path / "ran"
    steps = (
        attest.Step((sys.executable, "-c", "raise SystemExit(3)")),
        attest.Step((sys.executable, "-c", f"open({str(marker)!r}, 'w').close()")),
    )
    assert attest.exec_lane("t", steps) == 3
    assert not marker.exists()


def test_exec_lane_sets_and_unsets_environment(tmp_path: Path) -> None:
    out = tmp_path / "env.json"
    probe = (
        "import json, os; "
        f"json.dump({{k: os.environ.get(k) for k in ('A', 'B')}}, open({str(out)!r}, 'w'))"
    )
    step = attest.Step(
        (sys.executable, "-c", probe), env=(attest.EnvVar("A", "set"),), unset=("B",)
    )
    assert attest.exec_lane("t", (step,), environ={"B": "drop", "PATH": "/usr/bin:/bin"}) == 0
    assert json.loads(out.read_text(encoding="utf-8")) == {"A": "set", "B": None}


def test_lanes_never_inherit_soldr_porcelain() -> None:
    """Porcelain mode made a local Dylint pass lint nothing and still exit 0
    (forge-ci/soldr#4175). The verdict ledger stays on (DD-228): the Dylint
    guard reads replayed output too."""
    for steps in attest.lanes().values():
        for step in steps:
            env = step.environment({"SOLDR_PORCELAIN": "1", "PATH": "/bin"})
            assert "SOLDR_PORCELAIN" not in env, step.argv
            assert "SOLDR_VERDICTS" not in env, step.argv


# What soldr 0.9.54 printed under SOLDR_PORCELAIN=1 (exit 0, status ok), and
# the evidence lines of a real hosted pass (run 44612037074, Dylint host).
HOLLOW_DYLINT = [
    "Warning: failed to interpret `cargo metadata`'s json: missing field `packages`",
    "Warning: No libraries were found.",
]
LIBS = frozenset({"clud_dylints"})
REAL_DYLINT = [
    *(f"    0.20 Building workspace metadata entry `{lib}`" for lib in sorted(LIBS)),
    "   10.63 Checking with toolchain `nightly-2026-11-13-x86_64-unknown-linux-gnu`",
    "   11.21     0.33     Checking cfg-if v1.0.4",
]


def test_real_dylint_output_is_evidence() -> None:
    assert attest.dylint_pass_problem(REAL_DYLINT, LIBS) is None


@pytest.mark.parametrize(
    ("lines", "needle"),
    [
        (HOLLOW_DYLINT, "hollow pass"),
        ([], "did not load"),
        (REAL_DYLINT[1:], "did not load clud_dylints"),
        ([line for line in REAL_DYLINT if "Checking with" not in line], "never ran the check"),
    ],
)
def test_empty_pass_guard_rejects_a_dylint_run_that_linted_nothing(
    lines: list[str], needle: str
) -> None:
    problem = attest.dylint_pass_problem(lines, LIBS)
    assert problem is not None
    assert needle in problem


def _library_copy(tmp_path: Path) -> Path:
    src = Path("dylints") / "clud_dylints" / "src"
    shutil.copytree(ROOT / src, tmp_path / src)
    return tmp_path / src


def test_guard_lints_are_the_lints_the_library_registers() -> None:
    assert attest.registered_lints() == attest.DYLINT_LINTS
    fixture = ROOT / "dylints/clud_dylints/ui/registered/registered.rs"
    named = set(re.findall(r"^    (\w+),?$", fixture.read_text(encoding="utf-8"), re.MULTILINE))
    assert named == attest.DYLINT_LINTS


@pytest.mark.parametrize("lint", sorted(attest.DYLINT_LINTS - {"ban_discarded_wait_result"}))
def test_guard_rejects_a_library_that_registers_one_lint_less(lint: str, tmp_path: Path) -> None:
    """One library holds every lint (#3484), so loading it no longer proves each lint ran."""
    lib = _library_copy(tmp_path) / "lib.rs"
    call = f"    {lint}::register_lints(sess, lint_store);\n"
    text = lib.read_text(encoding="utf-8")
    assert call in text
    lib.write_text(text.replace(call, ""), encoding="utf-8")
    problem = attest.dylint_pass_problem(REAL_DYLINT, LIBS, tmp_path)
    assert problem is not None
    assert "does not register" in problem
    assert lint in problem


def test_guard_rejects_a_lint_dropped_from_its_modules_own_list(tmp_path: Path) -> None:
    module = _library_copy(tmp_path) / "ban_untimed_blocking.rs"
    text = module.read_text(encoding="utf-8")
    both = "&[BAN_UNTIMED_BLOCKING, BAN_DISCARDED_WAIT_RESULT]"
    assert both in text
    module.write_text(text.replace(both, "&[BAN_UNTIMED_BLOCKING]"), encoding="utf-8")
    problem = attest.dylint_pass_problem(REAL_DYLINT, LIBS, tmp_path)
    assert problem == "the Dylint library does not register ban_discarded_wait_result"


def test_guard_libraries_are_the_workspace_dylint_libraries() -> None:
    cargo = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    assert 'libraries = [{ path = "dylints/*" }]' in cargo
    assert attest.dylint_libraries() == LIBS


def _section_header(i: int, problem: str, combined: bool) -> str:
    """Soldr's log header for the Dylint pass of target `i`, which may be a wrong one."""
    target = SHIPPED_TARGETS[i]
    separate = "dylint" if i == 0 else f"dylint --target {target}"
    label = f"clippy+{separate}" if combined else separate
    args = _combined_args(target) if combined else _report_args("dylint", target)
    if i == 1:
        label = {"label": "dylint", "separate-label": separate}.get(problem, label)
        if problem == "args":
            args = _report_args("dylint", SHIPPED_TARGETS[0])
        elif problem == "separate-args":
            args = _report_args("dylint", target)
    return f"# --- step {label}: /bin/soldr cargo {shlex.join(args)} ---"


def _porcelain(root: Path, problem: str = "", combined: tuple[str, ...] = ()) -> attest.StepRun:
    directory = root / "logs" / "porcelain"
    directory.mkdir(parents=True, exist_ok=True)
    started = 0 if problem == "stale" else time.time_ns() // 1_000_000
    lines = [
        "# soldr porcelain run log",
        "# schema_version: 2",
        "# command: soldr lint",
        f"# started_at_ms: {started}",
    ]
    for i, target in enumerate(SHIPPED_TARGETS):
        header = _section_header(i, problem, target in combined)
        lines.append(header)
        if i == 1 and problem == "duplicate":
            lines.append(header)
        lines.extend(REAL_DYLINT)
        if i == 1 and problem == "library":
            del lines[-3]
        if i == 1 and problem == "check":
            del lines[-2]
        if i == 1 and problem == "replay":
            lines.extend([*HOLLOW_DYLINT, "soldr: dylint skipped: inputs match a passing run"])
    path = directory / f"{time.time_ns()}-lint.log"
    destination = root / "outside-lint.log" if problem in ("outside", "symlink") else path
    destination.write_text("\n".join(lines), encoding="utf-8")
    if problem == "symlink":
        path.symlink_to(destination)
    else:
        path = destination
    payload = {"status": "ok", "schema_version": 2, "exit_code": 0, "log_path": str(path)}
    return attest.StepRun(0, [json.dumps(payload)])


@pytest.mark.parametrize(
    "problem",
    [
        "library",
        "check",
        "duplicate",
        "args",
        "label",
        "outside",
        "symlink",
        "stale",
        "unframed",
        "replay",
        "ok",
    ],
)
def test_each_dylint_pass_requires_its_own_evidence(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, problem: str
) -> None:
    calls: list[str | None] = []

    def run(_step: attest.Step, env: dict[str, str]) -> attest.StepRun:
        calls.append(env.get("SOLDR_VERDICTS"))
        Path(env["SOLDR_LINT_STEP_REPORT_PATH"]).write_text(
            json.dumps(_step_report()), encoding="utf-8"
        )
        if problem == "unframed":
            return attest.StepRun(0, REAL_DYLINT)
        return _porcelain(tmp_path, "ok" if calls[-1] == "off" else problem)

    monkeypatch.setattr(attest, "_run_step", run)
    result = attest.exec_lane(
        "rust",
        attest.lanes()["rust"][:1],
        environ={"SOLDR_CACHE_DIR": str(tmp_path)},
        libraries=LIBS,
    )
    assert result == (0 if problem in ("replay", "ok") else 1)
    assert calls == ([None, "off"] if problem == "replay" else [None])


@pytest.mark.parametrize("combined", [SHIPPED_TARGETS, SHIPPED_TARGETS[1:2]])
@pytest.mark.parametrize(
    "problem",
    ["library", "check", "duplicate", "args", "separate-label", "separate-args", "ok"],
)
def test_each_combined_pass_requires_its_own_evidence(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, problem: str, combined: tuple[str, ...]
) -> None:
    def run(_step: attest.Step, env: dict[str, str]) -> attest.StepRun:
        Path(env["SOLDR_LINT_STEP_REPORT_PATH"]).write_text(
            json.dumps(_combine(_step_report(), *combined)), encoding="utf-8"
        )
        return _porcelain(tmp_path, problem, combined)

    monkeypatch.setattr(attest, "_run_step", run)
    result = attest.exec_lane(
        "rust",
        attest.lanes()["rust"][:1],
        environ={"SOLDR_CACHE_DIR": str(tmp_path)},
        libraries=LIBS,
    )
    assert result == (0 if problem == "ok" else 1)


def test_a_hollow_dylint_pass_that_exits_zero_fails_its_lane() -> None:
    script = "; ".join(f"print({line!r})" for line in HOLLOW_DYLINT)
    step = attest.Step((sys.executable, "-c", script), dylint_guard=True)
    assert attest.exec_lane("rust", (step,), libraries=LIBS) == 1


def test_unknown_lane_is_a_usage_error() -> None:
    assert attest.main(["no-such-lane"]) == 2
    assert attest.main(["--exec", "no-such-lane"]) == 2


# ── prooft on clud's policy: creation, binding, fallback ───────────────────

pytestmark_git = pytest.mark.skipif(shutil.which("git") is None, reason="git not installed")


def _git(repo: Path, *args: str) -> str:
    return process.run(["git", *args], cwd=repo, capture_output=True, text=True, check=True).stdout


def _commit(repo: Path, path: str, text: str, message: str) -> str:
    target = repo / path
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(text, encoding="utf-8")
    _git(repo, "add", path)
    _git(repo, "commit", "-q", "-m", message)
    return _git(repo, "rev-parse", "HEAD").strip()


@pytest.fixture
def repo(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    config = tmp_path / "gitconfig"
    config.write_text(
        "[user]\n\tname = clud-test\n\temail = clud-test@example.invalid\n"
        "[commit]\n\tgpgsign = false\n[init]\n\tdefaultBranch = main\n",
        encoding="utf-8",
    )
    monkeypatch.setenv("GIT_CONFIG_GLOBAL", str(config))
    monkeypatch.setenv("GIT_CONFIG_NOSYSTEM", "1")
    monkeypatch.setenv("GIT_CEILING_DIRECTORIES", str(tmp_path))
    root = tmp_path / "repo"
    root.mkdir()
    _git(root, "init", "-q")
    _commit(root, "ci-attestations.yml", POLICY_TEXT, "base: policy")
    _git(root, "branch", "base")
    _commit(root, "src/lib.rs", "pub fn f() {}\n", "feature")
    return root


PASS = (sys.executable, "-c", "pass")


def _plan(root: Path, **kwargs: object) -> _SkipMap:
    plan = Repo(root).plan("base", "HEAD", **kwargs)  # type: ignore[arg-type]
    return _SkipMap({job.job: job.skip for job in plan.jobs})


@pytestmark_git
def test_a_passing_lane_stamps_its_gates_and_skips_lint_job(repo: Path) -> None:
    Repo(repo).lane("py-static").run(list(PASS))
    Repo(repo).lane("rust").run(list(PASS))
    gates = {a.gate for a in Trailers.parse(_git(repo, "log", "-1", "--format=%B")).attestations}
    assert gates == set(ALL_LINT_GATES)
    plan = _plan(repo)
    assert plan == {LINT_JOB: True}


def test_gen_036_fail_fast_stops_before_rust_when_py_static_fails(repo: Path) -> None:
    ran: list[str] = []

    def runner(name: str) -> attest.LaneResult:
        ran.append(name)
        if name == "py-static":
            return attest.LaneResult(name, 1, 1)
        return attest.LaneResult(name, 0, 1)

    rc = attest.attest(["py-static", "rust"], root=repo, run=runner, ledger_root=repo / "ledger")
    assert rc == 1
    assert ran == ["py-static"]
    assert attest.classify_outcome(0) is attest.OutcomeKind.OK
    assert attest.classify_outcome(1) is attest.OutcomeKind.COMMAND_FAILED
    assert attest.classify_outcome(1, worker_fault=True) is attest.OutcomeKind.WORKER_FAULT


@pytestmark_git
def test_attest_skips_lane_already_attested_on_head(repo: Path) -> None:
    Repo(repo).lane("rust").run(list(PASS))
    counter = _Counting()
    assert attest.attest(["rust"], root=repo, run=counter, ledger_root=repo / "empty-ledger") == 0
    assert counter.ran == []


@pytestmark_git
def test_attest_stamps_passing_lane_on_one_tree(repo: Path) -> None:
    tree = _git(repo, "rev-parse", "HEAD^{tree}")
    names = list(attest.lanes())
    assert attest.attest(names, root=repo, run=lambda n: attest.LaneResult(n, 0, 1)) == 0
    assert _git(repo, "rev-parse", "HEAD^{tree}") == tree
    assert all(_plan(repo).values())


@pytestmark_git
def test_a_lane_that_dirties_the_tree_stamps_nothing(repo: Path) -> None:
    def run(name: str) -> attest.LaneResult:
        (repo / "src" / "lib.rs").write_text("pub fn changed() {}\n", encoding="utf-8")
        return attest.LaneResult(name, 0, 1)

    assert attest.attest(["rust"], root=repo, run=run) == 1
    assert not Trailers.parse(_git(repo, "log", "-1", "--format=%B")).attestations


@pytestmark_git
def test_a_failing_lane_stamps_nothing(repo: Path) -> None:
    before = _git(repo, "rev-parse", "HEAD")
    with pytest.raises(LaneFailed):
        Repo(repo).lane("rust").run([sys.executable, "-c", "raise SystemExit(1)"])
    assert _git(repo, "rev-parse", "HEAD") == before
    assert _plan(repo)[LINT_JOB] is False


@pytestmark_git
def test_a_dirty_tree_is_refused(repo: Path) -> None:
    (repo / "src" / "lib.rs").write_text("pub fn g() {}\n", encoding="utf-8")
    with pytest.raises(RuntimeError, match="dirty"):
        Repo(repo).lane("rust").run(list(PASS))


@pytestmark_git
def test_a_changed_tree_invalidates_the_proof(repo: Path) -> None:
    Repo(repo).lane("rust").run(list(PASS))
    (repo / "src" / "lib.rs").write_text("pub fn g() {}\n", encoding="utf-8")
    _git(repo, "commit", "-q", "-a", "--amend", "--no-edit")
    assert str(Repo(repo).verify().state(LINT_GATE)) == "wrong-tree"
    assert _plan(repo)[LINT_JOB] is False


@pytestmark_git
def test_a_rebase_keeps_the_proof_only_while_inputs_match(repo: Path) -> None:
    Repo(repo).lane("rust").run(list(PASS))
    message = _git(repo, "log", "-1", "--format=%B")
    tree = _git(repo, "rev-parse", "HEAD^{tree}").strip()
    _git(repo, "checkout", "-q", "base")
    other = _commit(repo, "README.md", "moved main\n", "main moved")
    rebased = process.run(
        ["git", "commit-tree", tree, "-p", other, "-F", "-"],
        cwd=repo,
        input=message,
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()
    _git(repo, "checkout", "-q", rebased)
    assert str(Repo(repo).verify().state(LINT_GATE)) == "valid"
    # Hosted verification requires exact parents. A copied trailer alone
    # cannot authorize a new stamp even if prooft accepts unchanged inputs.
    assert attest.pending_lanes(repo, ["rust"]) == ["rust"]
    run = _Counting()
    assert attest.attest(["rust"], root=repo, run=run) == 0
    assert run.ran == ["rust"]
    head = Repo(repo).commit()
    assert all(a.parents == head.parents for a in Trailers.parse(head.message).attestations)
    (repo / "crates" / "x" / "src").mkdir(parents=True)
    (repo / "crates" / "x" / "src" / "lib.rs").write_text("pub fn h() {}\n", encoding="utf-8")
    _git(repo, "add", "crates")
    _git(repo, "commit", "-q", "--amend", "--no-edit")
    assert str(Repo(repo).verify().state(LINT_GATE)) == "wrong-tree"


class _Counting:
    def __init__(self) -> None:
        self.ran: list[str] = []

    def __call__(self, name: str) -> attest.LaneResult:
        self.ran.append(name)
        return attest.LaneResult(name, 0, 3)


def _stamps(repo: Path) -> StrMap:
    trailers = Trailers.parse(_git(repo, "log", "-1", "--format=%B")).attestations
    return StrMap({a.gate: a.via for a in trailers})


@pytestmark_git
def test_ledger_is_shared_through_the_git_common_dir(repo: Path, tmp_path: Path) -> None:
    worktree = tmp_path / "wt"
    _git(repo, "worktree", "add", "-q", "--detach", str(worktree), "HEAD")
    expected = (repo / ".git").resolve() / "prooft-ledger"
    assert attest.ledger_dir(repo) == expected
    assert attest.ledger_dir(worktree) == expected
    first = _Counting()
    assert attest.attest(["rust"], root=repo, run=first) == 0
    assert first.ran == ["rust"]
    second = _Counting()
    assert attest.attest(["rust"], root=worktree, run=second) == 0
    assert second.ran == []
    assert _stamps(worktree)[LINT_GATE] == "reused"


@pytestmark_git
def test_a_ledger_hit_skips_the_lane_but_still_stamps_head(repo: Path) -> None:
    ledger = attest.ledger_dir(repo)
    assert attest.pending_lanes(repo, ["rust"]) == ["rust"]
    first = _Counting()
    assert attest.attest(["rust"], root=repo, run=first, ledger_root=ledger) == 0
    assert first.ran == ["rust"]
    assert _stamps(repo) == {gate: "run" for gate in RUST_GATES}
    _commit(repo, "README.md", "not a lane input\n", "docs only")
    assert not _stamps(repo)
    assert attest.pending_lanes(repo, ["rust"]) == []
    second = _Counting()
    assert attest.attest(["rust"], root=repo, run=second, ledger_root=ledger) == 0
    assert second.ran == []
    assert _stamps(repo) == {gate: "reused" for gate in RUST_GATES}
    assert str(Repo(repo).verify().state(LINT_GATE)) == "valid"


@pytestmark_git
def test_tree_change_restamps_only_from_a_fresh_ledger(repo: Path) -> None:
    from prooft.ledger import DirLedger
    from prooft.verify import verify

    r = Repo(repo)
    r.lane("rust").run(list(PASS))
    (repo / "README.md").write_text("docs only\n", encoding="utf-8")
    _git(repo, "add", "README.md")
    _git(repo, "commit", "-q", "--amend", "--no-edit")
    assert str(r.verify().state(LINT_GATE)) == "valid"
    assert attest.pending_lanes(repo, ["rust"]) == ["rust"]
    at = int(time.time()) - 3600
    DirLedger(attest.ledger_dir(repo)).record(
        "rust", r.keys(r.policy())["rust"], source="local pass", at=at
    )
    assert attest.pending_lanes(repo, ["rust"]) == []
    run = _Counting()
    assert attest.attest(["rust"], root=repo, run=run) == 0
    assert run.ran == []
    head = r.commit()
    assert set(verify(head, r.policy()).valid) == set(RUST_GATES)
    assert all(a.at == at for a in Trailers.parse(head.message).attestations)


@pytestmark_git
def test_reusing_a_ledger_entry_preserves_its_original_expiry(
    repo: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    from prooft.ledger import DirLedger

    at = int(time.time()) - 23 * 3600
    ledger = attest.ledger_dir(repo)
    r = Repo(repo)
    DirLedger(ledger).record("rust", r.keys(r.policy())["rust"], source="prior pass", at=at)
    run = _Counting()
    assert attest.attest(["rust"], root=repo, run=run) == 0
    assert not run.ran
    assert str(r.verify(now=at + 25 * 3600).state(LINT_GATE)) == "stale"
    monkeypatch.setattr(time, "time", lambda: at + 25 * 3600)
    assert attest.pending_lanes(repo, ["rust"]) == ["rust"]
    assert attest.attest(["rust"], root=repo, run=run) == 0
    assert run.ran == ["rust"]


@pytestmark_git
def test_final_verification_failure_fails_the_attestation(
    repo: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(attest, "ROOT", repo)
    monkeypatch.setattr(attest, "_prooft", lambda *_: 1)
    assert attest.attest(["rust"], root=repo, run=_Counting()) != 0


@pytestmark_git
def test_a_changed_input_misses_the_ledger(repo: Path) -> None:
    ledger = repo / "ledger"
    assert attest.attest(["rust"], root=repo, run=_Counting(), ledger_root=ledger) == 0
    _commit(repo, "src/lib.rs", "pub fn changed() {}\n", "input change")
    again = _Counting()
    assert attest.attest(["rust"], root=repo, run=again, ledger_root=ledger) == 0
    assert again.ran == ["rust"]
    assert _stamps(repo) == {gate: "run" for gate in RUST_GATES}


@pytestmark_git
def test_setup_build_pin_change_invalidates_rust_proof(repo: Path) -> None:
    path = ".github/actions/setup-build/action.yml"
    original = (ROOT / path).read_text(encoding="utf-8")
    updated, count = re.subn(r"setup-soldr@[0-9a-f]{40}", "setup-soldr@" + "a" * 40, original)
    assert count == 1
    assert updated != original
    _commit(repo, path, original, "initial setup")
    ledger = repo / "ledger"
    assert attest.attest(["rust"], root=repo, run=_Counting(), ledger_root=ledger) == 0
    _commit(repo, path, updated, "change only the setup-soldr pin")
    again = _Counting()
    assert attest.attest(["rust"], root=repo, run=again, ledger_root=ledger) == 0
    assert again.ran == ["rust"]
    assert _stamps(repo) == {gate: "run" for gate in RUST_GATES}


@pytestmark_git
def test_a_stale_or_failed_ledger_entry_reruns(repo: Path) -> None:
    from prooft.ledger import DirLedger

    ledger = repo / "ledger"
    policy = Repo(repo).policy()
    key = Repo(repo).keys(policy)["rust"]
    DirLedger(ledger).record("rust", key, source="old", at=1.0)
    run = _Counting()
    assert attest.attest(["rust"], root=repo, run=run, ledger_root=ledger) == 0
    assert run.ran == ["rust"]
    _commit(repo, "src/lib.rs", "pub fn broken() {}\n", "fails")
    assert (
        attest.attest(
            ["rust"],
            root=repo,
            run=lambda n: attest.LaneResult(n, 1, 1),
            ledger_root=ledger,
        )
        == 1
    )
    key = Repo(repo).keys(policy)["rust"]
    assert DirLedger(ledger).lookup("rust", key) is None


_INCLUDE = re.compile(r'include(?:_str|_bytes)?!\(\s*"([^"]+)"')


def test_every_lane_input_list_covers_the_files_the_crates_include() -> None:
    from prooft.keys import matches

    policy = _policy()
    assert set(policy.inputs) == set(attest.lanes())
    tracked = process.run(
        ["git", "ls-files", "*.rs"], cwd=ROOT, capture_output=True, text=True, check=True
    ).stdout.split()
    missed = []
    for rel in tracked:
        source = ROOT / rel
        text = source.read_text(encoding="utf-8", errors="replace")
        for target in _INCLUDE.findall(text):
            path = (source.parent / target).resolve()
            if not path.is_relative_to(ROOT):
                continue
            target_rel = path.relative_to(ROOT).as_posix()
            if not matches(target_rel, policy.inputs["rust"]):
                missed.append(f"rust: {rel} includes {target_rel}")
    assert not missed, missed
    for path in ("Cargo.lock", "rust-toolchain.toml", ".rustfmt.toml", "ci/attest.py", "lint"):
        assert matches(path, policy.inputs["rust"]), path
    assert matches("dylints/x/src/lib.rs", policy.inputs["rust"])


def test_py_static_inputs_cover_every_tracked_file() -> None:
    """`ci/banned_python3.py` scans the whole tree, so any edit can break the lane."""
    from prooft.keys import matches

    inputs = _policy().inputs["py-static"]
    tracked = process.run(
        ["git", "ls-files", "-z"], cwd=ROOT, capture_output=True, text=True, check=True
    ).stdout
    missed = [path for path in tracked.split("\0") if path and not matches(path, inputs)]
    assert not missed, missed


@pytestmark_git
def test_an_edit_only_a_repo_guard_reads_reruns_the_static_lane(repo: Path) -> None:
    ledger = repo / "ledger"
    assert attest.attest(["py-static"], root=repo, run=_Counting(), ledger_root=ledger) == 0
    _commit(repo, ".github/workflows/x.yml", "run: cargo xwin\n", "workflow")  # cross-lint: allow
    again = _Counting()
    assert attest.attest(["py-static"], root=repo, run=again, ledger_root=ledger) == 0
    assert again.ran == ["py-static"]


@pytestmark_git
@pytest.mark.parametrize("lane", ["py-static", "rust"])
def test_one_attested_lane_alone_never_skips_the_lint_job(repo: Path, lane: str) -> None:
    Repo(repo).lane(lane).run(list(PASS))
    assert _plan(repo)[LINT_JOB] is False


@pytestmark_git
def test_an_edited_trailer_is_rejected(repo: Path) -> None:
    Repo(repo).lane("rust").run(list(PASS))
    message = _git(repo, "log", "-1", "--format=%B").replace('"secs":0', '"secs":1')
    message = re.sub(r'"at":(\d+)', lambda m: f'"at":{int(m.group(1)) + 1}', message)
    _git(repo, "commit", "-q", "--amend", "-m", message)
    assert str(Repo(repo).verify().state(LINT_GATE)) == "bad-stamp"
    assert _plan(repo)[LINT_JOB] is False


@pytestmark_git
def test_stale_evidence_runs_hosted(repo: Path) -> None:
    Repo(repo).lane("rust").run(list(PASS))
    at = max(a.at for a in Trailers.parse(_git(repo, "log", "-1", "--format=%B")).attestations)
    plan = Repo(repo).plan("base", "HEAD", now=at + 25 * 3600)
    assert not plan.skips(LINT_JOB)


@pytestmark_git
@pytest.mark.parametrize(
    ("kwargs", "surface"),
    [
        ({"fork": True}, None),
        ({"title": "fix it [ci-full]"}, None),
        ({}, ".github/workflows/ci.yml"),
        ({}, "ci-attestations.yml"),
    ],
)
def test_untrusted_heads_skip_nothing(
    repo: Path, kwargs: dict[str, bool | str], surface: str | None
) -> None:
    if surface is not None:
        _commit(
            repo,
            surface,
            POLICY_TEXT + "# edited\n" if surface.endswith("attestations.yml") else "x\n",
            "touch",
        )
    Repo(repo).lane("rust").run(list(PASS))
    assert _plan(repo, **kwargs)[LINT_JOB] is False


@pytestmark_git
def test_the_base_policy_judges_not_the_head(repo: Path) -> None:
    """The base's policy decides which gates a job needs, whatever the head says."""
    Repo(repo).lane("py-static").run(list(PASS))
    Repo(repo).lane("rust").run(list(PASS))
    assert _plan(repo)[LINT_JOB] is True
    message = "\n".join(
        line
        for line in _git(repo, "log", "-1", "--format=%B").splitlines()
        if not line.startswith("Ci-Attestation:")
    )
    _git(repo, "commit", "-q", "--amend", "-m", message)
    assert _plan(repo)[LINT_JOB] is False


# ── ci.yml: client-optional verification and skip_lint wiring ──────────────


def _static_block() -> str:
    return CI_YML.split("\n  static:\n", 1)[1].split("\n  cache-maint:\n", 1)[0]


def test_ci_consumes_every_policy_job_output() -> None:
    static = _static_block()
    outputs = static.split("    outputs:", 1)[1].split("    steps:", 1)[0]
    for job in _policy().jobs:
        name = job.split(":", 1)[1]
        assert f"skip_{name}: ${{{{ steps.gate.outputs.skip_{name} }}}}" in outputs, job
        assert f"SKIP_{name.upper()}: ${{{{ steps.gate.outputs.skip_{name} }}}}" in static, job
    assert "# ci-plan: ci/ci_plan.py::CiPlan" in CI_YML


def test_verifier_uses_pinned_forge_ci_local_gate_verify() -> None:
    import tomllib

    ci_toml = tomllib.loads((ROOT / "ci.toml").read_text(encoding="utf-8"))
    linter = str(ci_toml["linter"])
    assert linter.startswith("forge-ci/ci.yml@"), linter
    sha = linter.removeprefix("forge-ci/ci.yml@")
    static = _static_block()
    assert "repository: forge-ci/ci.yml" in static
    assert f"ref: {sha}" in static
    step = static.split("- name: Verify lint attestations", 1)[1].split("\n      - name:", 1)[0]
    assert "github.event_name == 'merge_group'" in step
    assert "github.event_name == 'pull_request'" in step
    assert (
        "VERIFY_ATTESTATIONS: ${{ fromJSON(steps.preplan.outputs.preplan).verify_attestations }}"
        in step
    )
    assert "continue-on-error" not in step
    assert "ci_lint local-gate verify --repo . --trust --github-output" in step
    assert "forge-ci/prooft@a129070b29dfc05fddd4efe39fb151e584c03451" in (
        ROOT / "pyproject.toml"
    ).read_text(encoding="utf-8")


def test_compilation_and_tests_are_never_skipped_by_lint_attestation() -> None:
    build_step = BUILD_YML.split("- name: Build binaries and test harnesses", 1)[1].split(
        "\n      - name:", 1
    )[0]
    assert "reduced" not in build_step
    for job in ("build-linux-x64", "test-linux-x64-unit", "test-windows-x64", "test-macos-arm"):
        block = CI_YML.split(f"\n  {job}:\n", 1)[1].split("\n\n  ", 1)[0]
        assert "skip_lint" not in block, job


def test_a_remote_gate_attests_the_same_rust_lane_as_ci() -> None:
    """`run: soldr` linted Dylint on the host only, yet stamped all of `rust/all/lint`."""
    policy = (attest.ROOT / "ci-attestations.yml").read_text(encoding="utf-8")
    lane = policy.split("\n  rust:\n", 1)[1].split("\ngates:\n", 1)[0]
    assert "run: [bash, lint, --attest-lane, rust]" in lane
    script = (attest.ROOT / "lint").read_text(encoding="utf-8")
    assert 'exec "$VENV_PY" -m ci.attest --exec "${2:?lane name}"' in script
    command = attest.lanes("python")["rust"][0].argv
    assert command == ("soldr", "lint", "rust", "--check", "--cross-dylint")


def test_ci_lint_and_attestation_set_no_cargo_profile_env_vars() -> None:
    """#3482 B4: soldr hashes CARGO_PROFILE_* into verdict and Dylint cache keys."""
    import yaml

    doc = yaml.safe_load(CI_YML)
    lint_job = doc["jobs"]["lint"]
    env_maps = [lint_job.get("env") or {}] + [
        step.get("env") or {} for step in lint_job.get("steps") or [] if isinstance(step, dict)
    ]
    for env_map in env_maps:
        for key in env_map:
            assert not str(key).startswith("CARGO_PROFILE_"), key
    for env_var in (*attest.LANE_ENV, *attest._DYLINT_ENV):
        assert not env_var.key.startswith("CARGO_PROFILE_"), env_var.key
