#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "running-process==4.10.1",
# ]
# ///
# managed-by: clud
"""lint_workflow.py: machine check for a tailored /grind coordinator workflow.

Usage:
  lint_workflow.py <workflow.js> --args <args.json> [--scenario NAME ...] [--json]
  lint_workflow.py --list-scenarios

The /grind router tailors `grind-coord.js` to each run (talos-hq/clud#2873).
Hand-tailored orchestration is where last run's backpressure came from: a
watcher storm (32 watchers and 25 fixers for 9 PRs), two full builds in one
checkout, and a queue stuck behind one merge. So before launch a tailored
script must pass this tool, then an LLM review.

Two layers:
  * Static rules on the source (GW0xx): metadata, determinism, no worktrees,
    known agent types.
  * A simulated run per scenario (GS1xx): the script executes in Node against
    mock agents whose chaperones report scripted events (red checks, reviews,
    stale reports, ejections, wait storms, a dirty checkout, a failed worker).
    The trace is checked for the coordinator invariants: one central agent at
    a time, fixups before new tasks, the in-flight cap, a chaperone for every
    pushed head, bounded watches and fixups, cleanup after a dirty checkout,
    dependency order, human gates, and termination.

Exit codes: 0 clean, 1 findings, 2 usage error or Node missing.
"""

from __future__ import annotations

import argparse
import json
import re
import shutil
import sys
import tempfile
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import NamedTuple, TypedDict

from running_process import PIPE, RunningProcess, TimeoutExpired

class LintOutcome(NamedTuple):
    findings: list[Finding]
    scenarios_ran: list[str]


class TraceEv(Enum):
    START = "start"
    END = "end"
    OTHER = "other"


class AgentKind(Enum):
    ORCHESTRATOR = "grind-orchestrator"
    WORKER = "grind-worker"
    CHAPERONE = "grind-chaperone"
    REVIEWER = "grind-reviewer"
    OTHER = "other"

    def to_wire(self) -> str:
        return self.value


class Step(Enum):
    """What an agent was started for, from its label `<step>:<id>#n`."""

    WORK = "work"
    DRAFT = "draft"
    ASSEMBLE = "assemble"
    FIXUP = "fixup"
    EJECT = "eject"
    CLEANUP = "cleanup"
    CHAPERONE = "chaperone"
    PROMOTE = "promote"
    CLOSE_DRAFTS = "close-drafts"
    # These three need no `:<id>` part.
    FEATURE_PR = "feature-pr"
    TRIAGE = "triage"
    REVIEW = "review"
    OTHER = "other"


class ReplyStatus(Enum):
    PUSHED = "pushed"
    NO_CHANGE = "no_change"
    COVERED = "covered"
    MERGED = "merged"
    OTHER = "other"


class VerdictKind(Enum):
    MERGED = "merged"
    NEEDS_FIX = "needs_fix"
    EJECT_CANDIDATE = "eject_candidate"
    STUCK = "stuck"
    BASE_RED = "base_red"
    OTHER = "other"

    def to_wire(self) -> str:
        return self.value


class ModelKind(Enum):
    HAIKU = "haiku"
    SONNET = "sonnet"
    OTHER = "other"


class GateKind(Enum):
    HUMAN = "human"
    OTHER = "other"


class LandKind(Enum):
    MERGE = "merge"
    OTHER = "other"


def parse_trace_ev(raw: object) -> TraceEv:
    try:
        return TraceEv(raw)
    except ValueError:
        return TraceEv.OTHER


def parse_agent_kind(raw: object) -> AgentKind:
    try:
        return AgentKind(raw)
    except ValueError:
        return AgentKind.OTHER


def parse_step(label: str) -> Step:
    for step in (Step.FEATURE_PR, Step.TRIAGE, Step.REVIEW):
        if label.startswith(step.value):
            return step
    head, colon, _ = label.partition(":")
    try:
        return Step(head) if colon else Step.OTHER
    except ValueError:
        return Step.OTHER


def parse_reply_status(raw: object) -> ReplyStatus:
    try:
        return ReplyStatus(raw)
    except ValueError:
        return ReplyStatus.OTHER


def parse_verdict_kind(raw: object) -> VerdictKind:
    try:
        return VerdictKind(raw)
    except ValueError:
        return VerdictKind.OTHER


def parse_model_kind(raw: object) -> ModelKind:
    try:
        return ModelKind(raw)
    except ValueError:
        return ModelKind.OTHER


def parse_gate_kind(raw: object) -> GateKind:
    return GateKind.HUMAN if raw == GateKind.HUMAN.value else GateKind.OTHER


def parse_land_kind(raw: object) -> LandKind:
    return LandKind.MERGE if raw == LandKind.MERGE.value else LandKind.OTHER


def parse_text(raw: object) -> str | None:
    return raw if isinstance(raw, str) else None


def parse_count(raw: object) -> int:
    return raw if isinstance(raw, int) and not isinstance(raw, bool) else 0


# What a chaperone prompt must contain; compared on the lowercased prompt.
FOREGROUND_PHRASE = "foreground"
PR_MERGE_PHRASE = "pr_merge"

COORDINATOR_ROLES = tuple(kind for kind in AgentKind if kind is not AgentKind.OTHER)
CENTRAL_STEPS = frozenset(
    {
        Step.WORK,
        Step.DRAFT,
        Step.ASSEMBLE,
        Step.FIXUP,
        Step.EJECT,
        Step.CLEANUP,
        Step.FEATURE_PR,
    }
)
TERMINAL = frozenset({VerdictKind.MERGED, VerdictKind.STUCK, VerdictKind.BASE_RED})
SIM_TIMEOUT_S = 60
MAX_AGENTS = 600

