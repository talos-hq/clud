"""Publication must survive skipped recovery builders without bypassing gates."""

import ast
import re
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent
PUBLICATION = (
    "publish-candidate-catalog",
    "verify-candidate-public",
    "verify-candidate-installer",
    "verify-prior-public",
    "promote-release",
    "build-install-site",
    "deploy-install-site",
    "verify-promoted-public",
    "verify-published-installer",
    "notify-stable-release",
)
PUBLIC_ACCEPTANCE = (
    "public-host",
    "public-nixos",
    "public-distros",
    "catalog-unit",
    "resolver-unit",
    "catalog-site",
)


def job(workflow, name):
    text = (ROOT / ".github/workflows" / workflow).read_text()
    jobs = dict(re.findall(r"(?ms)^  ([a-z][a-z0-9-]*):\n(.*?)(?=^  [a-z][a-z0-9-]*:\n|\Z)", text))
    body = jobs[name]
    needs = re.search(r"(?m)^    needs: (.+)$", body)
    dependencies = [v.strip() for v in needs[1].strip("[]").split(",")] if needs else []
    lines = body.splitlines()
    condition = "success()"
    for index, line in enumerate(lines):
        if line.startswith("    if: "):
            condition = line.removeprefix("    if: ")
            if condition in (">-", "|", ">"):
                parts = []
                for continuation in lines[index + 1 :]:
                    if not continuation.startswith("      "):
                        break
                    parts.append(continuation.strip())
                condition = " ".join(parts)
            break
    return dependencies, condition.removeprefix("${{").removesuffix("}}").strip()


def holds(
    condition,
    states,
    *,
    ancestor_skipped,
    cancelled=False,
    tag="v2.8.65",
    event="workflow_dispatch",
    labels=(),
    resume="123",
    notarize_only=False,
):
    # GitHub adds success() when no status-check function is present. That
    # includes *ancestors*, not only the direct needs which may all be green.
    if not re.search(r"\b(?:always|success|failure|cancelled)\s*\(", condition):
        condition = "success() && (" + condition + ")"
    condition = re.sub(r"needs\.([a-z][a-z0-9-]*)\.result", lambda m: repr(states[m[1]]), condition)
    condition = re.sub(
        r"needs\.([a-z][a-z0-9-]*)\.outputs\.([a-z0-9_-]+)",
        lambda _m: repr("true"),
        condition,
    )
    condition = condition.replace("inputs.release_tag", repr(tag)).replace(
        "inputs.resume_run_id", repr(resume)
    )
    condition = condition.replace("inputs.notarize_only", repr(notarize_only))
    condition = condition.replace("github.event_name", repr(event))
    condition = re.sub(
        r"contains\(github\.event\.pull_request\.labels\.\*\.name, '([^']+)'\)",
        lambda m: repr(m[1] in labels),
        condition,
    )
    condition = condition.replace("always()", "True").replace("cancelled()", repr(cancelled))
    condition = condition.replace(
        "success()",
        repr(
            not ancestor_skipped and not cancelled and all(v == "success" for v in states.values())
        ),
    )
    condition = condition.replace("&&", " and ").replace("||", " or ")
    condition = re.sub(r"!(?!=)", "not ", condition)

    def evaluate(node):
        if isinstance(node, ast.Constant):
            return node.value
        if isinstance(node, ast.BoolOp):
            values = [bool(evaluate(value)) for value in node.values]
            return all(values) if isinstance(node.op, ast.And) else any(values)
        if isinstance(node, ast.UnaryOp) and isinstance(node.op, ast.Not):
            return not evaluate(node.operand)
        if isinstance(node, ast.Compare) and len(node.ops) == 1:
            left, right = evaluate(node.left), evaluate(node.comparators[0])
            if isinstance(node.ops[0], ast.Eq):
                return left == right
            if isinstance(node.ops[0], ast.NotEq):
                return left != right
        raise AssertionError(f"unsupported condition node: {ast.dump(node)}")

    return bool(evaluate(ast.parse(condition.strip(), mode="eval").body))


@pytest.mark.parametrize("name", PUBLICATION)
def test_recovery_publication_continues_after_skipped_builders(name):
    dependencies, condition = job("auto-release.yml", name)
    states = dict.fromkeys(dependencies, "success")
    assert holds(condition, states, ancestor_skipped=True), name
    assert holds(condition, states, ancestor_skipped=False), name
    assert not holds(condition, states, ancestor_skipped=True, cancelled=True), name
    for dependency in dependencies:
        for state in ("failure", "skipped", "cancelled"):
            failed = {**states, dependency: state}
            assert not holds(condition, failed, ancestor_skipped=True), (name, dependency, state)


@pytest.mark.parametrize("name", PUBLIC_ACCEPTANCE)
def test_called_acceptance_retains_eligibility_after_skipped_builders(name):
    dependencies, condition = job("installer-check.yml", name)
    states = dict.fromkeys(dependencies, "success")
    assert holds(condition, states, ancestor_skipped=True), name
    assert not holds(condition, states, ancestor_skipped=True, cancelled=True), name
    assert not holds(condition, states, ancestor_skipped=True, tag="", event="pull_request"), name
    expected_full_pr = name in ("catalog-unit", "resolver-unit", "catalog-site")
    assert (
        holds(
            condition,
            states,
            ancestor_skipped=True,
            tag="",
            event="pull_request",
            labels=("ci-full",),
        )
        is expected_full_pr
    )


