export const meta = {
  name: 'grind-coord',
  description: 'Coordinator template behind clud /grind: one worker at a time in the central checkout turns tasks into pushed PRs (or attested/branch-held drafts assembled into stacked rollup PRs of up to K=5/10/custom), Sonnet/Haiku chaperones watch each PR/rollup and report problems, and the coordinator schedules every fixup or single-PR ejection back through the central checkout before new work.',
  whenToUse: 'Started by the /grind router after triage and the question round, from a script it tailored to the run and passed through clud tool run grind/lint_workflow.py and an LLM review. Do not start it directly.',
  phases: [
    { title: 'Produce', detail: 'one worker at a time in the central checkout: task -> green local gate -> pushed PR or held draft -> stacked rollup with combined-tip verify/re-attest' },
    { title: 'Chaperone', detail: 'a Sonnet/Haiku watcher per PR/rollup reports merged, waiting or a problem to the coordinator and cleans up superseded drafts post-merge' },
    { title: 'Finish', detail: 'final checkout reset and the long-horizon feature PR, when there is one' },
  ],
}
// managed-by: clud
//
// The coordinator contract (docs/architecture/grind.md#coordinator-workflow,
// talos-hq/clud#2873, #3163). This file is the TEMPLATE: the router copies it,
// tailors TASKS/POLICY and prompt text to the run, and must pass the copy
// through `clud tool run grind/lint_workflow.py` (static rules plus a
// simulated run against mock agents) and an LLM review before launch.
// A tailored copy keeps these invariants, which the linter checks:
//   1. Central checkout: only one agent works in `args.repo` at a time, and
//      no agent uses a worktree. Builds share one warm cache.
//   2. Fixups first: a reported problem is fixed (or culprit ejected) in the
//      central checkout before any new assembly or task starts (backpressure).
//   3. In-flight cap: no new task/assembly starts while `policy.maxInFlight`
//      PRs/rollups are pushed and unsettled; the coordinator waits for a report.
//   4. Every pushed head gets a chaperone; chaperones only watch, promote,
//      clean up post-merge drafts, and report. Never `--admin`.
//   5. Combined-tip receipt: every stacked rollup `assemble:`/`fixup:`/`eject:`
//      must return a passing SHA-bound gate receipt (plus `prooft` attestation
//      when `gate.attestation_mode === 'enforcing'`) before any chaperone starts.
//   6. Bounded: watches, fixups, ejections and agent counts are capped, and a
//      problem already fixed on the same head is never fixed twice.
//   7. Clean between tasks: every central agent ends on the base branch,
//      clean and synced with origin; otherwise a cleanup agent runs next.

const A = args || {}
const REPO = A.repo
const GH = A.github_repo
if (!REPO || !GH) throw new Error('grind-coord needs args.repo (the central checkout) and args.github_repo (OWNER/REPO)')
const MAIN = A.main || 'main'
const RUN_ID = A.run_id || 'run'
const FEATURE = A.feature && A.feature.branch ? A.feature : null
// Long-horizon work lands on a feature branch: PRs target it, the checkout
// returns to it between tasks, and one final PR carries it to MAIN.
const BASE = FEATURE ? FEATURE.branch : MAIN
const LAND = A.land || 'auto'
if (!['auto', 'merge_queue', 'merge'].includes(LAND)) throw new Error(`args.land must be auto, merge_queue or merge, got ${LAND}`)
const P = A.policy || {}
const int = (v, d, lo, hi) => Math.min(hi, Math.max(lo, Math.floor(v ?? d)))
const STACK_SIZE = int(P.stackSize, 1, 1, 20)
const HOLDING_MODE = ['draft_pr', 'branch_only', 'local_branch'].includes(P.holdingMode) ? P.holdingMode : 'branch_only'
const GATE = A.gate || {}
const ATTEST_MODE = ['enforcing', 'shadow', 'none'].includes(GATE.attestation_mode) ? GATE.attestation_mode : 'none'
const POLICY = {
  maxInFlight: int(P.maxInFlight, 6, 1, 32),
  maxFixups: int(P.maxFixups, 3, 0, 8),
  maxWatches: int(P.maxWatches, 12, 1, 40),
  watchSeconds: int(P.watchSeconds, 540, 60, 540),
  maxCleanups: int(P.maxCleanups, 2, 0, 5),
  chaperoneModel: P.chaperoneModel || 'sonnet',
  workerModel: P.workerModel || null,
  stackSize: STACK_SIZE,
  holdingMode: HOLDING_MODE,
  maxStackLines: int(P.maxStackLines, 2000, 100, 20000),
  maxPendingDrafts: int(P.maxPendingDrafts, Math.max(1, STACK_SIZE), 1, 40),
  ejectAfterFixups: int(P.ejectAfterFixups, 2, 1, Math.max(1, int(P.maxFixups, 3, 0, 8))),
  maxEjections: int(P.maxEjections, 3, 0, 10),
  attestationMode: ATTEST_MODE,
}
if (!['haiku', 'sonnet'].includes(POLICY.chaperoneModel)) throw new Error('policy.chaperoneModel must be haiku or sonnet: chaperones only watch')
const GATE_TEXT = GATE.push
  ? `LOCAL GATE: push only with \`${GATE.push}\`; it runs the repository's checks and records the attestation on the pushed head. Never push with plain git push. Before it, run: ${(GATE.commands || []).map(c => `\`${c}\``).join(', ') || 'nothing else'}.`
  : `LOCAL GATE, all green before any push: ${(GATE.commands || []).map(c => `\`${c}\``).join(', ') || 'the planner-verified focused test'}. Never push red.`

const TASKS = (A.tasks || []).map(t => ({
  ...t,
  id: String(t.id),
  after: (t.after || []).map(String),
  affinity: t.affinity ? String(t.affinity) : 'default',
  standalone: Boolean(t.standalone),
}))
const IDS = new Set(TASKS.map(t => t.id))
for (const t of TASKS) for (const d of t.after) if (!IDS.has(d)) throw new Error(`task ${t.id} waits on unknown task ${d}`)
const TASK_BY_ID = new Map(TASKS.map(t => [t.id, t]))

const HEADER = `Central checkout: ${REPO}. GitHub repository: ${GH} (pass --repo ${GH}). Base branch: ${BASE}${FEATURE ? ` (a long-horizon feature branch; PRs target it, not ${MAIN})` : ''}.`
const CLEAN_END = `Before you return, leave the central checkout ready for the next task: \`git -C ${REPO} switch --discard-changes ${BASE}\`, \`git -C ${REPO} fetch origin ${BASE}\`, \`git -C ${REPO} merge --ff-only origin/${BASE}\`, then \`clud tool run git/state.py\`. Report checkout_clean=true only when the tree is clean and HEAD equals origin/${BASE}; ignored build caches stay.`
const NO_WAIT = 'Never wait for CI or the merge queue, never enqueue, never merge, never pass --admin: a chaperone watches and enqueues.'