# The mock host. It runs the workflow body like the real harness does (an
# async function with the hooks as parameters) and answers agents by label:
#   work:<id>, fixup:<id>#k, cleanup:<n>, chaperone:<id>#n, feature-pr.
HARNESS = r"""
import { writeFileSync } from 'node:fs';
import { readFile } from 'node:fs/promises';
// Failure paths exit immediately. Write the whole result before exiting even
// when stdout is a pipe and a long trace cannot fit in its buffer.
const report = value => writeFileSync(1, JSON.stringify(value) + '\n');
const source = await readFile(process.argv[2], 'utf8');
const cfg = JSON.parse(await readFile(process.argv[3], 'utf8'));
const META = 'export const meta =';
const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;
let execute;
try {
  execute = new AsyncFunction('args', 'agent', 'log', 'phase', 'parallel', 'pipeline', 'workflow', 'budget',
    source.replace(META, 'const meta ='));
} catch (e) { report({ error: 'syntax: ' + e.message, trace: [] }); process.exit(0); }
let seq = 0;
const trace = [];
const logs = [];
const S = cfg.scenario;
const heads = {};
const chapIndex = {};
let agents = 0;
let active = 0;
let idleSince = 0;
let tick = 0;
const sleep = ms => new Promise(r => setTimeout(r, ms));
const tok = (list, i) => (list && i < list.length) ? list[i] : 'merged';
function reply(label, prompt) {
  const [kind, rest] = label.includes(':') ? [label.slice(0, label.indexOf(':')), label.slice(label.indexOf(':') + 1)] : [label, ''];
  const task = rest.split('#')[0];
  if (kind === 'work') {
    const w = (S.worker || {})[task] || 'pushed';
    heads[task] = `h-${task}-0`;
    const clean = !((S.dirty || []).includes(task));
    if (w === 'failed') return { status: 'failed', summary: 'red local gate', failure_log: 'x', checkout_clean: clean };
    if (w === 'covered') return { status: 'covered', covered_by: '#1', covered_state: 'open', summary: 'covered', checkout_clean: clean };
    if (w === 'covered_merged') return { status: 'covered', covered_by: '#1', covered_state: 'merged', summary: 'covered', checkout_clean: clean };
    return { status: 'pushed', pr_url: `https://github.com/o/r/pull/${task}`, branch: `grind/${task}`, head_sha: heads[task],
      local_gate: 'ok', summary: 'pushed', checkout_clean: clean };
  }
  if (kind === 'draft') {
    const w = (S.worker || {})[task] || 'pushed';
    heads[task] = `hd-${task}-0`;
    const clean = !((S.dirty || []).includes(task));
    if (w === 'failed') return { status: 'failed', summary: 'red local gate', failure_log: 'x', checkout_clean: clean };
    if (w === 'covered') return { status: 'covered', covered_by: '#1', covered_state: 'open', summary: 'covered', checkout_clean: clean };
    if (w === 'covered_merged') return { status: 'covered', covered_by: '#1', covered_state: 'merged', summary: 'covered', checkout_clean: clean };
    const lines = Number(((S.diff_lines || {})[task]) ?? 100);
    const prNum = 1000 + Number(task.replace(/\D/g, '') || 1);
    return { status: 'pushed', branch: `grind/run/${task}`, head_sha: heads[task],
      draft_pr_url: `https://github.com/o/r/pull/${prNum}`, draft_pr_number: prNum, diff_lines: lines,
      local_gate: 'ok', summary: 'drafted', checkout_clean: clean };
  }
  if (kind === 'assemble') {
    const mode = (S.assemble || {})[task] || 'ok';
    heads[task] = `hs-${task}-0`;
    const clean = !((S.dirty || []).includes(task));
    if (mode === 'failed') return { status: 'failed', summary: 'assemble failed', checkout_clean: clean };
    const gateOk = mode !== 'unverified';
    const attOk = mode !== 'unattested';
    return { status: 'pushed', pr_url: `https://github.com/o/r/pull/9${task.replace(/\D/g, '') || '1'}`,
      branch: `grind/stack-run-${task}`, head_sha: heads[task],
      verified_head_sha: gateOk ? heads[task] : 'wrong-sha', gate_passed: gateOk,
      gate_commands_run: gateOk ? ['./push', './test'] : [],
      attested: attOk, attested_head_sha: attOk ? heads[task] : '',
      summary: 'assembled', checkout_clean: clean };
  }
  if (kind === 'eject') {
    const k = rest.split('#')[1];
    heads[task] = `he-${task}-${k}`;
    const m = prompt.match(/Suspected culprit:\s*([^\s.]+)/);
    return { status: 'pushed', head_sha: heads[task], ejected_task: m ? m[1] : '',
      verified_head_sha: heads[task], gate_passed: true, gate_commands_run: ['./push', './test'],
      attested: true, attested_head_sha: heads[task], summary: 'ejected', checkout_clean: true };
  }
  if (kind === 'promote') {
    const head = heads[task] || `hp-${task}-0`;
    return { status: 'promoted', pr_url: `https://github.com/o/r/pull/${task}`, head_sha: head, summary: 'promoted', checkout_clean: true };
  }
  if (kind === 'close-drafts') {
    return { status: 'closed', summary: 'closed drafts' };
  }
  if (kind === 'fixup') {
    const k = rest.split('#')[1];
    if ((S.fixup || {})[task] === 'no_change') return { status: 'no_change', summary: 'nothing to change', checkout_clean: true };
    heads[task] = `h-${task}-${k}`;
    const mode = (S.fixup || {})[task] || 'ok';
    const gateOk = mode !== 'unverified';
    const attOk = mode !== 'unattested';
    return { status: 'pushed', pr_url: `https://github.com/o/r/pull/${task}`, branch: `grind/${task}`, head_sha: heads[task],
      verified_head_sha: gateOk ? heads[task] : 'wrong', gate_passed: gateOk, gate_commands_run: gateOk ? ['./push'] : [],
      attested: attOk, attested_head_sha: attOk ? heads[task] : '', summary: 'fixed', checkout_clean: true };
  }
  if (kind === 'cleanup') return { checkout_clean: !S.stuck_dirty, summary: S.stuck_dirty ? 'still dirty' : 'clean' };
  if (kind === 'chaperone') {
    const i = chapIndex[task] = (chapIndex[task] ?? -1) + 1;
    const t = tok((S.chaperone || {})[task], i);
    const head = heads[task];
    if (t === 'stale') return { verdict: 'needs_fix', problem: 'red_check', head_sha: `h-${task}-old`, evidence_id: 'run-stale', summary: 'stale' };
    if (['red_check', 'review', 'conflict', 'ejected', 'parent_merged'].includes(t))
      return { verdict: 'needs_fix', problem: t, head_sha: head, evidence_id: `${t}-${i}`, failure_log: 'log', summary: t };
    if (t === 'eject_candidate')
      return { verdict: 'eject_candidate', problem: 'red_check', head_sha: head, evidence_id: `ej-${i}`, failure_log: 'log', summary: 'eject' };
    return { verdict: t, head_sha: head, summary: t, enqueued: t === 'queued', merge_sha: t === 'merged' ? `m-${task}` : '' };
  }
  return { summary: 'ok', status: 'no_change', checkout_clean: true };
}
const agent = async (prompt, opts = {}) => {
  agents += 1;
  if (agents > __MAX__) throw new Error('runaway: more than __MAX__ agents');
  const label = String(opts.label || '');
  const id = seq++;
  active += 1;
  trace.push({ ev: 'start', id, seq: id, label, agentType: opts.agentType || null, model: opts.model || null,
    isolation: opts.isolation || null, prompt: String(prompt) });
  await sleep(label.startsWith('chaperone:') ? 12 : 2);
  const r = reply(label, String(prompt));
  active -= 1;
  idleSince = tick;
  trace.push({ ev: 'end', id, seq: seq++, label, reply: r });
  return r;
};
const parallel = tasks => Promise.all(tasks.map(t => t().catch(() => null)));
const pipeline = (items, ...stages) => Promise.all(items.map(async (item, i) => {
  let v = item;
  for (const s of stages) { try { v = await s(v, item, i); } catch { return null; } if (v == null) return null; }
  return v;
}));
const budget = { total: null, spent: () => 0, remaining: () => Infinity };
let done = false;
const timer = setTimeout(() => { if (!done) { report({ error: 'timeout: the workflow did not finish', trace, logs }); process.exit(0); } }, __TIMEOUT_MS__);
// Deadlock detector: the workflow is still awaiting something, yet no agent
// has been running for 300 ms, so nothing can ever wake it.
const idle = setInterval(() => {
  tick += 1;
  if (!done && active === 0 && tick - idleSince > 6) {
    report({ error: 'deadlock: the workflow is waiting with no agent running', deadlock: true, trace, logs });
    process.exit(0);
  }
}, 50);
try {
  const result = await execute(cfg.args, agent, l => logs.push(String(l)), () => {}, parallel, pipeline,
    async () => { throw new Error('nested workflow() is not allowed in a grind coordinator'); }, budget);
  done = true; clearTimeout(timer); clearInterval(idle);
  report({ result, trace, logs });
} catch (e) {
  done = true; clearTimeout(timer); clearInterval(idle);
  report({ error: String(e && e.message || e), trace, logs });
}
"""