@pytest.mark.parametrize("name", ["publish-release", "publish-pypi"])
def test_publishers_honor_cancellation_even_when_all_proofs_pass(name):
    dependencies, condition = job("auto-release.yml", name)
    states = dict.fromkeys(dependencies, "success")
    assert not holds(condition, states, ancestor_skipped=True, cancelled=True), name


# Auto Release's notarize_only proof run: every job that writes public state.
PUBLISHERS = (
    "snapshot-public",
    "wheel-smoke",
    "publish-pypi",
    "publish-release",
    *PUBLICATION,
    "candidate-acceptance-gate",
    "check-published-installer-provisioning",
    "retry-published-installer",
    "released-acceptance-gate",
    "rollback-public",
)


@pytest.mark.parametrize("name", PUBLISHERS)
def test_notarize_only_proof_run_never_publishes(name):
    dependencies, condition = job("auto-release.yml", name)
    for state in ("success", "skipped"):
        states = dict.fromkeys(dependencies, state)
        if "full-ci-gate" in states:
            # Its own `if: !inputs.notarize_only` skips it in a proof run.
            states["full-ci-gate"] = "skipped"
        for ancestor_skipped in (True, False):
            assert not holds(
                condition, states, ancestor_skipped=ancestor_skipped, resume="", notarize_only=True
            ), (name, state)


@pytest.mark.parametrize("name", ["release-matrix", "build"])
def test_only_a_proof_run_builds_after_a_skipped_ci_gate(name):
    dependencies, condition = job("auto-release.yml", name)
    states = {**dict.fromkeys(dependencies, "success"), "full-ci-gate": "skipped"}
    assert holds(condition, states, ancestor_skipped=True, resume="", notarize_only=True)
    assert not holds(condition, states, ancestor_skipped=True, resume="", notarize_only=False)
    for state in ("failure", "cancelled"):
        failed = {**states, "full-ci-gate": state}
        assert not holds(condition, failed, ancestor_skipped=True, resume="", notarize_only=True)
    passed = dict.fromkeys(dependencies, "success")
    assert holds(condition, passed, ancestor_skipped=False, resume="", notarize_only=False)


# The proof run's chain must survive the skipped full-ci-gate ancestor, yet
# still require every direct predecessor to have succeeded.
PROOF_CHAIN = ("sign-macos", "macos-release-attest")


@pytest.mark.parametrize("name", PROOF_CHAIN)
def test_proof_chain_runs_past_the_skipped_gate_only_on_success(name):
    dependencies, condition = job("auto-release.yml", name)
    states = dict.fromkeys(dependencies, "success")
    assert holds(condition, states, ancestor_skipped=True, resume="", notarize_only=True)
    assert not holds(condition, states, ancestor_skipped=True, cancelled=True, resume="")
    for dependency in dependencies:
        for state in ("failure", "skipped", "cancelled"):
            failed = {**states, dependency: state}
            assert not holds(condition, failed, ancestor_skipped=True, resume=""), (
                dependency,
                state,
            )


CROSS_BUILD_JOBS = (
    "build-windows-x64",
    "build-macos-arm",
    "build-linux-arm",
    "build-windows-arm",
    "build-macos-x64",
)


@pytest.mark.parametrize("name", CROSS_BUILD_JOBS)
def test_ci_cross_builds_survive_skipped_pool_builds(name):
    """#3400 (WF-004) + #3416 (GEN-036): cross-build jobs gate on fast `static-checks`
    and carry an explicit status guard so a skipped `pool-builds` (or reused
    `static-checks`) falls back cleanly instead of triggering a skip cascade."""
    dependencies, condition = job("ci.yml", name)
    assert dependencies == ["static", "static-checks", "pool-builds"]
    assert "!cancelled()" in condition, (name, condition)
    assert "needs.static.result == 'success'" in condition, (name, condition)
    assert (
        "(needs.static-checks.result == 'success' || needs.static-checks.result == 'skipped')"
        in condition
    ), (name, condition)


def test_release_consolidates_hosted_macos_and_retries_provisioning_before_rollback():
    """#3423 / TEST-006: <= 2 hosted macOS jobs, >= 45m timeouts, retry before rollback."""
    release = (ROOT / ".github/workflows/auto-release.yml").read_text(encoding="utf-8")
    installer = (ROOT / ".github/workflows/installer-check.yml").read_text(encoding="utf-8")
    # Single consolidated Tier 3 job replaces the 7 split pre-publish macOS jobs.
    assert "\n  macos-release-attest:\n" in release
    for retired in (
        "notarize-macos",
        "macos-signature-smoke",
        "package-macos",
        "macos-installer-gate",
    ):
        assert f"\n  {retired}:\n" not in release
    assert "skip_hosted_macos: true" in release
    assert "macos-15-intel" not in release
    # Consolidated job timeout is 90m; post-promotion macOS probe is 45m and released-only.
    attest = release.split("\n  macos-release-attest:\n", 1)[1].split(
        "\n  build-static-musl:\n", 1
    )[0]
    assert "runs-on: macos-15" in attest
    assert "timeout-minutes: 90" in attest
    macos_probe = installer.split("\n  public-host-macos:\n", 1)[1].split(
        "\n  public-nixos:\n", 1
    )[0]
    assert "runs-on: macos-15" in macos_probe
    assert "timeout-minutes: 45" in macos_probe
    assert "inputs.mode == 'released'" in macos_probe
    # Zero-step provisioning cancellation triggers in-run retry before rollback-public.
    assert "check-published-installer-provisioning" in release
    assert "retry-published-installer" in release
    deps, _cond = job("auto-release.yml", "released-acceptance-gate")
    assert deps == [
        "verify-published-installer",
        "check-published-installer-provisioning",
        "retry-published-installer",
    ]
