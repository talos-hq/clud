"""Attest the hosted Rust lint lane locally or via Dell remote-gate with prooft.

    python -m ci.attest                 run the unified `rust` lane; stamp HEAD on pass
    python -m ci.attest rust            run only the named lanes
    python -m ci.attest --serial        one lane at a time (lower peak load)
    python -m ci.attest --list          print the lanes and their commands
    python -m ci.attest --exec LANE     run one lane's commands in this process

Each lane's output goes to target/attest/LANE.log; a failing lane prints its
tail.

Commit first: prooft refuses a dirty tree, and a lane that changes a tracked
file or moves HEAD stamps nothing. Each passing lane amends HEAD's message
with its `Ci-Attestation:` trailers (forge-ci/prooft, pinned in pyproject),
so run this before the first push, or push with `--force-with-lease` after.

Every lane declares `inputs` in ci-attestations.yml, so it has an input key.
A pass is recorded under that key in one ledger shared by every worktree of
the checkout (`<git common dir>/prooft-ledger`); a lane whose key already
passed there within its max age is not rerun, only stamped (DD-238).
"""

from __future__ import annotations

import os
import re
import shlex
import sys
import time
from collections.abc import Callable, Mapping, Sequence
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any

from running_process import RunningProcess

from ci import process
from ci.attest_steps import REPORT_ENV, LintLog, dylint_outputs, verified_gates
from ci.ci_types import EnvDict

ROOT = Path(__file__).resolve().parents[1]
POLICY = ROOT / "ci-attestations.yml"
# Lane names, as `ci-attestations.yml` spells them.
PY_STATIC_LANE = "py-static"
RUST_LANE = "rust"
# Each lane's full output; target/ is ignored, so writing here keeps the tree clean.
LOG_DIR = ROOT / "target" / "attest"
# Must equal `dylint-toolchain` in .github/workflows/ci.yml.
DYLINT_TOOLCHAIN = "nightly-2026-11-13"
# Never inherited by a lane: hosted jobs do not set them, and they change what
# a nested tool sees. SOLDR_PORCELAIN replaces the stdout of the `cargo
# metadata` cargo-dylint runs through soldr's shim, so Dylint finds "No
# libraries" and exits 0 without linting anything.
HOST_ONLY_ENV = ("SOLDR_PORCELAIN", REPORT_ENV, "SOLDR_REMOTE_BUILD")


# soldr's verdict ledger stays on (DD-228): a replay re-prints the recorded
# output of a pass on byte-identical inputs, so a lane right after `bash lint`
# (same host Dylint command) costs seconds. The ledger once recorded a hollow
# porcelain Dylint run as a pass (forge-ci/soldr#4175); the Dylint guard below
# reads replayed output too, and reruns a rejected replay with verdicts off.
@dataclass(frozen=True)
class EnvVar:
    key: str
    value: str


LANE_ENV: tuple[EnvVar, ...] = ()
_VERDICT_REPLAY = "inputs match a passing run"
_DYLINT_ENV: tuple[EnvVar, ...] = (EnvVar("SOLDR_FORCE_MANAGED_CARGO_SUBCOMMANDS", "1"),)


# A Dylint pass that exits 0 proves nothing unless it loaded every library
# and ran its check. Under SOLDR_PORCELAIN it printed "No libraries were
# found." and exited 0 (forge-ci/soldr#4175), and a verdict replay prints the
# recorded output of whatever pass it replays, so the guard reads the output
# either way.
_DYLINT_LIBRARY = re.compile(r"Building workspace metadata entry `([^`]+)`")
_DYLINT_CHECKED = re.compile(r"Checking with toolchain `")
_DYLINT_EMPTY = "No libraries were found"
# Every lint `dylints/clud_dylints` registers. Dylint's output names libraries,
# not lints, so the guard checks this list against the library's source.
DYLINT_LINTS = frozenset(
    {
        "ban_dirs_home_dir",
        "ban_discarded_wait_result",
        "ban_live_tui_stderr",
        "ban_manual_slash_normalize",
        "ban_raw_command_new",
        "ban_raw_local_socket_name",
        "ban_raw_pid_signal",
        "ban_raw_std_env_consts_cmp",
        "ban_raw_target_triple_string_ops",
        "ban_sqlite_open_in_loop",
        "ban_stringly_closed_set_struct_field",
        "ban_swallowed_child_stdio",
        "ban_tool_argv_outside_manifest",
        "ban_untimed_blocking",
        "enforce_lokr_boundary",
        "enforce_platform_boundary",
    }
)
_LINT_MODULE = re.compile(r"^    (\w+)::register_lints\(sess, lint_store\);$", re.MULTILINE)
_LINT_DECLARED = re.compile(r"^    pub ([A-Z][A-Z0-9_]*),$", re.MULTILINE)
_LINT_LIST = re.compile(r"^    lint_store\.register_lints\(&\[([^]]*)\]\);$", re.MULTILINE)


