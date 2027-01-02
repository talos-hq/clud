"""`./push`: attest a committed branch, push it, and open its PR.

    ./push                  attest Clippy, Dylint and rustfmt, push, open or reuse the PR
    ./push --cross          compatibility flag (all six targets are always covered)
    ./push --test           also run `bash test --host` (Tier 0 tests), after the lint lanes pass
    ./push --local          skip remote offload / paired Forge CI delegation and run locally
    ./push --prove-only     attest without pushing or opening a PR
    ./push --no-pr          attest and push only
    ./push --draft          open a new PR as draft (for PR stacking)
    ./push --replace-remote-head SHA  force-push with exact lease on rewritten history
    ./push --dry-run        print the steps and run nothing

The single entrypoint /grind workers and humans use to publish a change
(talos-hq/clud#2873). When `remote-gate.py` supports this repository,
`./push` compares local completion times with the Dell fleet prooft gate.
Exit 75 (`EX_TEMPFAIL`) triggers a fallback. Paired Soldr execution
requires explicit `SOLDR_REMOTE_BUILD=1` because a v1 receipt alone
requires repeating the lane locally to prove all target checks.

Set `SOLDR_PUSH_LOCAL=1` (or pass `--local`) to force local execution, or
`SOLDR_REMOTE_GATE_HOST=<host>` to target a specific fleet host instead of
`auto`. `SOLDR_REMOTE_GATE=1` disables offload as a recursion guard inside
remote gate units.

Beside the lint, `python -m ci.precheck` runs the merge queue's policy precheck
(ci-lint at `ci.toml`'s pin). A violation is printed with its rule and fix and
stops the push.

`python -m ci.attest` stamps HEAD with prooft `Ci-Attestation:` trailers for
each lane that passes (DD-225), which amends the commit, so the push uses
`--force-with-lease`. A failing lane stops the push: the gate is red, so fix
it.

Exit codes: 0 pushed, 1 a step failed, 2 usage, 3 refused (protected or
detached branch, dirty tree).
"""

from __future__ import annotations

import argparse
import os
import re
import shlex
import statistics
import sys
import time
from collections.abc import Callable, Mapping, Sequence
from concurrent.futures import Future, ThreadPoolExecutor
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

from ci import process
from ci.attest import OutcomeKind, classify_outcome, ledger_dir, pending_lanes
from ci.ci_types import EnvDict

ROOT = Path(__file__).resolve().parents[1]
REPO_SLUG = "talos-hq/clud"
PROOFT = "git+https://github.com/forge-ci/prooft@a129070b29dfc05fddd4efe39fb151e584c03451"
REMOTE_BUILD_ENABLED = "1"
RUST_LANE = "rust"
HOST_LANES = ("py-static", RUST_LANE)
CROSS_LANES: tuple[str, ...] = ()
EX_TEMPFAIL = 75


@dataclass(frozen=True)
class Step:
    name: str
    argv: tuple[str, ...]
    opens_pr: bool = False


@dataclass(frozen=True)
class PlanOptions:
    """Typed options for building the `./push` execution plan (GEN-045)."""

    python: str
    cross: bool = False
    test: bool = False
    pr: bool = True
    base: str = "main"
    push: bool = True
    remote_soldr: bool = False
    draft: bool = False
    replace_remote_head: str | None = None


def soldr_is_paired(env: Mapping[str, str], *, home: Path | None = None) -> bool:
    """Whether this host has a Forge CI pairing credential for soldr."""
    user_home = Path.home() if home is None else home
    soldr_home = env.get("SOLDR_HOME", "").strip()
    root = Path(soldr_home) if soldr_home else user_home / ".soldr"
    candidates = (
        root / "forge-ci-registration",
        user_home / ".soldr" / "forge-ci" / "credential.json",
    )
    for path in candidates:
        try:
            if path.is_file() and path.read_text(encoding="utf-8").strip():
                return True
        except OSError:
            continue
    return False


