"""`./push`: attest the committed branch, push it, open its PR (#2873).

`/grind`'s gate detection (`grind/detect_gate.py`) treats a repository's
`./push` as its whole local gate, so these tests pin what clud's runs and
what it refuses.
"""

from __future__ import annotations

import pathlib
import shlex
import sys
from collections.abc import Sequence

import pytest

from ci import push
from src.clud import _env


def _argv(steps: list[push.Step]) -> list[str]:
    return [shlex.join(s.argv) for s in steps]


def test_default_plan_attests_host_lanes_pushes_and_opens_a_pr() -> None:
    steps = push.plan("feat/x", push.PlanOptions(python="py", cross=False, test=False, pr=True))
    assert [s.name for s in steps] == ["attest", "push", "pr"]
    assert _argv(steps)[0] == "py -m ci.attest py-static rust"
    # prooft amends HEAD's message, so the push needs a lease.
    assert _argv(steps)[1] == "git push --force-with-lease -u origin HEAD:refs/heads/feat/x"
    assert _argv(steps)[2] == "gh pr create --fill --base main --head feat/x"
    assert (
        push.PROOFT
        == "git+https://github.com/forge-ci/prooft@a129070b29dfc05fddd4efe39fb151e584c03451"
    )
    root_push = (push.ROOT / "push").read_text(encoding="utf-8")
    assert push.PROOFT in root_push


def test_cross_and_test_flags_extend_the_plan() -> None:
    steps = push.plan(
        "feat/x", push.PlanOptions(python="py", cross=True, test=True, pr=False, base="dev")
    )
    # Lint (the attested lanes) runs before the unit tests.
    assert [s.name for s in steps] == ["attest", "test", "push"]
    assert _argv(steps)[1] == "bash test --host"
    for lane in push.CROSS_LANES:
        assert lane in _argv(steps)[0]


@pytest.mark.parametrize(
    ("branch", "dirty", "needle"),
    [
        ("main", False, "refusing to push main"),
        ("master", False, "refusing to push master"),
        ("HEAD", False, "detached"),
        ("", False, "detached"),
        ("feat/x", True, "dirty tree"),
    ],
)
def test_refusals(branch: str, dirty: bool, needle: str) -> None:
    why = push.refusal(branch, dirty)
    assert why is not None
    assert needle in why


def test_a_feature_branch_with_a_clean_tree_is_allowed() -> None:
    assert push.refusal("feat/x", dirty=False) is None


def test_a_failing_step_stops_everything_after_it(monkeypatch: pytest.MonkeyPatch) -> None:
    answers = {("git", "rev-parse"): "feat/x", ("git", "status"): ""}
    monkeypatch.setattr(
        push, "_out", lambda argv: push.CommandOutput(0, answers.get(tuple(argv[:2]), ""))
    )
    monkeypatch.setattr(push, "find_remote_gate", lambda *_, **__: None)
    monkeypatch.setattr(push, "soldr_is_paired", lambda *_, **__: False)
    ran: list[str] = []

    def run(argv: Sequence[str]) -> int:
        ran.append(argv[2] if argv[0] == sys.executable else argv[0])
        return 1 if argv[0] == sys.executable else 0

    assert push.main([], run=run) == 1
    assert ran == ["ci.attest"]