const WORKER = { type: 'object', required: ['status', 'summary', 'checkout_clean'], properties: {
  status: { enum: ['pushed', 'covered', 'no_change', 'failed'] },
  pr_url: { type: 'string' }, branch: { type: 'string' }, head_sha: { type: 'string' },
  draft_pr_url: { type: 'string' }, draft_pr_number: { type: 'integer' }, diff_lines: { type: 'integer' },
  verified_head_sha: { type: 'string' }, gate_passed: { type: 'boolean' },
  gate_commands_run: { type: 'array', items: { type: 'string' } },
  attested: { type: 'boolean' }, attested_head_sha: { type: 'string' },
  ejected_task: { type: 'string' },
  covered_by: { type: 'string' }, covered_state: { enum: ['merged', 'open'] }, local_gate: { type: 'string' }, failure_log: { type: 'string' },
  checkout_clean: { type: 'boolean' }, summary: { type: 'string' },
  problems: { type: 'array', items: { type: 'object' } },
} }
const WATCH = { type: 'object', required: ['verdict', 'summary'], properties: {
  verdict: { enum: ['merged', 'queued', 'waiting', 'needs_fix', 'eject_candidate', 'stuck', 'base_red'] },
  problem: { enum: ['red_check', 'review', 'conflict', 'ejected', 'parent_merged'] },
  culprit_task: { type: 'string' },
  head_sha: { type: 'string' }, evidence_id: { type: 'string' }, enqueued: { type: 'boolean' },
  merge_sha: { type: 'string' }, failure_log: { type: 'string' }, summary: { type: 'string' },
} }
const CLEAN = { type: 'object', required: ['checkout_clean', 'summary'], properties: {
  checkout_clean: { type: 'boolean' }, summary: { type: 'string' },
} }
const CHAP_OP = { type: 'object', required: ['status', 'summary'], properties: {
  status: { type: 'string' }, pr_url: { type: 'string' }, head_sha: { type: 'string' }, summary: { type: 'string' },
} }

// ---- state -----------------------------------------------------------------
const status = new Map(TASKS.map(t => [t.id, t.gate === 'human' ? 'waiting_on_person' : 'queued']))
const pr = new Map()          // task -> { url, branch, head, fixups, watches, fixed: Set }
const stacks = new Map()      // stackId -> { id, bucket, items, url, branch, head, fixups, watches, ejections, fixed: Set, ejected: [] }
const held = new Map()        // affinity -> [{ id, issue, branch, head, draft_pr_url, draft_pr_number, lines }]
const fixQueue = []           // { kind: 'pr'|'stack', task, stackId, problem, evidence, log, culprit }
const events = []             // chaperone reports waiting for the coordinator
const bgOps = []              // background non-central chaperone ops (close-drafts)
let wake = null
const notify = () => { if (wake) { const w = wake; wake = null; w() } }
const nextEvent = () => events.length ? Promise.resolve() : new Promise(r => { wake = r })
let inFlight = 0
let dirty = false
let cleanups = 0
let halted = false
let stackSeq = 0
const report = []
const problems = []

// A central agent that errors or dies returns null: its task fails or its PR
// is reported stuck, and the checkout is treated as dirty. Nothing throws out
// of the loop, so in-flight PRs keep their chaperones and the run reports.
const central = (prompt, opts) => agent(prompt, opts).catch(() => null)
const workerOpts = (label) => ({ label, phase: 'Produce', agentType: 'grind-worker', schema: WORKER, ...(POLICY.workerModel ? { model: POLICY.workerModel } : {}) })
const isStackable = (t) => POLICY.stackSize > 1 && !t.standalone

// Human gates block their dependents too.
let changed = true
while (changed) {
  changed = false
  for (const t of TASKS) if (status.get(t.id) === 'queued' && t.after.some(d => status.get(d) === 'waiting_on_person')) { status.set(t.id, 'waiting_on_person'); changed = true }
}