class FindingWire(TypedDict):
    rule: str
    message: str
    scenario: str


class ReportWire(TypedDict):
    ok: bool
    scenarios: list[str]
    findings: list[FindingWire]


@dataclass
class Finding:
    rule: str
    message: str
    scenario: str = ""

    def to_wire(self) -> FindingWire:
        return {"rule": self.rule, "message": self.message, "scenario": self.scenario}

    def text(self) -> str:
        where = f" [{self.scenario}]" if self.scenario else ""
        return f"{self.rule}{where}: {self.message}"


class AttestationMode(Enum):
    ENFORCING = "enforcing"
    SHADOW = "shadow"
    NONE = "none"


def parse_attestation_mode(raw: object) -> AttestationMode:
    try:
        return AttestationMode(raw)
    except ValueError:
        return AttestationMode.NONE


@dataclass
class Policy:
    max_in_flight: int = 6
    max_fixups: int = 3
    max_watches: int = 12
    max_cleanups: int = 2
    stack_size: int = 1
    max_stack_lines: int = 2000
    max_pending_drafts: int = 1
    eject_after_fixups: int = 2
    max_ejections: int = 3
    attestation_mode: AttestationMode = AttestationMode.NONE


def parse_policy(policy: object, attestation_mode: object) -> Policy:
    """The run's `policy` args, clamped the way the coordinator clamps them."""
    given = policy if isinstance(policy, dict) else {}

    def clamp(key: str, default: int, lo: int, hi: int) -> int:
        value = given.get(key)
        raw = (
            int(value)
            if isinstance(value, (int, float, str)) and not isinstance(value, bool)
            else default
        )
        return max(lo, min(hi, raw))

    stack_size = clamp("stackSize", 1, 1, 20)
    return Policy(
        clamp("maxInFlight", 6, 1, 32),
        clamp("maxFixups", 3, 0, 8),
        clamp("maxWatches", 12, 1, 40),
        clamp("maxCleanups", 2, 0, 5),
        stack_size,
        clamp("maxStackLines", 2000, 100, 20000),
        clamp("maxPendingDrafts", max(1, stack_size), 1, 40),
        clamp("ejectAfterFixups", 2, 1, 8),
        clamp("maxEjections", 3, 0, 10),
        parse_attestation_mode(attestation_mode),
    )


@dataclass(frozen=True)
class Task:
    id: str
    after: tuple[str, ...] = ()
    gate: GateKind = GateKind.OTHER
    standalone: bool = False


@dataclass(frozen=True)
class RunArgs:
    """The args the workflow is launched with. `json_text` is what the mock
    host hands to the script; the other fields are what the checks need."""

    json_text: str
    tasks: tuple[Task, ...]
    policy: Policy
    land: LandKind


def parse_args(text: str) -> RunArgs:
    args = json.loads(text)
    tasks = args.get("tasks")
    gate = args.get("gate")
    return RunArgs(
        json_text=text,
        tasks=tuple(parse_task(t) for t in tasks if isinstance(t, dict))
        if isinstance(tasks, list)
        else (),
        policy=parse_policy(
            args.get("policy"), gate.get("attestation_mode") if isinstance(gate, dict) else None
        ),
        land=parse_land_kind(args.get("land")),
    )


def parse_task(raw: object) -> Task:
    task = raw if isinstance(raw, dict) else {}
    after = task.get("after")
    return Task(
        id=str(task["id"]),
        after=tuple(str(d) for d in after) if isinstance(after, list) else (),
        gate=parse_gate_kind(task.get("gate")),
        standalone=bool(task.get("standalone")),
    )


