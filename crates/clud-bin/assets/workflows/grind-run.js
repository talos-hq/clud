// managed-by: clud
export const meta = {
  name: 'grind-run',
  description: 'Engine behind clud /grind (start it with /grind): one grind-worker per goal plans, edits, self-reviews, runs local CI and pushes, back to back in critical-path order, stacking dependents on their parent\'s pushed branch; each PR then gets a haiku watcher that escalates problems to an opus fixer. The staged plan/edit/review/integrate pipeline is opt-in.',
  whenToUse: 'Started by the /grind router skill, which gathers the goals, mode, models and CI choice first. Do not start it directly.',
  phases: [
    { title: 'Classify', detail: 'grind-planner plan-only: classify children, feature groups, threshold' },
    { title: 'Prework', detail: 'grind-prework: post the plan JSON comment on the meta issue' },
    { title: 'Gate', detail: 'grind-gate: observe one approved publication check' },
    { title: 'Produce', detail: 'grind-worker, one per goal: plan, edit, self-review, local CI (lint + test scripts), push; never waits on CI or merges' },
    { title: 'Plan', detail: 'staged pipeline only: grind-planner splits each goal into disjoint file tasks' },
    { title: 'Edit', detail: 'grind-editor: one at a time; read/write files only' },
    { title: 'Review', detail: 'grind-reviewer: read/edit only' },
    { title: 'Integrate', detail: 'grind-integrator: one at a time; focused test, multi-platform lint gate, push, return' },
    { title: 'Land', detail: 'grind-lander: the final feature PR only' },
    { title: 'Chaperone', detail: 'grind-chaperone, one chain per PR: haiku watcher (checks, enqueue, queue) escalating to an opus fixer in a recycled worktree; stacked PRs rebase --onto when their parent merges' },
  ],
}

// args: {
//   repo: '/abs/repo', github_repo: 'owner/name', main: 'main', mode: 'parallel' | 'sequential',
//   // github_repo may be omitted when plan.repo supplies the same forge identity.
//   goals: [{ id, title, brief, pipeline?, gate? }], ci: false, lane?: 'job-id',
//   pipeline?: 'worker' | 'staged',   // default worker (#2873): one grind-worker per goal owns
//                                     // plan+edit+self-review+local CI+push. 'staged' (run-wide, or
//                                     // per goal) is the opt-in planner/editor/reviewer/integrator chain.
//   workers?: 1,                      // grind-workers building at once (parallel mode only; 1..8)
//   models?: { worker, planner, editor, reviewer, integrator, watcher, fixer, chaperone },
//                                     // omitted = session model; watcher defaults to haiku, fixer to opus
//                                     // (chaperone is the legacy name for the fixer)
//   scripts?: { lint?: './lint', test?: './test' },     // run before every push; omitted = planner picks verify
//   queueWatchSeconds?: 540, queueFixups?: 2,           // chaperone watch deadline (60..540, foreground) and automatic fixups after a queue ejection (#2467)
//   fixupPool?: 2,                                      // chaperone fixup worktrees that may exist and build at once (DD-205)
//   maxAgents?: 4, maxFixRounds?: 10, agentErrors?: 3,   // agentErrors: tool-misuse allowance, apart from fix rounds (#1331)
//   gateAttempts?: 3, gateBackoffMs?: 1000, gateEpoch?: 0, gateEpochs?: {goalId: 0},
//   planOnly?: true, meta?: '<meta issue number>',
//   orchestration?: { session_repo: 'owner/repo', goals: [
//     { id, repo, main, checkout?: 'local' | 'worktree', gate?: 'human', gate_reason?: '...',
//       blockers: [{goal, when, edge?: 'file_overlap' | 'semantic' | 'merge', check?}] }
//   ], proposed_goals: [], risks: [] }, // run graph, separate from grind-plan/v1 stages
//   // A `merged` blocker's edge (#2873): file_overlap (default) and semantic stack the
//   // dependent on the parent's pushed branch in the worker pipeline; merge keeps the
//   // old wait for the parent's merge. A goal with gate 'human' is never planned or
//   // scheduled: it and its dependents are reported as waiting.
//   base?: 'main',   // default base branch for goals in no plan stage; omitted = main
//                    // a plan stage's `base` wins for its children (#1409)
//   // Stages (#1409): the router starts grind-run once per stage. The bug-stage
//   // call passes `plan` (prework posts it) and the bug children as `goals`
//   // (none when the plan is all feature: that call only posts the plan). The
//   // feature-stage call comes after the router cut the feature branch from the
//   // updated main, and passes `plan`, the feature children, `feature`,
//   // `feature_merge`, `problem_reporting` and:
//   plan_url?: '<url>',   // the plan comment the bug-stage call posted; prework is skipped
//   stuck_bugs?: ['103'], // bug children that did not merge in the bug-stage call;
//                         // feature goals listing one in depends_on_bugs are blocked
//   plan?: { schema: 'grind-plan/v1', run_id, meta, original, repo, main, mode,
//            preflight, structure, stages, deferred_groups, feature_merge,
//            problem_reporting, models, ci, scripts, rules, waiting_on_pr },
//            // deferred_groups: [{ group, sub_meta, children }] feature groups
//            // skipped this run; waiting_on_pr: an open feature PR number that,
//            // with rules.no_overlap 'bugs_only', limits the run to bug stages.
//            // At most one feature stage runs per run (#1412).
//            // the router's assembled plan; when present, grind-prework posts it
//            // on the meta issue before any worker runs (#1408)
//   feature?: { branch, worktree, pr },   // set by the router after feature setup (#1410):
//                    // the feature branch, its absolute worktree
//                    // (<repo>/.clud/grind/worktrees/feature) and its draft PR
//   feature_merge?: 'auto' | 'decide_later' | 'comment_only',
//                    // what happens to the feature PR once its goals settle;
//                    // args.plan.feature_merge is also read; default decide_later
//   problem_reporting?: 'issue' | 'comment',   // args.plan.problem_reporting is also read
// }
// problems (#1411): roles return them; the router files them per problem_reporting.
// With a plan the result is { goals, plan_url, problems, problem_reporting } (plus
// `feature` in a feature stage); without one it is the goal summary array.
// A plan-carrying call may have no goals: it only posts the plan.
const POSTS_PLAN = !!(args && args.plan && !args.plan_url && !args.planOnly)
if (!args || !args.repo || !Array.isArray(args.goals) || (!args.goals.length && !POSTS_PLAN)) {
  throw new Error('grind needs args {repo, mode, goals:[{id,title,brief}]}; start it with /grind')
}
if (!args.planOnly && args.mode !== 'parallel' && args.mode !== 'sequential') {
  throw new Error(`grind mode must be "parallel" or "sequential" (got ${JSON.stringify(args.mode)}); cron mode is driven by /grind-cron`)
}