// Longest remaining chain first, so the critical path enters the queue early.
const depth = new Map()
const chain = id => {
  if (depth.has(id)) return depth.get(id)
  depth.set(id, 0)
  const d = 1 + Math.max(0, ...TASKS.filter(t => t.after.includes(id)).map(t => chain(t.id)))
  depth.set(id, d)
  return d
}
TASKS.forEach(t => chain(t.id))
const depsReady = (t) => t.after.every(d => {
  if (status.get(d) === 'merged') return true
  if (!isStackable(t)) return false
  const dep = TASK_BY_ID.get(d)
  return dep && isStackable(dep) && dep.affinity === t.affinity && status.get(d) === 'drafted'
})
const ready = () => TASKS
  .filter(t => status.get(t.id) === 'queued' && (POLICY.stackSize === 1 ? t.after.every(d => status.get(d) === 'merged') : depsReady(t)))
  .sort((a, b) => {
    if (POLICY.stackSize > 1) {
      const ha = (held.get(a.affinity) || []).length > 0 ? 1 : 0
      const hb = (held.get(b.affinity) || []).length > 0 ? 1 : 0
      if (hb !== ha) return hb - ha
    }
    return depth.get(b.id) - depth.get(a.id)
  })
const blockedForever = () => TASKS.filter(t => status.get(t.id) === 'queued' &&
  t.after.some(d => ['failed', 'stuck', 'base_red', 'waiting_on_person', 'blocked', 'left_in_queue', 'covered_open', 'ejected'].includes(status.get(d))))
const pendingDraftCount = () => {
  let n = 0
  for (const list of held.values()) n += list.length
  return n
}

// Universal SHA-bound combined-tip verification receipt (#3163).
function receiptOk(r) {
  if (!r || r.status !== 'pushed' || !r.head_sha) return false
  if (r.gate_passed !== true || r.verified_head_sha !== r.head_sha) return false
  if (!Array.isArray(r.gate_commands_run) || r.gate_commands_run.length === 0) return false
  if (POLICY.attestationMode === 'enforcing' && (r.attested !== true || r.attested_head_sha !== r.head_sha)) return false
  if (POLICY.attestationMode === 'shadow' && GATE.push && !r.gate_commands_run.some(c => String(c).includes(GATE.push))) return false
  return true
}

// ---- chaperone: watch only, report to the coordinator ----------------------
function watch(taskId) {
  const p = pr.get(taskId)
  p.watches += 1
  const n = p.watches
  const land = LAND === 'merge'
    ? `This repository has no merge queue: once the checks pass, merge with \`clud tool run github/pr_merge.py -- ${p.url} --repo ${GH} --match-head-commit ${p.head}\` and confirm MERGED.`
    : `Once the checks pass, enqueue with \`clud tool run github/pr_merge.py -- ${p.url} --repo ${GH} --match-head-commit ${p.head}\` (it picks the merge queue when ${BASE} requires one, or merges directly), then wait with \`clud tool run github/pr_merge_watch.py -- ${p.url} --repo ${GH} --until merged --timeout ${POLICY.watchSeconds}\`.`
  const prompt = `${HEADER}\nWATCH PR ${p.url} (task ${taskId}), expected head ${p.head}. Watch ${n} of at most ${POLICY.maxWatches}.\n` +
    `Wait for required checks with \`clud tool run github/pr_merge_watch.py -- ${p.url} --repo ${GH} --no-merge-wait --timeout ${POLICY.watchSeconds}\` in the foreground (one Bash call, timeout 600000, never run_in_background: you get no completion notification). ${land}\n` +
    `You only watch and report; never edit, build, rebase, push, or pass --admin. Return verdict merged, queued (enqueued, still in the queue), waiting (checks still pending at your deadline; never needs_fix for a check that has not failed), base_red (the same job fails on ${BASE}), stuck, or needs_fix with problem red_check|review|conflict|ejected|parent_merged, the head_sha you judged, an evidence_id (the failing run id, review id or ejection reason; never a log file path) and failure_log (the failing job's last lines or the review comments). A rerun of an infrastructure failure is yours to do once; report it as waiting.`
  return agent(prompt, { label: `chaperone:${taskId}#${n}`, phase: 'Chaperone', agentType: 'grind-chaperone', model: POLICY.chaperoneModel, schema: WATCH })
    .catch(() => null)
    .then(r => { events.push({ kind: 'pr', task: taskId, r: r || { verdict: 'stuck', summary: 'chaperone returned nothing' } }); notify() })
}