class ScenarioWire(TypedDict):
    name: str
    about: str
    chaperone: dict[str, list[str]]
    worker: dict[str, str]
    dirty: list[str]
    fixup: dict[str, str]
    assemble: dict[str, str]
    diff_lines: dict[str, int]
    stuck_dirty: bool


@dataclass(frozen=True)
class MockAnswers:
    """How the mock host answers for one task or stack; empty means its default."""

    chaperone: tuple[str, ...] = ()
    worker: str = ""
    fixup: str = ""
    assemble: str = ""
    diff_lines: int | None = None


@dataclass
class Scenario:
    name: str
    about: str
    answers: dict[str, MockAnswers] = field(default_factory=dict)  # by task or stack id
    dirty: list[str] = field(default_factory=list)
    stuck_dirty: bool = False  # every cleanup reports the checkout as still dirty

    def to_wire(self) -> ScenarioWire:
        answers = self.answers.items()
        return {
            "name": self.name,
            "about": self.about,
            "chaperone": {i: list(a.chaperone) for i, a in answers if a.chaperone},
            "worker": {i: a.worker for i, a in answers if a.worker},
            "dirty": self.dirty,
            "fixup": {i: a.fixup for i, a in answers if a.fixup},
            "assemble": {i: a.assemble for i, a in answers if a.assemble},
            "diff_lines": {i: a.diff_lines for i, a in answers if a.diff_lines is not None},
            "stuck_dirty": self.stuck_dirty,
        }


# ---- the trace -----------------------------------------------------------------


@dataclass(frozen=True)
class Reply:
    """One mock agent's structured answer. `head_sha` and `verified_head_sha`
    stay None when absent: two absent heads count as equal."""

    status: ReplyStatus
    covered_state: ReplyStatus
    verdict: VerdictKind
    problem: str
    stale_evidence: bool
    head_sha: str | None
    gate_passed: bool
    verified_head_sha: str | None
    ran_gate_commands: bool
    attested: bool
    attested_head_sha: str | None
    left_dirty: bool

    def receipt_ok(self, mode: AttestationMode) -> bool:
        """Did this push prove its own (non-empty) head, attested if that is enforced?"""
        gate_ok = (
            self.gate_passed and self.verified_head_sha == self.head_sha and self.ran_gate_commands
        )
        return gate_ok and (
            mode is not AttestationMode.ENFORCING
            or (self.attested and self.attested_head_sha == self.head_sha)
        )


def parse_reply(raw: object) -> Reply:
    r = raw if isinstance(raw, dict) else {}
    return Reply(
        status=parse_reply_status(r.get("status")),
        covered_state=parse_reply_status(r.get("covered_state")),
        verdict=parse_verdict_kind(r.get("verdict")),
        problem=str(r.get("problem") or ""),
        stale_evidence=r.get("evidence_id") == "run-stale",
        head_sha=parse_text(r.get("head_sha")),
        gate_passed=r.get("gate_passed") is True,
        verified_head_sha=parse_text(r.get("verified_head_sha")),
        ran_gate_commands=bool(r.get("gate_commands_run")),
        attested=r.get("attested") is True,
        attested_head_sha=parse_text(r.get("attested_head_sha")),
        left_dirty=r.get("checkout_clean") is False,
    )


@dataclass(frozen=True)
class TraceEvent:
    ev: TraceEv
    id: int
    seq: int
    label: str
    agent_type: str | None
    model: str | None
    isolation: str
    prompt: str
    reply: Reply

    @property
    def step(self) -> Step:
        return parse_step(self.label)

    @property
    def central(self) -> bool:
        """Does this agent work in the one central checkout?"""
        promoted = self.step is Step.PROMOTE and (
            parse_agent_kind(self.agent_type) is AgentKind.WORKER
        )
        return promoted or self.step in CENTRAL_STEPS


def parse_trace_event(raw: object) -> TraceEvent:
    event = raw if isinstance(raw, dict) else {}
    return TraceEvent(
        ev=parse_trace_ev(event.get("ev")),
        id=parse_count(event.get("id")),
        seq=parse_count(event.get("seq")),
        label=parse_text(event.get("label")) or "",
        agent_type=parse_text(event.get("agentType")),
        model=parse_text(event.get("model")),
        isolation=str(event.get("isolation") or ""),
        prompt=parse_text(event.get("prompt")) or "",
        reply=parse_reply(event.get("reply")),
    )


@dataclass(frozen=True)
class SimRun:
    """What the mock host printed for one scenario."""

    error: str = ""
    deadlock: bool = False
    trace: tuple[TraceEvent, ...] = ()
    reported_tasks: frozenset[str] | None = None  # None: the script returned no object


def parse_run(text: str) -> SimRun:
    run = json.loads(text)
    trace = run.get("trace")
    result = run.get("result")
    reported = None
    if isinstance(result, dict):
        rows = result.get("tasks")
        reported = frozenset(
            str(row.get("task"))
            for row in (rows if isinstance(rows, list) else [])
            if isinstance(row, dict)
        )
    return SimRun(
        error=str(run.get("error") or ""),
        deadlock=bool(run.get("deadlock")),
        trace=tuple(parse_trace_event(e) for e in trace if isinstance(e, dict))
        if isinstance(trace, list)
        else (),
        reported_tasks=reported,
    )


# ---- static rules ------------------------------------------------------------


def static_findings(src: str) -> list[Finding]:
    out: list[Finding] = []
    roles = ", ".join(sorted(kind.to_wire() for kind in COORDINATOR_ROLES))
    if src.count("export const meta =") != 1:
        out.append(Finding("GW001", "expected exactly one `export const meta =` literal"))
    else:
        head = src.split("export const meta =", 1)[1][:2000]
        for key in ("name:", "description:"):
            if key not in head:
                out.append(Finding("GW001", f"meta is missing `{key[:-1]}`"))
    for pat, why in (
        (r"Date\.now\s*\(", "Date.now()"),
        (r"Math\.random\s*\(", "Math.random()"),
        (r"new\s+Date\s*\(\s*\)", "new Date()"),
    ):
        if re.search(pat, src):
            out.append(Finding("GW002", f"{why} breaks workflow resume; pass time in through args"))
    if re.search(r"isolation\s*:\s*['\"]worktree", src):
        out.append(
            Finding(
                "GW003",
                "a worktree agent: every build goes through the central checkout so caches stay warm",
            )
        )
    for m in re.finditer(r"agentType\s*:\s*['\"]([^'\"]+)['\"]", src):
        if parse_agent_kind(m.group(1)) not in COORDINATOR_ROLES:
            out.append(
                Finding(
                    "GW004",
                    f"agent type `{m.group(1)}` is not a coordinator role ({roles})",
                )
            )
    if re.search(r"\bworkflow\s*\(", src.split("export const meta =", 1)[-1]):
        out.append(
            Finding(
                "GW005",
                "nested workflow() call: a coordinator is one flat script the linter can simulate",
            )
        )
    return out