def dylint_libraries(root: Path = ROOT) -> frozenset[str]:
    """`[workspace.metadata.dylint] libraries = [{ path = "dylints/*" }]`."""
    return frozenset(path.parent.name for path in (root / "dylints").glob("*/Cargo.toml"))


def registered_lints(root: Path = ROOT) -> frozenset[str]:
    """The lints `clud_dylints`'s `register_lints` registers, read from its source.

    A module registers the lints it declares, unless it writes its own
    `lint_store.register_lints(&[...])` list; then only the listed ones count.
    """
    src = root / "dylints" / "clud_dylints" / "src"
    names: set[str] = set()
    for module in _LINT_MODULE.findall((src / "lib.rs").read_text(encoding="utf-8")):
        text = (src / f"{module}.rs").read_text(encoding="utf-8")
        declared = set(_LINT_DECLARED.findall(text))
        listed = _LINT_LIST.search(text)
        if listed:
            declared &= {name.strip() for name in listed.group(1).split(",")}
        names.update(name.lower() for name in declared)
    return frozenset(names)


def dylint_pass_problem(
    lines: Sequence[str], libraries: frozenset[str], root: Path = ROOT
) -> str | None:
    """Why a successful Dylint pass of `soldr lint` is not evidence, or None."""
    if not libraries:
        return "no Dylint libraries under dylints/"
    if any(_DYLINT_EMPTY in line for line in lines):
        return "Dylint found no libraries and linted nothing (a hollow pass)"
    built = {match.group(1) for line in lines for match in _DYLINT_LIBRARY.finditer(line)}
    missing = sorted(libraries - built)
    if missing:
        return f"Dylint did not load {', '.join(missing)} ({len(built)}/{len(libraries)} libraries)"
    if not any(_DYLINT_CHECKED.search(line) for line in lines):
        return "Dylint loaded its libraries but never ran the check"
    unregistered = sorted(DYLINT_LINTS - registered_lints(root))
    if unregistered:
        return f"the Dylint library does not register {', '.join(unregistered)}"
    return None


@dataclass(frozen=True)
class Step:
    """One command of a lane: argv, a repo-relative cwd, env to set and unset.

    `dylint_guard` marks a `soldr lint` run with a Dylint pass whose output must prove
    it linted (`dylint_pass_problem`).
    """

    argv: tuple[str, ...]
    cwd: str = "."
    env: tuple[EnvVar, ...] = ()
    unset: tuple[str, ...] = field(default=())
    dylint_guard: bool = False

    def environment(self, base: dict[str, str]) -> EnvDict:
        dropped = {*HOST_ONLY_ENV, *self.unset}
        env = EnvDict({key: value for key, value in base.items() if key not in dropped})
        for pair in LANE_ENV:
            env[pair.key] = pair.value
        for pair in self.env:
            env[pair.key] = pair.value
        return env


def dylint_driver_path(environ: Mapping[str, str]) -> Path:
    """The verified Dylint driver root: the caller's `DYLINT_DRIVER_PATH`, else soldr's.

    soldr resolves the same way (`dylint_driver.rs::driver_root`) and stages
    each prebuilt driver there under both `<channel>-<host>` and the short
    `<channel>` name (soldr 0.9.47+). It exports the variable only to the
    cargo-dylint it launches; setup-soldr exports it job-wide on a runner.
    """
    explicit = environ.get("DYLINT_DRIVER_PATH")
    if explicit:
        return Path(explicit)
    home = environ.get("SOLDR_HOME")
    return (Path(home) if home else Path.home() / ".soldr") / "dylint" / "drivers"


