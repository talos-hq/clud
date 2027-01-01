"""Unit tests for `ci/installer_plan.py` and `ci/installer_workflow_spec.py`."""

from __future__ import annotations

import pytest

from ci import installer_workflow_spec
from ci.installer_plan import (
    InstallerMode,
    InstallerPlanInput,
    compute_installer_plan,
    evaluate_candidate_build_gate,
    evaluate_candidate_catalog_gate,
)
from ci.workflow_plan_dsl import parse_needs, serialize_typed_plan


@pytest.mark.parametrize(
    ("event", "mode", "tag", "labels", "cand", "pub", "pub_mac", "cat_unit"),
    [
        ("workflow_dispatch", InstallerMode.RELEASED, "v2.8.90", "", False, True, True, True),
        ("workflow_call", InstallerMode.CANDIDATE, "v2.8.90", "", False, True, False, True),
        ("pull_request", InstallerMode.RELEASED, "", "ci-full", True, False, False, True),
        ("pull_request", InstallerMode.RELEASED, "", "ci:full", True, False, False, True),
        ("pull_request", InstallerMode.RELEASED, "", "", False, False, False, False),
    ],
)
def test_installer_plan_routing(
    event: str,
    mode: InstallerMode,
    tag: str,
    labels: str,
    cand: bool,
    pub: bool,
    pub_mac: bool,
    cat_unit: bool,
) -> None:
    plan = compute_installer_plan(
        InstallerPlanInput(
            event_name=event,
            mode=mode,
            release_tag=tag,
            pr_labels=labels,
            pr_head_sha="a" * 40,
            pr_head_repo="fork/clud",
            github_sha="b" * 40,
            github_repository="talos-hq/clud",
        )
    )
    assert plan.run_candidate_lanes is cand
    assert plan.run_public_lanes is pub
    assert plan.run_public_macos is pub_mac
    assert plan.run_catalog_unit_suite is cat_unit
    if event == "pull_request":
        assert plan.source_ref == "a" * 40
        assert plan.source_repo == "fork/clud"
    else:
        assert plan.source_ref == "b" * 40
        assert plan.source_repo == "talos-hq/clud"


def test_installer_stage1_candidate_gates() -> None:
    plan_json = serialize_typed_plan(
        compute_installer_plan(
            InstallerPlanInput(
                event_name="pull_request",
                mode=InstallerMode.RELEASED,
                release_tag="",
                pr_labels="ci-full",
                pr_head_sha="a" * 40,
                pr_head_repo="talos-hq/clud",
                github_sha="b" * 40,
                github_repository="talos-hq/clud",
            )
        )
    )
    ok_build = evaluate_candidate_build_gate(
        parse_needs(
            {
                "plan": {"result": "success", "outputs": {"plan": plan_json}},
                "candidate-build": {"result": "success"},
            }
        )
    )
    assert ok_build.allow_candidate_catalog is True
    assert ok_build.allow_candidate_dsh is True

    skipped_build = evaluate_candidate_build_gate(
        parse_needs(
            {
                "plan": {"result": "success", "outputs": {"plan": plan_json}},
                "candidate-build": {"result": "skipped"},
            }
        )
    )
    assert skipped_build.allow_candidate_catalog is False
    assert skipped_build.allow_candidate_dsh is False

    ok_cat = evaluate_candidate_catalog_gate(
        parse_needs(
            {
                "plan": {"result": "success", "outputs": {"plan": plan_json}},
                "candidate-catalog": {"result": "success"},
            }
        )
    )
    assert ok_cat.allow_candidate_hosts is True


def test_installer_workflow_spec_is_in_sync() -> None:
    report = installer_workflow_spec.check_workflow_drift()
    assert report.in_sync, report.issues