# ---- scenarios -----------------------------------------------------------------


def runnable(args: RunArgs) -> list[Task]:
    """Tasks the coordinator may start: not waiting on a person, directly or
    through a dependency."""
    waiting = {t.id for t in args.tasks if t.gate is GateKind.HUMAN}
    grew = True
    while grew:
        grew = False
        for t in args.tasks:
            if t.id not in waiting and any(d in waiting for d in t.after):
                waiting.add(t.id)
                grew = True
    return [t for t in args.tasks if t.id not in waiting]


def scenarios(args: RunArgs) -> list[Scenario]:
    pol = args.policy
    tasks = runnable(args)
    ids = [t.id for t in tasks]
    if not ids:
        return [Scenario("happy", "nothing to run")]
    first = ids[0]
    # A task nothing depends on, so a failure there blocks no other task.
    leaf = next((i for i in reversed(ids) if not any(i in t.after for t in tasks)), first)
    slow = {i: MockAnswers(chaperone=("waiting", "queued", "queued", "merged")) for i in ids}
    red_each = {i: MockAnswers(chaperone=("red_check", "merged")) for i in ids}
    if pol.stack_size > 1:
        return [
            Scenario(
                "stack_happy",
                "all compatible tasks batch into stacks and merge",
                {"stack-1": MockAnswers(chaperone=("waiting", "merged"))},
            ),
            Scenario(
                "stack_red_and_eject",
                "first stack goes red then ejects culprit",
                {"stack-1": MockAnswers(chaperone=("red_check", "red_check", "merged"))},
            ),
            Scenario(
                "stack_unverified",
                "an unverified rollup head must never be chaperoned",
                {"stack-1": MockAnswers(assemble="unverified")},
            ),
            Scenario(
                "stack_unattested",
                "an unattested rollup head must never be chaperoned when enforcing",
                {"stack-1": MockAnswers(assemble="unattested")},
            ),
            Scenario(
                "stack_dirty_checkout",
                "a dirty checkout forces cleanup before next central step",
                dirty=[first],
            ),
        ]
    happy_chap = {i: MockAnswers(chaperone=("waiting", "merged")) for i in ids}
    persistent_red = ("red_check",) * (pol.max_fixups + 2)
    wait_storm = ("waiting",) * (pol.max_watches + 6)
    queue_storm = ("queued",) * (pol.max_watches + 2)
    return [
        Scenario("happy", "every PR waits once, then merges", happy_chap),
        Scenario(
            "slow_queue", "every PR sits in the merge queue: the in-flight cap must hold", slow
        ),
        Scenario("red_check", "the first PR goes red once", {first: MockAnswers(chaperone=("red_check", "merged"))}),
        Scenario("review", "the first PR gets review comments", {first: MockAnswers(chaperone=("review", "merged"))}),
        Scenario(
            "stale_report",
            "a report about an old head must not be fixed",
            {first: MockAnswers(chaperone=("red_check", "stale", "merged"))},
        ),
        Scenario(
            "ejected",
            "the first PR is ejected from the queue",
            {first: MockAnswers(chaperone=("queued", "ejected", "merged"))},
        ),
        Scenario(
            "persistent_red",
            "red after every fixup: the PR must end stuck",
            {first: MockAnswers(chaperone=persistent_red)},
        ),
        Scenario(
            "wait_storm",
            "checks never finish: watches must stay bounded",
            {first: MockAnswers(chaperone=wait_storm)},
        ),
        Scenario(
            "queue_storm",
            "a PR outlasts its watches in the queue: left there, never redone",
            {first: MockAnswers(chaperone=queue_storm)},
        ),
        Scenario(
            "fix_no_change",
            "a fixup finds nothing to change: the same problem is never fixed twice",
            {first: MockAnswers(chaperone=("red_check", "red_check", "merged"), fixup="no_change")},
        ),
        Scenario("dirty_checkout", "a worker leaves the central checkout dirty", {}, [first]),
        Scenario("worker_failed", "a worker cannot get its gate green", {leaf: MockAnswers(worker="failed")}),
        Scenario(
            "covered_open",
            "an open PR already covers the first task: its dependents wait",
            {first: MockAnswers(worker="covered")},
        ),
        Scenario(
            "fix_while_producing", "problems arrive while tasks remain: fixups go first", red_each
        ),
    ]


# ---- invariants on a trace -------------------------------------------------------


# stringly: edge
def task_of(label: str) -> str:
    return label.split(":", 1)[1].split("#", 1)[0] if ":" in label else ""


def watched_head(prompt: str) -> str:
    """The head a chaperone was told to watch: the label contract's
    `expected head <sha>.` phrase."""
    m = re.search(r"expected head (\S+?)\.", prompt)
    return m.group(1) if m else ""