def check_dylint_driver(environ: Mapping[str, str]) -> int:
    """`_dylint.yml`'s `test -f` checks: the short-name driver dylint_testing asks for.

    Without it, the library's UI tests build `dylint_driver`
    from crates.io, which fails with "Could not parse toolchain".
    """
    driver = dylint_driver_path(environ) / DYLINT_TOOLCHAIN / "dylint-driver"
    if driver.is_file():
        print(f"attest: Dylint driver {driver}", flush=True)
        return 0
    print(
        f"attest: no verified Dylint driver at {driver}; run `soldr dylint prepare` "
        "(soldr 0.9.47+ stages the short channel name) or set DYLINT_DRIVER_PATH",
        file=sys.stderr,
    )
    return 1


def _dylint_fmt_steps() -> tuple[Step, ...]:
    """`ci.yml:lint`'s "Check dylint formatting" step.

    The `dylints/*` crates are outside the workspace, so the root `soldr lint`
    never formats them; without these, an attested skip would drop the check.
    """
    unset = ("RUSTUP_TOOLCHAIN",)
    add = ("soldr", "rustup", "component", "add", "--toolchain", DYLINT_TOOLCHAIN, "rustfmt")
    return (
        Step(add, unset=unset),
        *(
            Step(
                ("soldr", "lint", "rust", "--check", "--host-only", "--only", "fmt"),
                cwd=f"dylints/{name}",
                unset=unset,
            )
            for name in sorted(dylint_libraries())
        ),
    )


def _rust_lane() -> tuple[Step, ...]:
    """The Rust half of `ci.yml:lint`: `soldr lint` on all 6 targets (RUST-034), dylint fmt."""
    return (
        Step(
            ("soldr", "lint", "rust", "--check", "--cross-dylint"),
            env=_DYLINT_ENV,
            dylint_guard=True,
        ),
        *_dylint_fmt_steps(),
    )


class OutcomeKind(Enum):
    OK = "ok"
    COMMAND_FAILED = "command_failed"
    WORKER_FAULT = "worker_fault"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value


def classify_outcome(code: int, *, worker_fault: bool = False) -> OutcomeKind:
    """Classify a lint/attestation exit under GEN-036's typed taxonomy."""
    if code == 0:
        return OutcomeKind.OK
    return OutcomeKind.WORKER_FAULT if worker_fault else OutcomeKind.COMMAND_FAILED


def _wait_rc(proc: RunningProcess) -> int:
    code = proc.wait()
    return code if isinstance(code, int) else 1


def _py_static_lane(python: str) -> tuple[Step, ...]:
    """Fast Python & shell static lane (`GATE-020`, `GATE-021`, `GEN-036`)."""
    return (Step((python, "-m", "ci.lint", "--static-only", "--attested-rustfmt")),)


class LaneMap(dict[str, tuple[Step, ...]]):
    """Mapping from attestation lane name to its ordered steps."""


@dataclass(frozen=True)
class StepRun:
    returncode: int
    lines: list[str]


@dataclass(frozen=True)
class GuardedStepRun:
    returncode: int
    problem: str | None
    replay: bool = False


@dataclass(frozen=True)
class LaneBatch:
    results: list[LaneResult]
    remaining: list[str]


def lanes(python: str = sys.executable) -> LaneMap:
    """Every lane in ci-attestations.yml, by name, ordered cheapest-first (GEN-036)."""
    return LaneMap(
        {
            PY_STATIC_LANE: _py_static_lane(python),
            RUST_LANE: _rust_lane(),
        }
    )


def _run_step(step: Step, env: dict[str, str]) -> StepRun:
    """Run one step, streaming its merged output; keep the lines a guard reads."""
    if not step.dylint_guard:
        return StepRun(
            returncode=process.run(
                list(step.argv), cwd=ROOT / step.cwd, env=env, timeout=1800
            ).returncode,
            lines=[],
        )
    proc = RunningProcess(list(step.argv), cwd=ROOT / step.cwd, env=env)
    lines: list[str] = []
    for line in proc.line_iter(timeout=None):
        print(line, flush=True)
        lines.append(line)
    return StepRun(returncode=_wait_rc(proc), lines=lines)


