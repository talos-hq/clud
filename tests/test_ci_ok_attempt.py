"""Execute CI OK's independent run-attempt guard against hosted job results."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from tests import process

WORKFLOW = Path(__file__).resolve().parents[1] / ".github/workflows/ci.yml"


def _guard() -> str:
    gate = WORKFLOW.read_text(encoding="utf-8").split("\n  ci-ok:\n", 1)[1]
    step = gate.split("- name: Reject failed jobs in this run attempt\n", 1)[1]
    config, script = step.split("          script: |\n", 1)
    assert "if: always()" in config
    assert "retries: 3" in config
    assert "superseded" not in config
    lines = script.splitlines()
    end = next(i for i, line in enumerate(lines) if not line.startswith("            "))
    return "\n".join(line[12:] for line in lines[:end])


@pytest.mark.parametrize(
    "conclusion",
    [
        "failure",
        "cancelled",
        "timed_out",
        "startup_failure",
        "action_required",
        "success",
        "skipped",
        None,
        "empty",
        "api-error",
    ],
)
def test_attempt_guard_rejects_bad_jobs_outside_needs(conclusion: str | None) -> None:
    # Put the extra job past page one's boundary; it has no needs entry.
    jobs = [{"name": "selected", "conclusion": "success"}] * 100
    jobs.append({"name": "unlisted", "conclusion": conclusion, "html_url": "job-url"})
    if conclusion == "empty":
        jobs = []
    harness = """
const assert = require('node:assert/strict');
const failures = [];
const endpoint = {};
const github = {
  rest: {actions: {listJobsForWorkflowRunAttempt: endpoint}},
  paginate: async (method, params) => {
    assert.equal(method, endpoint);
    assert.deepEqual(params, {
      owner: 'talos-hq', repo: 'clud', run_id: 42, attempt_number: 2, per_page: 100,
    });
    if (CONCLUSION === 'api-error') throw new Error('API unavailable');
    return JOBS;
  },
};
const context = {repo: {owner: 'talos-hq', repo: 'clud'}, runId: 42};
const core = {setFailed: message => failures.push(message)};
process.env.GITHUB_RUN_ATTEMPT = '2';
(async () => { SCRIPT })().catch(error => failures.push(error.message)).then(() => {
  assert.equal(failures.length > 0, !['success', 'skipped', null].includes(CONCLUSION));
});
"""
    harness = harness.replace("CONCLUSION", json.dumps(conclusion))
    harness = harness.replace("JOBS", json.dumps(jobs))
    # Hang ceiling only: node start-up is slow on a loaded runner.
    result = process.run(
        ["node", "-e", harness.replace("SCRIPT", _guard())],
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert result.returncode == 0, result.stderr


@pytest.mark.parametrize("conclusion", ["cancelled", "failure"])
def test_attempt_guard_ignores_cancelled_when_superseded_by_later_run_but_keeps_failures(
    conclusion: str,
) -> None:
    """#3305: a cancelled lane on a superseded push/PR run must not poison CI OK
    once a later run on the same SHA exists; real failures still fail."""
    jobs = [
        {"name": "CI mode", "conclusion": "success", "html_url": "https://example.test/j/1"},
        {
            "name": "Build linux-x64 / x86_64-unknown-linux-gnu",
            "conclusion": conclusion,
            "html_url": "https://example.test/j/2",
        },
    ]
    harness = """
const assert = require('node:assert/strict');
const failures = [];
const notices = [];
const github = {
  rest: {
    actions: {
      listJobsForWorkflowRunAttempt: 'listJobs',
      getWorkflowRun: async () => ({data: {workflow_id: 777}}),
      listWorkflowRuns: 'listRuns',
    },
  },
  paginate: async (method, params) => {
    if (method === 'listJobs') return JOBS;
    if (method === 'listRuns') {
      assert.equal(params.workflow_id, 777);
      assert.equal(params.head_sha, '8f417566e4a09d8d9e745c2e8b55baf20c9d9370');
      return [
        {id: 42, status: 'completed', conclusion: 'cancelled'},
        {id: 99, status: 'completed', conclusion: 'success'},
      ];
    }
    throw new Error('unexpected paginate method ' + method);
  },
};
const context = {repo: {owner: 'talos-hq', repo: 'clud'}, runId: 42};
const core = {
  setFailed: message => failures.push(message),
  notice: message => notices.push(message),
};
process.env.GITHUB_RUN_ATTEMPT = '1';
process.env.HEAD_SHA = '8f417566e4a09d8d9e745c2e8b55baf20c9d9370';
(async () => { SCRIPT })().catch(error => failures.push(error.message)).then(() => {
  if (CONCLUSION === 'cancelled') {
    assert.deepEqual(failures, []);
    const matched = notices.some(n => n.includes('attempt 1') && n.includes('99'));
    assert.ok(matched, JSON.stringify(notices));
  } else {
    assert.equal(failures.length, 1);
    assert.ok(failures[0].includes('attempt 1'), failures[0]);
  }
});
"""
    harness = harness.replace("CONCLUSION", json.dumps(conclusion))
    harness = harness.replace("JOBS", json.dumps(jobs))
    result = process.run(
        ["node", "-e", harness.replace("SCRIPT", _guard())],
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert result.returncode == 0, result.stderr


def test_attempt_guard_reports_uncovered_and_attempt_for_unsuperseded_cancel() -> None:
    """#3305: an unsuperseded cancelled lane reads as uncovered and cites its attempt."""
    jobs = [
        {
            "name": "Build linux-x64 / x86_64-unknown-linux-gnu",
            "conclusion": "cancelled",
            "html_url": "https://example.test/j/2",
        },
    ]
    harness = """
const assert = require('node:assert/strict');
const failures = [];
const github = {
  rest: {
    actions: {
      listJobsForWorkflowRunAttempt: 'listJobs',
      getWorkflowRun: async () => ({data: {workflow_id: 777}}),
      listWorkflowRuns: 'listRuns',
    },
  },
  paginate: async (method) => {
    if (method === 'listJobs') return JOBS;
    if (method === 'listRuns') return [{id: 42, status: 'completed', conclusion: 'cancelled'}];
    throw new Error('unexpected method');
  },
};
const context = {repo: {owner: 'talos-hq', repo: 'clud'}, runId: 42};
const core = {setFailed: message => failures.push(message), notice: () => {}};
process.env.GITHUB_RUN_ATTEMPT = '3';
process.env.HEAD_SHA = '8f417566e4a09d8d9e745c2e8b55baf20c9d9370';
(async () => { SCRIPT })().catch(error => failures.push(error.message)).then(() => {
  assert.equal(failures.length, 1);
  assert.ok(failures[0].includes('uncovered'), failures[0]);
  assert.ok(failures[0].includes('attempt 3'), failures[0]);
});
"""
    harness = harness.replace("JOBS", json.dumps(jobs))
    result = process.run(
        ["node", "-e", harness.replace("SCRIPT", _guard())],
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert result.returncode == 0, result.stderr