class TraceCheck:
    """The coordinator invariants, checked on one simulated run."""

    def __init__(self, args: RunArgs, sc: Scenario, run: SimRun) -> None:
        self.args, self.pol, self.sc, self.run = args, args.policy, sc, run
        self.trace = run.trace
        self.starts = [e for e in self.trace if e.ev is TraceEv.START]
        self.tasks: dict[str, Task] = {t.id: t for t in args.tasks}
        self.findings: list[Finding] = []

    def add(self, rule: str, msg: str) -> None:
        self.findings.append(Finding(rule, msg, self.sc.name))

    def check(self) -> list[Finding]:
        if self.run.error:
            rule = "GS111" if self.run.deadlock else "GS100"
            self.add(rule, f"the workflow did not complete: {self.run.error}")
        for start in self.starts:
            self.roles(start)
        self.exclusive()
        self.walk()
        self.bounds()
        self.heads_watched()
        if self.pol.stack_size > 1:
            self.check_stack_invariants()
        self.reported()
        return self.findings

    # SS103/SS104/SS107/SS108/SS110: stacked-PR coordinator invariants (#3163).
    def check_stack_invariants(self) -> None:
        self._check_stack_membership_and_tail()
        self._check_stack_receipts()
        self._check_stack_close_order()
        self._check_no_admin_merge()

    def _check_no_admin_merge(self) -> None:
        for s in self.starts:
            if re.search(r"gh\s+pr\s+merge\b[^\n]*--admin", s.prompt.lower()):
                self.add("SS110", f"{s.label} instructs gh pr merge --admin")

    def _check_stack_membership_and_tail(self) -> None:
        standalone = {t for t, obj in self.tasks.items() if obj.standalone}
        for s in self.starts:
            lab, prompt = s.label, s.prompt
            if s.step is Step.DRAFT and task_of(lab) in standalone:
                self.add("SS103", f"{lab} drafted a standalone task; must use work:")
            if s.step is Step.ASSEMBLE:
                m = re.search(r"\((\d+)\s+items:\s*([^)]+)\)", prompt)
                if not m:
                    m = re.search(r",\s*(\d+)\s+items:\s*([^)]+)\)", prompt)
                if m:
                    count = int(m.group(1))
                    members = [x.strip() for x in m.group(2).split(",") if x.strip()]
                    if count > self.pol.stack_size or count > 20:
                        self.add(
                            "SS103", f"{lab} batched {count} > stackSize {self.pol.stack_size}"
                        )
                    if count == 1:
                        self.add("SS108", f"{lab} assembled a 1-item tail instead of promote:")
                    if standalone & set(members):
                        bad = sorted(standalone & set(members))
                        self.add("SS103", f"{lab} batched standalone task(s) {bad}")

    def _check_stack_receipts(self) -> None:
        bad_heads: set[str] = set()
        for e in self.trace:
            if e.ev is not TraceEv.END or e.step not in (
                Step.ASSEMBLE,
                Step.FIXUP,
                Step.EJECT,
            ):
                continue
            head = e.reply.head_sha
            if not head or e.reply.status is not ReplyStatus.PUSHED:
                continue
            if not e.reply.receipt_ok(self.pol.attestation_mode):
                bad_heads.add(head)
        for s in self.starts:
            lab = s.label
            head = watched_head(s.prompt)
            if s.step is Step.CHAPERONE and head in bad_heads:
                self.add("SS104", f"{lab} watched unverified/unattested rollup head {head}")

    def _check_stack_close_order(self) -> None:
        merged_stacks: set[str] = set()
        for e in self.trace:
            lab = e.label
            if (
                e.ev is TraceEv.END
                and e.step is Step.CHAPERONE
                and e.reply.verdict is VerdictKind.MERGED
            ):
                merged_stacks.add(task_of(lab))
            if e.ev is TraceEv.START and e.step is Step.CLOSE_DRAFTS:
                sid = task_of(lab)
                if sid not in merged_stacks:
                    self.add("SS107", f"{lab} ran before chaperone:{sid} reported merged")

    # GS101/GS107: roles, models, worktrees and the chaperone's wait rules.
    def roles(self, s: TraceEvent) -> None:
        lab, at, model = s.label, s.agent_type, s.model
        agent_kind = parse_agent_kind(at)
        model_kind = parse_model_kind(model)
        if s.isolation:
            self.add(
                "GS101",
                f"{lab} runs with isolation={s.isolation}; the central checkout is the only workspace",
            )
        if s.step is Step.OTHER:
            self.add("GS107", f"agent label `{lab}` is outside the coordinator label contract")
        if s.step is Step.CHAPERONE:
            self.chaperone_role(lab, at, model, s.prompt.lower())
        elif s.step in (Step.PROMOTE, Step.CLOSE_DRAFTS):
            if s.step is Step.CLOSE_DRAFTS and agent_kind is not AgentKind.CHAPERONE:
                self.add("GS107", f"{lab} must run as grind-chaperone, not {at}")
        elif s.central:
            if agent_kind is not AgentKind.WORKER:
                self.add("GS107", f"{lab} must run as grind-worker, not {at}")
            if model_kind is ModelKind.HAIKU:
                self.add("GS107", f"{lab} runs on haiku; central work needs a full model")

    def chaperone_role(self, lab: str, at: str | None, model: str | None, prompt: str) -> None:
        if parse_agent_kind(at) is not AgentKind.CHAPERONE:
            self.add("GS107", f"{lab} must run as grind-chaperone, not {at}")
        if parse_model_kind(model) not in (ModelKind.HAIKU, ModelKind.SONNET):
            self.add(
                "GS107",
                f"{lab} runs on {model or 'the session model'}; chaperones only watch, use sonnet or haiku",
            )
        forbids = re.search(r"never (?:use )?run_in_background", prompt)
        allows = re.search(
            r"(?<!never )(?<!never use )(?:with|use|using) run_in_background", prompt
        )
        if not forbids or allows or FOREGROUND_PHRASE not in prompt:
            self.add(
                "GS107",
                f"{lab}'s prompt must require foreground waits and forbid run_in_background (#2877)",
            )
        if self.args.land is LandKind.MERGE and PR_MERGE_PHRASE not in prompt:
            self.add(
                "GS107", f"{lab}: a repo without a merge queue needs the pinned pr_merge.py merge"
            )

    # GS102: one central agent at a time.
    def exclusive(self) -> None:
        open_ids: set[int] = set()
        central_ids: set[int] = set()
        for e in self.trace:
            eid, lab = e.id, e.label
            if e.ev is TraceEv.START and e.central:
                central_ids.add(eid)
            if eid not in central_ids:
                continue
            if e.ev is TraceEv.END:
                open_ids.discard(eid)
                continue
            if open_ids:
                self.add(
                    "GS102",
                    f"{lab} started while another agent was working in the central checkout",
                )
            open_ids.add(eid)
        if open_ids:
            self.add("GS100", "a central agent never finished")

    # GS103/GS104/GS105/GS108/GS112: the ordered walk.
    def walk(self) -> None:
        w = Walk(self)
        for e in self.trace:
            (w.on_start if e.ev is TraceEv.START else w.on_end)(e)
        w.finish()

    # GS106: bounded watches and agents.
    def bounds(self) -> None:
        per: dict[str, int] = {}
        for s in self.starts:
            lab = s.label
            if s.step is Step.CHAPERONE:
                t = task_of(lab)
                per[t] = per.get(t, 0) + 1
        for t, n in per.items():
            if n > self.pol.max_watches + 1:
                self.add(
                    "GS106",
                    f"{n} chaperone calls for {t} (maxWatches {self.pol.max_watches}): a watcher storm",
                )
        n_tasks = max(1, len(self.tasks))
        bound = (
            n_tasks * (4 + self.pol.max_watches + self.pol.max_fixups) + self.pol.max_cleanups + 8
        )
        if len(self.starts) > bound:
            self.add(
                "GS106", f"{len(self.starts)} agents for {n_tasks} tasks exceeds the bound {bound}"
            )

    # GS109: every pushed head is watched (unless refused by combined-tip receipt).
    def heads_watched(self) -> None:
        watched: dict[str, set[str]] = {}
        for s in self.starts:
            lab = s.label
            if s.step is Step.CHAPERONE:
                watched.setdefault(task_of(lab), set()).add(watched_head(s.prompt))
        for e in self.trace:
            lab = e.label
            if (
                e.ev is TraceEv.END
                and e.step in (Step.WORK, Step.FIXUP, Step.ASSEMBLE, Step.EJECT)
                and e.reply.status is ReplyStatus.PUSHED
            ):
                t, head = task_of(lab), e.reply.head_sha or ""
                if e.step in (Step.ASSEMBLE, Step.EJECT) or t.startswith("stack-"):
                    if not e.reply.receipt_ok(self.pol.attestation_mode):
                        continue
                if head not in watched.get(t, set()):
                    self.add("GS109", f"pushed head {head} of {t} never got a chaperone")

    # GS110: every task is reported.
    def reported(self) -> None:
        got = self.run.reported_tasks
        if self.run.error or got is None:
            return
        missing = [t for t in self.tasks if t not in got]
        if missing:
            self.add("GS110", f"the result does not report tasks {', '.join(missing)}")