def _lint_evidence(
    report: Path, log: LintLog, output: Sequence[str], libraries: frozenset[str]
) -> GuardedStepRun:
    try:
        gates = verified_gates(report, POLICY)
        lines = log.read(output)
        sections = dylint_outputs(gates, lines)
    except (OSError, ValueError) as exc:
        return GuardedStepRun(0, f"invalid Soldr lint evidence ({exc})")
    for section in sections:
        problem = dylint_pass_problem(section.lines, libraries)
        if problem:
            return GuardedStepRun(
                0, f"{section.target}: {problem}", any(_VERDICT_REPLAY in line for line in lines)
            )
    return GuardedStepRun(0, None)


def _lint_attempt(step: Step, env: dict[str, str], libraries: frozenset[str]) -> GuardedStepRun:
    # Every run and retry owns a new report. An inherited file cannot attest HEAD.
    with TemporaryDirectory(prefix="clud-lint-") as scratch:
        report = Path(scratch).resolve() / "steps.json"
        # Only the outer lint process may use porcelain. Soldr scrubs the
        # switch before running cargo children and frames their captured logs.
        log = LintLog.begin(env)
        result = _run_step(step, {**env, REPORT_ENV: str(report), "SOLDR_PORCELAIN": "1"})
        if result.returncode:
            return GuardedStepRun(result.returncode, None)
        return _lint_evidence(report, log, result.lines, libraries)


def _guarded_step(
    name: str, step: Step, env: dict[str, str], libraries: frozenset[str]
) -> GuardedStepRun:
    """Run a step; for a Dylint pass, also return why its output is not evidence.

    A replayed verdict that the guard rejects is rerun once with the ledger
    off, so a poisoned record costs a real run instead of a failed lane.
    """
    if not step.dylint_guard:
        return GuardedStepRun(returncode=_run_step(step, env).returncode, problem=None)
    attempt = _lint_attempt(step, env, libraries)
    if attempt.problem and attempt.replay:
        print(
            f"attest: lane {name}: replayed verdict rejected ({attempt.problem}); rerunning",
            flush=True,
        )
        return _lint_attempt(step, {**env, "SOLDR_VERDICTS": "off"}, libraries)
    return attempt


def exec_lane(
    name: str,
    steps: Sequence[Step],
    *,
    environ: dict[str, str] | None = None,
    libraries: frozenset[str] | None = None,
) -> int:
    """Run one lane's steps in order; the first failure, or a hollow Dylint pass, ends it."""
    base = dict(os.environ if environ is None else environ)
    libs = dylint_libraries() if libraries is None else libraries
    for step in steps:
        print(f"+ [{name}] ({step.cwd}) {shlex.join(step.argv)}", flush=True)
        outcome = _guarded_step(name, step, step.environment(base), libs)
        if outcome.problem:
            print(f"attest: lane {name}: {outcome.problem}; it stamps nothing", file=sys.stderr)
            return 1
        if outcome.returncode != 0:
            print(
                f"attest: lane {name} failed (exit {outcome.returncode}); it stamps nothing",
                file=sys.stderr,
            )
            return outcome.returncode
    return 0


def _prooft(*args: str) -> int:
    return process.run(
        [sys.executable, "-m", "prooft.cli", "-C", str(ROOT), *args],
        cwd=ROOT,
        timeout=120,
    ).returncode


@dataclass(frozen=True)
class LaneResult:
    name: str
    code: int
    secs: int
    reused: bool = False
    outcome_kind: OutcomeKind = OutcomeKind.OK
    proof_at: int | None = None

    def __post_init__(self) -> None:
        if self.code != 0 and self.outcome_kind is OutcomeKind.OK:
            object.__setattr__(self, "outcome_kind", classify_outcome(self.code))


LEDGER_DIR = "prooft-ledger"
REMOTE_SOLDR_LANES = frozenset({RUST_LANE})
_REMOTE_SOLDR_ENV = (
    ("SOLDR_REMOTE_BUILD", "1"),
    ("SOLDR_FORCE_MANAGED_CARGO_SUBCOMMANDS", "1"),
)


def _remote_soldr_env(base: Mapping[str, str]) -> EnvDict:
    dropped = {*HOST_ONLY_ENV}
    env = EnvDict({key: value for key, value in base.items() if key not in dropped})
    env.update(_REMOTE_SOLDR_ENV)
    return env