// Validate the entire graph before classification, prework, or any goal agent.
// This is structural validation. A local checkout still requires a clean-tree
// check, and worktree creation still requires the session's explicit consent.
const nonempty = (s) => typeof s === 'string' && s.trim().length > 0
// A full commit SHA (SHA-1 or SHA-256), lowercased, or null (#3334). A model
// that retypes a short SHA as a full one invents a commit, so a SHA reaches a
// prompt only from a structured result and only when it is a full one.
const fullSha = (s) => {
  const t = typeof s === 'string' ? s.trim().toLowerCase() : ''
  return /^(?:[0-9a-f]{40}|[0-9a-f]{64})$/.test(t) ? t : null
}
// Errors name the fix, not only the fault (#2873): the router repairs the graph
// from the message before asking for approval again.
const HUMAN_GATE_HINT = 'mark a goal that waits on a person (a maintainer decision, hardware, a vote) with gate: "human" and a gate_reason instead; it is reported as waiting and never scheduled'
const graphGoal = (g, sessionRepo) => {
  if (!g || !nonempty(g.id)) throw new Error('run plan: every goal needs an id')
  if (!nonempty(g.repo) || !nonempty(g.main)) throw new Error(`goal ${g.id}: repo and main are required`)
  if (!/^[^\s/]+\/[^\s/]+$/.test(g.repo)) throw new Error(`goal ${g.id}: repo must be owner/name`)
  const checkout = g.checkout || (g.repo === sessionRepo ? 'local' : 'worktree')
  if (checkout !== 'local' && checkout !== 'worktree') {
    throw new Error(`goal ${g.id}: unknown checkout ${JSON.stringify(checkout)}; use "local" (the session checkout, session repository only) or "worktree" (a sister repository, or an isolated worktree), or omit it`)
  }
  if (checkout === 'local' && g.repo !== sessionRepo) throw new Error(`goal ${g.id}: a sister repo must use a worktree`)
  if (!Array.isArray(g.blockers)) throw new Error(`goal ${g.id}: blockers must be an array of {goal, when}; use [] for none`)
  if (g.gate !== undefined && g.gate !== 'human') {
    throw new Error(`goal ${g.id}: unknown gate ${JSON.stringify(g.gate)}; the only gate is "human" (${HUMAN_GATE_HINT.replace(/^mark a goal/, 'a goal')})`)
  }
  return { ...g, checkout }
}
const EDGES = ['file_overlap', 'semantic', 'merge']
const graphBlocker = (blocker, goal, ids) => {
  if (!blocker || !ids.has(blocker.goal)) {
    throw new Error(`unknown goal ${JSON.stringify(blocker && blocker.goal)} in blockers of ${goal.id}: a blocker names exactly one goal id of this graph (${[...ids.keys()].join(', ')}); list several goals as several blockers, and ${HUMAN_GATE_HINT}`)
  }
  if (!['merged', 'released', 'tag', 'published'].includes(blocker.when)) throw new Error(`unknown condition ${JSON.stringify(blocker.when)}: use merged, released, tag or published`)
  if (blocker.when !== 'merged' && !nonempty(blocker.check)) throw new Error(`blocker ${blocker.goal} → ${goal.id} (${blocker.when}) has no check`)
  if (blocker.edge !== undefined && !EDGES.includes(blocker.edge)) {
    throw new Error(`blocker ${blocker.goal} → ${goal.id}: unknown edge ${JSON.stringify(blocker.edge)}; use file_overlap (shared files: stack), semantic (consumes its change: stack and read its diff) or merge (needs it merged first)`)
  }
  if (blocker.edge !== undefined && blocker.when !== 'merged') {
    throw new Error(`blocker ${blocker.goal} → ${goal.id}: edge applies only to a merged condition, not ${blocker.when}`)
  }
}
// Critical-path order (#2873): a topological order in which, among the goals
// whose blockers are all scheduled, one that must wait for a merge or a
// publication goes last, then the head of the longest remaining dependency
// chain goes first, then the listed order. Stacked chains are produced back to
// back and never queue behind a merge wait.
const waitsForMerge = (g) => g.blockers.some(b => b.when !== 'merged' || b.edge === 'merge')
const criticalOrder = (goals) => {
  const children = new Map(goals.map(g => [g.id, []]))
  goals.forEach(g => g.blockers.forEach(b => children.get(b.goal).push(g.id)))
  const height = new Map()
  const heightOf = (id) => {
    if (!height.has(id)) height.set(id, 1 + Math.max(0, ...children.get(id).map(heightOf)))
    return height.get(id)
  }
  const index = new Map(goals.map((g, i) => [g.id, i]))
  const pending = new Map(goals.map(g => [g.id, new Set(g.blockers.map(b => b.goal))]))
  const ordered = []
  while (pending.size) {
    const ready = goals.filter(g => pending.has(g.id) && pending.get(g.id).size === 0)
    ready.sort((a, b) => (waitsForMerge(a) - waitsForMerge(b))
      || (heightOf(b.id) - heightOf(a.id)) || (index.get(a.id) - index.get(b.id)))
    const next = ready[0]
    ordered.push(next)
    pending.delete(next.id)
    pending.forEach(blockers => blockers.delete(next.id))
  }
  return ordered
}
const graphOrder = (goals, ids) => {
  const done = new Set()
  const active = []
  const ordered = []
  const visit = (id) => {
    if (done.has(id)) return
    const cycle = active.indexOf(id)
    if (cycle >= 0) throw new Error(`dependency cycle: ${[...active.slice(cycle), id].join(' → ')}`)
    active.push(id)
    const goal = ids.get(id)
    goal.blockers.forEach(b => visit(b.goal))
    active.pop()
    done.add(id)
    ordered.push(goal)
  }
  goals.forEach(g => visit(g.id))
  return ordered
}
const validateRunPlan = (plan) => {
  if (!plan || !nonempty(plan.session_repo)) throw new Error('run plan: session_repo is required')
  if (!Array.isArray(plan.goals) || !plan.goals.length) throw new Error('run plan: goals must be a nonempty array')
  const goals = plan.goals.map(g => graphGoal(g, plan.session_repo))
  const ids = new Map()
  goals.forEach(g => {
    if (ids.has(g.id)) throw new Error(`duplicate goal ${JSON.stringify(g.id)}`)
    ids.set(g.id, g)
  })
  goals.forEach(g => g.blockers.forEach(b => graphBlocker(b, g, ids)))
  // graphOrder rejects a cycle; criticalOrder then picks the schedule, breaking
  // ties by the listed order.
  graphOrder(goals, ids)
  return { ...plan, goals: criticalOrder(goals) }
}
const ORCHESTRATION = args.orchestration === undefined ? null : validateRunPlan(args.orchestration)
const RUN_GOALS = new Map((ORCHESTRATION ? ORCHESTRATION.goals : []).map(g => [g.id, g]))
const validateApprovedContext = () => {
  if (ORCHESTRATION.session_root !== args.repo) throw new Error('run plan: execution root differs from approved session_root')
  for (const g of RUN_GOALS.values()) {
    if (g.repo === ORCHESTRATION.session_repo && g.main !== (args.main || 'main')) {
      throw new Error(`run plan: execution main differs from approved main for ${g.id}`)
    }
  }
  for (const stage of ((args.plan && args.plan.stages) || [])) {
    for (const [id, deps] of Object.entries(stage.depends_on_bugs || {})) {
      const goal = RUN_GOALS.get(String(id).replace(/^#/, ''))
      if (!goal || !Array.isArray(deps)) throw new Error('run plan: invalid classification dependencies')
      for (const dep of deps) {
        if (!goal.blockers.some(b => b.goal === String(dep).replace(/^#/, ''))) {
          throw new Error(`run plan: classification dependency ${dep} → ${id} is absent from the approved graph`)
        }
      }
    }
  }
}
if (ORCHESTRATION) {
  validateApprovedContext()
  const selected = new Map(args.goals.map(g => [String(g.id), g]))
  for (const id of selected.keys()) {
    if (!RUN_GOALS.has(id)) throw new Error(`run plan: selected goal ${id} was not approved`)
  }
  args.goals = ORCHESTRATION.goals.filter(g => selected.has(g.id)).map(g => selected.get(g.id))
}

// Human gates (#2873): a goal that waits on a person is never planned or
// scheduled, and neither is anything that needs it. They are reported as
// waiting, so the producer queue holds only work an agent can finish.
const HUMAN_WAITING = []
// Classification (planOnly) still places every child; only execution skips them.
if (!args.planOnly) {
  const waiting = new Map()
  const humanGate = (g) => {
    const approved = RUN_GOALS.get(String(g.id))
    if (g.gate !== undefined && g.gate !== 'human') throw new Error(`goal ${g.id}: unknown gate ${JSON.stringify(g.gate)}; the only gate is "human"`)
    if (g.gate === 'human') return g.gate_reason || (approved && approved.gate_reason) || 'needs a person'
    return approved && approved.gate === 'human' ? (approved.gate_reason || 'needs a person') : null
  }
  for (const g of args.goals) {
    const id = String(g.id)
    const reason = humanGate(g)
    if (reason) waiting.set(id, `waiting: human gate (${reason}); not planned or scheduled`)
  }
  // The approved graph is topologically ordered. Propagate through all its
  // goals, including unselected intermediates, before filtering the run.
  for (const g of RUN_GOALS.values()) {
    if (waiting.has(g.id)) continue
    const reason = humanGate(g)
    if (reason) { waiting.set(g.id, `waiting: human gate (${reason}); not planned or scheduled`); continue }
    const up = g.blockers.find(b => waiting.has(b.goal))
    if (up) waiting.set(g.id, `waiting: blocked by human-gated goal ${up.goal}; not scheduled`)
  }
  args.goals = args.goals.filter(g => {
    const note = waiting.get(String(g.id))
    if (note === undefined) return true
    log(`goal ${g.id}: ${note}`)
    HUMAN_WAITING.push({ goal: g.id, id: g.id, merged: false, status: 'waiting', gate: 'human', note, problems: [] })
    return false
  })
}

const REPO = args.repo
const MAIN = args.main || 'main'
// The checkout path and the forge identity serve different purposes (#1897).
// Validate the explicit/recorded identity before any agent can act on a fork.
const githubRepository = (value) => {
  const invalid = () => new Error('GitHub repository must be an explicit OWNER/REPO in github_repo or plan.repo')
  if (typeof value !== 'string') throw invalid()
  const slug = value.trim()
  if (!/^[A-Za-z0-9][A-Za-z0-9_.-]*\/[A-Za-z0-9_.-]+$/.test(slug)
    || slug.split('/').some(part => part === '.' || part === '..')) throw invalid()
  return slug
}
const suppliedRepository = args.github_repo === undefined ? null : githubRepository(args.github_repo)
const recordedRepository = args.plan?.repo === undefined ? null : githubRepository(args.plan.repo)
if (suppliedRepository && recordedRepository
  && suppliedRepository.toLowerCase() !== recordedRepository.toLowerCase()) {
  throw new Error('GitHub repository disagrees with the recorded plan')
}
const GITHUB_REPO = suppliedRepository || recordedRepository
// A current /grind router always passes one, so a missing repository means a
// stale router skill copy, not a missing argument (#2437).
if (!GITHUB_REPO) {
  throw new Error('GitHub repository is missing: pass github_repo or plan.repo as OWNER/REPO. '
    + 'The current /grind router always passes it, so ~/.claude/skills/grind/SKILL.md is probably '
    + 'a stale copy that no longer matches the installed grind-run workflow: check that it still '
    + 'carries the `managed-by: clud` marker, and relaunch clud to refresh it before retrying.')
}
const REPO_HEADER = `Repo: ${REPO} (default branch ${MAIN}).\nGitHub repository: ${GITHUB_REPO}. Pass --repo ${GITHUB_REPO} to gh issue/pr/run/label/search/workflow commands and the PR waiter. Put this repository directly in gh api endpoints.`
const PARALLEL = args.mode === 'parallel'
const CI = !!args.ci
const MAX_AGENTS = Math.max(1, Math.floor(args.maxAgents ?? 4))
const MAX_FIX = Math.max(0, Math.floor(args.maxFixRounds ?? 10))
// A lander's own mistake (a bad flag, a missing tool) is not a CI or review
// failure: it never spends a fix round (#1331). It has its own small allowance
// per goal; past it the goal stops with `gave_up: tool misuse`.
const MAX_AGENT_ERRORS = Math.max(0, Math.floor(args.agentErrors ?? 3))
const MODELS = args.models || {}
const gateInteger = (name, fallback, minimum, maximum) => {
  const value = args[name] ?? fallback
  if (!Number.isInteger(value) || value < minimum || value > maximum) {
    throw new Error(`${name} must be an integer from ${minimum} to ${maximum}`)
  }
  return value
}
const GATE_ATTEMPTS = gateInteger('gateAttempts', 3, 1, 5)
const GATE_BACKOFF_MS = gateInteger('gateBackoffMs', 1000, 1, 30000)
// Each resume replays its history; cap that history before launching any agent.
const MAX_GATE_EPOCH = 64
const GATE_EPOCH = gateInteger('gateEpoch', 0, 0, MAX_GATE_EPOCH)
// Resume only deferred branches: completed gate prompts must retain their native
// cache keys. Epochs select fresh observations; they never assert readiness.
const GATE_EPOCHS = args.gateEpochs ?? {}
if (!GATE_EPOCHS || typeof GATE_EPOCHS !== 'object' || Array.isArray(GATE_EPOCHS)) {
  throw new Error('gateEpochs must map approved goal ids to integer epochs')
}
for (const [id, epoch] of Object.entries(GATE_EPOCHS)) {
  if (!RUN_GOALS.has(id) || !Number.isInteger(epoch) || epoch < 0 || epoch > MAX_GATE_EPOCH) {
    throw new Error(`invalid gate epoch for approved goal ${id}`)
  }
}
let replayEpoch = null
const requestedEpoch = (id) => GATE_EPOCHS[String(id)] ?? GATE_EPOCH
const gateEpoch = (id) => replayEpoch ?? requestedEpoch(id)

// The repo's ./lint and ./test, chosen once by the /grind router (#1336).
const SCRIPTS = (args.scripts && (args.scripts.lint || args.scripts.test)) ? args.scripts : null
// Local CI is the hard gate before every push (#2873): a chosen test script
// runs too, not only lint. A local iteration costs minutes; a red PR in a
// merge queue costs an hour.
const scriptLines = () => [SCRIPTS.lint, SCRIPTS.test].filter(Boolean)
// Cross-target lint is what a local host cannot leave to a native lane.
const LINT_GATE = `MULTI-PLATFORM LINT GATE, required before every push: run the repo's lint, then in a Rust workspace that declares [workspace.metadata.soldr].targets, run Clippy and Dylint for every declared target through soldr (\`soldr lint rust\` runs cross-target Clippy; for Dylint use the repo's lint script or CI recipe, normally \`soldr dylint prepare --target <triple>\` then \`soldr dylint --all -- --workspace --all-targets --target <triple>\`). A finding blocks the push; fix it. If a target's toolchain cannot be provisioned on this machine, name the target in your summary; never claim it passed. A repo with no declared targets uses its plain lint. Run the run's test script when one is listed above; beyond it, leave full suites to required CI.`
const verifyBlock = (p) => SCRIPTS
  ? `Verify commands, in this order, before every push (fix rounds included):\n` +
    `1. the goal's focused test:\n${p.verify}\n` +
    scriptLines().map((c, i) => `${i + 2}. ${c}`).join('\n') +
    `\nThe run's scripts (${scriptLines().join(', ')}) were chosen for this run; run every one before every push and rerun after every fix until green.` +
    `\n${LINT_GATE}`
  : `Verify commands:\n${p.verify}\n${LINT_GATE}`

// The pipeline (#2873): 'worker' (default) gives each goal one grind-worker
// that plans, edits, self-reviews, runs local CI and pushes. 'staged' is the
// opt-in planner -> editor -> reviewer -> integrator chain, run-wide or per goal
// (for a risky goal that should get a separate reviewer).
const PIPELINES = ['worker', 'staged']
const PIPELINE = args.pipeline ?? 'worker'
if (!PIPELINES.includes(PIPELINE)) throw new Error(`pipeline must be "worker" or "staged" (got ${JSON.stringify(args.pipeline)})`)
for (const g of args.goals) {
  if (g.pipeline !== undefined && !PIPELINES.includes(g.pipeline)) {
    throw new Error(`goal ${g.id}: pipeline must be "worker" or "staged" (got ${JSON.stringify(g.pipeline)})`)
  }
}
const pipelineOf = (g) => g.pipeline || PIPELINE
// Workers building at once. Sequential goals share one checkout, so one.
const WORKERS = args.mode === 'parallel' ? gateInteger('workers', 1, 1, 8) : 1

// Model per role; the lander shares the integrator's choice, prework the planner's.
// A chaperone chain has two: the watcher only observes and enqueues, so it is
// cheap (haiku); the fixer diagnoses and fixes, so it is large (opus) (#2873).
const opts = (role, label, phase, schema) => {
  const type = role === 'watcher' || role === 'fixer' ? 'chaperone' : role
  const o = { label, phase, schema, agentType: `grind-${type}` }
  const m = role === 'editor' ? MODELS.editor
    : role === 'watcher' ? MODELS.watcher || 'haiku'
    : role === 'fixer' ? MODELS.fixer || MODELS.chaperone || 'opus'
    : MODELS[role === 'lander' ? 'integrator' : role === 'prework' ? 'planner' : role]
  if (m) o.model = m
  return o
}

// Counting semaphore for plan/review agents, a mutex for the one editor, and a
// mutex for the one integrator, so its builds never overlap.
const semaphore = (n) => {
  let free = n
  const queue = []
  // Native pipeline stages restore their branch context after a queued permit
  // resolves. A plain VM await can otherwise inherit the releasing branch's
  // cache chain, even when the queue carries permits rather than callbacks.
  return async (fn) => {
    let acquired = false
    let failure = null
    try {
      const results = await pipeline([true], async () => {
        if (free > 0) free--
        else await new Promise(resolve => queue.push(resolve))
        acquired = true
        return true
      }, async () => {
        try { return { value: await fn() } }
        catch (cause) { failure = { cause }; return {} }
      })
      if (failure) throw failure.cause
      if (!results[0]) throw new Error('native semaphore stage did not complete')
      return results[0].value
    } finally {
      if (acquired) {
        if (queue.length) queue.shift()()
        else free++
      }
    }
  }
}
const light = semaphore(MAX_AGENTS)
const exclusive = semaphore(1)
const editing = semaphore(1)
const producing = semaphore(WORKERS)

// Problems found outside a task (#1411): optional on every role's schema,
// recorded once per run however many rounds or roles report them.
const PROBLEMS = { type: 'array', description: 'problems found outside this task (bugs, flaky tests, doc gaps); the router files them, never you', items: { type: 'object', required: ['kind', 'summary'], properties: {
  kind: { type: 'string' }, summary: { type: 'string' }, evidence: { type: 'string' }, related_issue: { type: 'string' } } } }
const problemKey = (p) => [p.kind, p.summary, p.related_issue || ''].map(s => String(s || '').trim().toLowerCase()).join('|')
const PROBLEMS_SEEN = new Map()
const collect = (res, role, goalId) => {
  for (const p of (res && Array.isArray(res.problems) ? res.problems : [])) {
    if (!p || !String(p.summary || '').trim()) continue
    const k = problemKey(p)
    if (PROBLEMS_SEEN.has(k)) continue
    PROBLEMS_SEEN.set(k, { kind: p.kind, summary: p.summary, evidence: p.evidence, related_issue: p.related_issue, role, goal: goalId })
  }
  return res
}
const allProblems = () => [...PROBLEMS_SEEN.values()]
const problemsOf = (id) => allProblems().filter(p => String(p.goal) === String(id))
const logProblems = () => allProblems().forEach(p => log(`problem: [${p.kind}] ${p.summary} (${p.role} ${p.goal})`))

const PLAN = {
  type: 'object', required: ['checkout', 'branch', 'depends_on', 'tasks', 'verify'],
  properties: {
    checkout: { type: 'string', description: 'absolute path the goal is worked in (its worktree, or the repo in sequential mode)' },
    branch: { type: 'string' },
    depends_on: { type: 'array', items: { type: 'string' }, description: 'ids of other goals this one must land after; [] means isolated' },
    verify: { type: 'string', description: 'exact lint/build/test commands for the integrator, newline separated' },
    tasks: { type: 'array', items: { type: 'object', required: ['id', 'files', 'instructions'], properties: {
      id: { type: 'string' }, files: { type: 'array', items: { type: 'string' }, description: 'files this task writes; a check that writes nothing belongs in verify' }, instructions: { type: 'string' } } } },
    context: { type: 'object', description: 'the context pack (#1339): issue text and code excerpts every worker and the reviewer start from', properties: {
      issue: { type: 'string', description: "the goal issue's body and comments, verbatim" },
      excerpts: { type: 'array', items: { type: 'object', required: ['path', 'start', 'end', 'text'], properties: {
        path: { type: 'string' }, start: { type: 'integer' }, end: { type: 'integer' }, why: { type: 'string' },
        text: { type: 'string', description: 'the exact lines start..end' } } } } } },
    covered_by: { type: 'string', description: 'dedup preflight (#2467): an open or merged PR (#N) that already closes this goal; set it and leave tasks empty to skip the goal' },
    problems: PROBLEMS,
  },
}
const WORK = { type: 'object', required: ['files_touched', 'summary'], properties: {
  files_touched: { type: 'array', items: { type: 'string' } }, summary: { type: 'string' }, blocked: { type: 'string' }, problems: PROBLEMS } }
const REVIEW = { type: 'object', required: ['approved', 'summary'], properties: {
  approved: { type: 'boolean' }, summary: { type: 'string' }, fixes_applied: { type: 'array', items: { type: 'string' } },
  must_verify: { type: 'array', items: { type: 'string' }, description: 'checks the integrator must run before pushing (focused test, reproduction, script); an unrun check goes here, never into a rejection' },
  problems: PROBLEMS } }
// Reported artifacts are downstream context, never proof that a publication
// gate is ready. That still requires the approved check to succeed.
const ARTIFACTS = { type: 'object', properties: {
  version: { type: 'string' }, tag: { type: 'string' }, release_url: { type: 'string' },
} }
const GATE = { type: 'object', required: ['ready', 'evidence'], properties: {
  ready: { type: 'boolean' }, evidence: { type: 'string' },
} }
const INTEG = { type: 'object', required: ['pushed', 'summary'], properties: {
  pushed: { type: 'boolean' }, pr_url: { type: 'string' }, summary: { type: 'string' }, failure_log: { type: 'string' },
  head_sha: { type: 'string', description: 'the full SHA you pushed' },
  handoff: { type: 'string', description: 'compact notes for the chaperone that takes this PR from here with no other history: what changed and why, what you verified, what is fragile' },
  artifacts: ARTIFACTS, problems: PROBLEMS } }
// The one worker of a goal (#2873): what it pushed, and what a stacked child
// and the chaperone need to take over with no other history.
const WORKER = { type: 'object', required: ['status', 'summary'], properties: {
  status: { type: 'string', enum: ['pushed', 'covered', 'no_change', 'failed'] },
  pr_url: { type: 'string' }, branch: { type: 'string' },
  head_sha: { type: 'string', description: 'the full SHA you pushed' },
  base_sha: { type: 'string', description: 'the full SHA you branched from: the stacked parent\'s head, or origin/<base>' },
  checkout: { type: 'string', description: 'absolute path you worked in' },
  covered_by: { type: 'string', description: 'covered only: the open or merged PR (#N) that already closes the goal' },
  local_ci: { type: 'string', description: 'the exact commands you ran before the push and their result' },
  files_touched: { type: 'array', items: { type: 'string' } },
  summary: { type: 'string' }, failure_log: { type: 'string' },
  handoff: { type: 'string', description: 'compact notes for the chaperone that takes this PR from here with no other history: what changed and why, what you verified, what is fragile' },
  artifacts: ARTIFACTS, problems: PROBLEMS } }
const LAND = { type: 'object', required: ['status', 'summary'], properties: {
  status: { type: 'string', enum: ['merged', 'enqueued', 'needs_fix', 'base_red', 'gave_up', 'tool_misuse'] }, summary: { type: 'string' }, failure_log: { type: 'string' },
  head_sha: { type: 'string', description: 'enqueued only: the full head SHA passed to --match-head-commit' },
  command: { type: 'string', description: 'tool_misuse only: the command that failed' }, artifacts: ARTIFACTS, problems: PROBLEMS } }
// The chaperone's verdict (#2467, DD-192, DD-205): needs_fix is a red check or
// new review before the queue, needs_fixup an ejection or conflict after it,
// green a stacked PR's passing checks (it is never enqueued before its parent merges).
const CHAPERONE = { type: 'object', required: ['verdict', 'summary'], properties: {
  verdict: { type: 'string', enum: ['merged', 'queued', 'green', 'waiting', 'needs_fix', 'needs_fixup', 'stuck', 'base_red', 'tool_misuse'] },
  head_sha: { type: 'string', description: 'the PR head the verdict is about' },
  evidence_id: { type: 'string', description: 'needs_fix/needs_fixup: the failing run id, queue ejection or review id the problem comes from' },
  enqueued: { type: 'boolean', description: 'queued only: the PR is already in the merge queue' },
  exit_code: { type: 'integer', description: 'pr_merge_watch exit code (0 merged, 4 timeout, 13 ejected, 14 unmergeable)' },
  command: { type: 'string', description: 'tool_misuse only: the command that failed' },
  summary: { type: 'string' }, failure_log: { type: 'string' }, artifacts: ARTIFACTS, problems: PROBLEMS } }
const CLEANUP = { type: 'object', required: ['summary'], properties: { summary: { type: 'string' }, problems: PROBLEMS } }
const PARK = { type: 'object', required: ['parked', 'clean', 'summary'], properties: {
  parked: { type: 'boolean', description: "true when the goal's changes were committed to the park branch" },
  branch: { type: 'string' }, files: { type: 'array', items: { type: 'string' } },
  clean: { type: 'boolean', description: "git status --porcelain shows none of the goal's paths afterwards" },
  summary: { type: 'string' }, problems: PROBLEMS } }

const CLASSIFY = {
  type: 'object', required: ['children', 'groups', 'order', 'confident'],
  properties: {
    children: { type: 'array', items: { type: 'object', required: ['id', 'track'], properties: {
      id: { type: 'string' }, track: { type: 'string', enum: ['bug', 'feature'] },
      group: { type: 'string', description: 'feature group name; omitted for bugs or an unplaceable feature' },
      read: { type: 'boolean', description: "the child's issue body was read (gh issue view), not classified from its title alone" },
      depends_on_bugs: { type: 'array', items: { type: 'string' } } } } },
    groups: { type: 'array', items: { type: 'object', required: ['name', 'independent', 'children'], properties: {
      name: { type: 'string' }, independent: { type: 'boolean' }, children: { type: 'array', items: { type: 'string' } } } } },
    order: { type: 'array', items: { type: 'string' }, description: 'dependency order of child ids' },
    confident: { type: 'boolean' },
    problems: PROBLEMS,
  },
}

// Plan-only helpers (#1406): one classification line per child, and the
// threshold that decides whether a meta issue is worth regrouping.
// Child ids arrive as numbers (plan stages), strings or '#N' (goals, planner
// output); every comparison between them goes through idKey.
const idKey = (x) => String(x ?? '').trim().replace(/^#/, '')
const slug = (s) => String(s).toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-+|-+$/g, '').slice(0, 40).replace(/-+$/g, '')
const featureBranch = (meta, group) => `grind/meta-${meta}-${slug(group)}`
const classificationLines = (c, meta) => (c.children || []).map(ch => {
  const id = idKey(ch.id)
  return ch.track === 'bug'
    ? `#${id} bug → ${MAIN}`
    : `#${id} feature → ${featureBranch(meta, ch.group || 'feature')}`
})
// #1830: the planner's track flipped for identical input (a one-child meta
// read as bug, then feature, minutes apart). A feature is one part of a
// multi-part change, so a lone child, or one classified without reading its
// issue, takes the bug track; groups keep only the features left.
const stabilizeClassification = (c, goals = []) => {
  const lone = goals.length === 1
  const children = (c.children || []).map(ch => {
    if (ch.track !== 'feature' || (!lone && ch.read === true)) return ch
    const { group, depends_on_bugs, ...rest } = ch
    return { ...rest, track: 'bug' }
  })
  const features = new Set(children.filter(ch => ch.track === 'feature').map(ch => idKey(ch.id)))
  const groups = (c.groups || [])
    .map(g => ({ ...g, children: (g.children || []).filter(id => features.has(idKey(id))) }))
    .filter(g => g.children.length > 0)
  return { ...c, children, groups }
}
// `ids`: every child of the meta issue; one the planner left out is unplaced.
const thresholdVerdict = (c, ids = []) => {
  const children = c.children || []
  const groups = c.groups || []
  const names = new Set(groups.map(g => g.name))
  const classified = new Set(children.map(ch => idKey(ch.id)))
  if (c.confident !== true) return { path: 'simple', reason: 'classification not confident' }
  if (ids.some(id => !classified.has(idKey(id)))) return { path: 'simple', reason: 'a child could not be placed' }
  if (children.some(ch => ch.track === 'feature' && !(ch.group && names.has(ch.group)))) return { path: 'simple', reason: 'a child could not be placed' }
  if (children.length < 8) return { path: 'simple', reason: 'fewer than 8 children' }
  if (groups.filter(g => g.independent === true && (g.children || []).length >= 3).length < 2) return { path: 'simple', reason: 'fewer than 2 independent feature groups of 3+' }
  return { path: 'regroup' }
}

// Prework helpers (#1408): the plan comment is public, so local-only state
// (preflight, absolute paths) never leaves the machine.
const LOCAL_ONLY = ['repo_path', 'checkout', 'worktree', 'stash', 'wip', 'start_branch']
const stripLocal = (v) => Array.isArray(v)
  ? v.map(stripLocal)
  : (v && typeof v === 'object')
    ? Object.fromEntries(Object.entries(v).filter(([k]) => !LOCAL_ONLY.includes(k)).map(([k, x]) => [k, stripLocal(x)]))
    : v
const publicPlan = (p) => {
  const pub = stripLocal(JSON.parse(JSON.stringify(p)))
  if ('preflight' in pub) pub.preflight = 'handled'
  return pub
}
const PLAN_LIMIT = 65536
// Pretty JSON, except that an array element holding no nested array/object
// (a child id, a one-line child entry) stays on one line (#1408).
const planJson = (v, pad = '') => {
  const inner = pad + ' '
  const nests = (x) => !!x && typeof x === 'object' && Object.values(x).some(y => y && typeof y === 'object')
  if (Array.isArray(v)) {
    if (!v.length) return '[]'
    return '[\n' + v.map(x => inner + (nests(x) ? planJson(x, inner) : JSON.stringify(x === undefined ? null : x))).join(',\n') + '\n' + pad + ']'
  }
  if (v && typeof v === 'object') {
    const e = Object.entries(v).filter(([, x]) => x !== undefined && typeof x !== 'function')
    if (!e.length) return '{}'
    return '{\n' + e.map(([k, x]) => inner + JSON.stringify(k) + ': ' + planJson(x, inner)).join(',\n') + '\n' + pad + '}'
  }
  return JSON.stringify(v === undefined ? null : v)
}
// The prework agent posts a body as one single-quoted shell word, and clud's
// command hook reads a backtick, `$(`, `<(` or `>(` as a substitution even
// inside quotes. So a body holds no backtick, single quote, `$`, `<` or `>`
// outside its marker: the fence is `~~~json`, and those characters inside
// JSON strings become \u escapes (JSON.parse restores them).
const inert = (json) => json.replace(/[`'$<>]/g, (c) => '\\u' + c.charCodeAt(0).toString(16).padStart(4, '0'))
// The comment bodies for a plan: one when it fits in `limit` characters,
// else part 1 (every field, stages without their per-child entries) plus
// parts 2..N carrying each stage's children and their depends_on_bugs
// entries. The caller refuses to post if any body still reaches PLAN_LIMIT.
const planBodies = (p, limit = 60000) => {
  const cap = Math.min(limit, PLAN_LIMIT - 1)
  const pub = publicPlan(p)
  const id = pub.run_id
  const fence = (s) => '\n~~~json\n' + inert(s) + '\n~~~'
  const single = `<!-- grind:v1 plan run=${id} -->` + fence(planJson(pub))
  if (single.length <= cap) return [single]
  const stages = Array.isArray(pub.stages) ? pub.stages : []
  const isStage = (s) => !!s && typeof s === 'object' && !Array.isArray(s)
  const kids = (s) => isStage(s) && Array.isArray(s.children) ? s.children : []
  const deps = (s) => isStage(s) && s.depends_on_bugs && typeof s.depends_on_bugs === 'object' ? s.depends_on_bugs : {}
  const cid = (c) => String(c && typeof c === 'object' ? c.id : c)
  const has = (o, k) => Object.prototype.hasOwnProperty.call(o, k)
  // Part 1: every field; each stage keeps only depends_on_bugs entries that
  // name no child of it (per-child entries travel with the child).
  const head = { ...pub, stages: stages.map(s => {
    if (!isStage(s) || !Array.isArray(s.children)) return s
    const ids = new Set(s.children.map(cid))
    const rest = Object.fromEntries(Object.entries(deps(s)).filter(([k]) => !ids.has(String(k))))
    return { ...s, children: [], ...(has(s, 'depends_on_bugs') ? { depends_on_bugs: rest } : {}) }
  }) }
  const items = []
  stages.forEach((s, i) => kids(s).forEach(c => items.push({ i, c, d: has(deps(s), cid(c)) ? deps(s)[cid(c)] : undefined })))
  const body = (list) => {
    const out = []
    list.forEach(({ i, c, d }) => {
      let e = out.find(b => b.index === i)
      if (!e) out.push(e = { index: i, stage: stages[i].stage, group: stages[i].group, children: [] })
      e.children.push(c)
      if (d !== undefined) (e.depends_on_bugs = e.depends_on_bugs || {})[cid(c)] = d
    })
    return planJson({ stages: out })
  }
  // Room for a worst-case marker (part=9999/9999) and the fence. Sizes are
  // counted per item (an over-estimate of its lines), not re-serialized.
  const room = cap - `<!-- grind:v1 plan run=${id} part=9999/9999 -->`.length - 16
  const stageCost = (i) => inert(planJson({ index: i, stage: stages[i].stage, group: stages[i].group, children: [], depends_on_bugs: {} }, '  ')).length + 32
  const itemCost = ({ c, d }) => inert(JSON.stringify(c)).length + 12 + (d === undefined ? 0 : inert(planJson(d, '    ')).length + inert(JSON.stringify(cid(c))).length + 14)
  const chunks = []
  let cur = []
  let size = 32
  let seen = new Set()
  for (const it of items) {
    const cost = () => itemCost(it) + (seen.has(it.i) ? 0 : stageCost(it.i))
    if (cur.length && size + cost() > room) { chunks.push(cur); cur = []; size = 32; seen = new Set() }
    size += cost()
    seen.add(it.i)
    cur.push(it)
  }
  if (cur.length) chunks.push(cur)
  const n = chunks.length + 1
  const mark = (k) => `<!-- grind:v1 plan run=${id} part=${k}/${n} -->`
  return [
    mark(1) + fence(planJson(head)) + `\nThe plan continues in parts 2..${n} (part=k/${n}), posted right after this comment.`,
    ...chunks.map((ch, k) => mark(k + 2) + fence(body(ch))),
  ]
}
const PREWORK = { type: 'object', required: ['posted'], properties: {
  posted: { type: 'boolean' }, plan_url: { type: 'string' }, part_urls: { type: 'array', items: { type: 'string' } }, error: { type: 'string' }, problems: PROBLEMS } }

// Plan-only pass: one read-only grind-planner, no worker/reviewer/integrator/lander.
if (args.planOnly) {
  phase('Classify')
  const c = await agent(
    `Follow your built-in /grind-plan procedure in PLAN-ONLY mode (read-only: no Write/Edit, no worktree, no push, no branch).\n\n${REPO_HEADER} Meta issue: #${args.meta}.\nChildren of the meta issue:\n` +
    args.goals.map(g => `${g.id}: ${g.title}\n${g.brief}`).join('\n\n') +
    `\n\nClassify every child as bug or feature, name the feature groups and whether they are independent, which feature children depend on which bugs, and the dependency order. Classify every child listed above exactly once, using its id as given; set confident to false if any child cannot be placed. Set read to true only for a child whose issue you read; a lone child, or an unread one, takes the bug track. Return it through StructuredOutput.`,
    opts('planner', 'classify', 'Classify', CLASSIFY))
  // log() lines never reach the router (the Workflow result arrives as a
  // notification carrying only the return value), so the classification
  // lines and the keep message are returned too.
  collect(c, 'planner', 'classify')
  if (!c) {
    const keep = `keeping #${args.meta} as is: planner died`
    log(keep)
    return { planOnly: true, path: 'simple', reason: 'planner died', message: keep, lines: [], problems: allProblems() }
  }
  const stable = stabilizeClassification(c, args.goals)
  const classified = new Set((stable.children || []).map(ch => idKey(ch.id)))
  const lines = [...classificationLines(stable, args.meta),
    ...args.goals.filter(g => !classified.has(idKey(g.id))).map(g => `#${idKey(g.id)} unclassified`)]
  lines.forEach(l => log(l))
  const { path, reason } = thresholdVerdict(stable, args.goals.map(g => g.id))
  const nGroups = (stable.groups || []).length
  const message = path === 'simple'
    ? `keeping #${args.meta} as is: ${reason} (${nGroups} feature group${nGroups === 1 ? '' : 's'}, ${args.goals.length} children)`
    : `regroup #${args.meta}: ${nGroups} feature groups, ${args.goals.length} children`
  log(message)
  return { planOnly: true, path, reason, message, lines, classification: stable, problems: allProblems() }
}

// Prework (#1408): record the plan on the meta issue before any worker runs.
// A feature-stage call (#1409) reuses the comment the bug-stage call posted.
let PLAN_URL = args.plan_url || null
if (PLAN_URL) {
  log(`plan: ${PLAN_URL} (posted earlier; prework skipped)`)
} else if (args.plan) {
  phase('Prework')
  const bodies = planBodies(args.plan)
  const oversized = bodies.findIndex(b => b.length >= PLAN_LIMIT)
  if (oversized >= 0) {
    const note = `plan comment part ${oversized + 1} is ${bodies[oversized].length} characters (GitHub's limit is ${PLAN_LIMIT})`
    log(`plan comment not posted: ${note}; stopping before any worker`)
    return { stopped: 'prework', note, problems: allProblems() }
  }
  const pw = collect(await agent(
    `Follow your built-in /grind-prework procedure.\n\n${REPO_HEADER} Meta issue: #${args.plan.meta}.\n` +
    `Post these ${bodies.length} comment bod${bodies.length === 1 ? 'y' : 'ies'} verbatim, in order:\n\n` +
    bodies.map((b, i) => `--- body ${i + 1} of ${bodies.length} ---\n${b}`).join('\n\n'),
    opts('prework', 'prework', 'Prework', PREWORK)), 'prework', 'prework')
  if (!pw || !pw.posted || !pw.plan_url) {
    const note = !pw ? 'prework agent died' : (pw.error || (pw.posted ? 'no plan_url returned' : 'posted=false'))
    log(`plan comment not posted: ${note}; stopping before any worker`)
    logProblems()
    return { stopped: 'prework', note, problems: allProblems() }
  }
  PLAN_URL = pw.plan_url
  log(`plan: ${PLAN_URL}`)
}

// Stages (#1409): the bugs stage lands on main first, then each feature stage
// lands on its own feature branch. A goal's base comes from its stage.
const ALL_STAGES = (args.plan && Array.isArray(args.plan.stages)) ? args.plan.stages.filter(s => s && typeof s === 'object') : []
const isBugStage = (s) => s.stage === 'bugs'
// One feature per run, no overlap (#1412): deferred groups and, under
// rules.no_overlap 'bugs_only', an open feature PR drop feature stages here.
const DEFERRED = new Set((args.plan && Array.isArray(args.plan.deferred_groups) ? args.plan.deferred_groups : [])
  .map(d => d && d.group).filter(Boolean).map(String))
const WAITING_PR = args.plan && args.plan.waiting_on_pr
const BUGS_ONLY = !!(WAITING_PR && args.plan.rules && args.plan.rules.no_overlap === 'bugs_only')
const stageName = (s) => String(s.group || s.name || s.branch || 'feature')
if (BUGS_ONLY) log(`no overlap: feature PR #${WAITING_PR} open under meta ${args.plan.meta || args.meta || '(unknown)'}; bugs only`)
const removedStages = []
let keptFeature = false
const STAGES = ALL_STAGES.filter(s => {
  if (isBugStage(s)) return true
  let note = null
  if (BUGS_ONLY) note = `no overlap: waiting on feature PR #${WAITING_PR}`
  else if (s.group && DEFERRED.has(String(s.group))) note = `deferred group ${s.group}`
  else if (keptFeature) note = `deferred group ${stageName(s)}`
  if (note) {
    log(`deferred: ${stageName(s)}`)
    removedStages.push({ s, note })
    return false
  }
  keptFeature = true
  return true
})
const keptIds = new Set()
STAGES.forEach(s => (Array.isArray(s.children) ? s.children : []).forEach(c => keptIds.add(idKey(c))))
const DEFERRED_GOALS = []
const deferredNote = {}
removedStages.forEach(({ s, note }) => (Array.isArray(s.children) ? s.children : []).forEach(c => {
  const id = idKey(c)
  if (!keptIds.has(id) && !(id in deferredNote)) deferredNote[id] = note
}))
// A deferred group's children never run this time, even when the router left
// its stage out of `stages` (a bugs-only plan moves every group here).
;(args.plan && Array.isArray(args.plan.deferred_groups) ? args.plan.deferred_groups : []).forEach(d => {
  if (!d || !Array.isArray(d.children)) return
  const note = BUGS_ONLY ? `no overlap: waiting on feature PR #${WAITING_PR}` : `deferred group ${stageName(d)}`
  d.children.forEach(c => {
    const id = String(c)
    if (!keptIds.has(id) && !(id in deferredNote)) deferredNote[id] = note
  })
})
args.goals = args.goals.filter(g => {
  const note = deferredNote[idKey(g.id)]
  if (note === undefined) return true
  DEFERRED_GOALS.push({ goal: g.id, id: g.id, merged: false, status: 'deferred', note, problems: [] })
  return false
})
const stageBase = {}
const stageOf = {}
STAGES.forEach(s => (Array.isArray(s.children) ? s.children : []).forEach(c => {
  const id = idKey(c)
  if (s.base && !(id in stageBase)) stageBase[id] = s.base
  if (!(id in stageOf)) stageOf[id] = s
}))
// Feature-branch mode (#1410): feature-stage goals land on args.feature.branch.
// No feature stage survived the #1412 filter: nothing lands on the feature branch.
const NO_FEATURE_LEFT = BUGS_ONLY || (removedStages.length > 0 && !keptFeature)
const FEATURE = (args.feature && args.feature.branch && !NO_FEATURE_LEFT) ? args.feature : null
// The router stores 'auto' | 'later' | 'comment'; the long spellings are accepted too.
const FEATURE_MERGE_ALIASES = { auto: 'auto', later: 'decide_later', decide_later: 'decide_later', comment: 'comment_only', comment_only: 'comment_only' }
const FEATURE_MERGE = [args.feature_merge, args.plan && args.plan.feature_merge]
  .map(m => FEATURE_MERGE_ALIASES[m]).find(Boolean) || 'decide_later'
// Where the router files problems (#1411): 'issue' (default) or 'comment'.
const PROBLEM_REPORTING = [args.problem_reporting, args.plan && args.plan.problem_reporting]
  .find(m => m === 'issue' || m === 'comment') || 'issue'
const isFeatureGoal = (g) => {
  if (!FEATURE) return false
  const s = stageOf[idKey(g.id)]
  return s ? !isBugStage(s) : !STAGES.length
}
const baseOf = (g) => g.base || stageBase[idKey(g.id)] || (isFeatureGoal(g) ? FEATURE.branch : null) || args.base || MAIN
const featureCheckout = (g) => (!PARALLEL && isFeatureGoal(g))
  ? `\nThis is a feature-stage goal: work in the feature worktree ${FEATURE.worktree} (never the user's checkout ${REPO}); that is the goal's checkout.`
  : ''
const featurePlanNote = (g) => !isFeatureGoal(g) ? '' : PARALLEL
  ? `\n\nFeature-stage goal: create the goal worktree and branch from origin/${FEATURE.branch}, not origin/${MAIN}.`
  : `\n\nFeature-stage goal, sequential mode: checkout must be the feature worktree ${FEATURE.worktree}, never ${REPO}; branch from origin/${FEATURE.branch}.`
// #1393: the feature PR number, the run id, and the issue that carries the
// feature's Closes line and marker (a meta of metas' sub-meta, else the meta).
const featurePrNum = () => String(FEATURE.pr || '').replace(/\/+$/, '').replace(/^.*\//, '').replace(/^#/, '')
const FEATURE_RUN_ID = (args.plan && args.plan.run_id) || (FEATURE ? String(FEATURE.branch).replace(/^grind\/meta-\d+-/, '') : '')
const featureMetaOf = (g) => (stageOf[String(g.id)] && stageOf[String(g.id)].sub_meta) || (args.plan && args.plan.meta) || args.meta
const featureIntegrateNote = (g) => !isFeatureGoal(g) ? '' :
  `\n\nFeature-stage goal (feature branch ${FEATURE.branch}, feature PR ${FEATURE.pr || '(none)'}, feature worktree ${FEATURE.worktree}):\n` +
  `1. Before rebasing the goal onto origin/${FEATURE.branch}: git fetch; if origin/${MAIN} has commits not in origin/${FEATURE.branch}, ` +
  `merge ${MAIN} into the feature branch in the feature worktree (first git merge --ff-only origin/${FEATURE.branch}, then git merge --no-ff origin/${MAIN}), then plain push of ${FEATURE.branch} (no force). ` +
  `Never rebase the feature branch.\n` +
  `2. Rebase the goal branch onto origin/${FEATURE.branch}. The goal PR's base is ${FEATURE.branch}, not ${MAIN}; its body uses \`Refs #${g.id}\`, not Closes.\n` +
  `3. Do not edit the feature PR: the goal's chaperone adds \`Closes #${g.id}\` to it only once this goal has landed on the feature branch, so a goal that never lands is never closed by the feature merge.`
const featureLandNote = (g) => {
  if (!isFeatureGoal(g)) return ''
  const fpr = featurePrNum() || '<feature pr>'
  const meta = featureMetaOf(g)
  const original = args.plan && args.plan.original
  const marker = (goalPr) => `<!-- grind:v1 feature-pr=#${fpr} branch=${FEATURE.branch}${goalPr ? ` goal-pr=#${goalPr}` : ''} run=${FEATURE_RUN_ID || '<run-id>'} -->`
  const others = [meta, original].filter(Boolean).map(n => `#${n}`)
  return `\n\nFeature-stage goal: merge this PR into the feature branch ${FEATURE.branch} with \`gh pr merge <n> --merge --match-head-commit <sha> --repo ${GITHUB_REPO}\` (never --admin, never --delete-branch), never into ${MAIN}.\n` +
    `Once it has merged, record the landing so issue #${g.id} is never lost (#1393):\n` +
    `1. gh issue comment ${g.id} --repo ${GITHUB_REPO} --body 'Landed on feature branch ${FEATURE.branch} via #<n>; closes when feature PR #${fpr} merges into ${MAIN}. ${marker('<n>')}'` +
    (others.length ? `. For ${others.join(' and ')}: read its comments (gh issue view <m> --json comments --repo ${GITHUB_REPO}) and, only if none has a marker with feature-pr=#${fpr}, post one: ${marker(null)}` : '') + `.\n` +
    `2. gh pr view ${fpr} --json body --repo ${GITHUB_REPO}, then gh pr edit ${fpr} --repo ${GITHUB_REPO} --body '<body>' with a \`Closes #${g.id}\` line added and the goals table row for #${g.id} updated; keep every other line, including the other Closes lines. ` +
    `View it again and repeat the edit if \`Closes #${g.id}\` is missing (another lander may have edited the body at the same time).\n` +
    `Never create or apply a label (#1958). Never gh issue close; the feature PR's Closes lines close the issues when it merges into ${MAIN}.`
}
// Stuck-bug rule (#1409): `block_dependents_only` is the only rule the spec
// defines, so it also applies when the plan omits rules.stuck_bug.
const STUCK_RULE = args.plan && args.plan.rules && args.plan.rules.stuck_bug
const STUCK_BUG_BLOCKS = !!args.plan && (!STUCK_RULE || STUCK_RULE === 'block_dependents_only')
// Bugs that did not merge in an earlier, bug-stage call of this run.
const STUCK_BUGS = new Set((Array.isArray(args.stuck_bugs) ? args.stuck_bugs : []).map(idKey))
const bugDepsOf = (g) => {
  const s = stageOf[idKey(g.id)]
  if (!s || isBugStage(s) || !s.depends_on_bugs || typeof s.depends_on_bugs !== 'object') return []
  const entry = Object.entries(s.depends_on_bugs).find(([k]) => idKey(k) === idKey(g.id))
  return entry && Array.isArray(entry[1]) ? entry[1].map(idKey) : []
}
// The goal id (as the router spelled it) for a normalized id.
const goalIdOf = {}
args.goals.forEach(g => { goalIdOf[idKey(g.id)] = g.id })

// Only approved dependencies belong in a goal's context. Their outcomes are
// recorded before the landed promise settles, so even parallel planners see
// the final upstream PR and result rather than a guessed branch or URL.
const upstreamContext = (g) => {
  const approved = RUN_GOALS.get(String(g.id))
  if (!approved || !approved.blockers.length) return ''
  const results = approved.blockers.map(b => ({
    goal: b.goal, repo: RUN_GOALS.get(b.goal).repo, condition: b.when,
    result: outcome[b.goal] || null,
  }))
  return `\nUpstream results (approved blockers):\n${JSON.stringify(results, null, 1)}`
}

const ctx = (g) => `${REPO_HEADER} Mode: ${args.mode}. Local CI (bosn): ${CI ? `on, lane ${args.lane || '(pick from ci.yml)'}` : 'off'}.\nGoal ${g.id}: ${g.title}\n${g.brief}` +
  (PLAN_URL ? `\nPlan comment: ${PLAN_URL} (read it before you start; it is the recorded plan and never changes).` : '') +
  featureCheckout(g) + upstreamContext(g)
const others = (g) => args.goals.filter(o => o.id !== g.id).map(o => `${o.id}: ${o.title}`).join('\n') || '(none)'

const plan = (g) => light(() => agent(
  `Follow your built-in /grind-plan procedure.\n\n${ctx(g)}\nBase branch: ${baseOf(g)} (branch from origin/${baseOf(g)}).\n\nOther goals in this run (for depends_on):\n${others(g)}` +
  (SCRIPTS ? `\n\nRun scripts chosen: ${scriptLines().join(', ')}. The integrator runs them before every push, so verify must hold only the goal's focused test; do not add lint or test commands.` : '') +
  featurePlanNote(g),
  opts('planner', `plan:${g.id}`, 'Plan', PLAN)).then(r => collect(r, 'planner', g.id)))

// The context pack (#1339, #1344): rendered once per goal and placed first
// in every worker's and the reviewer's prompt, so their requests are
// byte-identical up to PACK_END and the prompt cache serves the pack after
// the first agent. Nothing that varies per agent may appear in it.
const PACK_END = '\n--- end of context pack ---\n'
const packOf = (p) => {
  const c = (p && p.context) || {}
  const excerpts = Array.isArray(c.excerpts) ? c.excerpts : []
  const issue = String(c.issue || '').trim()
  if (!issue && !excerpts.length) return ''
  const parts = ['Context pack for this goal. Read it before anything else; do not re-fetch the issue or re-read these ranges.']
  if (issue) parts.push(`Issue:\n${issue}`)
  for (const e of excerpts) parts.push(`${e.path}:${e.start}-${e.end}${e.why ? ` (${e.why})` : ''}\n${String(e.text || '')}`)
  return parts.join('\n\n') + PACK_END
}

// One editor at a time, whatever the mode: it takes every task of its goal in
// one agent, so edits never queue behind a worker pool (DD-205).
const work = (p, g) => editing(() => agent(
  `${packOf(p)}Follow your built-in /grind-edit procedure.\n\n${ctx(g)}\n\nCheckout: ${p.checkout}\n` +
  p.tasks.map(t => `Task ${t.id}. Files you own: ${t.files.join(', ')}\n${t.instructions}`).join('\n\n'),
  opts('editor', `edit:${g.id}`, 'Edit', WORK)).then(r => collect(r, 'editor', g.id)))
  .then(r => ({ p, results: [r].filter(Boolean) }))

const review = ({ p, results }, g) => light(() => agent(
  `${packOf(p)}Follow your built-in /grind-review procedure.\n\n${ctx(g)}\n\nCheckout: ${p.checkout}\nWorker reports:\n${JSON.stringify(results, null, 1)}`,
  opts('reviewer', `review:${g.id}`, 'Review', REVIEW)).then(r => collect(r, 'reviewer', g.id))).then(r => ({ p, review: r }))

const integrate = (p, g, note) => exclusive(() => agent(
  `Follow your built-in /grind-integrate procedure.\n\n${ctx(g)}\n\nCheckout: ${p.checkout}\nBranch: ${p.branch}\n` +
  `Base: origin/${baseOf(g)}${p.depends_on.length ? ` (it already contains ${p.depends_on.join(', ')}, which landed first)` : ''}\n` +
  `${verifyBlock(p)}\n\n${note}${featureIntegrateNote(g)}\nReturn as soon as the PR is pushed, with head_sha and a compact handoff: a chaperone takes the PR from there, so never wait for CI. Return any release version, tag and release URL produced by this goal in artifacts; omit unknown values.`,
  opts('integrator', `integrate:${g.id}`, 'Integrate', INTEG)).then(r => collect(r, 'integrator', g.id)))

// One worker per goal (#2873). It owns dedup, plan, edit, self-review, local
// CI and the push, then returns: its PR's chaperone takes over and the next
// goal starts at once. A stacked goal branches from its parent's pushed branch.
const stackBase = (g) => {
  const stack = stackOf(g)
  if (!stack.parent) return { stacked: null, note: '' }
  const id = String(stack.parent.goal)
  const up = outcome[id]
  if (up && up.pushed && !up.merged && nonempty(up.branch)) {
    return { stacked: { goal: id, edge: stack.parent.edge || 'file_overlap', pr: up.pr, branch: up.branch, head_sha: fullSha(up.head_sha) }, note: '' }
  }
  const why = up && up.merged ? 'has already merged' : 'pushed no PR'
  return { stacked: null, note: `Its stack parent, goal ${id}, ${why}: branch from origin/${baseOf(g)} and say so in the PR body.\n` }
}
const workerCheckout = (g, base) => {
  if (isFeatureGoal(g) && !PARALLEL) return `Checkout: the feature worktree ${FEATURE.worktree}.\n`
  if (!PARALLEL) return `Checkout: ${REPO}, shared by every goal in this run (its build cache is warm). Work there; never create a worktree.\n`
  const path = `~/.clud/worktrees/${repoName}-wt-${slug(g.id) || 'goal'}`
  return `Checkout: your own worktree. Run git -C ${REPO} fetch origin ${base}, then git -C ${REPO} worktree add --no-track ${path} -b grind/${slug(g.id) || 'goal'}-<slug> origin/${base} (reuse it if it exists). Work only there.\n`
}
const workerBase = (g, stacked) => {
  const base = baseOf(g)
  if (!stacked) return `Base: origin/${base}. The PR targets ${base}.\n`
  return `Base: STACKED on goal ${stacked.goal}'s pushed PR ${stacked.pr}. Fetch origin ${stacked.branch} and branch from origin/${stacked.branch} (head ${stacked.head_sha || 'its current head'}), not origin/${base}; wherever the procedure says origin/<base>, use origin/${stacked.branch}. ` +
    `The PR still targets ${base} (gh pr create --repo ${GITHUB_REPO} --base ${base}); its body says "Stacked on ${stacked.pr}: merge after it." Until the parent merges this PR also shows the parent's commits; its chaperone rebases it with git rebase --onto origin/${base} <your base_sha> once the parent merges. ` +
    `Return base_sha: the parent head you branched from, copied verbatim from the output of git rev-parse HEAD run right after you branch; never retype it or expand a short SHA.\n` +
    (stacked.edge === 'semantic' ? `This goal consumes the parent's change: read its diff first (gh pr diff ${stacked.pr} --repo ${GITHUB_REPO}).\n` : '')
}
const produce = (g, stacked, note) => producing(() => agent(
  `Follow your built-in /grind-worker procedure.\n\n${ctx(g)}\n\n` +
  `You are this goal's only worker: dedup preflight, plan, edit (RED -> GREEN), self-review, local CI and push are all yours, and nobody reviews after you. ` +
  `Return the moment the PR is pushed: never wait for CI or the merge queue and never enqueue; a chaperone takes the PR from there.\n` +
  workerCheckout(g, stacked ? stacked.branch : baseOf(g)) + workerBase(g, stacked) + note +
  `${verifyBlock({ verify: 'the RED -> GREEN focused test you write for this goal' })}\n` +
  `Local CI is the hard gate: never push red. Record every command you ran and its result in local_ci.` +
  featureIntegrateNote(g) +
  `\nReturn status pushed with pr_url, branch, head_sha, base_sha and a compact handoff; covered with covered_by when an open or merged PR already closes the goal; no_change when nothing should change (say why); failed with failure_log otherwise. Return any release version, tag and release URL in artifacts.`,
  opts('worker', `work:${g.id}`, 'Produce', WORKER)).then(r => collect(r, 'worker', g.id)))

const produceAndHandOff = async (g, state) => {
  const { stacked, note } = stackBase(g)
  const r = await produce(g, stacked, note)
  if (!r) return { merged: false, note: 'worker died' }
  if (r.status === 'covered') return { merged: false, status: 'covered', note: `covered by ${String(r.covered_by || '').trim() || r.summary}` }
  if (r.status === 'no_change') return { merged: false, status: 'no_change', note: `no change: ${r.summary}` }
  if (r.status !== 'pushed' || !nonempty(r.pr_url)) {
    // Sequential parking needs the goal's files (#1424).
    if (Array.isArray(r.files_touched) && r.files_touched.length) {
      state.p = { checkout: r.checkout || REPO, branch: r.branch || '', tasks: [], depends_on: [] }
      state.results = [r]
    }
    return { merged: false, pushed: false, pr: r.pr_url, note: r.failure_log || r.summary }
  }
  const p = { checkout: r.checkout || REPO, branch: r.branch || '', depends_on: [], tasks: [],
    verify: nonempty(r.local_ci) ? `# the worker's local CI (rerun what the fix touches):\n${r.local_ci}` : "# the focused test the worker's handoff names" }
  const stack = stacked ? { ...stacked, base_sha: stackCut(g, stacked, r.base_sha) } : null
  return handOff(p, g, { pr_url: r.pr_url, head_sha: r.head_sha, summary: r.summary, handoff: r.handoff, artifacts: r.artifacts }, null, stack)
}
// Where a stacked PR was cut from its parent (#3334): the parent's recorded
// head, which the worker was told to branch from, else the worker's own full
// base_sha. A worker's SHA that disagrees with the record or is not a full SHA
// is journaled and ignored, never passed on; with neither, the fixer resolves
// the parent's head itself.
const stackCut = (g, stacked, reported) => {
  const recorded = fullSha(stacked.head_sha)
  const told = fullSha(reported)
  if (nonempty(reported) && (!told || (recorded && told !== recorded))) {
    log(`goal ${g.id}: worker base_sha ${String(reported).trim()} ignored; ${recorded ? `using the parent's recorded head ${recorded}` : 'not a full SHA'}`)
  }
  return recorded || told
}

// Parking (#1424): in sequential mode every goal shares one checkout, so a
// goal that ends unmerged with work nobody pushed would leak its files into
// the next goal's lint and plan. The workflow has no shell; the integrator
// moves the goal's files to a local wip/grind-<goal> branch, under the build
// lock, and returns the checkout to origin/<base>.
const parkBranch = (g) => `wip/grind-${slug(g.id) || 'goal'}`
const goalFiles = (p, results) => [...new Set([
  ...(p.tasks || []).flatMap(t => t.files || []),
  ...(results || []).flatMap(r => (r && Array.isArray(r.files_touched)) ? r.files_touched : []),
].map(String).filter(Boolean))]
const preflightNote = () => (args.plan && args.plan.preflight)
  ? JSON.stringify(args.plan.preflight)
  : '(none recorded: the checkout was clean when the run started)'
const park = (p, results, g, why) => exclusive(() => agent(
  `Follow the Park procedure of your built-in /grind-integrate instructions (park only: no goal commit, push, PR, lint or test).\n\n${ctx(g)}\n\n` +
  `PARK goal ${g.id}: ${why}. Its changes must not stay in the checkout for the next goal.\n` +
  `Checkout: ${p.checkout}\nPark branch: ${parkBranch(g)} (local only, never pushed)\nReturn to: origin/${baseOf(g)}\n` +
  `Goal files: ${goalFiles(p, results).join(', ') || '(none listed)'}\n` +
  `Preflight (the user's pre-run state; never park, reset or discard it): ${preflightNote()}`,
  opts('integrator', `park:${g.id}`, 'Integrate', PARK)).then(r => collect(r, 'integrator', g.id)))

// Dependents wait until what they depend on has merged, then rebase onto the
// new origin/<base> of their stage (main for bugs, the feature branch for a
// feature stage); isolated goals go straight to origin/<base>.
//
// A goal may depend only on goals listed *before* it. That rules out cycles
// and self-dependencies, and in sequential mode it means every dependency has
// already settled, so no wait can hang.
const landed = {}
const settle = {}
// The pushed gate (#2873): resolves to the goal's settled result once its PR is
// pushed, or null when it pushed nothing. A stacked dependent waits on this,
// never on landed.
const pushed = {}
const settlePushed = {}
const order = {}
// Goals whose PR has merged, so a stacked child's watch can notice its parent
// merged while it was still red (#2873).
const MERGED_GOALS = new Set()
const armGates = (g) => {
  landed[g.id] = new Promise(r => { settle[g.id] = r })
  landed[g.id].then(m => { if (m) MERGED_GOALS.add(String(g.id)) })
  pushed[g.id] = new Promise(r => { settlePushed[g.id] = r })
}
args.goals.forEach((g, i) => {
  order[g.id] = i
  armGates(g)
})
const earlierDeps = (p, g) => {
  const approved = RUN_GOALS.get(String(g.id))
  const merged = approved ? approved.blockers.filter(b => b.when === 'merged').map(b => b.goal) : []
  const deps = [...new Set([...(p.depends_on || []), ...merged])].map(d => { const id = goalIdOf[idKey(d)]; return id === undefined ? String(d) : String(id) })
  const kept = deps.filter(d => d in order && order[d] < order[g.id])
  const dropped = deps.filter(d => !kept.includes(d))
  if (dropped.length) log(`goal ${g.id}: ignoring depends_on ${dropped.join(', ')} (unknown, itself, or not listed earlier)`)
  return { ...p, depends_on: kept }
}

// Workers and reviewers cannot run commands (#1397), so a task that writes no
// file is a check: hand it to the integrator's verify instead of a worker.
const routeCheckTasks = (p) => {
  const tasks = p.tasks || []
  const writes = (t) => (t.files || []).length > 0
  const checks = tasks.filter(t => !writes(t))
  if (!checks.length) return { ...p, tasks }
  log(`moving file-less task(s) ${checks.map(t => t.id).join(', ')} into verify`)
  return {
    ...p,
    tasks: tasks.filter(writes),
    verify: [p.verify, ...checks.map(t => `# from planned task ${t.id} (may be prose; run the equivalent checks):\n${t.instructions}`)]
      .filter(Boolean).join('\n'),
  }
}

// Review gate (#1424): the reviewer cannot run anything, so "nothing has been
// run yet" is the integrator's to-do list, not a verdict. Such a rejection is
// overridden; the integrator runs must_verify and is told to treat any real
// defect the summary names as a reason not to push.
const NOT_RUN = new RegExp([
  String.raw`\bnothing (?:has|had) (?:yet )?been (?:run|executed|tested|verified)\b`,
  String.raw`\b(?:has|have|had)(?: not|n[’']t) (?:yet )?been (?:run|executed|tested|verified)\b`,
  String.raw`\bnot (?:been )?(?:run|executed|tested|verified) yet\b`,
  String.raw`\b(?:my role|reviewers?|i) (?:can ?not|can[’']t|may not|am not allowed to|am unable to|is unable to|are unable to) (?:run|build|lint|test|execute)\b`,
].join('|'), 'i')
const mustVerify = (rv) => (rv && Array.isArray(rv.must_verify) ? rv.must_verify : [])
  .map(s => String(s || '').trim()).filter(Boolean)
const reviewGate = (rv) => {
  if (rv && rv.approved) return { ok: true }
  if (rv && NOT_RUN.test(String(rv.summary || ''))) return { ok: true, overridden: true }
  return { ok: false }
}
// must_verify joins the verify commands, so fix rounds rerun it too.
const withMustVerify = (p, rv) => {
  const mv = mustVerify(rv)
  if (!mv.length) return p
  return { ...p, verify: [p.verify, `# reviewer must_verify (the reviewer cannot run anything; run each, and treat a failure as a defect to fix):`, ...mv].filter(Boolean).join('\n') }
}
const reviewNote = (rv, gate) => `Reviewer summary: ${rv.summary}` +
  (mustVerify(rv).length ? `\nThe reviewer's must_verify items are in the verify commands above; run every one before pushing.` : '') +
  (gate.overridden ? `\nThe reviewer returned approved=false only because nothing had been run yet; that is your job, so the rejection was overridden. If the summary names a real defect, fix it before pushing, or return pushed=false.` : '')

// Dependents (#1424): what a settled goal's dependents are told.
const outcome = {}
const depNote = (dep) => {
  const r = outcome[String(dep)]
  return `blocked: dependency ${dep} ${r && r.rejected ? 'was rejected' : r && r.blocked ? 'is blocked' : 'did not land'}`
}
const settledBlock = (p) => {
  // A dependency still with its chaperone has not settled; landed[dep] decides.
  const dep = p.depends_on.find(d => String(d) in outcome && !outcome[String(d)].merged && !outcome[String(d)].chaperoned)
  return dep === undefined ? null : { merged: false, blocked: true, note: depNote(dep) }
}

const integrateAndHandOff = async ({ p: planned, review: rv }, g) => {
  const gate = reviewGate(rv)
  if (!gate.ok) return { merged: false, rejected: !!rv, note: `review rejected: ${rv ? rv.summary : 'no review'}` }
  if (gate.overridden) log(`goal ${g.id}: the reviewer only said nothing had been run; integrating (the integrator runs the checks)`)
  const p = withMustVerify(planned, rv)
  for (const dep of p.depends_on) {
    if (!(await landed[dep])) return { merged: false, blocked: true, note: depNote(dep) }
  }
  const integ = await integrate(p, g, reviewNote(rv, gate))
  if (!integ || !integ.pushed) return { merged: false, pushed: false, pr: integ && integ.pr_url, note: integ ? integ.failure_log || integ.summary : 'integrator died' }
  return handOff(p, g, integ, rv)
}

// Chaperones (DD-205, superseding DD-195's lander wait and integrator fixups).
// At push each PR gets its own chaperone chain, outside every lock: wait for
// checks, enqueue pinned to the head (or, in a feature stage with no queue,
// merge into the feature branch), follow the queue. On an exception it fixes up
// itself in a slot of a bounded worktree pool, then watches the new head. The
// next goal never waits for any of this; a dependent waits on landed[goal].
// A Workflow subagent never receives a background completion notification, so
// the chaperone runs every waiter in the foreground under the 600 s Bash cap;
// a longer deadline cannot fit and is rejected here (#2732).
const QUEUE_WATCH_S = gateInteger('queueWatchSeconds', 540, 60, 540)
const FOREGROUND_WAIT_BASE = `Run each waiter in the foreground as one Bash call with timeout 600000; never use run_in_background: ` +
  `you get no notification here, and ending your turn while a waiter runs abandons the PR. `
const FOREGROUND_WAIT = FOREGROUND_WAIT_BASE + `When the checks pass, enqueue before you return. `
// A stacked PR is never enqueued before its parent merges (#2873).
const FOREGROUND_WAIT_STACKED = FOREGROUND_WAIT_BASE + `When the checks pass, return green; never enqueue a stacked PR. `
const MAX_QUEUE_FIXUPS = gateInteger('queueFixups', 2, 0, 5)
const POOL_SIZE = gateInteger('fixupPool', 2, 1, 8)
const MAX_QUEUED_WATCHES = 3
// A watcher whose waiter hit its deadline with checks still pending returns
// waiting (talos-hq/clud#2877): it is watched again, never escalated and never
// a fix attempt, up to this many times before the chain hands the PR back.
const MAX_WAITING_WATCHES = 6
const CHAINS = []
// The child registry (#2873): goal id -> its chain, so a parent's merge wakes
// the chains stacked on it.
const CHAIN_OF = {}
const settleOnce = (e, merged) => {
  if (e.settled) return
  e.settled = true
  settle[e.g.id](merged)
}
const finish = (e, status, merged, note) => {
  e.state = 'done'
  Object.assign(e.result, { merged, status, note, chaperoned: false })
  settleOnce(e, merged)
}
// Workflow agent() has no forked-history option, so a chaperone starts empty and
// reads this. Fallback order: the integrator's (or worker's) handoff, then the
// push summary; the plan, pack and reviewer summary are present when staged.
const handoffOf = (p, g, integ, rv) => `${packOf(p)}Handoff. You have no other history of this goal; this is all of it.\n${ctx(g)}\n` +
  `Branch: ${p.branch}\nBase: origin/${baseOf(g)}\nPR: ${integ.pr_url}\n` +
  (p.tasks.length || rv
    ? `Planned tasks: ${p.tasks.map(t => `${t.id} (${t.files.join(', ')})`).join('; ')}\n` +
      `Reviewer: ${rv ? rv.summary : '(none)'}\nIntegrator: ${nonempty(integ.handoff) ? integ.handoff : integ.summary}\n`
    : `Worker: ${nonempty(integ.handoff) ? integ.handoff : integ.summary}\n`)
const headLine = (e) => `Head: ${e.head || '(resolve the full SHA with gh pr view --json headRefOid)'}\n`
const landSteps = (e) => {
  const watchChecks = `clud tool run github/pr_merge_watch.py -- ${e.pr} --repo ${GITHUB_REPO} --no-merge-wait --timeout ${QUEUE_WATCH_S}`
  if (e.stack) {
    return `This PR is STACKED on ${e.stack.pr} (goal ${e.stack.goal}), which has not merged. Never enqueue or merge it: once the parent merges, the workflow rebases it onto origin/${baseOf(e.g)} and a later watch enqueues it.\n` +
      `1. Wait for the PR's required checks, once: ${watchChecks}\n` +
      `Return verdict green when they pass; map any other exit code as usual.`
  }
  if (isFeatureGoal(e.g)) {
    return `1. Wait for the PR's checks: ${watchChecks}\n2. The feature branch has no merge queue. ${readyDraft(e)}${featureLandNote(e.g)}\nReturn merged only after you observe the merge.`
  }
  const follow = `clud tool run github/pr_merge_watch.py -- ${e.pr} --repo ${GITHUB_REPO} --until merged --timeout ${QUEUE_WATCH_S}`
  if (e.enqueued) return `The PR is already in the queue. Run once: ${follow}`
  return `1. Wait for the PR's required checks: ${watchChecks}\n` +
    `2. Enqueue it pinned to the head: clud tool run github/pr_merge.py -- ${e.pr} --repo ${GITHUB_REPO} --match-head-commit <full-head-sha> --ready ` +
    `(--ready marks a draft PR ready first: a draft-opening push leaves goal PRs as drafts, and a draft is never stuck)\n` +
    `3. Follow the queue, once: ${follow}`
}
// A goal PR the repository's push opened as a draft (#3331): GitHub refuses to
// merge it ("Pull Request is still a draft"), so the chaperone readies it first.
const readyDraft = (e) => `First, if gh pr view ${e.pr} --repo ${GITHUB_REPO} --json isDraft --jq .isDraft prints true, run gh pr ready ${e.pr} --repo ${GITHUB_REPO}: a draft is not stuck. `
const DRAFT_ERROR = /still a draft|is a draft|isDraft/i
const MAX_DRAFT_RETRIES = 2
// The watcher only observes and does the mechanical enqueue; any problem goes
// back to the chain, which hands it to a fixer (#2873).
const WAITING_RULE = `If your waiter reaches its deadline with checks still pending or running, return waiting: never needs_fix for a check that has not failed. ` +
  `With needs_fix or needs_fixup, give head_sha and evidence_id (the failing run id, the queue ejection, or the review id). `
const draftNote = (e) => e.draftRetry
  ? `The last watch stopped because the PR is still a draft (${e.draftRetry}). That is not stuck: ${isFeatureGoal(e.g) ? readyDraft(e) : 'enqueue with --ready as below, which readies it first. '}\n`
  : ''
const watch = (e, tag) => agent(
  `${e.handoff}\nFollow your WATCH procedure.\n${headLine(e)}${draftNote(e)}${landSteps(e)}\n` +
  (e.stack ? FOREGROUND_WAIT_STACKED : FOREGROUND_WAIT) + WAITING_RULE +
  `Fix rounds used: ${e.fixes} of ${MAX_FIX}. Queue fixups used: ${e.fixups} of ${MAX_QUEUE_FIXUPS}. Return your verdict by the exit codes.`,
  opts('watcher', `chaperone:${e.g.id}#${tag}`, 'Chaperone', CHAPERONE)).then(r => collect(r, 'chaperone', e.g.id))

// The pool: at most POOL_SIZE fixups build at once, each in a numbered worktree.
// The most recently used free slot goes first, because its target/ is warmest.
const fixSlots = semaphore(POOL_SIZE)
const FREE_SLOTS = Array.from({ length: POOL_SIZE }, (_, i) => i + 1)
const USED_SLOTS = new Set()
const repoName = String(REPO).replace(/[\\/]+$/, '').split(/[\\/]/).pop()
const slotPath = (n) => `~/.clud/worktrees/${repoName}-wt-grind-fixup-${n}`
const inSlot = (fn) => fixSlots(async () => {
  const n = FREE_SLOTS.shift()
  USED_SLOTS.add(n)
  try { return await fn(n) } finally { FREE_SLOTS.unshift(n) }
})
// Step 3 of a fixup, by event. A stacked PR rebases onto its parent's branch
// until the parent merges; then the parent's commits are dropped with --onto.
const fixStep = (e, kind, path, base) => {
  const cut = e.stack ? fullSha(e.stack.base_sha) : null
  if (kind === 'PARENT MERGED') {
    return `3. parent_merged_needs_rebase: the stack parent ${e.stack.pr} (goal ${e.stack.goal}) merged into ${base}. Drop its commits and keep only this PR's: git -C ${path} fetch origin ${base}, then ${cutCheck(e, path, cut)}git -C ${path} rebase --onto origin/${base} ${cut || '<the verified cut>'} (HEAD is this PR's head, detached). ` +
      `Resolve conflicts by keeping both changes; never drop this PR's work.\n`
  }
  if (kind === 'PARENT FAILED') {
    return `3. parent_failed: the stack parent ${e.stack.pr} (goal ${e.stack.goal}) will not merge. If this change stands alone, drop the parent's commits: git -C ${path} fetch origin ${base}, then ${cutCheck(e, path, cut)}git -C ${path} rebase --onto origin/${base} ${cut || '<the verified cut>'}. ` +
      `If it needs the parent's change, push nothing and return pushed=false with why.\n`
  }
  const onto = e.stack ? e.stack.branch : base
  return `3. Rebase onto origin/${onto} when the failure is a conflict or the queue dropped it. Fix what is reported, by name; never weaken a test or skip CI.\n`
}
// Fail closed on a cut that does not exist (#3334): every SHA is checked with
// git before rebase --onto, and a replacement is copied from a command's
// output, never retyped.
const cutCheck = (e, path, cut) => {
  const resolve = `gh pr view ${e.stack.pr} --repo ${GITHUB_REPO} --json headRefOid --jq .headRefOid`
  const verify = (sha) => `git -C ${path} cat-file -e ${sha}^{commit} && git -C ${path} merge-base --is-ancestor ${sha} HEAD`
  const fallback = `resolve the parent's final head with ${resolve} (or git -C ${path} rev-parse on a ref that names it), copy the SHA verbatim from that output (never retype or expand a short SHA), and verify it the same way`
  const failClosed = `If no candidate passes, run no rebase, push nothing and return pushed=false with failure_log "stack cut <sha> does not exist or is not an ancestor of HEAD". `
  return cut
    ? `verify the cut exists and is an ancestor of HEAD: ${verify(cut)}. If that fails, ${fallback}. ${failClosed}Then `
    : `no recorded cut is known: ${fallback} (${verify('<sha>')}). ${failClosed}Then `
}
const fixPrompt = (e, kind, n, slot) => {
  const path = slotPath(slot)
  const base = baseOf(e.g)
  const refs = e.stack && kind !== 'PARENT MERGED' && kind !== 'PARENT FAILED' ? `${base} ${e.stack.branch}` : base
  return `${e.handoff}\nFollow your FIXUP procedure.\n${headLine(e)}${kind} ${n}: fix this PR in fixup worktree ${path}, never in ${REPO}.\n` +
    `1. If it is missing: git -C ${REPO} fetch origin, then git -C ${REPO} worktree add --detach ${path} origin/${base}\n` +
    `2. Recycle it (ignored files such as target/ stay warm): git -C ${path} fetch origin +refs/heads/${e.p.branch}:refs/remotes/origin/${e.p.branch} ${refs}, git -C ${path} switch --detach --discard-changes origin/${e.p.branch}, git -C ${path} clean -fd\n` +
    fixStep(e, kind, path, base) +
    `4. ${verifyBlock(e.p)}\n` +
    `5. Push: git -C ${path} push --force-with-lease=${e.p.branch}:<the head you started from> origin HEAD:refs/heads/${e.p.branch}. Return pushed=true and head_sha; a watch follows.\n` +
    `What failed:\n${e.why}`
}
// Returns true when the chain should watch the new head. Every hand-off is
// journaled: watcher -> fixer, then fixer -> watcher (#2873).
const fixInPool = async (e, kind) => {
  const n = kind === 'FIX ROUND' ? ++e.fixes : kind === 'QUEUE FIXUP' ? ++e.fixups : ++e.rebases
  const tag = `${e.fixes + e.fixups + e.rebases}`
  log(`goal ${e.g.id}: watcher -> fixer: ${kind.toLowerCase()} ${n} for ${e.pr}`)
  const fixed = await inSlot(slot => agent(fixPrompt(e, kind, n, slot),
    opts('fixer', `chaperone-fix:${e.g.id}#${tag}`, 'Chaperone', INTEG)).then(r => collect(r, 'chaperone', e.g.id)))
  if (!fixed || !fixed.pushed) {
    finish(e, 'stuck', false, `stuck: ${kind.toLowerCase()} ${n} not pushed: ${fixed ? fixed.failure_log || fixed.summary : 'chaperone died'}`)
    return false
  }
  e.head = fullSha(fixed.head_sha)
  e.result.head_sha = e.head
  e.enqueued = false
  log(`goal ${e.g.id}: fixer -> watcher: pushed ${e.head || 'a new head'}`)
  return true
}
const stuckNote = (e, what, why) => `stuck: ${what}: ${why}`
// What the chain does next: 'watch', 'fix round', 'queue fixup', 'queued', 'green' or 'done'.
const judge = (e, v) => {
  const verdict = (v && v.verdict) || 'stuck'
  const why = v ? v.failure_log || v.summary : 'chaperone died'
  e.why = why
  e.draftRetry = ''
  if (v && v.artifacts) e.result.artifacts = { ...(e.result.artifacts || {}), ...v.artifacts }
  if (verdict === 'merged') { finish(e, 'merged', true, v.summary || 'merged'); return 'done' }
  if (verdict === 'base_red') {
    finish(e, 'base-red', false, `base-red: ${why}; the same required job fails on ${MAIN}, so no fix round was spent`)
    return 'done'
  }
  // Green only means something for a stacked PR; any other is watched again and enqueued.
  if (verdict === 'green') return e.stack ? 'green' : 'queued'
  if (verdict === 'queued') { e.enqueued = e.enqueued || v.enqueued === true; return 'queued' }
  if (verdict === 'waiting') return 'wait'
  // A draft is fixable, not stuck (#3331): watch again with the ready step,
  // bounded so a PR that never readies still ends.
  if (!e.stack && DRAFT_ERROR.test(String(why || '')) && verdict !== 'needs_fix' && verdict !== 'needs_fixup') {
    if (e.drafts < MAX_DRAFT_RETRIES) {
      e.drafts++
      e.draftRetry = String(why).trim().slice(0, 200)
      log(`goal ${e.g.id}: ${e.pr} is still a draft; watching again to ready it (${e.drafts} of ${MAX_DRAFT_RETRIES})`)
      return 'watch'
    }
    finish(e, 'stuck', false, `stuck: ${e.pr} is still a draft after ${MAX_DRAFT_RETRIES} attempts to ready it: ${why}`)
    return 'done'
  }
  // Dedupe escalations (talos-hq/clud#2878): the same problem on the same head
  // from the same run or review was already given to a fixer, so this is stale
  // state (a check or CHANGES_REQUESTED not yet refreshed); watch again.
  if (verdict === 'needs_fix' || verdict === 'needs_fixup') {
    // Only a verdict naming both is comparable: without them a repeat may be a
    // new run on the same head (a second queue ejection), which must escalate.
    const head = v && nonempty(v.head_sha) ? v.head_sha : null
    const key = head && nonempty(v.evidence_id) ? `${verdict}|${head}|${v.evidence_id}` : null
    if (key && e.escalated.has(key)) {
      log(`goal ${e.g.id}: ${verdict} on ${head} (${v.evidence_id}) already went to a fixer; watching again`)
      return 'wait'
    }
    if (key) e.escalated.add(key)
  }
  if (verdict === 'tool_misuse') {
    e.agentErrors++
    if (e.agentErrors <= MAX_AGENT_ERRORS) return 'watch'
    finish(e, 'stuck', false, `gave_up: tool misuse (${v.command || v.summary})`)
    return 'done'
  }
  if (verdict === 'needs_fix' && e.fixes < MAX_FIX) return 'FIX ROUND'
  if (verdict === 'needs_fix') { finish(e, 'stuck', false, stuckNote(e, `checks still red after ${e.fixes} fix round(s)`, why)); return 'done' }
  if (verdict === 'needs_fixup' && e.fixups < MAX_QUEUE_FIXUPS) return 'QUEUE FIXUP'
  if (verdict === 'needs_fixup') { finish(e, 'stuck', false, stuckNote(e, `dropped by the merge queue after ${e.fixups} fixup(s)`, why)); return 'done' }
  finish(e, 'stuck', false, `stuck: ${why}`)
  return 'done'
}
const observe = async (e, tag) => {
  let v = null
  try { v = await watch(e, tag) } catch (err) { v = { verdict: 'stuck', summary: `chaperone failed: ${err && err.message ? err.message : err}` } }
  return judge(e, v)
}
// A stacked PR (#2873): keep its own checks green while the parent is open,
// then wait for the parent's chain. Its merge is the parent_merged_needs_rebase
// event: a fixer drops the parent's commits with rebase --onto, and the chain
// goes on as an ordinary PR. Returns true when the chain should continue.
const stackedPhase = async (e) => {
  for (let queued = 0; queued < MAX_QUEUED_WATCHES;) {
    e.watches++
    const next = await observe(e, e.watches)
    if (next === 'done') return false
    if (next === 'wait') { if (waited(e)) continue; return false }
    if (next === 'green') break
    // The parent merged meanwhile (its branch may be gone): rebase first; a
    // red check is then fixed on the rebased PR.
    if (MERGED_GOALS.has(String(e.stack.goal))) break
    if (next === 'queued') { queued++; continue }
    if (next === 'watch') continue
    if (!(await fixInPool(e, next))) return false
  }
  const parentId = String(e.stack.goal)
  log(`goal ${e.g.id}: ${e.pr} is stacked on ${e.stack.pr}; waiting for goal ${parentId} to merge`)
  const merged = await landed[parentId]
  const parent = CHAIN_OF[parentId]
  if (!merged && parent && parent.state === 'queued') {
    finish(e, 'stacked', false, `stacked: parent ${e.stack.pr} is still in the merge queue; once it merges run git rebase --onto origin/${baseOf(e.g)} ${fullSha(e.stack.base_sha) || `<the parent head: ${e.stack.pr}'s headRefOid>`} on ${e.p.branch}`)
    return false
  }
  const event = merged ? 'parent_merged_needs_rebase' : 'parent_failed'
  e.why = `${event}: stack parent ${e.stack.pr} (goal ${parentId}) ${merged ? 'merged' : `ended unmerged (${(outcome[parentId] || {}).note || 'no PR'})`}`
  log(`goal ${e.g.id}: ${event}`)
  if (!(await fixInPool(e, merged ? 'PARENT MERGED' : 'PARENT FAILED'))) return false
  e.stack = null
  return true
}
// Bounded by the fix budgets, the misuse allowance and MAX_QUEUED_WATCHES.
// One more waiting watch, or hand the PR back unescalated once they run out.
const waited = (e) => {
  if (++e.waits <= MAX_WAITING_WATCHES) return true
  e.state = 'queued'
  e.result.note = `waiting: checks still pending after ${MAX_WAITING_WATCHES} watches; resume watches ${e.pr} again`
  settleOnce(e, false)
  return false
}
const chain = async (e) => {
  if (e.stack && !(await stackedPhase(e))) return
  for (let queued = 0; queued < MAX_QUEUED_WATCHES;) {
    e.watches++
    const next = await observe(e, e.watches)
    if (next === 'done') return
    if (next === 'wait') { if (waited(e)) continue; return }
    if (next === 'queued') { queued++; continue }
    if (next === 'watch') continue
    if (!(await fixInPool(e, next))) return
    queued = 0
  }
  e.state = 'queued'
  // A dependent never waits on Finish, which cannot run while it does.
  settleOnce(e, false)
}
const startChain = (e) => {
  e.running = chain(e).catch(err => finish(e, 'stuck', false, `stuck: ${err && err.message ? err.message : err}`))
}
// `stack`: the pushed parent a worker branched from, or null (#2873).
const handOff = (p, g, integ, rv, stack = null) => {
  const result = { merged: false, pushed: true, chaperoned: true, status: 'pushed', pr: integ.pr_url,
    branch: p.branch, head_sha: integ.head_sha || null,
    note: integ.summary, artifacts: { ...(integ.artifacts || {}) }, ...(stack ? { stacked_on: stack.goal } : {}) }
  const e = { g, p, pr: integ.pr_url, head: fullSha(integ.head_sha), handoff: handoffOf(p, g, integ, rv), result, stack,
    enqueued: false, fixes: 0, fixups: 0, rebases: 0, agentErrors: 0, watches: 0, waits: 0, drafts: 0, draftRetry: '', escalated: new Set(), why: '', state: 'watching', settled: false }
  CHAINS.push(e)
  CHAIN_OF[String(g.id)] = e
  startChain(e)
  log(`goal ${g.id}: pushed ${integ.pr_url}${stack ? ` stacked on ${stack.pr}` : ''}; its chaperone takes it from here`)
  return result
}
// Finish: every chain has stopped; a PR still queued gets one last bounded wait.
const finishChains = async () => {
  await Promise.all(CHAINS.map(e => e.running))
  await Promise.all(CHAINS.filter(e => e.state === 'queued').map(async e => {
    const next = await observe(e, 'final')
    if (next === 'done') return
    // Still pending at Finish: report it, never escalate (talos-hq/clud#2877).
    if (next === 'wait') return finish(e, 'waiting', false, `waiting: ${e.pr}'s checks are still pending at Finish (not a failure)`)
    if (next === 'queued' || next === 'watch') {
      return finish(e, 'queued', false, `queued: ${e.pr} is still in the merge queue at Finish (not a failure)`)
    }
    if (await fixInPool(e, next)) {
      startChain(e)
      await e.running
      if (e.state === 'queued') finish(e, 'queued', false, `queued: ${e.pr} is still in the merge queue at Finish (not a failure)`)
    }
  }))
  if (USED_SLOTS.size) {
    const paths = [...USED_SLOTS].sort().map(slotPath)
    try {
      await agent(`Follow your CLEANUP procedure. The run is over. Remove these fixup worktrees of ${REPO}, and nothing else:\n` +
        paths.map(path => `git -C ${REPO} worktree remove --force ${path}`).join('\n') + `\nA missing one is fine. Report what you removed.`,
        opts('watcher', 'chaperone-cleanup', 'Chaperone', CLEANUP))
    } catch (err) {
      log(`fixup worktree cleanup failed (the daemon reclaims them later): ${err && err.message ? err.message : err}`)
    }
  }
}

// Set when a park left the shared sequential checkout dirty: every later
// goal is blocked rather than built on top of it (#1424).
let DIRTY_AFTER = null

const inspectGate = (g, blocker, index, attempt) => light(() => agent(
  `Observe this approved dependency gate once.\n${ctx(g)}\n` +
  `Observation: ${gateEpoch(g.id)}/${attempt}.\n` +
  `Upstream goal: ${blocker.goal}. Required condition: ${blocker.when}.\n` +
  `Exact approved Bash check (copy verbatim):\n${blocker.check}\n` +
  'Report ready only after successful native execution. Include the observed output as evidence. ' +
  'A failed or denied check means not ready. Do not retry, sleep, edit or publish.',
  opts('gate', `gate:${g.id}:${index}`, 'Gate', GATE)))

// The native Workflow owns this bounded schedule. Each checker observes once;
// its semaphore slot is released before the native timer wait. Distinct prompts
// prevent a prior not-ready agent result being replayed as the next observation.
const observeGate = async (g, blocker, index) => {
  let observed = null
  let attempts = 0
  for (let attempt = 1; attempt <= GATE_ATTEMPTS; attempt++) {
    attempts = attempt
    observed = null
    try {
      observed = await inspectGate(g, blocker, index, attempt)
    } catch (error) {
      if (error && error.name === 'AbortError') throw error
      observed = { ready: false, evidence: `check unavailable: ${error && error.message ? error.message : error}` }
      log(`goal ${g.id}: ${observed.evidence}`)
    }
    if (observed && observed.ready === true) break
    if (attempt < GATE_ATTEMPTS) {
      if (typeof setTimeout !== 'function') {
        log(`goal ${g.id}: native timer unavailable; deferring the gate`)
        break
      }
      const delay = Math.min(30000, GATE_BACKOFF_MS * 2 ** (attempt - 1))
      try {
        await new Promise(resolve => setTimeout(resolve, delay))
      } catch (error) {
        if (error && error.name === 'AbortError') throw error
        log(`goal ${g.id}: native timer failed; deferring: ${error && error.message ? error.message : error}`)
        break
      }
    }
  }
  return { ready: !!(observed && observed.ready === true),
    evidence: observed && observed.evidence || 'check unavailable',
    attempts }
}

// Stacking (#2873). In the worker pipeline a `merged` blocker whose edge is
// file_overlap (the default) or semantic is a pushed gate: the dependent
// branches from the parent's pushed branch and its PR still targets <base>;
// its chaperone rebases it with `git rebase --onto` once the parent merges.
// Only an edge marked merge still waits for the parent's merge.
const stacksOn = (b) => b.when === 'merged' && (b.edge || 'file_overlap') !== 'merge'
const stackAncestors = (id, seen = new Set()) => {
  const approved = RUN_GOALS.get(String(id))
  for (const b of (approved ? approved.blockers : [])) {
    if (stacksOn(b) && !seen.has(b.goal)) {
      seen.add(b.goal)
      stackAncestors(b.goal, seen)
    }
  }
  return seen
}
// A goal stacks on one parent. A stack blocker already inside another one's
// branch adds nothing; past that, a second parent cannot share the branch, so
// the dependent waits for it to merge instead (merge-gated).
const STACKS = new Map()
const stackOf = (g) => {
  const id = String(g.id)
  if (STACKS.has(id)) return STACKS.get(id)
  const approved = RUN_GOALS.get(id)
  const edges = pipelineOf(g) === 'worker' && approved ? approved.blockers.filter(stacksOn) : []
  const direct = edges.filter(b => !edges.some(o => o !== b && stackAncestors(o.goal).has(b.goal)))
  const demoted = new Set(direct.slice(1).map(b => b.goal))
  if (demoted.size) log(`goal ${id}: stacks on ${direct[0].goal}; waits for ${[...demoted].join(', ')} to merge (one stack parent per goal)`)
  STACKS.set(id, { edges, parent: direct[0] || null, demoted })
  return STACKS.get(id)
}
// What a stacked blocker's settled result means for its dependent: null when
// the dependent may proceed, else the blocked result.
const stackGate = async (b, blocked) => {
  if (await pushed[b.goal]) return null
  const up = outcome[b.goal]
  if (up && up.status === 'deferred') return { blocker: b, upstream: up }
  if (up && (up.merged || up.status === 'covered' || up.status === 'no_change')) return null
  // A file-overlap parent with no PR leaves nothing to conflict with: branch from <base>.
  if ((b.edge || 'file_overlap') === 'file_overlap') return null
  throw blocked(depNote(b.goal), b)
}

// Enforce approved dependencies before a planner or worker touches this goal.
// A missing stage or external publication needs a resumable gate, not guessed
// success. Cross-repository execution needs a separately rooted session first.
const approvedDependencies = async (g, approved) => {
  const blocked = (note, gate) => ({ merged: false, blocked: true, note, ...(gate ? { gate } : {}) })
  if (approved.repo !== ORCHESTRATION.session_repo) {
    return blocked(`blocked: ${approved.repo} requires a separately rooted repository session`)
  }
  let dependencies
  const stack = stackOf(g)
  try {
    // Subscribe to every blocker together: any hard failure wins immediately,
    // even if an earlier blocker is deferred or has not finished yet.
    dependencies = await Promise.all(approved.blockers.map(async b => {
      if (!(b.goal in landed) || (!PARALLEL && !(b.goal in outcome))) {
        throw blocked(`blocked: dependency ${b.goal} has not settled in this execution stage`, b)
      }
      if (stack.edges.includes(b) && !stack.demoted.has(b.goal)) return stackGate(b, blocked)
      if (await landed[b.goal]) return null
      const upstream = outcome[b.goal]
      if (upstream && upstream.status === 'deferred') return { blocker: b, upstream }
      throw blocked(depNote(b.goal), b)
    }))
  } catch (error) {
    if (error && error.blocked === true) return error
    throw error
  }
  const deferred = dependencies.find(Boolean)
  if (deferred) {
    const { blocker, upstream } = deferred
    return { ...blocked(depNote(blocker.goal), upstream.gate || blocker), status: 'deferred',
      waiting_on: blocker.goal, gate_evidence: upstream.gate_evidence || 'upstream gate unavailable' }
  }
  return null
}

const approvedChecks = async (g, approved) => {
  for (const [index, b] of approved.blockers.entries()) {
    if (b.when !== 'merged') {
      const observed = await observeGate(g, b, index)
      if (!observed.ready) {
        return { merged: false, blocked: true, gate: b,
          note: `blocked: dependency ${b.goal} still requires ${b.when} evidence`,
          status: 'deferred', gate_evidence: observed.evidence,
          gate_attempts: observed.attempts }
      }
    }
  }
  return null
}

// Restore the native branch before each phase, including after dependency
// promises resolve in another goal's context. Keep terminal results outside
// pipeline's null-means-stop convention, and preserve thrown errors for parking.
const inNativeStages = async (stages) => {
  let stopped = null
  let failure = null
  const results = await pipeline([true], ...stages.map(stage => async () => {
    if (stopped || failure) return true
    try { stopped = await stage() }
    catch (cause) { failure = { cause } }
    return true
  }))
  if (failure) throw failure.cause
  if (!results[0]) throw new Error('native goal stage did not complete')
  return stopped
}

const approvedBlock = (g) => {
  const approved = RUN_GOALS.get(String(g.id))
  return approved ? inNativeStages([
    () => approvedDependencies(g, approved),
    () => approvedChecks(g, approved),
  ]) : null
}

const dirtyBlock = () => !PARALLEL && DIRTY_AFTER !== null
  ? { merged: false, blocked: true, note: `blocked: checkout not clean after parking goal ${DIRTY_AFTER}` } : null
// Failed bugs block only the feature children that list them (#1409).
const stuckBugBlock = async (g) => {
  if (STUCK_BUG_BLOCKS) {
    for (const bug of bugDepsOf(g)) {
      const dep = goalIdOf[bug]
      const stuck = dep === undefined ? STUCK_BUGS.has(bug) : !(await landed[dep])
      if (stuck) return { merged: false, blocked: true, note: `blocked: bug #${bug} did not land` }
    }
  }
  return null
}

const attemptStagedGoal = async (g, state) => {
  let worked
  let reviewed
  return inNativeStages([
    dirtyBlock,
    () => approvedBlock(g),
    () => stuckBugBlock(g),
    async () => {
      const planned = await plan(g)
      if (!planned) return { merged: false, note: 'planner died' }
      // Dedup preflight (#2467): an open or merged PR already closes this goal.
      if (nonempty(planned.covered_by)) return { merged: false, status: 'covered', note: `covered by ${String(planned.covered_by).trim()}` }
      const p = routeCheckTasks(earlierDeps(planned, g))
      if (!p.tasks.length) return { merged: false, note: 'plan had no file-writing tasks; nothing for workers to do' }
      const early = settledBlock(p)
      if (early) return early
      state.p = p
      return null
    },
    async () => { worked = await work(state.p, g); state.results = worked.results },
    async () => { reviewed = await review(worked, g); state.review = reviewed.review },
    () => integrateAndHandOff(reviewed, g),
  ])
}

// The worker pipeline (#2873): approved gates, then one worker, then the PR's
// chaperone. Nothing here waits on CI or a merge unless an edge says merge.
const attemptWorkerGoal = async (g, state) => inNativeStages([
  dirtyBlock,
  () => approvedBlock(g),
  () => stuckBugBlock(g),
  () => produceAndHandOff(g, state),
])

const attemptGoal = (g, state) => pipelineOf(g) === 'worker' ? attemptWorkerGoal(g, state) : attemptStagedGoal(g, state)

// Did anything write to the checkout? A rejected or blocked goal whose
// workers touched no file and whose reviewer applied no fix left nothing to
// park; any other failure may have (the integrator writes too).
const wroteSomething = (state, result) => {
  if (!result.rejected && !result.blocked) return true
  const touched = (state.results || []).some(r => r && Array.isArray(r.files_touched) && r.files_touched.length)
  const fixed = !!(state.review && Array.isArray(state.review.fixes_applied) && state.review.fixes_applied.length)
  return touched || fixed
}

// Sequential mode: a goal that wrote files and ends unmerged with nothing
// pushed has its changes parked before the next goal starts (#1424).
const parkIfNeeded = async (g, state, result) => {
  if (PARALLEL || !state.p || result.merged || result.pushed) return result
  if (!wroteSomething(state, result)) return result
  const why = result.rejected ? 'its review was rejected' : result.blocked ? 'it was blocked' : 'it failed before its work was pushed'
  let pk = null
  try {
    pk = await park(state.p, state.results, g, why)
  } catch (e) {
    log(`goal ${g.id}: park failed: ${e && e.message ? e.message : e}`)
  }
  if (!pk || !pk.clean) {
    DIRTY_AFTER = String(g.id)
    log(`goal ${g.id}: checkout not clean after parking; blocking the goals after it`)
    return { ...result, note: `${result.note}; checkout NOT clean after parking (${pk ? pk.summary : 'park agent died'})` }
  }
  return pk.parked
    ? { ...result, parked: pk.branch || parkBranch(g), note: `${result.note}; parked on ${pk.branch || parkBranch(g)}` }
    : result
}

// Every goal settles exactly once, whatever happens to it, so a dependent can
// never wait on a goal that died, threw, or was rejected.
const runGoal = async (g) => {
  const state = {}
  let result = { merged: false, note: 'dropped' }
  try {
    result = await attemptGoal(g, state)
  } catch (e) {
    result = { merged: false, note: `failed: ${e && e.message ? e.message : e}` }
  }
  try {
    result = await parkIfNeeded(g, state, result)
  } catch (e) {
    log(`goal ${g.id}: park step failed: ${e && e.message ? e.message : e}`)
  } finally {
    outcome[String(g.id)] = result
    settlePushed[g.id](result.pushed ? result : null)
    // A handed-off goal settles when its chaperone chain does (DD-205).
    if (!result.chaperoned) settle[g.id](!!result.merged)
  }
  return result
}

const runBatch = async (goals) => {
  if (PARALLEL) return parallel(goals.map(g => () => runGoal(g)))
  // One goal at a time, all in the local checkout, so the build cache is reused.
  const rs = []
  for (const g of goals) rs.push(await runGoal(g))
  return rs
}

// Native resume stops using ALL cached agents at its first cache miss, even
// across parallel branches. Replay complete prior rounds before changing any
// gate prompt. Each round has the same goal list, branch slots and observations
// as that round had in the previous run; completed goals never enter later
// rounds. This also preserves sequential cache chains across independent goals.
const runApprovedRounds = async () => {
  const lastEpoch = Math.max(GATE_EPOCH, ...args.goals.map(g => requestedEpoch(g.id)))
  const byId = {}
  for (let epoch = GATE_EPOCH; epoch <= lastEpoch; epoch++) {
    replayEpoch = epoch
    const goals = args.goals.filter(g => requestedEpoch(g.id) >= epoch)
    for (const g of goals) {
      delete outcome[String(g.id)]
      armGates(g)
    }
    const round = await runBatch(goals)
    goals.forEach((g, i) => { byId[String(g.id)] = round[i] })
  }
  replayEpoch = null
  return args.goals.map(g => byId[String(g.id)])
}

let results
phase(PIPELINE === 'worker' ? 'Produce' : 'Plan')
const featureStages = STAGES.filter(s => !isBugStage(s))
if (!ORCHESTRATION && STAGES.some(isBugStage) && featureStages.length) {
  // Bug stage first (plus any goal in no stage), then each feature stage in order.
  // The router normally starts one call per stage, so one batch is empty.
  const featureIds = new Set()
  const batches = featureStages.map(s => {
    const ids = new Set((Array.isArray(s.children) ? s.children : []).map(idKey))
    const goals = args.goals.filter(g => ids.has(idKey(g.id)) && !featureIds.has(idKey(g.id)))
    goals.forEach(g => featureIds.add(idKey(g.id)))
    return { label: `stage feature ${s.group || s.name || s.branch || 'feature'}`, goals }
  })
  batches.unshift({ label: 'stage bugs', goals: args.goals.filter(g => !featureIds.has(idKey(g.id))) })
  const byId = {}
  for (const b of batches.filter(b => b.goals.length)) {
    log(`${b.label}: ${b.goals.length} goal(s)`)
    const rs = await runBatch(b.goals)
    // A stage is over when its PRs are: the next one builds on what they land.
    await Promise.all(CHAINS.map(e => e.running))
    b.goals.forEach((g, i) => { byId[idKey(g.id)] = rs[i] })
  }
  results = args.goals.map(g => byId[idKey(g.id)])
} else {
  results = ORCHESTRATION ? await runApprovedRounds() : await runBatch(args.goals)
}

phase('Chaperone')
await finishChains()
const summary = args.goals.map((g, i) => ({ goal: g.id, ...(results[i] || { merged: false, note: 'dropped' }), problems: problemsOf(g.id) }))
summary.filter(s => !s.merged).forEach(s => log(`NOT merged: goal ${s.goal}: ${s.note}`))
DEFERRED_GOALS.forEach(d => {
  log(`deferred: goal ${d.goal}: ${d.note}`)
  summary.push(d)
})
HUMAN_WAITING.forEach(w => summary.push(w))
// The router combines this small manifest with the original approved arguments
// and the actual native Workflow launch references. No completed-goal bypass
// or invented run identifier is accepted from the model.
const remaining = summary.filter(s => ORCHESTRATION && s.status === 'deferred' &&
  s.gate && s.gate.when !== 'merged' && nonempty(s.gate.check)).map(s => String(s.goal))
const nextEpochs = { ...GATE_EPOCHS }
const exhausted = remaining.some(id => gateEpoch(id) >= MAX_GATE_EPOCH)
for (const id of remaining) nextEpochs[id] = Math.min(MAX_GATE_EPOCH, gateEpoch(id) + 1)
const resume = remaining.length ? {
  schema: 'grind-publication-resume/v1', remaining_goals: remaining, gateEpochs: nextEpochs,
  ...(exhausted ? { exhausted: true, reason: 'native replay history limit reached; retain deferred work' } : {}),
} : null
const resumeResult = resume ? { resume } : {}
if (PLAN_URL) log(`plan: ${PLAN_URL}`)
if (allProblems().length) log(`problems go to: ${PROBLEM_REPORTING} (the router files them)`)
if (!FEATURE) {
  logProblems()
  // Problems no goal owns (prework's) ride on one extra entry, so the router files them too.
  const goalIds = new Set(summary.map(s => String(s.goal)))
  const orphans = allProblems().filter(p => !goalIds.has(String(p.goal)))
  if (orphans.length) summary.push({ goal: 'run', status: 'problems', note: 'problems reported outside any goal', problems: orphans })
  // With a plan the router needs plan_url back for the feature-stage call.
  return args.plan || ORCHESTRATION ? { goals: summary, plan_url: PLAN_URL, problems: allProblems(), problem_reporting: PROBLEM_REPORTING, ...resumeResult } : summary
}

// Feature landing (#1410): once every feature-stage goal has settled.
// Under auto the feature PR is readied and enqueued only when every non-gated
// feature goal landed on the feature branch and at least one did (#3332): a
// feature PR queued early holds an empty branch, and GitHub then refuses every
// goal-PR merge into it ("protected head branch of a queued pull request").
const featureLanding = () => {
  const ids = new Set(args.goals.filter(isFeatureGoal).map(g => idKey(g.id)))
  const settled = new Set(['covered', 'no_change'])
  const goals = summary.filter(s => ids.has(idKey(s.goal)) && !s.gate && s.status !== 'deferred')
  return {
    landed: goals.filter(s => s.merged).map(s => String(s.goal)),
    open: goals.filter(s => !s.merged && !settled.has(s.status)).map(s => String(s.goal)),
  }
}
const feature = { branch: FEATURE.branch, pr: FEATURE.pr || null, policy: FEATURE_MERGE, merged: false, note: '' }
const landing = featureLanding()
if (resume) {
  feature.note = 'waiting for deferred publication goals; feature PR stays draft'
} else if (!FEATURE.pr) {
  feature.note = 'no feature PR'
} else if (FEATURE_MERGE === 'auto' && landing.open.length) {
  feature.note = `feature PR stays draft: goal(s) ${landing.open.join(', ')} did not land on ${FEATURE.branch}, so it is never readied or enqueued`
} else if (FEATURE_MERGE === 'auto' && !landing.landed.length) {
  feature.note = `feature PR stays draft: no goal landed on ${FEATURE.branch}, and an empty feature PR is never enqueued`
} else if (FEATURE_MERGE === 'auto') {
  phase('Land')
  const l = collect(await agent(
    `Follow your built-in /grind-land procedure for the FEATURE PR (the last step of a feature stage; goal PRs have chaperones).\n\n${REPO_HEADER}` +
    (PLAN_URL ? `\nPlan comment: ${PLAN_URL} (read it before you start; it is the recorded plan and never changes).` : '') +
    `\nFeature PR: ${FEATURE.pr}\nFeature branch: ${FEATURE.branch}\n\n` +
    `Goals landed on the feature branch: ${landing.landed.join(', ')}.\n` +
    `Before anything else, confirm the branch holds goal commits: gh pr diff ${featurePrNum() || FEATURE.pr} --repo ${GITHUB_REPO} --name-only. ` +
    `If it prints no file, stop and return status 'gave_up' with summary 'feature branch has no goal commits': never ready or merge an empty feature PR.\n` +
    `1. gh pr ready ${FEATURE.pr} --repo ${GITHUB_REPO}\n2. Wait for CI with github/pr_merge_watch.\n` +
    `3. gh pr merge ${FEATURE.pr} --merge --repo ${GITHUB_REPO} (no --admin, no --squash, no --delete-branch).\n` +
    `If a review is required and missing, return status 'gave_up' with summary 'waiting for review'; do not retry.`,
    opts('lander', 'land:feature', 'Land', LAND)), 'lander', 'feature')
  feature.merged = !!(l && l.status === 'merged')
  feature.note = l ? (l.failure_log || l.summary) : 'lander died'
} else if (FEATURE_MERGE === 'comment_only') {
  feature.note = 'the router posts the result comment; feature PR stays draft'
} else {
  feature.note = 'feature PR left open for the user; the router marks it ready once every feature goal landed'
}
log(`feature ${feature.branch}: PR ${feature.pr || '(none)'}, policy ${feature.policy}, ${feature.merged ? 'merged' : 'not merged'}: ${feature.note}`)
feature.problems = problemsOf('feature')
logProblems()
return { goals: summary, feature, plan_url: PLAN_URL, problems: allProblems(), problem_reporting: PROBLEM_REPORTING, ...resumeResult }