# The value `soldr` and `./push` give their own switches.
_FLAG_SET = "1"


class BranchKind(Enum):
    DETACHED = "detached"
    PROTECTED = "protected"
    FEATURE = "feature"


def parse_branch_kind(abbrev_ref: str) -> BranchKind:
    """Classify the output of `git rev-parse --abbrev-ref HEAD`."""
    if abbrev_ref in ("", "HEAD"):
        return BranchKind.DETACHED
    return BranchKind.PROTECTED if abbrev_ref in ("main", "master") else BranchKind.FEATURE


def should_bypass_remote(*, local: bool, dry_run: bool, env: Mapping[str, str]) -> bool:
    """Mirror soldr's `./push` remote bypass flags and recursion guards."""
    return (
        local
        or dry_run
        or env.get("SOLDR_PUSH_LOCAL") == _FLAG_SET
        or env.get("SOLDR_REMOTE_GATE") == _FLAG_SET
    )


def find_remote_gate(repo_root: Path, env: Mapping[str, str]) -> Path | None:
    """Locate `gh-runner/scripts/remote-gate.py` via `GH_RUNNER_ROOT` or sibling checkouts."""
    candidates: list[Path] = []
    gh_runner_root = env.get("GH_RUNNER_ROOT", "").strip()
    if gh_runner_root:
        candidates.append(Path(gh_runner_root) / "scripts" / "remote-gate.py")
    candidates.append(repo_root.parent / "gh-runner" / "scripts" / "remote-gate.py")
    candidates.append(repo_root.parent / "forge-ci" / "gh-runner" / "scripts" / "remote-gate.py")
    candidates.append(
        repo_root.parent.parent / "forge-ci" / "gh-runner" / "scripts" / "remote-gate.py"
    )
    for candidate in candidates:
        if candidate.is_file():
            return candidate
    return None


def remote_gate_supports_repo(remote_gate: Path, repo_slug: str = REPO_SLUG) -> bool:
    """Whether a `remote_gate_worker*.py` module beside `remote-gate.py` lists `repo_slug`."""
    try:
        return any(
            f'"{repo_slug}"' in module.read_text(encoding="utf-8", errors="replace")
            for module in sorted(remote_gate.parent.glob("remote_gate_worker*.py"))
        )
    except OSError:
        return False


def remote_gate_argv(remote_gate: Path, repo_root: Path, env: Mapping[str, str]) -> list[str]:
    host = env.get("SOLDR_REMOTE_GATE_HOST", "").strip() or "auto"
    return [
        "uv",
        "run",
        "--no-project",
        "python",
        str(remote_gate),
        host,
        str(repo_root),
        "--prooft",
    ]


def attest_environment(env: Mapping[str, str], *, use_remote_soldr: bool) -> EnvDict:
    """Environment for child steps: enable paired soldr remote builds when requested."""
    out = EnvDict(env)
    if use_remote_soldr:
        out.setdefault("SOLDR_REMOTE_BUILD", REMOTE_BUILD_ENABLED)
        out["CLUD_ATTEST_SOLDR_REMOTE"] = "1"
    else:
        out.pop("CLUD_ATTEST_SOLDR_REMOTE", None)
        out.pop("SOLDR_REMOTE_BUILD", None)
    return out


def plan(branch: str, options: PlanOptions) -> list[Step]:
    """The steps `./push` runs, in order. Pure, so tests pin it."""
    # Run the lint lanes before any explicitly requested tests.
    lanes = HOST_LANES + (CROSS_LANES if options.cross else ())
    attest_flags = ("--remote-soldr",) if options.remote_soldr else ()
    steps: list[Step] = [Step("attest", (options.python, "-m", "ci.attest", *attest_flags, *lanes))]
    if options.test:
        steps.append(Step("test", ("bash", "test", "--host")))
    if options.push:
        lease = (
            f"--force-with-lease=refs/heads/{branch}:{options.replace_remote_head}"
            if options.replace_remote_head
            else "--force-with-lease"
        )
        steps.append(
            Step("push", ("git", "push", lease, "-u", "origin", f"HEAD:refs/heads/{branch}"))
        )
        if options.pr:
            draft_flag = ("--draft",) if options.draft else ()
            steps.append(
                Step(
                    "pr",
                    (
                        "gh",
                        "pr",
                        "create",
                        *draft_flag,
                        "--fill",
                        "--base",
                        options.base,
                        "--head",
                        branch,
                    ),
                    opens_pr=True,
                )
            )
    return steps