def run_remote_soldr_host_lint(todo: Sequence[str], log_dir: Path = LOG_DIR) -> LaneBatch:
    """Run unified `soldr lint --check --cross-dylint` in one paired Forge CI soldr session.

    Returns `LaneBatch(results, remaining)` where `results` holds passing or failed
    results for the covered rust lane and `remaining` holds lanes still to run
    individually (or falling back locally if the Dylint guard rejects a hollow pass).
    """
    covered = [name for name in todo if name in REMOTE_SOLDR_LANES]
    if not covered:
        return LaneBatch(results=[], remaining=list(todo))
    log_dir.mkdir(parents=True, exist_ok=True)
    log = log_dir / "remote-soldr.log"
    started = time.monotonic()
    argv = ["soldr", "lint", "rust", "--check", "--cross-dylint"]
    print(
        f"attest: paired soldr remote lint for {', '.join(covered)}: {shlex.join(argv)}",
        flush=True,
    )
    with TemporaryDirectory(prefix="clud-paired-") as scratch:
        report = Path(scratch).resolve() / "steps.json"
        return _run_paired(todo, covered, argv, log, started, report)


def _run_paired(
    todo: Sequence[str],
    covered: list[str],
    argv: list[str],
    log: Path,
    started: float,
    report: Path,
) -> LaneBatch:
    env = _remote_soldr_env(os.environ)
    env[REPORT_ENV] = str(report)
    env["SOLDR_PORCELAIN"] = "1"
    lint_log = LintLog.begin(env)
    proc = RunningProcess(argv, cwd=ROOT, env=env)
    lines: list[str] = []
    with log.open("w", encoding="utf-8", errors="replace") as handle:
        for line in proc.line_iter(timeout=None):
            handle.write(line + "\n")
            handle.flush()
            lines.append(line)
    code = _wait_rc(proc)
    secs = int(time.monotonic() - started)
    worker_fault = code != 0 and any(
        marker in line
        for line in lines
        for marker in (
            "lost the connection to the soldr daemon",
            "connection refused",
            "timed out",
            "EX_TEMPFAIL",
        )
    )
    outcome = classify_outcome(code, worker_fault=worker_fault)
    verdict = "passed" if code == 0 else f"FAILED (exit {code})"
    print(
        f"attest: remote soldr lint {verdict} in {secs} s "
        f"(outcome_kind={outcome.to_wire()}); log {log}",
        flush=True,
    )
    if code != 0:
        print("\n".join(f"  [remote-soldr] {line}" for line in lines[-40:]), flush=True)
        return LaneBatch(
            results=[LaneResult(name, code, secs, outcome_kind=outcome) for name in covered],
            remaining=[name for name in todo if name not in REMOTE_SOLDR_LANES],
        )
    remaining = [name for name in todo if name not in REMOTE_SOLDR_LANES]
    completed: list[LaneResult] = []
    for name in covered:
        if name == RUST_LANE:
            # A v1 receipt path says nothing about target coverage. Only the
            # local fallback emits a complete report from this invocation.
            problem = _lint_evidence(report, lint_log, lines, dylint_libraries()).problem
            if problem:
                print(
                    f"attest: remote-soldr rust rejected ({problem}); falling back to lane",
                    flush=True,
                )
                remaining.append(name)
                continue
            # The paired session runs only `soldr lint`; finish the lane here.
            code = exec_lane(name, _dylint_fmt_steps())
            secs = int(time.monotonic() - started)
        completed.append(LaneResult(name, code, secs))
    return LaneBatch(results=completed, remaining=remaining)


def ledger_dir(root: Path = ROOT) -> Path:
    """`<git common dir>/prooft-ledger`: one directory every worktree of the clone shares."""
    out = process.run(
        ["git", "rev-parse", "--git-common-dir"],
        cwd=root,
        capture_output=True,
        text=True,
        check=True,
        timeout=30,
    ).stdout.strip()
    common = Path(out)
    return (common if common.is_absolute() else root / common).resolve() / LEDGER_DIR


