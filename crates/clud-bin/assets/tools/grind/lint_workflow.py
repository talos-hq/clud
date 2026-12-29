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
from collections.abc import Mapping
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import NamedTuple, TypeAlias

from running_process import PIPE, RunningProcess, TimeoutExpired

JsonValue: TypeAlias = None | bool | int | float | str | list["JsonValue"] | dict[str, "JsonValue"]


class LintOutcome(NamedTuple):
    findings: list[Finding]
    scenarios_ran: list[str]


def _dict(value: JsonValue) -> dict[str, JsonValue]:
    return value if isinstance(value, dict) else {}


def _dicts(value: JsonValue) -> list[dict[str, JsonValue]]:
    if not isinstance(value, list):
        return []
    return [item for item in value if isinstance(item, dict)]


def _str(value: JsonValue) -> str:
    return value if isinstance(value, str) else ""


def _opt_str(value: JsonValue) -> str | None:
    return value if isinstance(value, str) else None


def _int(value: JsonValue) -> int:
    return value if isinstance(value, int) and not isinstance(value, bool) else 0


def _list(value: JsonValue) -> list[JsonValue]:
    return value if isinstance(value, list) else []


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


# stringly: edge
def parse_trace_ev(entry: object) -> TraceEv:
    raw = entry.get("ev") if isinstance(entry, dict) else entry
    if raw == TraceEv.START.value:
        return TraceEv.START
    if raw == TraceEv.END.value:
        return TraceEv.END
    return TraceEv.OTHER


# stringly: edge
def parse_agent_kind(raw: str | None) -> AgentKind:
    for member in AgentKind:
        if member is not AgentKind.OTHER and member.value == raw:
            return member
    return AgentKind.OTHER


# stringly: edge
def parse_entry_agent_type(entry: object) -> str | None:
    return _opt_str(entry.get("agentType")) if isinstance(entry, dict) else None


# stringly: edge
def parse_entry_label(entry: object) -> str:
    return _str(entry.get("label")) if isinstance(entry, dict) else ""


# stringly: edge
def parse_entry_model(entry: object) -> str | None:
    return _opt_str(entry.get("model")) if isinstance(entry, dict) else None


# stringly: edge
def parse_reply_status(entry: object) -> ReplyStatus:
    raw = entry.get("status") if isinstance(entry, dict) else entry
    for member in ReplyStatus:
        if member is not ReplyStatus.OTHER and member.value == raw:
            return member
    return ReplyStatus.OTHER


# stringly: edge
def parse_covered_status(entry: object) -> ReplyStatus:
    raw = entry.get("covered_state") if isinstance(entry, dict) else entry
    return parse_reply_status(raw)


# stringly: edge
def parse_verdict_kind(entry: object) -> VerdictKind:
    if isinstance(entry, dict):
        if "reply" in entry and isinstance(entry.get("reply"), dict):
            raw = _dict(entry.get("reply")).get("verdict")
        else:
            raw = entry.get("verdict")
    else:
        raw = entry
    for member in VerdictKind:
        if member is not VerdictKind.OTHER and member.value == raw:
            return member
    return VerdictKind.OTHER


# stringly: edge
def parse_model_kind(raw: str | None) -> ModelKind:
    if raw == ModelKind.HAIKU.value:
        return ModelKind.HAIKU
    if raw == ModelKind.SONNET.value:
        return ModelKind.SONNET
    return ModelKind.OTHER


# stringly: edge
def parse_gate_kind(entry: object) -> GateKind:
    raw = entry.get("gate") if isinstance(entry, dict) else entry
    return GateKind.HUMAN if raw == GateKind.HUMAN.value else GateKind.OTHER


# stringly: edge
def parse_land_kind(entry: object) -> LandKind:
    raw = entry.get("land") if isinstance(entry, dict) else entry
    return LandKind.MERGE if raw == LandKind.MERGE.value else LandKind.OTHER


# stringly: edge
def parse_is_stale_evidence(reply: object) -> bool:
    return isinstance(reply, dict) and reply.get("evidence_id") == "run-stale"