function watchStack(stackId) {
  const s = stacks.get(stackId)
  s.watches += 1
  const n = s.watches
  const land = LAND === 'merge'
    ? `This repository has no merge queue: once checks pass, merge with \`clud tool run github/pr_merge.py -- ${s.url} --repo ${GH} --match-head-commit ${s.head}\` and confirm MERGED.`
    : `Once checks pass, enqueue with \`clud tool run github/pr_merge.py -- ${s.url} --repo ${GH} --match-head-commit ${s.head}\` (never --admin), then wait with \`clud tool run github/pr_merge_watch.py -- ${s.url} --repo ${GH} --until merged --timeout ${POLICY.watchSeconds}\`.`
  const prompt = `${HEADER}\nWATCH STACK ROLLUP PR ${s.url} (${stackId}, tasks: ${s.items.map(i => i.id).join(', ')}), expected head ${s.head}. Watch ${n} of at most ${POLICY.maxWatches}.\n` +
    `Wait for required checks with \`clud tool run github/pr_merge_watch.py -- ${s.url} --repo ${GH} --no-merge-wait --timeout ${POLICY.watchSeconds}\` in the foreground (one Bash call, timeout 600000, never run_in_background: you get no completion notification). ${land}\n` +
    `You only watch and report; never edit, build, rebase, push, or pass --admin. Return verdict merged (with merge_sha), queued, waiting, base_red, stuck, needs_fix, or eject_candidate (naming culprit_task if one sub-PR caused the failure).`
  return agent(prompt, { label: `chaperone:${stackId}#${n}`, phase: 'Chaperone', agentType: 'grind-chaperone', model: POLICY.chaperoneModel, schema: WATCH })
    .catch(() => null)
    .then(r => { events.push({ kind: 'stack', stackId, r: r || { verdict: 'stuck', summary: 'chaperone returned nothing' } }); notify() })
}

function closeStackDrafts(stackId, mergeSha) {
  const s = stacks.get(stackId)
  const drafts = s.items.filter(i => i.draft_pr_number).map(i => `#${i.draft_pr_number}`)
  const branches = POLICY.holdingMode === 'local_branch' ? [] : s.items.map(i => i.branch).filter(Boolean)
  const overTen = s.items.slice(10).filter(i => i.issue).map(i => `#${i.issue}`)
  if (!drafts.length && !branches.length && !overTen.length) return
  const prompt = `${HEADER}\nPOST-MERGE CLEANUP for merged rollup PR ${s.url} (${stackId}, merge SHA ${mergeSha || 'confirmed'}).\n` +
    `${drafts.length ? `Close each superseded draft PR: ${drafts.join(', ')} with \`gh pr close <n> --delete-branch --comment "Superseded by and merged in ${s.url} (${mergeSha || 'merged'})." --repo ${GH}\`. ` : ''}` +
    `${branches.length ? `Delete retired held remote branches if still present: \`git push origin --delete ${branches.join(' ')}\`. ` : ''}` +
    `${overTen.length ? `GitHub auto-closes at most 10 linked issues per PR: run \`clud grind reconcile\` so remaining issues beyond #10 (${overTen.join(', ')}) close cleanly without calling gh issue close directly. ` : ''}` +
    `Do not close any ejected draft PRs (${s.ejected.map(e => e.id).join(', ') || 'none'}).`
  bgOps.push(agent(prompt, { label: `close-drafts:${stackId}`, phase: 'Chaperone', agentType: 'grind-chaperone', model: POLICY.chaperoneModel, schema: CHAP_OP }).catch(() => null))
}

function settle(taskId, final) {
  status.set(taskId, final)
  inFlight -= 1
  report.push({ task: taskId, status: final, pr: pr.get(taskId) && pr.get(taskId).url })
}

function settleStack(stackId, final, mergeSha) {
  const s = stacks.get(stackId)
  inFlight -= 1
  for (const item of s.items) {
    status.set(item.id, final)
    report.push({ task: item.id, status: final, pr: s.url, stack: stackId })
  }
  if (final === 'merged') closeStackDrafts(stackId, mergeSha)
}

// The coordinator's reaction to one chaperone report.
function handle(ev) {
  if (ev.kind === 'stack') return handleStack(ev.stackId, ev.r)
  const { task, r } = ev
  const p = pr.get(task)
  if (r.verdict === 'merged') return settle(task, 'merged')
  if (r.verdict === 'base_red' || r.verdict === 'stuck') return settle(task, r.verdict)
  if (r.verdict === 'needs_fix') {
    // Dedup on problem kind and head, never on evidence_id alone: a real
    // Sonnet chaperone filled evidence_id with a timestamped log path, which
    // differs on every report. A report about an older head, or about a
    // problem already fixed on this head, is stale: watch again instead of
    // fixing twice (talos-hq/clud#2878).
    const key = `${r.problem}@${p.head}`
    if ((r.head_sha && r.head_sha !== p.head) || p.fixed.has(key)) {
      log(`${task}: stale ${key} on ${r.head_sha || '?'}; watching again`)
    } else if (p.fixups >= POLICY.maxFixups) {
      return settle(task, 'stuck')
    } else {
      fixQueue.push({ kind: 'pr', task, problem: r.problem, evidence: key, log: [r.evidence_id, r.failure_log || r.summary].filter(Boolean).join('\n') })
      return
    }
  }
  rewatch(task, r.verdict)
}

function handleStack(stackId, r) {
  const s = stacks.get(stackId)
  if (r.verdict === 'merged') return settleStack(stackId, 'merged', r.merge_sha)
  if (r.verdict === 'base_red' || r.verdict === 'stuck') return settleStack(stackId, r.verdict)
  if (r.verdict === 'needs_fix' || r.verdict === 'eject_candidate') {
    const key = `${r.problem || r.verdict}@${s.head}`
    if ((r.head_sha && r.head_sha !== s.head) || s.fixed.has(key)) {
      log(`${stackId}: stale ${key}; watching again`)
    } else if (s.fixups >= POLICY.maxFixups && (s.items.length <= 1 || s.ejections >= POLICY.maxEjections)) {
      return settleStack(stackId, 'stuck')
    } else {
      fixQueue.push({
        kind: 'stack',
        stackId,
        problem: r.problem || r.verdict,
        evidence: key,
        culprit: r.culprit_task || null,
        forceEject: r.verdict === 'eject_candidate',
        log: [r.evidence_id, r.failure_log || r.summary].filter(Boolean).join('\n'),
      })
      return
    }
  }
  rewatchStack(stackId, r.verdict)
}

// Watch again within the budget; past it, stop tracking the PR. A PR still in
// the merge queue is reported left_in_queue, never re-marked as unstarted.
function rewatch(task, verdict) {
  if (pr.get(task).watches >= POLICY.maxWatches) return settle(task, verdict === 'queued' ? 'left_in_queue' : 'stuck')
  watch(task)
}

function rewatchStack(stackId, verdict) {
  if (stacks.get(stackId).watches >= POLICY.maxWatches) return settleStack(stackId, verdict === 'queued' ? 'left_in_queue' : 'stuck')
  watchStack(stackId)
}

async function cleanup() {
  cleanups += 1
  const r = await central(`${HEADER}\nCLEANUP the central checkout after a task left it dirty. Park any uncommitted work you find on a branch named grind/parked-<n> with a commit, never discard it, then: ${CLEAN_END}`,
    { label: `cleanup:${cleanups}`, phase: 'Produce', agentType: 'grind-worker', schema: CLEAN, model: 'sonnet' })
  dirty = !(r && r.checkout_clean)
  if (dirty && cleanups > POLICY.maxCleanups) {
    // Stop central work but keep the run: chaperones drain, the result reports.
    halted = true
    problems.push({ kind: 'checkout', summary: `the central checkout ${REPO} stayed dirty after ${cleanups} cleanups; no further central work ran` })
  }
}

async function runFixup(f) {
  if (f.kind === 'stack') return runStackFixOrEject(f)
  const p = pr.get(f.task)
  p.fixups += 1
  phase('Produce')
  const r = await central(`${HEADER}\nFIXUP PR ${p.url} (task ${f.task}, branch ${p.branch}, head ${p.head}), fix ${p.fixups} of at most ${POLICY.maxFixups}. Problem: ${f.problem}.\n` +
    `Chaperone evidence:\n${f.log || '(none)'}\n` +
    `In the central checkout: \`git -C ${REPO} fetch origin ${p.branch} ${BASE}\`, switch to ${p.branch} at origin/${p.branch}. ${f.problem === 'conflict' || f.problem === 'ejected' || f.problem === 'parent_merged' ? `Rebase onto origin/${BASE} first. ` : ''}` +
    `Read the failure before changing anything; never weaken or skip a test. ${GATE_TEXT} Push to ${p.branch} with --force-with-lease=${p.branch}:${p.head}. ${NO_WAIT} ${CLEAN_END}`,
    workerOpts(`fixup:${f.task}#${p.fixups}`))
  dirty = !(r && r.checkout_clean)
  p.fixed.add(f.evidence)
  if (r && r.status === 'pushed' && r.head_sha) { p.head = r.head_sha; rewatch(f.task) }
  // Nothing to change (review already addressed, a flaky check rerun): keep
  // the head and watch again; p.fixed stops a second fix of the same problem.
  else if (r && (r.status === 'no_change' || r.status === 'covered')) rewatch(f.task)
  else settle(f.task, 'stuck')
}