def run_lane_child(name: str, log_dir: Path = LOG_DIR) -> LaneResult:
    """Run `--exec NAME` in a child, teeing its merged output to `<log_dir>/NAME.log`."""
    log_dir.mkdir(parents=True, exist_ok=True)
    log = log_dir / f"{name}.log"
    started = time.monotonic()
    proc = RunningProcess(
        [sys.executable, "-m", "ci.attest", "--exec", name], cwd=ROOT, env=dict(os.environ)
    )
    with log.open("w", encoding="utf-8", errors="replace") as handle:
        for line in proc.line_iter(timeout=None):
            handle.write(line + "\n")
            handle.flush()
    code = _wait_rc(proc)
    secs = int(time.monotonic() - started)
    outcome = classify_outcome(code)
    verdict = "passed" if code == 0 else f"FAILED (exit {code})"
    print(
        f"attest: lane {name} {verdict} in {secs} s (outcome_kind={outcome.to_wire()}); log {log}",
        flush=True,
    )
    if code != 0:
        tail = log.read_text(encoding="utf-8", errors="replace").splitlines()[-40:]
        print("\n".join(f"  [{name}] {line}" for line in tail), flush=True)
    return LaneResult(name, code, secs, outcome_kind=outcome)


def _run_todo_lanes(
    todo: Sequence[str],
    *,
    parallel: bool,
    run: Callable[[str], LaneResult],
    remote_soldr: bool,
    root: Path,
    fail_fast: bool = True,
) -> list[LaneResult]:
    """Run fast static lanes before heavy Rust lanes; stop early on fail-fast (GEN-036)."""
    results: list[LaneResult] = []
    fast_lanes = [name for name in todo if name == PY_STATIC_LANE]
    heavy_lanes = [name for name in todo if name != PY_STATIC_LANE]
    if fast_lanes:
        fast_results = run_lanes(fast_lanes, parallel=False, run=run)
        results.extend(fast_results)
        if fail_fast and any(r.code != 0 for r in fast_results):
            return results
    remote_results: list[LaneResult] = []
    remaining: Sequence[str] = heavy_lanes
    if remote_soldr and root == ROOT and heavy_lanes:
        batch = run_remote_soldr_host_lint(heavy_lanes)
        remote_results, remaining = batch.results, batch.remaining
        results.extend(remote_results)
        if fail_fast and any(r.code != 0 for r in remote_results):
            return results
    results.extend(run_lanes(remaining, parallel=parallel, run=run))
    return results


def run_lanes(
    names: Sequence[str],
    *,
    parallel: bool = True,
    run: Callable[[str], LaneResult] = run_lane_child,
) -> list[LaneResult]:
    """Every lane at once (soldr's daemon caps the compiles), or one after another."""
    if not parallel or len(names) < 2:
        return [run(name) for name in names]
    with ThreadPoolExecutor(max_workers=len(names)) as pool:
        return list(pool.map(run, names))


def _partition_lanes(
    names: Sequence[str],
    policy: Any,
    valid_gates: set[str],
    keys: Mapping[str, str],
    ledger: Any,
    now: float,
) -> LaneBatch:
    from prooft.verify import fresh

    reused: list[LaneResult] = []
    todo: list[str] = []
    for name in names:
        lane_gates = policy.lane_gates(name)
        if lane_gates and all(gate.path in valid_gates for gate in lane_gates):
            print(f"attest: lane {name} already attested on HEAD", flush=True)
            continue
        key = keys.get(name, "")
        proof = ledger.lookup(name, key) if key else None
        if proof and fresh(proof.at, now, policy.max_age_seconds(name)):
            print(
                f"attest: lane {name} skipped: key {key[:12]} passed ({proof.source})", flush=True
            )
            reused.append(LaneResult(name, 0, 0, reused=True, proof_at=int(proof.at)))
        else:
            todo.append(name)
    return LaneBatch(results=reused, remaining=todo)


def _exact_gates(head: Any, policy: Any) -> set[str]:
    """Match hosted verification. Repo.verify relaxes tree and parent checks
    for unchanged input keys. Only the local ledger may authorize restamping.
    """
    from prooft.verify import verify

    return set(verify(head, policy).valid)


def pending_lanes(root: Path, names: Sequence[str]) -> list[str]:
    """Estimate work before offload. The stamping process always rechecks it."""
    import prooft
    from prooft.ledger import DirLedger

    repo = prooft.open(root)
    policy = repo.policy()
    head = repo.commit()
    return _partition_lanes(
        names,
        policy,
        _exact_gates(head, policy),
        repo.keys(policy, head.sha),
        DirLedger(ledger_dir(root)),
        time.time(),
    ).remaining