class Walk:
    """One ordered pass over the trace, tracking what the coordinator knew."""

    def __init__(self, tc: TraceCheck) -> None:
        self.tc = tc
        self.pushed: set[str] = set()
        self.settled: set[str] = set()
        self.merged: set[str] = set()
        self.worked: set[str] = set()
        self.owed: dict[str, list[str]] = {}  # task -> problem@head reports not yet fixed
        self.fixed: dict[str, set[str]] = {}  # task -> problem@head already fixed
        self.repeats: dict[str, list[str]] = {}  # reports of a problem already fixed on that head
        self.fixups: dict[str, int] = {}
        self.need_cleanup = False
        self.last_report = {
            task_of(e.label): e.seq
            for e in tc.trace
            if e.ev is TraceEv.END and e.step is Step.CHAPERONE
        }

    def on_start(self, e: TraceEvent) -> None:
        lab = e.label
        if e.central:
            if self.need_cleanup and e.step is not Step.CLEANUP:
                self.tc.add(
                    "GS105", f"{lab} started on a dirty central checkout; a cleanup must run first"
                )
            if e.step is Step.CLEANUP:
                self.need_cleanup = False
        if e.step is Step.WORK:
            self.start_work(lab, task_of(lab))
        elif e.step is Step.DRAFT:
            self.start_draft(lab, task_of(lab))
        elif e.step is Step.ASSEMBLE:
            self.start_assemble(lab)
        elif e.step in (Step.FIXUP, Step.EJECT):
            self.start_fixup(e, task_of(lab))

    def start_draft(self, lab: str, t: str) -> None:
        if t in self.worked:
            self.tc.add("GS112", f"{lab} started again: a task is worked once")
        self.worked.add(t)
        self._check_fixups_first(lab)
        task = self.tc.tasks.get(t, Task(t))
        if task.gate is GateKind.HUMAN:
            self.tc.add("GS108", f"{lab} started a task that waits on a person")

    def start_assemble(self, lab: str) -> None:
        self._check_fixups_first(lab)
        live = self.pushed - self.settled
        if len(live) >= self.tc.pol.max_in_flight:
            self.tc.add(
                "GS103",
                f"{lab} started with {len(live)} PRs in flight (cap {self.tc.pol.max_in_flight})",
            )

    def _check_fixups_first(self, lab: str) -> None:
        pol = self.tc.pol
        owing = sorted(
            k for k, v in self.owed.items() if v and self.fixups.get(k, 0) < pol.max_fixups
        )
        if owing:
            self.tc.add(
                "GS104",
                f"{lab} started while fixups were owed for {', '.join(owing)}; fixups go first",
            )

    def start_work(self, lab: str, t: str) -> None:
        pol = self.tc.pol
        if t in self.worked:
            self.tc.add("GS112", f"{lab} started again: a task is worked once")
        self.worked.add(t)
        live = self.pushed - self.settled
        if len(live) >= pol.max_in_flight:
            self.tc.add(
                "GS103", f"{lab} started with {len(live)} PRs in flight (cap {pol.max_in_flight})"
            )
        owing = sorted(
            k for k, v in self.owed.items() if v and self.fixups.get(k, 0) < pol.max_fixups
        )
        if owing:
            self.tc.add(
                "GS104",
                f"{lab} started while fixups were owed for {', '.join(owing)}; fixups go first",
            )
        task = self.tc.tasks.get(t, Task(t))
        if task.gate is GateKind.HUMAN:
            self.tc.add("GS108", f"{lab} started a task that waits on a person")
        for d in task.after:
            if d not in self.merged:
                self.tc.add("GS108", f"{lab} started before its dependency {d} merged")

    def start_fixup(self, e: TraceEvent, t: str) -> None:
        lab = e.label
        if e.step is Step.FIXUP:
            self.fixups[t] = self.fixups.get(t, 0) + 1
            if self.fixups[t] > self.tc.pol.max_fixups:
                self.tc.add("GS106", f"{lab} exceeds maxFixups {self.tc.pol.max_fixups}")
        pending = self.owed.get(t) or []
        if not pending:
            repeats = self.repeats.get(t) or []
            if repeats:
                self.tc.add("GS113", f"{lab} fixes {repeats.pop(0)} a second time on the same head")
            else:
                self.tc.add("GS104", f"{lab} started with no problem reported on the current head")
            return
        key = pending.pop(0)
        if key in self.fixed.setdefault(t, set()):
            self.tc.add("GS113", f"{lab} fixes {key} a second time on the same head")
        self.fixed[t].add(key)

    def on_end(self, e: TraceEvent) -> None:
        lab, r = e.label, e.reply
        t = task_of(lab)
        if e.step in CENTRAL_STEPS and r.left_dirty:
            self.need_cleanup = True
        if e.step in (Step.WORK, Step.ASSEMBLE):
            if r.status is ReplyStatus.PUSHED:
                if e.step is Step.WORK or (
                    r.gate_passed and r.verified_head_sha == r.head_sha
                ):
                    self.pushed.add(t)
            elif r.status is ReplyStatus.NO_CHANGE or (
                r.status is ReplyStatus.COVERED and r.covered_state is ReplyStatus.MERGED
            ):
                self.merged.add(t)
        if e.step is Step.CHAPERONE:
            self.report(t, r, e.seq)

    def report(self, t: str, r: Reply, seq: int) -> None:
        verdict = r.verdict
        # Settled once its final report is back: a terminal verdict, or the
        # coordinator stopped watching (watch budget spent, left in the queue).
        if verdict in TERMINAL or self.last_report.get(t) == seq:
            self.settled.add(t)
        if verdict is VerdictKind.MERGED:
            self.merged.add(t)
        if verdict not in (
            VerdictKind.NEEDS_FIX,
            VerdictKind.EJECT_CANDIDATE,
        ) or r.stale_evidence:
            return
        key = f"{r.problem or verdict.to_wire()}@{r.head_sha}"
        if key in self.fixed.get(t, set()):
            # Already fixed on this head: watching again is correct, fixing is not.
            self.repeats.setdefault(t, []).append(key)
            return
        self.owed.setdefault(t, []).append(key)

    def finish(self) -> None:
        for t, pending in self.owed.items():
            if pending and self.fixups.get(t, 0) < self.tc.pol.max_fixups:
                self.tc.add(
                    "GS104", f"a problem on {t} ({pending[0]}) was reported and never fixed"
                )