def refusal(branch: str, dirty: bool) -> str | None:
    kind = parse_branch_kind(branch)
    if kind is BranchKind.DETACHED:
        return "detached HEAD: switch to a feature branch first"
    if kind is BranchKind.PROTECTED:
        return f"refusing to push {branch}: open a feature branch (git switch -c <name>)"
    if dirty:
        return "dirty tree: commit first, prooft attests commits"
    return None


@dataclass(frozen=True)
class CommandOutput:
    returncode: int
    stdout: str


def _out(argv: Sequence[str], *, timeout: int | float = 60) -> CommandOutput:
    res = process.run(
        list(argv), cwd=ROOT, capture_output=True, text=True, check=False, timeout=timeout
    )
    return CommandOutput(returncode=res.returncode, stdout=(res.stdout or "").strip())


def _step(
    argv: Sequence[str], *, env: Mapping[str, str] | None = None, timeout: int | float = 1800
) -> int:
    print(f"./push: $ {shlex.join(argv)}", flush=True)
    return process.run(
        list(argv),
        cwd=ROOT,
        env=None if env is None else dict(env),
        check=False,
        timeout=timeout,
    ).returncode


@dataclass(frozen=True)
class RouteSample:
    at: float
    duration: float


@dataclass(frozen=True)
class RouteTimings:
    """Median of up to three successful runs for the same outstanding lanes."""

    directory: Path

    def _recent(self, route: str) -> list[RouteSample]:
        now = time.time()
        try:
            lines = (self.directory / route).read_text(encoding="utf-8").splitlines()
            pairs = (line.split() for line in lines[-3:])
            samples = (RouteSample(float(at), float(duration)) for at, duration in pairs)
            return [s for s in samples if 0 <= now - s.at < 86400 and 0 < s.duration < 86400]
        except (OSError, ValueError):
            return []

    def seconds(self, route: str) -> float | None:
        durations = [s.duration for s in self._recent(route)]
        return statistics.median(durations) if durations else None

    def record(self, route: str, started: float) -> None:
        from ci.forge_env import _write_text_atomic

        samples = self._recent(route)[-2:]
        samples.append(RouteSample(time.time(), time.monotonic() - started))
        try:
            body = "".join(f"{s.at} {s.duration}\n" for s in samples)
            _write_text_atomic(self.directory / route, body)
        except OSError as exc:
            print(f"push: cannot save timing: {exc}", file=sys.stderr)

    def faster(self, candidate: str, default: str) -> bool:
        first = self.seconds(candidate)
        other = self.seconds(default)
        return first is not None and other is not None and first <= other


def _offload_remote_gate(
    remote_gate: Path,
    root: Path,
    environ: Mapping[str, str],
    runner: Callable[[Sequence[str]], int],
) -> int | None:
    code = runner(remote_gate_argv(remote_gate, root, environ))
    if code == EX_TEMPFAIL:
        outcome: OutcomeKind = classify_outcome(code, worker_fault=True)
        print(
            f"Dells unavailable or draining (outcome_kind={outcome.to_wire()}); "
            "falling back to local ./push",
            file=sys.stderr,
        )
        return None
    return code if code != 0 else None