async function runStackFixOrEject(f) {
  const s = stacks.get(f.stackId)
  const ejectAt = Math.min(POLICY.ejectAfterFixups, POLICY.maxFixups)
  const shouldEject = (f.forceEject || s.fixups >= ejectAt) && s.items.length > 1 && s.ejections < POLICY.maxEjections
  phase('Produce')
  if (shouldEject) {
    s.ejections += 1
    const candidate = f.culprit || s.items[s.items.length - 1].id
    const r = await central(`${HEADER}\nEJECT sub-task from rollup PR ${s.url} (${s.id}, branch ${s.branch}, head ${s.head}), ejection ${s.ejections} of ${POLICY.maxEjections}. Suspected culprit: ${candidate}.\n` +
      `Evidence:\n${f.log || '(none)'}\n` +
      `Rebuild ${s.branch} from origin/${BASE} without the culprit commit(s), strip its Closes line and update the \`grind:v1 stack-rollup\` marker in ${s.url}, comment on the ejected draft PR (or open a draft PR for its branch in branch_only mode), run the FULL combined-tip gate and re-attest (${GATE_TEXT}), and push with --force-with-lease=${s.branch}:${s.head}. Return gate_passed, verified_head_sha, gate_commands_run, attested, attested_head_sha, ejected_task. ${NO_WAIT} ${CLEAN_END}`,
      workerOpts(`eject:${s.id}#${s.ejections}`))
    dirty = !(r && r.checkout_clean)
    s.fixed.add(f.evidence)
    if (!receiptOk(r)) {
      problems.push({ kind: 'verification', summary: `eject on ${s.id} failed combined-tip verification/attestation receipt` })
      return settleStack(s.id, 'stuck')
    }
    const droppedId = String(r.ejected_task || candidate)
    const idx = s.items.findIndex(i => i.id === droppedId)
    const [dropped] = idx >= 0 ? s.items.splice(idx, 1) : [s.items.pop()]
    if (dropped) {
      s.ejected.push(dropped)
      status.set(dropped.id, 'ejected')
      report.push({ task: dropped.id, status: 'ejected', pr: dropped.draft_pr_url || s.url, stack: s.id })
    }
    s.head = r.head_sha
    return rewatchStack(s.id)
  }
  if (s.fixups >= POLICY.maxFixups) return settleStack(s.id, 'stuck')
  s.fixups += 1
  const r = await central(`${HEADER}\nFIXUP STACK ROLLUP PR ${s.url} (${s.id}, branch ${s.branch}, head ${s.head}), fix ${s.fixups} of at most ${POLICY.maxFixups}. Problem: ${f.problem}.\n` +
    `Chaperone evidence:\n${f.log || '(none)'}\n` +
    `If locked in merge queue (GH006), dequeue first. Fix in the central checkout, run the FULL combined-tip gate and re-attest (${GATE_TEXT}), push with --force-with-lease=${s.branch}:${s.head}. Return gate_passed, verified_head_sha, gate_commands_run, attested, attested_head_sha. ${NO_WAIT} ${CLEAN_END}`,
    workerOpts(`fixup:${s.id}#${s.fixups}`))
  dirty = !(r && r.checkout_clean)
  s.fixed.add(f.evidence)
  if (r && (r.status === 'no_change' || r.status === 'covered')) return rewatchStack(s.id)
  if (!receiptOk(r)) {
    problems.push({ kind: 'verification', summary: `fixup on ${s.id} failed combined-tip verification/attestation receipt` })
    return settleStack(s.id, 'stuck')
  }
  s.head = r.head_sha
  rewatchStack(s.id)
}