# stringly: edge
def _prompt_has_foreground(prompt: str) -> bool:
    return "foreground" in prompt


# stringly: edge
def _prompt_has_pr_merge(prompt: str) -> bool:
    return "pr_merge" in prompt


ALLOWED_AGENT_TYPES = {"grind-orchestrator", "grind-worker", "grind-chaperone", "grind-reviewer"}
CENTRAL_PREFIXES = ("work:", "draft:", "assemble:", "fixup:", "eject:", "cleanup:", "feature-pr")
CHAPERONE_PREFIXES = ("chaperone:", "promote:", "close-drafts:")
TERMINAL = {"merged", "stuck", "base_red"}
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


@dataclass
class Finding:
    rule: str
    message: str
    scenario: str = ""

    def text(self) -> str:
        where = f" [{self.scenario}]" if self.scenario else ""
        return f"{self.rule}{where}: {self.message}"


class AttestationMode(Enum):
    ENFORCING = "enforcing"
    SHADOW = "shadow"
    NONE = "none"

    # stringly: edge
    @classmethod
    def from_wire(cls, value: object) -> AttestationMode:
        if isinstance(value, str):
            try:
                return cls(value)
            except ValueError:
                pass
        return cls.NONE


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

    @staticmethod
    def of(args: dict[str, JsonValue]) -> Policy:
        p = _dict(args.get("policy"))
        gate = _dict(args.get("gate"))

        def clamp(key: str, default: int, lo: int, hi: int) -> int:
            value = p.get(key)
            raw = (
                int(value)
                if isinstance(value, (int, float, str)) and not isinstance(value, bool)
                else default
            )
            return max(lo, min(hi, raw))

        stack_size = clamp("stackSize", 1, 1, 20)
        att_mode = AttestationMode.from_wire(gate.get("attestation_mode"))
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
            att_mode,
        )


@dataclass
class Scenario:
    name: str
    about: str
    chaperone: Mapping[str, JsonValue] = field(default_factory=dict)
    worker: Mapping[str, JsonValue] = field(default_factory=dict)
    dirty: list[str] = field(default_factory=list)
    fixup: Mapping[str, JsonValue] = field(default_factory=dict)
    assemble: Mapping[str, JsonValue] = field(default_factory=dict)
    diff_lines: Mapping[str, JsonValue] = field(default_factory=dict)


# ---- static rules ------------------------------------------------------------