def _parse_args(argv: Sequence[str] | None) -> argparse.Namespace:
    ap = argparse.ArgumentParser(prog="./push", description=(__doc__ or "").split("\n\n", 1)[0])
    ap.add_argument(
        "--cross", action="store_true", help="compatibility flag (cross lint is always on)"
    )
    ap.add_argument("--test", action="store_true", help="also run `bash test --host` after lint")
    ap.add_argument("--local", action="store_true", help="skip remote offload and run locally")
    ap.add_argument("--prove-only", action="store_true", help="attest without pushing")
    ap.add_argument("--no-pr", action="store_true", help="push without opening a PR")
    ap.add_argument("--draft", action="store_true", help="open a new PR as draft")
    ap.add_argument(
        "--replace-remote-head",
        metavar="SHA",
        default=None,
        help="exact 40-hex remote head SHA for --force-with-lease on rewritten history",
    )
    ap.add_argument(
        "--pipeline-fix",
        action="store_true",
        help="allow pushing when main CI or Auto Release is red (PIPE-001 override)",
    )
    ap.add_argument("--base", default="main")
    ap.add_argument("--dry-run", action="store_true")
    return ap.parse_args(argv)


def main(
    argv: Sequence[str] | None = None,
    *,
    run: Callable[[Sequence[str]], int] | None = None,
    env: Mapping[str, str] | None = None,
    repo_root: Path | None = None,
    precheck: Callable[[], int] | None = None,
) -> int:
    ns = _parse_args(argv)
    if ns.replace_remote_head is not None and not re.fullmatch(
        r"[0-9a-fA-F]{40}", ns.replace_remote_head
    ):
        msg = (
            "./push: --replace-remote-head expects a 40-char hex SHA, "
            f"got {ns.replace_remote_head!r}"
        )
        print(msg, file=sys.stderr)
        return 2
    environ = os.environ if env is None else env
    root = ROOT if repo_root is None else repo_root
    branch = _out(["git", "rev-parse", "--abbrev-ref", "HEAD"]).stdout
    status = _out(["git", "status", "--porcelain", "--untracked-files=no"]).stdout
    why = refusal(branch, bool(status))
    if why:
        print(f"./push: {why}", file=sys.stderr)
        return 3
    if run is None and environ.get("CLUD_PIPELINE_GUARD_CHECKED") != "1":
        from ci import push_pipeline_guard

        guard_rc = push_pipeline_guard.main(
            [*(argv or ()), "--branch", branch, "--repo-root", str(root)],
            env=environ,
        )
        if guard_rc != 0:
            return guard_rc
    if precheck is None and run is None:
        precheck = _run_precheck
    return _publish(ns, branch, root, environ, run, precheck)


@dataclass(frozen=True)
class AttestationRoute:
    timings: RouteTimings | None
    gate: Path | None = None
    paired: bool = False


def _select_route(
    ns: argparse.Namespace, root: Path, environ: Mapping[str, str]
) -> AttestationRoute:
    timings = None
    pending = list(HOST_LANES)
    if not ns.dry_run and (root / "ci-attestations.yml").is_file():
        pending = pending_lanes(root, HOST_LANES)
        if not pending:
            return AttestationRoute(None)
        timings = RouteTimings(ledger_dir(root) / "timings" / "-".join(pending))
    if should_bypass_remote(local=ns.local, dry_run=ns.dry_run, env=environ):
        return AttestationRoute(timings)

    gate = find_remote_gate(root, environ)
    if gate and not remote_gate_supports_repo(gate):
        gate = None
    paired = (
        RUST_LANE in pending
        and environ.get("SOLDR_REMOTE_BUILD") == REMOTE_BUILD_ENABLED
        and soldr_is_paired(environ)
    )
    if timings and not environ.get("SOLDR_REMOTE_GATE_HOST"):
        # Compare the end-to-end paired strategy (including possible local
        # fallback) separately from the independent fleet prooft worker.
        if paired and timings.faster("local", "paired-fallback"):
            paired = False
        if gate and timings.faster("paired-fallback" if paired else "local", "fleet"):
            gate = None
    return AttestationRoute(timings, gate, paired)