async function runDraft(t) {
  status.set(t.id, 'working')
  phase('Produce')
  const bucketHeld = held.get(t.affinity) || []
  const draftedParent = t.after.map(d => bucketHeld.find(h => h.id === d)).filter(Boolean).pop()
  const branchFrom = draftedParent ? draftedParent.branch : `origin/${BASE}`
  const holdInstruction = POLICY.holdingMode === 'draft_pr'
    ? `Open an attested DRAFT PR against ${BASE} (\`--draft\`, using \`Refs #${t.issue || t.id}\`, NEVER \`Closes\`, with \`<!-- grind:v1 stack-draft run=${RUN_ID} goal=${t.id} -->\`), then record it with \`clud grind-facts stack --checkout ${REPO} --draft <pr-num> --branch grind/${RUN_ID}/${t.id}\`.`
    : POLICY.holdingMode === 'branch_only'
      ? `Push branch \`grind/${RUN_ID}/${t.id}\` (${GATE.push ? `\`${GATE.push} --no-pr\`` : 'plain `git push -u origin`'}) WITHOUT opening a PR (branch_only holding avoids draft CI amplification), then record it with \`clud grind-facts stack --checkout ${REPO} --branch grind/${RUN_ID}/${t.id}\`.`
      : `Keep branch \`grind/${RUN_ID}/${t.id}\` local only (local_branch holding; do not push yet).`
  const r = await central(`${HEADER}\nDRAFT TASK ${t.id} (affinity: ${t.affinity}): ${t.title || ''}\n${t.brief || ''}\n` +
    `Dedup first (an open or merged PR already closing it means status covered). Branch from ${branchFrom}, prove RED -> GREEN, self-review, run local gate (${GATE_TEXT}). ${holdInstruction} Return branch, head_sha, draft_pr_url, draft_pr_number, diff_lines. ${NO_WAIT} ${CLEAN_END}`,
    workerOpts(`draft:${t.id}`))
  dirty = !(r && r.checkout_clean)
  if (r && Array.isArray(r.problems)) problems.push(...r.problems)
  if (!r || r.status === 'failed') { status.set(t.id, 'failed'); report.push({ task: t.id, status: 'failed', log: r && r.failure_log }); return }
  if (r.status === 'covered' && r.covered_state !== 'merged') { status.set(t.id, 'covered_open'); report.push({ task: t.id, status: 'covered_open', pr: r.covered_by }); return }
  if (r.status === 'covered' || r.status === 'no_change') { status.set(t.id, 'merged'); report.push({ task: t.id, status: r.status, pr: r.covered_by }); return }
  status.set(t.id, 'drafted')
  const list = held.get(t.affinity) || []
  list.push({
    id: t.id,
    issue: t.issue || null,
    branch: r.branch || `grind/${RUN_ID}/${t.id}`,
    head: r.head_sha,
    draft_pr_url: r.draft_pr_url || r.pr_url || null,
    draft_pr_number: r.draft_pr_number || null,
    lines: Number(r.diff_lines || 0),
  })
  held.set(t.affinity, list)
}

function readyBucket(forceLargest = false) {
  let largest = null
  for (const [bucket, items] of held.entries()) {
    if (!items.length) continue
    if (!largest || items.length > largest.items.length) largest = { bucket, items }
    const totalLines = items.reduce((acc, i) => acc + i.lines, 0)
    const moreInBucket = TASKS.some(t => status.get(t.id) === 'queued' && isStackable(t) && t.affinity === bucket)
    if (items.length >= POLICY.stackSize || totalLines >= POLICY.maxStackLines || !moreInBucket) {
      return { bucket, items }
    }
  }
  return forceLargest ? largest : null
}