def test_an_existing_pr_is_reused(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    url = "https://github.com/talos-hq/clud/pull/1"
    answers = {("git", "rev-parse"): "feat/x", ("git", "status"): "", ("gh", "pr"): url}
    monkeypatch.setattr(
        push, "_out", lambda argv: push.CommandOutput(0, answers.get(tuple(argv[:2]), ""))
    )
    monkeypatch.setattr(push, "find_remote_gate", lambda *_, **__: None)
    monkeypatch.setattr(push, "soldr_is_paired", lambda *_, **__: False)
    ran: list[str] = []
    assert push.main([], run=lambda argv: ran.append(argv[0]) or 0) == 0
    assert "gh" not in ran
    assert url in capsys.readouterr().out


def test_refused_branch_exits_3(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(
        push, "_out", lambda argv: push.CommandOutput(0, "main" if argv[1] == "rev-parse" else "")
    )
    assert push.main([], run=lambda argv: 0) == 3


def test_soldr_pairing_detection_checks_registration_and_credential(tmp_path) -> None:
    home = tmp_path / "home"
    soldr_home = tmp_path / "soldr-home"
    assert not push.soldr_is_paired({}, home=home)

    reg = soldr_home / "forge-ci-registration"
    reg.parent.mkdir(parents=True)
    reg.write_text("   \n", encoding="utf-8")
    assert not push.soldr_is_paired({"SOLDR_HOME": str(soldr_home)}, home=home)

    reg.write_text("tok-123\n", encoding="utf-8")
    assert push.soldr_is_paired({"SOLDR_HOME": str(soldr_home)}, home=home)

    cred = home / ".soldr" / "forge-ci" / "credential.json"
    cred.parent.mkdir(parents=True)
    cred.write_text('{"token":"abc"}', encoding="utf-8")
    assert push.soldr_is_paired({}, home=home)


def test_remote_bypass_and_prove_only_plan() -> None:
    assert push.should_bypass_remote(local=True, dry_run=False, env={})
    assert push.should_bypass_remote(local=False, dry_run=True, env={})
    assert push.should_bypass_remote(local=False, dry_run=False, env={"SOLDR_PUSH_LOCAL": "1"})
    assert push.should_bypass_remote(local=False, dry_run=False, env={"SOLDR_REMOTE_GATE": "1"})
    assert not push.should_bypass_remote(local=False, dry_run=False, env={})

    steps = push.plan(
        "feat/x",
        push.PlanOptions(
            python="py", cross=False, test=False, pr=True, push=False, remote_soldr=True
        ),
    )
    assert [s.name for s in steps] == ["attest"]
    assert _argv(steps)[0] == "py -m ci.attest --remote-soldr py-static rust"


@pytest.mark.parametrize("remote", [None, "0", "1"])
def test_paired_soldr_requires_explicit_opt_in_unless_local(
    monkeypatch: pytest.MonkeyPatch, tmp_path, remote
) -> None:
    answers = {("git", "rev-parse"): "feat/x", ("git", "status"): ""}
    monkeypatch.setattr(
        push, "_out", lambda argv: push.CommandOutput(0, answers.get(tuple(argv[:2]), ""))
    )
    monkeypatch.setattr(push, "soldr_is_paired", lambda env: True)
    monkeypatch.setattr(push, "find_remote_gate", lambda root, env: None)

    env = {} if remote is None else {"SOLDR_REMOTE_BUILD": remote}
    seen_remote: list[tuple[str, ...]] = []
    rc = push.main(
        ["--prove-only"],
        run=lambda argv: seen_remote.append(tuple(argv)) or 0,
        env=env,
        repo_root=tmp_path,
    )
    assert rc == 0
    assert ("--remote-soldr" in seen_remote[0]) == (remote == "1")

    seen_local: list[tuple[str, ...]] = []
    rc = push.main(
        ["--local", "--prove-only"],
        run=lambda argv: seen_local.append(tuple(argv)) or 0,
        env=env,
        repo_root=tmp_path,
    )
    assert rc == 0
    assert "--remote-soldr" not in seen_local[0]


def test_remote_gate_offload_falls_back_on_tempfail_and_aborts_on_failure(
    monkeypatch: pytest.MonkeyPatch, tmp_path
) -> None:
    scripts = tmp_path / "gh-runner" / "scripts"
    scripts.mkdir(parents=True)
    gate = scripts / "remote-gate.py"
    gate.write_text("#!/usr/bin/env python\n", encoding="utf-8")
    worker = scripts / "remote_gate_worker.py"
    worker.write_text('PROOFT_ADAPTERS = {"clud": {"repo": "talos-hq/clud"}}\n', encoding="utf-8")

    answers = {("git", "rev-parse"): "feat/x", ("git", "status"): ""}
    monkeypatch.setattr(
        push, "_out", lambda argv: push.CommandOutput(0, answers.get(tuple(argv[:2]), ""))
    )
    monkeypatch.setattr(push, "soldr_is_paired", lambda env: False)

    env = {"GH_RUNNER_ROOT": str(tmp_path / "gh-runner")}
    calls: list[list[str]] = []

    def tempfail_then_ok(argv: Sequence[str]) -> int:
        calls.append(list(argv))
        return push.EX_TEMPFAIL if str(gate) in argv else 0

    rc = push.main(["--prove-only"], run=tempfail_then_ok, env=env, repo_root=tmp_path)
    assert rc == 0
    assert any(str(gate) in c for c in calls)
    assert any("ci.attest" in c for c in calls)

    calls.clear()
    rc = push.main(
        ["--prove-only"],
        run=lambda argv: calls.append(list(argv)) or 1,
        env=env,
        repo_root=tmp_path,
    )
    assert rc == 1
    assert len(calls) == 1
    assert str(gate) in calls[0]


def test_attest_environment_sets_soldr_remote_build_only_when_enabled() -> None:
    assert "SOLDR_REMOTE_BUILD" not in push.attest_environment({}, use_remote_soldr=False)
    enabled = push.attest_environment({}, use_remote_soldr=True)
    assert enabled["SOLDR_REMOTE_BUILD"] == "1"
    assert enabled["CLUD_ATTEST_SOLDR_REMOTE"] == "1"
    explicit = push.attest_environment({"SOLDR_REMOTE_BUILD": "0"}, use_remote_soldr=True)
    assert explicit["SOLDR_REMOTE_BUILD"] == "0"


def test_draft_and_replace_remote_head_flags_in_plan() -> None:
    old_sha = "a" * 40
    steps = push.plan(
        "feat/x",
        push.PlanOptions(
            python="py",
            cross=False,
            test=False,
            pr=True,
            draft=True,
            replace_remote_head=old_sha,
        ),
    )
    assert [s.name for s in steps] == ["attest", "push", "pr"]
    expected_push = (
        f"git push --force-with-lease=refs/heads/feat/x:{old_sha} -u origin HEAD:refs/heads/feat/x"
    )
    assert _argv(steps)[1] == expected_push
    assert _argv(steps)[2] == "gh pr create --draft --fill --base main --head feat/x"


def test_replace_remote_head_rejects_invalid_sha(monkeypatch: pytest.MonkeyPatch) -> None:
    answers = {("git", "rev-parse"): "feat/x", ("git", "status"): ""}
    monkeypatch.setattr(
        push, "_out", lambda argv: push.CommandOutput(0, answers.get(tuple(argv[:2]), ""))
    )
    assert push.main(["--replace-remote-head", "not-a-sha"], run=lambda argv: 0) == 2
    assert push.main(["--replace-remote-head", ""], run=lambda argv: 0) == 2


def test_main_forwards_draft_and_replace_remote_head(
    monkeypatch: pytest.MonkeyPatch, tmp_path
) -> None:
    old_sha = "0123456789abcdef" * 2 + "01234567"
    answers = {("git", "rev-parse"): "feat/x", ("git", "status"): ""}
    monkeypatch.setattr(
        push, "_out", lambda argv: push.CommandOutput(0, answers.get(tuple(argv[:2]), ""))
    )
    monkeypatch.setattr(push, "soldr_is_paired", lambda env: False)
    monkeypatch.setattr(push, "find_remote_gate", lambda root, env: None)
    seen: list[list[str]] = []
    rc = push.main(
        ["--local", "--draft", "--replace-remote-head", old_sha],
        run=lambda argv: seen.append(list(argv)) or 0,
        env={},
        repo_root=tmp_path,
    )
    assert rc == 0
    assert any(f"--force-with-lease=refs/heads/feat/x:{old_sha}" in cmd for cmd in seen)
    assert any(cmd[:3] == ["gh", "pr", "create"] and "--draft" in cmd for cmd in seen)


@pytest.mark.parametrize("table", ["remote_gate_worker.py", "remote_gate_worker_setup.py"])
def test_remote_gate_support_is_found_in_whichever_module_holds_the_table(
    tmp_path: pathlib.Path, table: str
) -> None:
    """gh-runner moved the table out of remote_gate_worker.py on 2026-12-12."""
    gate = tmp_path / "remote-gate.py"
    gate.write_text("", encoding="utf-8")
    (tmp_path / "remote_gate_worker.py").write_text("", encoding="utf-8")
    assert not push.remote_gate_supports_repo(gate)
    (tmp_path / table).write_text('"clud": {"repo": "talos-hq/clud"}\n', encoding="utf-8")
    assert push.remote_gate_supports_repo(gate)


def test_route_timings_only_prefer_a_faster_recent_client(tmp_path, monkeypatch) -> None:
    samples = push.RouteTimings(tmp_path)
    assert not samples.faster("local", "fleet")
    monkeypatch.setattr(push.time, "monotonic", lambda: 100.0)
    samples.record("local", 95)
    samples.record("fleet", 90)
    assert samples.faster("local", "fleet")
    samples.record("fleet", 99)
    samples.record("fleet", 99)
    assert not samples.faster("local", "fleet")
    (tmp_path / "fleet").write_text("broken")
    assert not samples.faster("local", "fleet")
    samples.record("fleet", 90)
    monkeypatch.setattr(push.time, "time", lambda: (tmp_path / "local").stat().st_mtime + 90000)
    assert not samples.faster("local", "fleet")


@pytest.mark.parametrize("paired", [False, True])
def test_opt_in_attestation_records_actual_route(tmp_path, monkeypatch, paired) -> None:
    # A no-op runner can start and finish within the same Windows clock tick.
    clock = 100.0
    monkeypatch.setattr(push.time, "monotonic", lambda: clock)

    def run(cmd):
        nonlocal clock
        if "ci.attest" in cmd:
            clock += 2.5
        return 0

    monkeypatch.setattr(
        push, "_out", lambda argv: push.CommandOutput(0, "feat/x" if "rev-parse" in argv else "")
    )
    (tmp_path / "ci-attestations.yml").touch()
    monkeypatch.setattr(push, "ledger_dir", lambda root: tmp_path)
    monkeypatch.setattr(push, "pending_lanes", lambda root, names: ["rust"])
    monkeypatch.setattr(push, "soldr_is_paired", lambda env: paired)
    monkeypatch.setattr(push, "find_remote_gate", lambda root, env: None)
    assert (
        push.main(
            ["--prove-only"],
            run=run,
            env=_env.child_env({"SOLDR_REMOTE_BUILD": "1"}),
            repo_root=tmp_path,
        )
        == 0
    )
    samples = push.RouteTimings(tmp_path / "timings" / "rust")
    assert samples.seconds("paired-fallback" if paired else "local") == 2.5
    assert samples.seconds("local" if paired else "paired-fallback") is None


@pytest.mark.parametrize("fresh", [True, False])
def test_local_or_fresh_proof_blocks_inherited_delegation(tmp_path, monkeypatch, fresh) -> None:
    (tmp_path / "ci-attestations.yml").touch()
    monkeypatch.setattr(push, "pending_lanes", lambda root, names: [] if fresh else ["rust"])
    monkeypatch.setattr(push, "ledger_dir", lambda root: tmp_path)
    monkeypatch.setattr(push, "find_remote_gate", lambda *_: pytest.fail("unexpected offload"))
    monkeypatch.setattr(push, "soldr_is_paired", lambda *_: pytest.fail("unexpected pairing"))
    inherited = {"CLUD_ATTEST_SOLDR_REMOTE": "1", "SOLDR_REMOTE_BUILD": "1"}
    seen = []

    def step(cmd, *, env):
        seen.append(cmd)
        assert "--remote-soldr" not in cmd
        assert "CLUD_ATTEST_SOLDR_REMOTE" not in env
        assert env.get("SOLDR_REMOTE_BUILD") != "1"
        return 0

    monkeypatch.setattr(push, "_step", step)
    args = push._parse_args(["--prove-only"] if fresh else ["--local", "--prove-only"])
    assert push._publish(args, "feat/x", tmp_path, inherited, None) == 0
    assert len(seen) == 1
    assert inherited["SOLDR_REMOTE_BUILD"] == "1"


def test_route_timings_ignore_isolated_outlier_and_expire_individually(tmp_path, monkeypatch):
    samples = push.RouteTimings(tmp_path)
    monkeypatch.setattr(push.time, "monotonic", lambda: 100)
    monkeypatch.setattr(push.time, "time", lambda: 100)
    samples.record("local", 96)
    samples.record("local", 94)
    monkeypatch.setattr(push.time, "time", lambda: 900)
    samples.record("local", 10)
    assert samples.seconds("local") == 6
    monkeypatch.setattr(push.time, "time", lambda: 86600)
    assert samples.seconds("local") == 90


@pytest.mark.parametrize("available", [True, False])
def test_compare_only_available_routes_for_pending_work(tmp_path, monkeypatch, available):
    (tmp_path / "ci-attestations.yml").touch()
    monkeypatch.setattr(push, "ledger_dir", lambda root: tmp_path)
    monkeypatch.setattr(push, "pending_lanes", lambda root, names: ["rust"])
    monkeypatch.setattr(push, "find_remote_gate", lambda *_: tmp_path / "gate")
    monkeypatch.setattr(push, "remote_gate_supports_repo", lambda _: True)
    monkeypatch.setattr(push, "soldr_is_paired", lambda _: available)
    samples = push.RouteTimings(tmp_path / "timings" / "rust")
    for route, elapsed in [("local", 30), ("fleet", 60), ("paired-fallback", 5)]:
        samples.record(route, push.time.monotonic() - elapsed)
    seen = []
    ns = push._parse_args(["--prove-only"])
    assert not push._publish(ns, "feat/x", tmp_path, {}, lambda cmd: seen.append(cmd) or 0)
    assert len(seen) == 1
    assert "--remote-soldr" not in seen[0]


@pytest.mark.parametrize(
    ("worker", "verify", "record"), [(0, 1, None), (0, 0, "fleet"), (75, 0, "local")]
)
def test_time_only_successfully_verified_offload(tmp_path, monkeypatch, worker, verify, record):
    (tmp_path / "ci-attestations.yml").touch()
    monkeypatch.setattr(push, "ledger_dir", lambda root: tmp_path)
    monkeypatch.setattr(push, "pending_lanes", lambda root, names: ["py-static"])
    monkeypatch.setattr(push, "find_remote_gate", lambda *_: tmp_path / "gate")
    monkeypatch.setattr(push, "remote_gate_supports_repo", lambda _: True)
    monkeypatch.setattr(push, "soldr_is_paired", lambda _: pytest.fail("unexpected Rust pairing"))
    calls = []

    def run(cmd):
        calls.append(cmd)
        return worker if "--prooft" in cmd else verify

    ns = push._parse_args(["--prove-only"])
    assert push._publish(ns, "feat/x", tmp_path, {}, run) == verify
    assert len(calls) == 2
    timings = tmp_path / "timings" / "py-static"
    assert {p.name for p in timings.glob("*")} == ({record} if record else set())