def _publish(
    ns: argparse.Namespace,
    branch: str,
    root: Path,
    environ: Mapping[str, str],
    run: Callable[[Sequence[str]], int] | None,
    precheck: Callable[[], int] | None = None,
) -> int:
    """Attest and publish, with the queue's policy precheck running meanwhile.

    Started first, so it overlaps the whole of the lint on every route; the
    branch is pushed only once both have passed.
    """
    if precheck is None:
        return _publish_attested(ns, branch, root, environ, run, None)
    if ns.dry_run:
        print("./push: would run precheck (ci-lint, as the merge queue does)")
        return _publish_attested(ns, branch, root, environ, run, None)
    with ThreadPoolExecutor(max_workers=1) as pool:
        verdict = pool.submit(precheck)
        return _publish_attested(ns, branch, root, environ, run, verdict)


def _run_precheck() -> int:
    return _step((sys.executable, "-m", "ci.precheck"))


def _publish_attested(
    ns: argparse.Namespace,
    branch: str,
    root: Path,
    environ: Mapping[str, str],
    run: Callable[[Sequence[str]], int] | None,
    verdict: Future[int] | None,
) -> int:
    route = _select_route(ns, root, environ)
    timings = route.timings
    use_remote_soldr = route.paired
    child_env = attest_environment(environ, use_remote_soldr=use_remote_soldr)
    runner: Callable[[Sequence[str]], int] = (
        (lambda cmd: _step(cmd, env=child_env)) if run is None else run
    )

    fleet_start: float | None = None

    def timed(cmd: Sequence[str]) -> int:
        nonlocal fleet_start
        start = time.monotonic()
        code = runner(cmd)
        if code == 0 and timings:
            if "--prooft" in cmd:
                fleet_start = start
            elif "ci.attest" in cmd:
                if fleet_start is not None:
                    timings.record("fleet", fleet_start)
                else:
                    timings.record("paired-fallback" if use_remote_soldr else "local", start)
        return code

    if route.gate:
        abort = _offload_remote_gate(route.gate, root, environ, timed)
        if abort is not None:
            return abort
    if use_remote_soldr:
        print("./push: soldr is paired with Forge CI; using remote soldr attestation", flush=True)
    steps = plan(
        branch,
        PlanOptions(
            python=sys.executable,
            cross=ns.cross,
            test=ns.test,
            pr=not ns.no_pr,
            base=ns.base,
            push=not ns.prove_only,
            remote_soldr=use_remote_soldr,
            draft=ns.draft,
            replace_remote_head=ns.replace_remote_head,
        ),
    )
    return _execute_steps(steps, branch=branch, dry_run=ns.dry_run, run=timed, verdict=verdict)


def _execute_steps(
    steps: Sequence[Step],
    *,
    branch: str,
    dry_run: bool,
    run: Callable[[Sequence[str]], int],
    verdict: Future[int] | None = None,
) -> int:
    def precheck_failed() -> bool:
        if verdict is None or verdict.result() == 0:
            return False
        print("./push: precheck failed; the branch was not pushed", file=sys.stderr)
        return True

    for step in steps:
        if step.argv[:2] == ("git", "push") and precheck_failed():
            return 1
        if dry_run:
            print(f"./push: would run {step.name}: {shlex.join(step.argv)}")
            continue
        if step.opens_pr:
            res = _out(["gh", "pr", "view", branch, "--json", "url", "-q", ".url"])
            if res.returncode == 0 and res.stdout:
                print(f"./push: PR {res.stdout}")
                continue
        code = run(step.argv)
        if code != 0:
            outcome = classify_outcome(code, worker_fault=code == EX_TEMPFAIL)
            print(
                f"./push: {step.name} failed (exit {code}, outcome_kind={outcome.to_wire()}); "
                "nothing after it ran",
                file=sys.stderr,
            )
            return 1
    # `--prove-only` has no push step to stop at.
    return 1 if precheck_failed() else 0


if __name__ == "__main__":
    sys.exit(main())