def attest(
    names: Sequence[str],
    *,
    parallel: bool = True,
    root: Path = ROOT,
    run: Callable[[str], LaneResult] = run_lane_child,
    ledger_root: Path | None = None,
    remote_soldr: bool = False,
    fail_fast: bool = True,
) -> int:
    """Run the lanes, then stamp HEAD once per lane that passed.

    `prooft run` cannot share HEAD between concurrent lanes (each amends it),
    so this applies its rules around the whole batch instead: a clean tree
    before, the same HEAD and a clean tree after, and only then one
    `LaneRun.record` per passing lane. Recording amends only the message, so
    every stamp binds the same tree and parents.

    A lane whose input key has a fresh pass in the shared ledger is not run;
    it is stamped `via: reused` under the same key. A lane that runs and
    passes is written to the ledger. The ledger is local evidence only: no
    hosted job reads it, and the merge queue reads no attestation at all.
    """
    import prooft
    from prooft.ledger import DirLedger

    repo = prooft.open(root)
    if not repo.git.is_clean():
        print("attest: dirty tree: commit first, prooft attests commits", file=sys.stderr)
        return 2
    head = repo.commit()
    before = head.sha
    policy = repo.policy()
    valid_gates = _exact_gates(head, policy)
    keys = repo.keys(policy, before)
    ledger = DirLedger(ledger_dir(root) if ledger_root is None else ledger_root)
    partition = _partition_lanes(names, policy, valid_gates, keys, ledger, time.time())
    reused, todo = partition.results, partition.remaining
    todo_results = _run_todo_lanes(
        todo,
        parallel=parallel,
        run=run,
        remote_soldr=remote_soldr,
        root=root,
        fail_fast=fail_fast,
    )
    results = [*reused, *todo_results]
    if repo.commit().sha != before or not repo.git.is_clean():
        print(
            "attest: a lane moved HEAD or changed tracked files; nothing stamped", file=sys.stderr
        )
        return 1
    for result in results:
        if result.code != 0:
            continue
        via = "reused" if result.reused else "run"
        repo.lane(result.name, policy=policy).record(secs=result.secs, via=via, at=result.proof_at)
        if not result.reused and keys.get(result.name):
            ledger.record(result.name, keys[result.name], source=f"local run on {before[:12]}")
    failed = [r.name for r in results if r.code != 0]
    verification = _prooft("verify") if root == ROOT else 0
    if failed:
        print(f"attest: not attested (CI runs them): {', '.join(failed)}", file=sys.stderr)
        return 1
    return verification


def _print_lanes(table: dict[str, tuple[Step, ...]]) -> int:
    for name, steps in table.items():
        print(name)
        for step in steps:
            print(f"  ({step.cwd}) {shlex.join(step.argv)}")
    return 0


def main(argv: Sequence[str] | None = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    table = lanes()
    if args[:1] == ["--list"]:
        return _print_lanes(table)
    if args == ["--check-driver"]:
        return check_dylint_driver(os.environ)
    if args[:1] == ["--exec"]:
        if len(args) != 2 or args[1] not in table:
            print(f"usage: python -m ci.attest --exec {{{','.join(table)}}}", file=sys.stderr)
            return 2
        return exec_lane(args[1], table[args[1]])
    serial = "--serial" in args
    fail_fast = "--no-fail-fast" not in args
    from src.clud import _env as clud_env
    from src.clud._env import EnvKey

    remote_soldr = "--remote-soldr" in args or clud_env.flag(EnvKey.CLUD_ATTEST_SOLDR_REMOTE)
    args = [
        arg
        for arg in args
        if arg not in ("--serial", "--remote-soldr", "--fail-fast", "--no-fail-fast")
    ]
    unknown = [name for name in args if name not in table]
    if unknown:
        print(
            f"attest: unknown lane(s) {', '.join(unknown)}; known: {', '.join(table)}",
            file=sys.stderr,
        )
        return 2
    return attest(
        args or list(table),
        parallel=not serial,
        remote_soldr=remote_soldr,
        fail_fast=fail_fast,
    )


if __name__ == "__main__":
    sys.exit(main())