async function promoteSingle(bucket, item) {
  held.set(bucket, (held.get(bucket) || []).filter(i => i.id !== item.id))
  const refLine = FEATURE ? `\`Refs #${item.issue || item.id}\` (feature mode: only the feature PR carries Closes)` : `\`Closes #${item.issue || item.id}\``
  if (POLICY.holdingMode === 'draft_pr' && item.draft_pr_url) {
    const r = await agent(`${HEADER}\nPROMOTE single remaining draft PR ${item.draft_pr_url} (task ${item.id}, expected head ${item.head}): ensure body has ${refLine} via \`gh pr edit ${item.draft_pr_number || item.draft_pr_url} --body ... --repo ${GH}\` and run \`gh pr ready ${item.draft_pr_number || item.draft_pr_url} --repo ${GH}\` (never --admin).`,
      { label: `promote:${item.id}`, phase: 'Chaperone', agentType: 'grind-chaperone', model: POLICY.chaperoneModel, schema: CHAP_OP }).catch(() => null)
    const prUrl = (r && r.pr_url) || item.draft_pr_url
    if (!r || r.status === 'failed' || !prUrl) { status.set(item.id, 'failed'); report.push({ task: item.id, status: 'failed' }); return }
    pr.set(item.id, { url: prUrl, branch: item.branch, head: (r && r.head_sha) || item.head, fixups: 0, watches: 0, fixed: new Set() })
  } else {
    phase('Produce')
    const r = await central(`${HEADER}\nPROMOTE single held branch ${item.branch} (task ${item.id}): run local gate (${GATE_TEXT}), push if local, and open a ready PR against ${BASE} with ${refLine}. ${NO_WAIT} ${CLEAN_END}`,
      workerOpts(`promote:${item.id}`))
    dirty = !(r && r.checkout_clean)
    if (!r || r.status === 'failed' || !r.pr_url) { status.set(item.id, 'failed'); report.push({ task: item.id, status: 'failed' }); return }
    pr.set(item.id, { url: r.pr_url, branch: item.branch, head: r.head_sha || item.head, fixups: 0, watches: 0, fixed: new Set() })
  }
  status.set(item.id, 'in_flight')
  inFlight += 1
  watch(item.id)
}

async function assembleStack(bucket, items) {
  const batch = items.slice(0, POLICY.stackSize)
  held.set(bucket, items.slice(batch.length))
  stackSeq += 1
  const stackId = `stack-${stackSeq}`
  // Distinct stack head branch even in feature mode so head != base (DD-096).
  const stackBranch = `grind/stack-${RUN_ID}-${stackId}`
  const refs = batch.filter(i => i.issue).map(i => `${FEATURE ? 'Refs' : 'Closes'} #${i.issue}`).join('\n')
  const marker = `<!-- grind:v1 stack-rollup run=${RUN_ID} stack=${stackId} issues=${batch.filter(i => i.issue).map(i => `#${i.issue}`).join(',')} drafts=${batch.filter(i => i.draft_pr_number).map(i => `#${i.draft_pr_number}`).join(',')} branches=${batch.map(i => i.branch).join(',')} -->`
  phase('Produce')
  const r = await central(`${HEADER}\nASSEMBLE STACK ${stackId} (affinity: ${bucket}, ${batch.length} items: ${batch.map(i => i.id).join(', ')}) onto branch \`${stackBranch}\` from origin/${BASE}.\n` +
    `Apply each branch in deterministic order (${batch.map(i => `${i.id}:${i.branch}`).join(', ')}) as distinct per-issue commits (${FEATURE ? 'using --no-ff per DD-095' : 'cherry-pick linear default'}). Resolve shared-file glue once. Run the FULL combined-tip gate and mandatory re-attestation (${GATE_TEXT}). Open a READY rollup PR targeting ${BASE} with summary table, ONLY originating-issue ${FEATURE ? 'Refs' : 'Closes'} lines (never Closes #<draft-pr>):\n${refs}\n${marker}\n` +
    `Record the rollup PR with \`clud grind-facts stack --checkout ${REPO} --rollup <rollup-pr-num>\`. Return status, pr_url, branch, head_sha, verified_head_sha, gate_passed, gate_commands_run, attested, attested_head_sha. ${NO_WAIT} ${CLEAN_END}`,
    workerOpts(`assemble:${stackId}`))
  dirty = !(r && r.checkout_clean)
  if (r && Array.isArray(r.problems)) problems.push(...r.problems)
  if (!receiptOk(r)) {
    problems.push({ kind: 'verification', summary: `${stackId} refused: missing passing combined-tip verification or attestation receipt` })
    for (const item of batch) {
      status.set(item.id, 'stuck')
      report.push({ task: item.id, status: 'stuck', stack: stackId })
    }
    return
  }
  stacks.set(stackId, {
    id: stackId,
    bucket,
    items: batch,
    url: r.pr_url,
    branch: r.branch || stackBranch,
    head: r.head_sha,
    fixups: 0,
    watches: 0,
    ejections: 0,
    fixed: new Set(),
    ejected: [],
  })
  for (const item of batch) status.set(item.id, 'in_flight')
  inFlight += 1
  watchStack(stackId)
}