def check_trace(args: RunArgs, sc: Scenario, run: SimRun) -> list[Finding]:
    return TraceCheck(args, sc, run).check()


# ---- running ------------------------------------------------------------------


class HarnessError(Exception):
    """Node printed no result for a scenario."""


def simulate(node: str, script: Path, args: RunArgs, sc: Scenario, work: Path) -> SimRun:
    try:
        return parse_run(run_harness(node, script, args, sc, work))
    except HarnessError as exc:
        return SimRun(error=str(exc))


def run_harness(node: str, script: Path, args: RunArgs, sc: Scenario, work: Path) -> str:
    """Run one scenario in Node and return the JSON line the mock host printed."""
    harness = work / "harness.mjs"
    if not harness.exists():
        body = HARNESS.replace("__MAX__", str(MAX_AGENTS)).replace(
            "__TIMEOUT_MS__", str(SIM_TIMEOUT_S * 1000 - 5000)
        )
        harness.write_text(body, encoding="utf-8")
    cfg = work / f"{sc.name}.json"
    cfg.write_text(
        f'{{"args": {args.json_text}, "scenario": {json.dumps(sc.to_wire())}}}', encoding="utf-8"
    )
    try:
        res = RunningProcess.run(
            [node, str(harness), str(script), str(cfg)],
            stdout=PIPE,
            stderr=PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=SIM_TIMEOUT_S,
            check=False,
        )
    except TimeoutExpired:
        raise HarnessError("timeout: node did not exit") from None
    out = (res.stdout or "").strip().splitlines()
    if not out:
        raise HarnessError(
            f"no result (the workflow deadlocked or crashed): {(res.stderr or '').strip()[-400:]}"
        )
    return out[-1]


def lint(script: Path, args: RunArgs, only: list[str] | None = None) -> LintOutcome:
    src = script.read_text(encoding="utf-8")
    findings = static_findings(src)
    node = shutil.which("node")
    if not node:
        raise SystemExit("node is required for the simulated run; install Node.js")
    ran: list[str] = []
    with tempfile.TemporaryDirectory(prefix="grind-lint-") as tmp:
        for sc in scenarios(args):
            if only and sc.name not in only:
                continue
            ran.append(sc.name)
            findings += check_trace(args, sc, simulate(node, script, args, sc, Path(tmp)))
    seen: set[str] = set()
    unique = [x for x in findings if not (x.text() in seen or seen.add(x.text()))]
    return LintOutcome(unique, ran)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=(__doc__ or "").split("\n\n", 1)[0])
    ap.add_argument("script", nargs="?", type=Path)
    ap.add_argument("--args", type=Path, help="the JSON args the workflow will be launched with")
    ap.add_argument("--scenario", action="append", help="run only these scenarios")
    ap.add_argument("--list-scenarios", action="store_true")
    ap.add_argument("--json", action="store_true")
    ns = ap.parse_args(argv)
    if ns.list_scenarios:
        for sc in scenarios(parse_args('{"tasks": [{"id": "a"}]}')):
            print(f"{sc.name}: {sc.about}")
        return 0
    if not ns.script or not ns.args:
        ap.print_usage(sys.stderr)
        return 2
    args = parse_args(ns.args.read_text(encoding="utf-8"))
    try:
        findings, ran = lint(ns.script, args, ns.scenario)
    except SystemExit as e:
        print(str(e), file=sys.stderr)
        return 2
    if ns.json:
        report: ReportWire = {
            "ok": not findings,
            "scenarios": ran,
            "findings": [x.to_wire() for x in findings],
        }
        print(json.dumps(report, indent=2))
    else:
        for x in findings:
            print(x.text())
        print(
            f"{'FAIL' if findings else 'OK'}: {len(findings)} finding(s) across {len(ran)} simulated scenario(s): {', '.join(ran)}"
        )
    return 1 if findings else 0


if __name__ == "__main__":
    sys.exit(main())