def static_findings(src: str) -> list[Finding]:
    out: list[Finding] = []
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
        if m.group(1) not in ALLOWED_AGENT_TYPES:
            out.append(
                Finding(
                    "GW004",
                    f"agent type `{m.group(1)}` is not a coordinator role ({', '.join(sorted(ALLOWED_AGENT_TYPES))})",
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


def runnable(args: dict[str, JsonValue]) -> list[dict[str, JsonValue]]:
    """Tasks the coordinator may start: not waiting on a person, directly or
    through a dependency."""
    tasks = _dicts(args.get("tasks"))
    waiting = {str(t["id"]) for t in tasks if parse_gate_kind(t) is GateKind.HUMAN}
    grew = True
    while grew:
        grew = False
        for t in tasks:
            tid = str(t["id"])
            if tid not in waiting and any(str(d) in waiting for d in _list(t.get("after"))):
                waiting.add(tid)
                grew = True
    return [t for t in tasks if str(t["id"]) not in waiting]


def scenarios(args: dict[str, JsonValue], pol: Policy) -> list[Scenario]:
    tasks = runnable(args)
    ids = [str(t["id"]) for t in tasks]
    if not ids:
        return [Scenario("happy", "nothing to run")]
    first = ids[0]
    # A task nothing depends on, so a failure there blocks no other task.
    leaf = next(
        (i for i in reversed(ids) if not any(i in map(str, _list(t.get("after"))) for t in tasks)),
        first,
    )
    slow: dict[str, JsonValue] = {i: ["waiting", "queued", "queued", "merged"] for i in ids}
    red_each: dict[str, JsonValue] = {i: ["red_check", "merged"] for i in ids}
    if pol.stack_size > 1:
        return [
            Scenario(
                "stack_happy",
                "all compatible tasks batch into stacks and merge",
                chaperone={"stack-1": ["waiting", "merged"]},
            ),
            Scenario(
                "stack_red_and_eject",
                "first stack goes red then ejects culprit",
                chaperone={"stack-1": ["red_check", "red_check", "merged"]},
            ),
            Scenario(
                "stack_unverified",
                "an unverified rollup head must never be chaperoned",
                assemble={"stack-1": "unverified"},
            ),
            Scenario(
                "stack_unattested",
                "an unattested rollup head must never be chaperoned when enforcing",
                assemble={"stack-1": "unattested"},
            ),
            Scenario(
                "stack_dirty_checkout",
                "a dirty checkout forces cleanup before next central step",
                dirty=[first],
            ),
        ]
    happy_chap: dict[str, JsonValue] = {i: ["waiting", "merged"] for i in ids}
    persistent_red: list[JsonValue] = ["red_check"] * (pol.max_fixups + 2)
    wait_storm: list[JsonValue] = ["waiting"] * (pol.max_watches + 6)
    queue_storm: list[JsonValue] = ["queued"] * (pol.max_watches + 2)
    return [
        Scenario("happy", "every PR waits once, then merges", happy_chap),
        Scenario(
            "slow_queue", "every PR sits in the merge queue: the in-flight cap must hold", slow
        ),
        Scenario("red_check", "the first PR goes red once", {first: ["red_check", "merged"]}),
        Scenario("review", "the first PR gets review comments", {first: ["review", "merged"]}),
        Scenario(
            "stale_report",
            "a report about an old head must not be fixed",
            {first: ["red_check", "stale", "merged"]},
        ),
        Scenario(
            "ejected",
            "the first PR is ejected from the queue",
            {first: ["queued", "ejected", "merged"]},
        ),
        Scenario(
            "persistent_red",
            "red after every fixup: the PR must end stuck",
            {first: persistent_red},
        ),
        Scenario(
            "wait_storm",
            "checks never finish: watches must stay bounded",
            {first: wait_storm},
        ),
        Scenario(
            "queue_storm",
            "a PR outlasts its watches in the queue: left there, never redone",
            {first: queue_storm},
        ),
        Scenario(
            "fix_no_change",
            "a fixup finds nothing to change: the same problem is never fixed twice",
            {first: ["red_check", "red_check", "merged"]},
            fixup={first: "no_change"},
        ),
        Scenario("dirty_checkout", "a worker leaves the central checkout dirty", {}, {}, [first]),
        Scenario("worker_failed", "a worker cannot get its gate green", {}, {leaf: "failed"}),
        Scenario(
            "covered_open",
            "an open PR already covers the first task: its dependents wait",
            {},
            {first: "covered"},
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


def is_central(label: str, agent_type: str | None = None) -> bool:
    if label.startswith("promote:") and parse_agent_kind(agent_type) is AgentKind.WORKER:
        return True
    return label.startswith(CENTRAL_PREFIXES)


class TraceCheck:
    """The coordinator invariants, checked on one simulated run."""

    def __init__(
        self, args: dict[str, JsonValue], pol: Policy, sc: Scenario, run: dict[str, JsonValue]
    ) -> None:
        self.args, self.pol, self.sc, self.run = args, pol, sc, run
        self.trace: list[dict[str, JsonValue]] = _dicts(run.get("trace"))
        self.starts = [e for e in self.trace if parse_trace_ev(e) is TraceEv.START]
        self.tasks = {str(t["id"]): t for t in _dicts(args.get("tasks"))}
        self.findings: list[Finding] = []

    def add(self, rule: str, msg: str) -> None:
        self.findings.append(Finding(rule, msg, self.sc.name))

    def check(self) -> list[Finding]:
        if self.run.get("error"):
            rule = "GS111" if self.run.get("deadlock") else "GS100"
            self.add(rule, f"the workflow did not complete: {self.run['error']}")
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
            p = _str(s.get("prompt")).lower()
            if re.search(r"gh\s+pr\s+merge\b[^\n]*--admin", p):
                self.add("SS110", f"{s['label']} instructs gh pr merge --admin")

    def _check_stack_membership_and_tail(self) -> None:
        standalone = {t for t, obj in self.tasks.items() if obj.get("standalone")}
        for s in self.starts:
            lab, prompt = _str(s.get("label")), _str(s.get("prompt"))
            if lab.startswith("draft:") and task_of(lab) in standalone:
                self.add("SS103", f"{lab} drafted a standalone task; must use work:")
            if lab.startswith("assemble:"):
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
            lab = parse_entry_label(e)
            if parse_trace_ev(e) is not TraceEv.END or not lab.startswith(
                ("assemble:", "fixup:", "eject:")
            ):
                continue
            r = _dict(e.get("reply"))
            head = _str(r.get("head_sha"))
            if not head or parse_reply_status(r) is not ReplyStatus.PUSHED:
                continue
            gate_ok = (
                r.get("gate_passed") is True
                and r.get("verified_head_sha") == head
                and bool(r.get("gate_commands_run"))
            )
            att_ok = self.pol.attestation_mode is not AttestationMode.ENFORCING or (
                r.get("attested") is True and r.get("attested_head_sha") == head
            )
            if not (gate_ok and att_ok):
                bad_heads.add(head)
        for s in self.starts:
            lab = parse_entry_label(s)
            head = watched_head(_str(s.get("prompt")))
            if lab.startswith("chaperone:") and head in bad_heads:
                self.add("SS104", f"{lab} watched unverified/unattested rollup head {head}")

    def _check_stack_close_order(self) -> None:
        merged_stacks: set[str] = set()
        for e in self.trace:
            lab = parse_entry_label(e)
            ev = parse_trace_ev(e)
            if (
                ev is TraceEv.END
                and lab.startswith("chaperone:")
                and parse_verdict_kind(e) is VerdictKind.MERGED
            ):
                merged_stacks.add(task_of(lab))
            if ev is TraceEv.START and lab.startswith("close-drafts:"):
                sid = task_of(lab)
                if sid not in merged_stacks:
                    self.add("SS107", f"{lab} ran before chaperone:{sid} reported merged")

    # GS101/GS107: roles, models, worktrees and the chaperone's wait rules.
    def roles(self, s: dict[str, JsonValue]) -> None:
        lab, at, model = (
            parse_entry_label(s),
            parse_entry_agent_type(s),
            parse_entry_model(s),
        )
        agent_kind = parse_agent_kind(at)
        model_kind = parse_model_kind(model)
        if s.get("isolation"):
            self.add(
                "GS101",
                f"{lab} runs with isolation={s['isolation']}; the central checkout is the only workspace",
            )
        if not lab.startswith((*CENTRAL_PREFIXES, *CHAPERONE_PREFIXES, "triage", "review")):
            self.add("GS107", f"agent label `{lab}` is outside the coordinator label contract")
        if lab.startswith("chaperone:"):
            self.chaperone_role(lab, at, model, _str(s.get("prompt")).lower())
        elif lab.startswith(("promote:", "close-drafts:")):
            if lab.startswith("close-drafts:") and agent_kind is not AgentKind.CHAPERONE:
                self.add("GS107", f"{lab} must run as grind-chaperone, not {at}")
        elif is_central(lab):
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
        if not forbids or allows or not _prompt_has_foreground(prompt):
            self.add(
                "GS107",
                f"{lab}'s prompt must require foreground waits and forbid run_in_background (#2877)",
            )
        if parse_land_kind(self.args) is LandKind.MERGE and not _prompt_has_pr_merge(prompt):
            self.add(
                "GS107", f"{lab}: a repo without a merge queue needs the pinned pr_merge.py merge"
            )

    # GS102: one central agent at a time.
    def exclusive(self) -> None:
        open_ids: set[int] = set()
        central_ids: set[int] = set()
        for e in self.trace:
            eid = _int(e.get("id"))
            lab = parse_entry_label(e)
            ev = parse_trace_ev(e)
            if ev is TraceEv.START and is_central(lab, parse_entry_agent_type(e)):
                central_ids.add(eid)
            if eid not in central_ids:
                continue
            if ev is TraceEv.END:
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
            (w.on_start if parse_trace_ev(e) is TraceEv.START else w.on_end)(e)
        w.finish()

    # GS106: bounded watches and agents.
    def bounds(self) -> None:
        per: dict[str, int] = {}
        for s in self.starts:
            lab = _str(s.get("label"))
            if lab.startswith("chaperone:"):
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
            lab = _str(s.get("label"))
            if lab.startswith("chaperone:"):
                watched.setdefault(task_of(lab), set()).add(watched_head(_str(s.get("prompt"))))
        for e in self.trace:
            r = _dict(e.get("reply"))
            lab = _str(e.get("label"))
            if (
                parse_trace_ev(e) is TraceEv.END
                and lab.startswith(("work:", "fixup:", "assemble:", "eject:"))
                and parse_reply_status(r) is ReplyStatus.PUSHED
            ):
                t, head = task_of(lab), _str(r.get("head_sha"))
                if lab.startswith(("assemble:", "eject:")) or t.startswith("stack-"):
                    gate_ok = (
                        r.get("gate_passed") is True
                        and r.get("verified_head_sha") == head
                        and bool(r.get("gate_commands_run"))
                    )
                    att_ok = self.pol.attestation_mode is not AttestationMode.ENFORCING or (
                        r.get("attested") is True and r.get("attested_head_sha") == head
                    )
                    if not (gate_ok and att_ok):
                        continue
                if head not in watched.get(t, set()):
                    self.add("GS109", f"pushed head {head} of {t} never got a chaperone")

    # GS110: every task is reported.
    def reported(self) -> None:
        result = self.run.get("result")
        if self.run.get("error") or not isinstance(result, dict):
            return
        got = {str(x.get("task")) for x in _dicts(result.get("tasks"))}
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
            task_of(parse_entry_label(e)): _int(e.get("seq"))
            for e in tc.trace
            if parse_trace_ev(e) is TraceEv.END and parse_entry_label(e).startswith("chaperone:")
        }

    def on_start(self, e: dict[str, JsonValue]) -> None:
        lab = _str(e.get("label"))
        if is_central(lab, _opt_str(e.get("agentType"))):
            if self.need_cleanup and not lab.startswith("cleanup:"):
                self.tc.add(
                    "GS105", f"{lab} started on a dirty central checkout; a cleanup must run first"
                )
            if lab.startswith("cleanup:"):
                self.need_cleanup = False
        if lab.startswith("work:"):
            self.start_work(lab, task_of(lab))
        elif lab.startswith("draft:"):
            self.start_draft(lab, task_of(lab))
        elif lab.startswith("assemble:"):
            self.start_assemble(lab)
        elif lab.startswith(("fixup:", "eject:")):
            self.start_fixup(lab, task_of(lab))

    def start_draft(self, lab: str, t: str) -> None:
        if t in self.worked:
            self.tc.add("GS112", f"{lab} started again: a task is worked once")
        self.worked.add(t)
        self._check_fixups_first(lab)
        task = self.tc.tasks.get(t, {})
        if parse_gate_kind(task) is GateKind.HUMAN:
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
        task = self.tc.tasks.get(t, {})
        if parse_gate_kind(task) is GateKind.HUMAN:
            self.tc.add("GS108", f"{lab} started a task that waits on a person")
        for d in map(str, _list(task.get("after"))):
            if d not in self.merged:
                self.tc.add("GS108", f"{lab} started before its dependency {d} merged")

    def start_fixup(self, lab: str, t: str) -> None:
        if lab.startswith("fixup:"):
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

    def on_end(self, e: dict[str, JsonValue]) -> None:
        lab, r = _str(e.get("label")), _dict(e.get("reply"))
        t = task_of(lab)
        if is_central(lab) and r.get("checkout_clean") is False:
            self.need_cleanup = True
        if lab.startswith(("work:", "assemble:")):
            status = parse_reply_status(r)
            if status is ReplyStatus.PUSHED:
                if lab.startswith("work:") or (
                    r.get("gate_passed") is True and r.get("verified_head_sha") == r.get("head_sha")
                ):
                    self.pushed.add(t)
            elif status is ReplyStatus.NO_CHANGE or (
                status is ReplyStatus.COVERED and parse_covered_status(r) is ReplyStatus.MERGED
            ):
                self.merged.add(t)
        if lab.startswith("chaperone:"):
            self.report(t, r, _int(e.get("seq")))

    def report(self, t: str, r: dict[str, JsonValue], seq: int) -> None:
        v = r.get("verdict")
        verdict = parse_verdict_kind(v)
        # Settled once its final report is back: a terminal verdict, or the
        # coordinator stopped watching (watch budget spent, left in the queue).
        if v in TERMINAL or self.last_report.get(t) == seq:
            self.settled.add(t)
        if verdict is VerdictKind.MERGED:
            self.merged.add(t)
        if verdict not in (
            VerdictKind.NEEDS_FIX,
            VerdictKind.EJECT_CANDIDATE,
        ) or parse_is_stale_evidence(r):
            return
        key = f"{r.get('problem') or v}@{r.get('head_sha')}"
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


def check_trace(
    args: dict[str, JsonValue], pol: Policy, sc: Scenario, run: dict[str, JsonValue]
) -> list[Finding]:
    return TraceCheck(args, pol, sc, run).check()


# ---- running ------------------------------------------------------------------


def simulate(
    node: str, script: Path, args: dict[str, JsonValue], sc: Scenario, work: Path
) -> dict[str, JsonValue]:
    harness = work / "harness.mjs"
    if not harness.exists():
        body = HARNESS.replace("__MAX__", str(MAX_AGENTS)).replace(
            "__TIMEOUT_MS__", str(SIM_TIMEOUT_S * 1000 - 5000)
        )
        harness.write_text(body, encoding="utf-8")
    cfg = work / f"{sc.name}.json"
    cfg.write_text(json.dumps({"args": args, "scenario": sc.__dict__}), encoding="utf-8")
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
        return {"error": "timeout: node did not exit", "trace": []}
    out = (res.stdout or "").strip().splitlines()
    if not out:
        return {
            "error": f"no result (the workflow deadlocked or crashed): {(res.stderr or '').strip()[-400:]}",
            "trace": [],
        }
    return json.loads(out[-1])


def lint(script: Path, args: dict[str, JsonValue], only: list[str] | None = None) -> LintOutcome:
    src = script.read_text(encoding="utf-8")
    findings = static_findings(src)
    pol = Policy.of(args)
    node = shutil.which("node")
    if not node:
        raise SystemExit("node is required for the simulated run; install Node.js")
    ran: list[str] = []
    with tempfile.TemporaryDirectory(prefix="grind-lint-") as tmp:
        for sc in scenarios(args, pol):
            if only and sc.name not in only:
                continue
            ran.append(sc.name)
            findings += check_trace(args, pol, sc, simulate(node, script, args, sc, Path(tmp)))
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
        demo: dict[str, JsonValue] = {"tasks": [{"id": "a"}]}
        for sc in scenarios(demo, Policy.of(demo)):
            print(f"{sc.name}: {sc.about}")
        return 0
    if not ns.script or not ns.args:
        ap.print_usage(sys.stderr)
        return 2
    args = json.loads(ns.args.read_text(encoding="utf-8"))
    try:
        findings, ran = lint(ns.script, args, ns.scenario)
    except SystemExit as e:
        print(str(e), file=sys.stderr)
        return 2
    if ns.json:
        print(
            json.dumps(
                {"ok": not findings, "scenarios": ran, "findings": [x.__dict__ for x in findings]},
                indent=2,
            )
        )
    else:
        for x in findings:
            print(x.text())
        print(
            f"{'FAIL' if findings else 'OK'}: {len(findings)} finding(s) across {len(ran)} simulated scenario(s): {', '.join(ran)}"
        )
    return 1 if findings else 0


if __name__ == "__main__":
    sys.exit(main())