async function runTask(t) {
  status.set(t.id, 'working')
  phase('Produce')
  const refLine = FEATURE ? ` with \`Refs #${t.issue}\` (feature mode: only the feature PR carries Closes)` : (t.issue ? ` with \`Closes #${t.issue}\`` : '')
  const r = await central(`${HEADER}\nTASK ${t.id}: ${t.title || ''}\n${t.brief || ''}\n` +
    `You are the only agent on this task until its PR is pushed. Dedup first (an open or merged PR already closing it means status covered, with covered_by and covered_state merged or open). Branch from origin/${BASE}, write the focused regression test first (RED), make it pass (GREEN), review your own diff. ${GATE_TEXT} Open the PR against ${BASE}${refLine}. ${NO_WAIT} ${CLEAN_END}`,
    workerOpts(`work:${t.id}`))
  dirty = !(r && r.checkout_clean)
  if (r && Array.isArray(r.problems)) problems.push(...r.problems)
  if (!r || r.status === 'failed') { status.set(t.id, 'failed'); report.push({ task: t.id, status: 'failed', log: r && r.failure_log }); return }
  // An OPEN covering PR has not landed: its dependents must not start (they
  // wait for a merge), so it blocks them instead of counting as merged.
  if (r.status === 'covered' && r.covered_state !== 'merged') { status.set(t.id, 'covered_open'); report.push({ task: t.id, status: 'covered_open', pr: r.covered_by }); return }
  if (r.status === 'covered' || r.status === 'no_change') { status.set(t.id, 'merged'); report.push({ task: t.id, status: r.status, pr: r.covered_by }); return }
  pr.set(t.id, { url: r.pr_url, branch: r.branch, head: r.head_sha, fixups: 0, watches: 0, fixed: new Set() })
  status.set(t.id, 'in_flight')
  inFlight += 1
  watch(t.id)
}

// ---- the coordinator loop --------------------------------------------------
// One central agent at a time. Priority: cleanup, then chaperone reports,
// then fixups/ejections, then ready stack assemblies, then new drafts/tasks
// while under the caps; otherwise wait for the next chaperone report.
log(`grind-coord: ${TASKS.length} tasks on ${BASE}; stackSize ${POLICY.stackSize} (${POLICY.holdingMode}), in-flight cap ${POLICY.maxInFlight}, chaperones on ${POLICY.chaperoneModel}`)
for (;;) {
  if (dirty && !halted) { await cleanup(); continue }
  while (events.length) handle(events.shift())
  if (halted) {
    // A dirty checkout cannot take fixups or tasks; drain the chaperones.
    while (fixQueue.length) {
      const f = fixQueue.shift()
      if (f.kind === 'stack') settleStack(f.stackId, 'stuck')
      else settle(f.task, 'stuck')
    }
    if (inFlight > 0) { await nextEvent(); continue }
    break
  }
  if (fixQueue.length) { await runFixup(fixQueue.shift()); continue }
  for (const t of blockedForever()) { status.set(t.id, 'blocked'); report.push({ task: t.id, status: 'blocked' }) }
  if (POLICY.stackSize > 1 && inFlight < POLICY.maxInFlight) {
    const flush = readyBucket()
    if (flush) {
      const { bucket, items } = flush
      if (items.length === 1) { await promoteSingle(bucket, items[0]); continue }
      await assembleStack(bucket, items)
      continue
    }
  }
  const next = ready()[0]
  if (POLICY.stackSize === 1) {
    if (next && inFlight < POLICY.maxInFlight) { await runTask(next); continue }
  } else {
    if (next && !isStackable(next) && inFlight < POLICY.maxInFlight) { await runTask(next); continue }
    if (next && isStackable(next) && pendingDraftCount() < POLICY.maxPendingDrafts) {
      await runDraft(next)
      continue
    }
    // Prevent multi-bucket stall when holding bay is full or no new draft can start.
    if (inFlight < POLICY.maxInFlight && pendingDraftCount() > 0) {
      const forced = readyBucket(true)
      if (forced) {
        const { bucket, items } = forced
        if (items.length === 1) { await promoteSingle(bucket, items[0]); continue }
        await assembleStack(bucket, items)
        continue
      }
    }
  }
  if (inFlight > 0) { await nextEvent(); continue }
  break
}

await Promise.all(bgOps)
for (const t of TASKS) if (status.get(t.id) === 'queued' || status.get(t.id) === 'drafted') { status.set(t.id, 'blocked'); report.push({ task: t.id, status: 'blocked' }) }
phase('Finish')
let featurePr = null
if (FEATURE && !halted && TASKS.some(t => status.get(t.id) === 'merged')) {
  const landedIssues = TASKS.filter(t => status.get(t.id) === 'merged' && t.issue).map(t => `Closes #${t.issue}`).join('\n')
  featurePr = await central(`${HEADER}\nFEATURE: every landed task is on ${BASE}. Open or update the PR from ${BASE} into ${MAIN} (draft unless args say otherwise), listing each task's PR and carrying the single-closer lines (DD-096):\n${landedIssues}\nMerge origin/${MAIN} into ${BASE} first if it is behind and the merge is clean; push that merge with \`${GATE.push || 'git push'}\` after the local gate passes. Never merge the feature PR yourself and never pass --admin. ${CLEAN_END}`,
    workerOpts('feature-pr'))
}
const waiting = TASKS.filter(t => status.get(t.id) === 'waiting_on_person').map(t => ({ task: t.id, status: 'waiting_on_person', reason: t.gate_reason || '' }))
return { base: BASE, tasks: [...report, ...waiting], feature_pr: featurePr, problems }
