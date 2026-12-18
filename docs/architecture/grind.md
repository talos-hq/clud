# `grind` Execution Contract

This document is the single owner of the required behavior of `clud grind`
and the `/grind` skill DAG it launches. Current behavior that conflicts with
it is a bug, not a compatibility contract.

## Launch

`clud grind` acquires the current checkout's mutation claim before the
harness starts; direct `/grind` invocations acquire it in the router. See
[checkout claims](checkout-claims.md) for contention and restart behavior.

`clud grind [url]` starts exactly one normal, foreground, interactive PTY
session for the Claude harness. With no URL, clud resolves the repository's
`origin` remote to its forge issues page; an explicit URL is used verbatim.
The seeded prompt is:

```text
/grind <resolved URL>
```

clud passes it to the harness's normal interactive entrypoint. It does not
use a headless prompt flag or subcommand (`-p`, `exec`), relaunch the backend,
issue an external repeat prompt, inject or poll DONE/BLOCKED markers, set an
iteration count, use the daemon repeat worker, or enable stream-json
rendering. Everything after the prompt belongs to the harness.

`grind` requires the Claude harness: `/grind` drives Claude Code's Workflow
tool and, in cron mode, its native `/loop`. A Codex or DeepSeek model uses
`--harness claude`. Other harnesses are refused before launch
(`command::builder::grind_launch_error`); clud never substitutes `clud loop`
or a hand-rolled loop.

### Third-party model routes and the Workflow tool

`/grind` depends entirely on Claude Code's Workflow tool. `--openrouter`,
`--deepseek`, `--kimi` and the other Anthropic-compatible providers resolve
to the Claude harness through `ModelProvider::native_harness()`, so
`grind_launch_error` (`crates/clud-bin/src/command/builder.rs`) admits them
([provider-selection.md](provider-selection.md)). The router starts the
workflow and ends its turn; the run then advances only on task
notifications. If the gateway model never emits the Workflow tool call, or
the tool is suppressed, no notification ever arrives and the run waits
silently with no error. Signs of this failure:

- the router's turn ended with no Workflow `tool_use` in the transcript;
- `~/.clud/tmp/grind/<session>.json` gets no run-facts update and no
  worktree appears under `~/.clud/worktrees/`;
- `--disallowedTools` in `clud --dry-run ... grind <url>` names Workflow.

The remedy is to rerun on the Claude route or on a model that supports tool
use. `grind_launches_the_workflow_session_on_every_non_anthropic_claude_route`
in `crates/clud-bin/src/command/tests/grind_launch.rs` pins the launch side.

**Verified end to end on OpenRouter (#1811).** On 2026-10-05, installed
clud 2.8.27 ran `clud --openrouter --model ~anthropic/claude-sonnet-latest
grind` on smoke meta #1825 (one child, #1818). The run used sequential mode,
the session model for every role, and `feature_merge: later`. Every stage
completed: routing, the plan-only pass, the two-call question round,
prework, plan → work → review → integrate → land (goal PR #1827 merged into
the feature branch by the lander), and Finish. Finish marked feature PR #1826
ready, filed follow-up #1828, and removed the run facts and `plan.json`.
#1826 then merged, closing #1818 and #1825.

Why every role billed to OpenRouter: the launch was pinned (the
`gateway model discovery is off` notice), and the overlay gave every
`ANTHROPIC_DEFAULT_*` slot and the subagent slot the pinned id. Its only
credential was the OpenRouter token at `https://openrouter.ai/api`, with
`ANTHROPIC_API_KEY` empty. Workflow agents with no model override inherit
that session, so no request could authenticate to Anthropic.

What this run did not check (#1811):
- OpenRouter's activity page, so the per-role wire ids were not read there.
- The invalid-key failure path. Testing it would overwrite the stored vault
  key.

Defects it found: #1828 (`./test` pty timing on the integrator host), and
#1830 (classification flipped bug/feature for the same child across two
launches).

## Repository identity and bounded watch recovery (#1897)

Intake resolves a GitHub `OWNER/REPO` from an explicit input URL or the
checkout's `origin` remote. A fork's gh default can select its upstream, so
every repository-scoped gh command and PR waiter receives an explicit
`--repo`; API endpoints spell out that owner/name. An unresolved or
conflicting identity stops before mutations or delegation.

| Workflow field | Meaning |
| --- | --- |
| `repo` | Absolute local checkout path |
| `github_repo` | Explicit GitHub `OWNER/REPO`, including plan-only calls |
| `plan.repo` | The recorded forge identity; supplies `github_repo` when omitted |

`grind-run` validates the slug and rejects missing, malformed or conflicting
values before any agent starts. Comparison is case-insensitive. Every
classification, prework, goal-role and final feature-landing prompt carries
the selected GitHub repository separately from its checkout. The feature
landing commands carry the same `--repo` explicitly.

Planner/lander reads use the supported `gh issue view --repo OWNER/REPO N
--comments` or `--json comments` forms. This does not grant general `gh api`
access to capped roles. The task parser already understood the separator,
but the top-level splitter still diverted its file list into backend
passthrough; `grind-facts` now owns its raw `--` arguments end to end.
The task separator (`grind-facts task --checkout ABS -- FILE...`), scoped gh
reads and prework's quoted parentheses are covered through the real CLI/hook
and Rust parser/role-cap tests.
Prework still comments only on the recorded meta issue; other roles retain
their existing mutation limits.

The lander follows the shared [watch-recovery contract](hook-dispatch.md#watch-recovery-and-continuation-2004).
Choose a bounded deadline from verified execution limits and the slowest
selected CI lane, including setup and queue time. Keep one live waiter and
use the declared session/background completion mechanism. Grind uses the
watcher's default branch-required check selection, matching the merge queue;
advisory checks do not block landing. Keep the default cancellation policy.

Exit `4`, or resumable wrapper `124`, leaves CI incomplete. Reconcile the
same repository, PR, head, run IDs and scope, then continue after the old
waiter has stopped. Never restart live waiters or CI because an observation
expired. Observation count alone neither spends a fix round nor proves a
failure. A verified external runtime limit must be reported with the
incomplete state and an exact resume command.

Offline tests execute the production workflow body in a controlled JavaScript
host, exercise real hook/CLI paths, and run the existing watcher with offline
snapshots. They do not claim a real Claude Workflow or model integration.

## The DAG

`/grind` is a router over bundled skills, one bundled workflow, and ten
capped agent types:

```
/grind ─ reconcile ─ /grind-intake (routing) ─ grind-run planOnly (classify) ─ preflight ─ ONE question round ─┐
  ┌─────────────────────────────────────────────────────────────────────────────────────────────────────────┘
  ├─ parallel   ─┐
  ├─ sequential ─┴─ workflow grind-run: prework → [bug stage, then feature stage]: one worker per goal (critical-path order) ⇒ chaperone per PR (haiku watcher → opus fixer) ─ Finish
  │                  (opt-in pipeline "staged": plan → edit → review → integrate ⇒ chaperone per PR)
  └─ cron ─ /grind-cron ─ /loop: one sequential run per tick
```

The sections below follow that order: [routing](#input-routing), the
[planning pass](#plan-only-classification-pass) and its threshold,
[meta of metas](#meta-of-metas-and-no-overlap),
[preflight and the question round](#preflight-and-the-single-question-round),
[problem reporting](#problem-reporting),
[prework](#prework-and-the-plan-comment), the
[two stages](#bug-stage-then-feature-stage),
[feature-branch mode](#feature-branch-mode) and the
[worker pipeline](#the-worker-pipeline-one-worker-per-goal-stacked-dependents-2873).

| Asset | Source | Installed to |
|---|---|---|
| Skills `grind`, `grind-intake`, `grind-prework`, `grind-plan`, `grind-edit`, `grind-review`, `grind-integrate`, `grind-land`, `grind-cron` | `crates/clud-bin/assets/skills/` (`skills.rs::BUNDLED_SKILLS`) | `~/.claude/skills/` (Claude-only via `HarnessCapability::ClaudeGrindRuntime`) |
| Agents `grind-orchestrator`, `grind-gate`, `grind-prework`, `grind-worker`, `grind-planner`, `grind-editor`, `grind-reviewer`, `grind-integrator`, `grind-chaperone`, `grind-lander` (final feature PR only) | `crates/clud-bin/assets/agents/` (`claude_files.rs`) | `~/.claude/agents/` |
| Workflow `grind-run` | `crates/clud-bin/assets/workflows/grind-run.js` (`claude_files.rs`) | `~/.claude/workflows/` |

Each workflow agent runs as its `grind-<role>` type and is told to invoke
its leaf skill, so the procedure lives once, in the skill, and each leaf is
also usable directly (for example `/grind-land` on an existing PR).

The read-only `grind-orchestrator` role is the router-callable exception to
the internal-role delegation rule. It inspects all repositories and proposes
the run graph; it cannot write, fetch, build or create checkouts, even in
parallel mode. Its shell cap rejects output redirections and command-local
environment overrides in addition to mutating commands. The router calls it
once after intake and presents the graph for approval before classification.
The approved graph travels as `orchestration`, separately from classification
stages. Its selected goals run in critical-path topological order, and
approved dependencies settle before downstream work, even when a per-goal
planner omits them: in the worker pipeline a `file_overlap` or `semantic`
merged blocker settles at its push (the dependent stacks on it), and an
`edge: "merge"` one at its merge; see the
[worker pipeline](#the-worker-pipeline-one-worker-per-goal-stacked-dependents-2873).
Each dependent role receives its approved blockers' settled
outcomes, including their reported PR URL, branch, head and optional release
artifacts (`version`, `tag`, `release_url`). Reported artifacts do not satisfy
a publication gate. Failed upstream goals block their dependents, except that a
`file_overlap` parent with no PR lets its dependent branch from `<base>`;
independent goals can continue. A goal marked `gate: "human"` is never
scheduled and is reported as waiting, with its dependents.

Cross-stage resumption and separately rooted repository sessions remain under
development in #1338 and #1422. The current graph path returns an explicit
blocked result for missing-stage dependencies or a sister repository needing
its own session. Unavailable publication evidence defers that branch, as
described below; neither condition counts as a successful merge or authorizes
execution in the wrong root.

The internal `grind-gate` role defaults to Haiku and denies shell execution without a binding. Its hook can
bind an exact read-only native Bash check from run facts' approved `orchestration` graph to
a native workflow task labeled `gate:<downstream-id>:<blocker-index>`. Lookup
uses the hook's parent-session transcript path and agent ID, streams the
session-local workflow directories with constant memory, and rejects ambiguous metadata,
symlinks, oversized metadata, wrong roots/roles/repositories and plan-only
facts. The label cannot select a command outside that approved blocker.
Lookup time grows with retained workflow directories, without a fixed limit
on how many workflow runs a recurring session may accumulate.
This relies on harness-owned metadata and router-owned run facts; it is not a
sandbox against arbitrary processes that can modify those control files.
The pre-tool hook claims one check attempt per native gate agent. It wraps the
approved read-only Bash expression with a per-attempt completion receipt that
preserves its shell status. This is necessary because Bash may interpret a
nonzero predicate status as a successful tool call and omit that status from
its hook response. Native success/failure hooks require the matching zero-status
receipt before recording success in the locked session-local sidecar.
Explicit background requests are denied; timeout/background responses,
interrupted checks and absent or unrecognized receipts fail closed. A `StructuredOutput`
report of `ready: true` requires a successful outcome matching the current
approved check, label and root. Missing or pending evidence cannot release
work. A retry needs a new native gate agent. These records share the harness
session directory's lifecycle and trust boundary; they contain the binding
and outcome, without command stdout/stderr.
The workflow starts this role after the approved upstream goal lands and
before downstream planning. A successful native check releases that blocker;
an unavailable or unsuccessful observation defers the dependent and its
transitive dependents, preserving the original gate and immediate blocker.
Independent work continues; an upstream implementation failure remains a
failure rather than a deferred publication branch. Each observation uses a
fresh native agent, with bounded native timer backoff between observations;
independent goals continue while a gate waits. The result includes a small
`grind-publication-resume/v1` manifest for precisely the deferred goals.
Per-goal observation epochs change gate prompts only on deferred branches.
The workflow replays whole earlier observation rounds unchanged before starting
the next round for deferred goals: native cache lookup stops globally after
the first new agent call, including calls on other parallel branches. This
ordering applies in sequential mode too. At most 64 resume generations are
accepted; an exhausted history stops explicitly and retains the deferred work.
Full-graph verification is ongoing. The router retains the
original approved arguments and actual native launch references in run facts
for same-session `/loop` resumption. Native resumption and scheduled handoff
are undergoing harness verification; cross-repository execution remains under
development.

Graph resumption requires Claude Code 2.1.306 or newer: the old 2.1.282 runtime
used a shared rolling cache chain whose keys changed when parallel cached
calls completed in a different order. The PreToolUse hook checks the latest
matching session-version record in a bounded tail of the harness transcript.
Missing metadata receives a bounded 310 ms native flush window because hook
groups can run before asynchronous transcript persistence finishes. A known
old version is refused immediately; absent metadata never grants admission.
An older, missing or unrecognized version refuses graph launch or resumption.
Native PostToolUse launch receipts also bind each cache to its originating
supported runtime, session, run ID and script path. A resume must also match the
completed native workflow snapshot: preserve every original argument and use
exactly its returned next epoch map. Missing snapshots, exhausted manifests or
model-invented epoch advances fail closed. A runtime upgrade does not
migrate an old cache; missing or incompatible provenance refuses resumption.
Keep the deferred manifest and launch references, report the unsupported
capability, and do not run Finish or restart completed goals. The check
uses the same harness-owned transcript trust boundary as native gate identity.

### Grind skills require explicit invocation

The leaves and roles exist for the workflow, and for a person testing one by
hand; a model must never pick them up from an ordinary prompt.

- **All grind skills**, including `/grind`, have
  `disable-model-invocation: true` for Claude and Codex's
  `allow_implicit_invocation: false` policy. A person can still invoke them
  directly. The router reads `grind-intake` and `grind-cron` as files next to
  its own directory instead of invoking them.
- **The agent types** ignore that frontmatter, so they're still listed to the
  model. clud's PreToolUse hook refuses direct `Agent` calls to the internal
  execution roles. `grind-orchestrator` is the read-only router exception.
  The workflow's `agent()` spawns don't go
  through the `Agent` tool, so the workflow is unaffected.
  `CLUD_ALLOW_GRIND_AGENTS=1` lifts the block for testing a role by hand.
- **Each execution agent carries its procedure.** A hidden skill can't be loaded with
  the `Skill` tool or `skills:` preload, so `claude_files.rs` writes each
  agent file with its leaf skill's body appended. The skill remains the
  single source. The standalone orchestrator instructions live in its agent
  definition; it has no duplicate leaf skill.

### Router questions

A workflow cannot ask questions while it runs, so the `/grind` skill asks
everything first:

- **Mode.** *Parallel*: each goal gets a git worktree; one editor at a time reads and
  write. *Sequential*: one goal at a time from `origin/<main>` in the local
  checkout, no worktrees or sister clones, so a heavy C++/Rust build cache is
  reused. *Cron*: the harness's `/loop`, one issue per tick, each tick a
  sequential run. Parallel Rust worktrees keep private Cargo targets if builds
  or tests may overlap. The measured, opt-in shared-target option for strictly
  sequential work is in [skill-system.md](skill-system.md#worktree-cargo-targets-1685).
- **Models** for the worker (with the opt-in staged pipeline: planner,
  editor, reviewer and integrator; the lander shares the integrator's).
  Chaperone watchers default to `haiku` and fixers to `opus`
  (`models.watcher`, `models.fixer`; `models.chaperone` is the fixer's
  legacy name). The default is the session's own model, whatever route
  resolved it; an unchanged default is omitted so the agent inherits it.
  `grind-run.js` maps `args.models` onto each `agent()`'s `model`. On a
  direct gateway route the launch is pinned (DD-077) and every
  `ANTHROPIC_DEFAULT_*` slot carries the pinned id, so a tier alias stays
  inside the pin; a full wire id passes straight to the gateway, outside
  it, because the direct route has no bridge to refuse it (#1810).
- **Local CI**: offered only when `bosn --version` succeeds and
  `.github/workflows/ci.yml` exists. Otherwise the router prints why
  ("bosn not installed; local CI replay skipped", or that `ci.yml` is
  missing) and CI is off. Local CI is bosn, never `act` or Docker directly:
  the question is not gated on `docker info`, and bosn is always latest,
  never pinned (see [ci.md](ci.md#local-validation-before-remote-ci) and its
  local CI budget: one full plan per change). The choice is local-only
  (bosn on this machine): remote CI always runs, and grind only adds testing (#1429).
  `block_bad_cmd_grind_caps.rs` refuses, for every grind role, a skip marker
  (`[skip ci]`, `[ci skip]`, `[no ci]`, `[skip actions]`, `[actions skip]`,
  `skip-checks: true`) in a commit, PR or merge message, `gh pr edit
  --remove-label` of a CI-lane label, and `gh workflow disable`; adding a
  lane label stays allowed.

These are part of the single up-front round described in
[Preflight and the single question round](#preflight-and-the-single-question-round).
The router records the answers (`mode`, `ci`, `scripts`, `preflight`,
`feature_merge`, `problem_reporting`, `tracks`, `meta`, and later `feature`)
in its **run facts** for the hook below, and removes them when the run ends.

**Run facts (#1337).** One JSON file per Claude Code session,
`~/.clud/tmp/grind/<session_id>.json`, never in the working tree. The
router gets the path from `clud grind-facts path` (it reads
`CLAUDE_CODE_SESSION_ID`, which Claude Code exports to shell commands) and
removes the file with `clud grind-facts clear`. The hook reads the file for
the `session_id` in each PreToolUse payload; a workflow agent's payload
carries its parent session's id (`tests/harness/test_grind_facts.py`), so
every agent resolves its own run. Two runs, in one repo or two, never share
or clobber facts, and one run finishing cannot change another's caps. A
session with no file, or with a file older than 72 hours (a crashed run the
session-temp sweep has not removed yet; every hook lookup and
`clud grind-facts path` refresh a live one, and `/grind-cron` asks for it
every tick), gets the strictest caps
(sequential, no CI), and the hook log says why
(`crates/clud-bin/src/grind_facts.rs`,
[DD-103](../DESIGN_DECISIONS.md#dd-103-grind-run-facts-are-keyed-by-session-id-and-live-under-cludtmpgrind)).

**Goals in several repositories (#1422).** The router starts one
`grind-run` per repository, concurrently, all under its one session id. The
facts file then holds `{"repos": [{"repo": "<abs checkout>", ...}, ...]}`,
and the hook selects the entry whose `repo` contains the calling agent's
working directory (the deepest when roots nest); `clud grind-facts task`
files a task under the entry containing its checkout. A directory in no
entry, or in two of equal depth, gets the strictest caps, never another
repository's `scripts`, CI or feature. Each entry's `meta` is that
repository's own tracker issue, and `grind-prework` may comment on any
entry's `meta`, since the hook's `cwd` need not lie in the lane's checkout
(#2468). One workflow per repository, rather
than one workflow over several, because `grind-run` holds one `repo`, one
`main`, one integrator semaphore and one repository's caps.

### Input routing

Issue [#1404](https://github.com/zackees/clud/issues/1404); the steps live
in [`grind-intake/SKILL.md`](../../crates/clud-bin/assets/skills/grind-intake/SKILL.md).
Every run works on a meta issue:

- **One issue.** The bundled `github/is_meta_issue.py` tool alone decides
  meta-ness. A meta issue's open children are the goals. A multi-part
  non-meta issue gets intake's one question, *Convert #N into a meta
  issue?* (*Convert to a meta issue* / *Abort*): convert creates the
  children first, then a meta issue that `Tracks #N`, and comments on the
  original (which stays open); *Abort* refuses with
  ``run `/do N` (or `clud do N`) instead`` and creates nothing. A
  single-change issue is wrapped in a one-child meta (`Tracks #N`, #N
  attached as its only sub-issue) and runs the normal bug stage (#2160).
- **Issue list.** A new meta issue tracks the given issues as sub-issues.
- **Prompt.** Split into deliverables, one child issue each, under a new meta.
- **Nothing.** Pick from the open issues, then route as a list.
- **Stops that create nothing.** A meta issue whose children are all closed
  (`Nothing to do`), a `gh` failure reported by the tool (never read as "not
  meta"), and a conversion that fails partway (the partial state is listed)
  all end the run before any question, the run facts or worktree.

**Tracks.** After the plan-only pass each child carries a track, `bug`
(lands on `<main>` in the bug stage) or `feature` (lands on the feature
branch), recorded in the run facts' `tracks`; see
[Bug stage, then feature stage](#bug-stage-then-feature-stage).

### Plan-only classification pass

Issue [#1406](https://github.com/zackees/clud/issues/1406). Before asking
anything about a meta issue, the router writes `{"phase": "plan"}` to
the run facts and starts `grind-run` with `planOnly: true, meta`. One
`grind-planner` classifies every child as a bug (`#N bug → main`) or a
feature (`#N feature → grind/meta-<T>-<group>`), names feature groups and
their independence, and returns without starting any other role. The hook
refuses the planner `git worktree add` and file writes in this phase.
The complexity threshold is
`grind-run.js::thresholdVerdict`: it picks `path: regroup` only for a confident
classification with every child placed, 8+ children, and at least 2
independent feature groups of 3+; otherwise it logs
`keeping #T as is: <reason>` and the meta issue is left untouched. A child
the planner leaves out is printed `#N unclassified` and counts as unplaced.
The router then rewrites the run facts without `phase` for the real run. The
`phase` marker in the run facts is the hook's only plan-only signal; the
`PLAN-ONLY` prompt text is for the planner, and the hook never reads it.

### Meta of metas and no overlap

Issue [#1412](https://github.com/zackees/clud/issues/1412). The commands
live in the router skill, section 2b
([`grind/SKILL.md`](../../crates/clud-bin/assets/skills/grind/SKILL.md));
this is the contract.

- **Regroup only after confirmation.** `path: regroup` is a proposal until
  the user confirms it in the question round.
- **Shape.** One sub-meta per feature group; bugs stay directly under the
  top meta. A single feature group gets no sub-meta.
- **User-made sub-metas** are reused in place: the old body is kept in
  `<details>Previous content</details>`, surplus groups get new sub-metas,
  and leftovers are rewritten as `no children after regrouping`.
- **Grind-made sub-metas** (marker `<!-- grind:v1 -->`)
  are kept and their children are not touched.
- **Moves** use `replace_parent`. The 8-level depth / 100-children guard
  fails the run before prework, not midway.
- **Undo.** Every change is recorded in the run facts' `undo`.
- **One feature group per run.** The rest go to `deferred_groups`.
- **No overlap.** An open feature PR under the same top meta makes the run
  bugs-only (`waiting_on_pr`, rule `rules.no_overlap`). "Under" means a PR
  into `<main>` whose `grind/meta-<X>-…` head names the top meta or one of
  its sub-metas, since a group's feature branch carries its sub-meta's
  number. A feature PR under a different top meta does not block.
- **Abandoned feature PRs.** A stalled or ended run leaves its feature PR
  open (#1819). The router marks a blocking PR *abandoned* when no goal
  landed on it and no run owning it (`clud grind-facts owner <pr>`) has
  made a tool call in 30 minutes; the hook refreshes a run's facts file on
  every lookup, so its age is that run's silence. The question round then
  offers to close it and run the feature stage. A live PR always blocks.
- `grind-run.js` enforces the deferral and the no-overlap rule, not just the
  router.
- **Closing the top meta.** The chosen group's feature PR carries
  `Closes #<sub-meta>` and its children, never the top meta: feature PRs
  merge in any order, so no single PR may close it. Bug children close
  through their own PRs. No grind role closes the top meta.

### Preflight and the single question round

Issue [#1407](https://github.com/zackees/clud/issues/1407); spec
[#1392](https://github.com/zackees/clud/issues/1392) §0 and §2.

- **Order.** Routing → planning pass → preflight → **one** question round
  (at most 2 `AskUserQuestion` calls of at most 4 questions each: repo and
  plan first, run policies second) → prework → run. Nothing is asked
  after prework starts.
- **Dirty repo.** Preflight inspects the checkout. The options are: stash
  as `grind-<run-id>`; commit to a local-only branch `wip/grind-<run-id>`;
  carry the changes into the feature worktree as the feature branch's first
  commit (offered only when a feature stage exists); or abort, which
  creates nothing. The run's own `.clud/grind/` files are excluded from the
  check, the stash and the WIP commit.
- **Recording.** The answers go into the run facts as `preflight` (what was
  stashed or branched), `feature_merge`, `problem_reporting` and `tracks`.
  Finish restores only what `preflight` recorded.
- **Enforcement.** `block_bad_cmd_grind_caps::tool_reason` denies
  `AskUserQuestion` to every `grind-*` subagent. The main-session router is
  bound by its skill text instead, pinned by
  `tests/harness/test_grind_upfront.py`.

The rationale is in
[DD-097](../DESIGN_DECISIONS.md#dd-097-the-grind-run-plans-before-it-asks-one-up-front-question-round-none-after-prework);
the preflight exclusion and carry are in
[DD-101](../DESIGN_DECISIONS.md#dd-101-grinds-preflight-never-touches-its-own-files-and-carry-becomes-the-feature-branchs-first-commit).

### Problem reporting

Issue [#1411](https://github.com/zackees/clud/issues/1411). The
`problem_reporting` answer is recorded as described in
[Preflight and the single question round](#preflight-and-the-single-question-round).

- **Returned, not filed.** Every role may return
  `problems: [{kind, summary, evidence, related_issue}]` alongside its
  result. Roles never file anything themselves.
- **Collected once.** `grind-run` collects the problems from every role and
  dedupes them by `kind` + `summary` + `related_issue`.
- **Only the router files.** It follows `problem_reporting`:
  - `issue`: one issue per problem, body carrying `Refs #<meta>` and the
    marker (no label)
    `<!-- grind:followup meta=<T> stage=<stage> feature-pr=<N> -->`. It is
    never attached as a sub-issue of the meta.
  - `comment`: one comment per problem on its `related_issue`, or on the
    meta issue when there is none.
- **Never blocking.** Follow-ups do not hold up closing the meta issue and
  are not counted by the no-overlap check.
- **Later pickup.** Intake and cron treat a follow-up (its body carries the
  `grind:followup` marker) from the bug stage as eligible at once; one from
  a feature stage becomes eligible only after that stage's feature PR has
  merged.
- **Filing failures.** A failed filing does not stop the run; the router
  lists each unfiled problem inline in its final report.

The rationale is in
[DD-098](../DESIGN_DECISIONS.md#dd-098-grind-follow-up-issues-are-never-sub-issues-of-the-meta).

### Prework and the plan comment

Issue [#1408](https://github.com/zackees/clud/issues/1408); spec
[#1392](https://github.com/zackees/clud/issues/1392) §0.

- **Role.** `grind-prework` is the first agent of the real run, after the
  question round and before any planner or editor. It does not plan; it
  records the plan the router assembled.
- **Local copy.** The router writes the full `grind-plan/v1` object to
  `.clud/grind/plan.json` and passes it to `grind-run` as `args.plan`, with
  the meta issue as `args.meta` (the top meta issue in a meta of metas).
  The run facts also carry `meta`, so the hook knows which issue prework may
  comment on. Finish deletes `plan.json`.
- **Public comment.** Prework posts the plan once on the meta issue, in a
  `~~~json` fenced block under `<!-- grind:v1 plan run=<run-id> -->`, piping
  the body as one single-quoted word:
  `printf '%s' '<body>' | gh issue comment <meta> --body-file -`. clud's
  command hook reads a backtick, `$(`, `<(` or `>(` as a substitution even
  inside quotes, so the workflow keeps backticks, single quotes, `$`, `<`
  and `>` out of the JSON (`\u` escapes). The
  comment is public on public repos, so local-only fields are dropped:
  `preflight` becomes `"handled"`, and the starting branch, stash name, WIP
  branch and local paths never appear. The local details stay in
  `plan.json`.
- **Never edited.** Nobody edits the plan comment, so no plan decision
  (goals, order, stages) can change mid-run. Every later agent is told its
  URL and reads it before starting. A rule the user adds while the run works
  does not touch the plan; it is a [mid-run directive](#mid-run-directives-2996).
- **Size.** GitHub caps a comment at 65,536 characters. Per-child entries stay
  one line; above about 60,000 characters the plan is split into numbered
  comments marked `part=k/N`, linked from the first. A part that would
  still reach the limit stops the run before prework posts anything.
- **Failure stops the run.** If prework cannot post, the workflow returns
  `stopped: 'prework'` before any other agent starts; the router reports
  that the plan was not posted and no work was done.
- **Status comment.** Results live in a separate comment,
  `<!-- grind:v1 status run=<run-id> -->`, one line per child. The router,
  not prework, posts it when the run starts and edits it
  (`gh api -X PATCH repos/<o>/<r>/issues/comments/<id>`) as results arrive
  and at Finish.
- **Caps.** Read-only git and `gh`, plus `gh issue comment` on the
  run facts' meta issue only, fed by `printf '%s' '<body>'`. No Write/Edit,
  builds or worktrees.

Why the body is shell-inert and piped from `printf`:
[DD-102](../DESIGN_DECISIONS.md#dd-102-the-grind-plan-comment-body-is-shell-inert-and-piped-from-printf).

### Bug stage, then feature stage

Issue [#1409](https://github.com/zackees/clud/issues/1409). The stage fields
are defined by the plan; see
[Prework and the plan comment](#prework-and-the-plan-comment).

- **One call per stage.** The feature branch must be cut from `<main>`
  *after* the bug stage has merged, and only the router may create it, so
  the router starts `grind-run` twice. The bug-stage call gets `plan`, the
  bug children and `base: <main>`; prework posts the plan there, and the
  result carries `plan_url`. An all-feature plan still makes this call, with
  no goals, so the plan is recorded before any branch exists. The router
  then sets up the feature branch and starts the feature-stage call with the
  feature children, `base: <feature branch>`, `plan_url` (prework is
  skipped), `feature`, `feature_merge`, `problem_reporting` and
  `stuck_bugs`.
- **Order.** Given goals from both stages in one call, `grind-run` still
  runs every bug-stage goal first and each feature stage after it, against
  that stage's `stage.base`.
- **Base.** A goal's base is its plan stage's `base`; `args.base` (default
  `<main>`) covers goals in no stage.
- **Ids.** Plan stages hold numbers, goals and planner output strings or
  `#N`; the workflow compares them after stripping `#` (`idKey`).
- **Stuck bug.** The rule is `block_dependents_only` (also when the plan
  omits `rules.stuck_bug`). When a bug does not merge, in this call or as
  listed in `stuck_bugs`, only the feature children that list it in
  `depends_on_bugs` are blocked, reported as `blocked: bug #N did not land`.
  Every other goal proceeds.
- **Caps.** While the bug stage runs, the run facts have no `feature`, so the
  lander merges bug PRs into `<main>` under the plain caps.

Why two calls:
[DD-100](../DESIGN_DECISIONS.md#dd-100-the-grind-router-starts-grind-run-once-per-stage).

### Feature-branch mode

Issue [#1410](https://github.com/zackees/clud/issues/1410); spec
[#1392](https://github.com/zackees/clud/issues/1392) §6. Used for
feature-stage children of a meta issue; issue safety is in
[#1393](https://github.com/zackees/clud/issues/1393).

- **Setup.** After the bug-stage call returns and before the feature-stage
  call, the router creates `grind/meta-<M>-<run-id>` from the updated
  `origin/<main>` in the worktree
  `.clud/grind/worktrees/feature` and pushes it. `<M>` is the feature meta:
  the meta issue, or the chosen group's sub-meta in a meta of metas. It
  opens the **draft feature PR** into `<main>` (body `Closes #<M>`, plus
  `Closes #<original>` for a converted issue) and passes
  `feature: {branch, worktree, pr}` and `feature_merge` to the workflow and
  the run facts. The user's checkout is not touched after preflight.
- **Bug fixes reach the branch.** The branch is cut after the bug stage
  has merged, so it already contains those fixes. Anything that lands on
  `<main>` later is merged into it by the next feature-stage integrator (see
  *Merge commit, main merged in* below), never rebased.
- **Goals.** Each goal PR's base is the feature branch, so it still gets CI
  and a review trail. The integrator rebases the goal onto the feature
  branch, writes `Refs #N`, and never edits the feature PR. The lander
  merges the goal PR into the feature branch with `--admin --merge` (never
  `--delete-branch`), and only then adds `Closes #N` to the feature PR's
  body (keeping `Closes #<M>` and every other line), so a goal that never
  lands is never closed by the feature merge. Parallel goal worktrees branch
  from the feature branch; sequential goals run inside the feature worktree.
- **Merge policy** (`feature_merge`, asked up front):
  - `auto`: once CI is green the lander marks the PR ready and runs
    `gh pr merge --merge`, never `--admin`, so branch protection and required
    reviews still apply. The workflow starts the lander only when every
    non-gated feature goal landed on the feature branch and at least one did
    (#3332); the lander also confirms `gh pr diff <fpr> --name-only` is not
    empty first. Otherwise the PR stays a draft and the note names the goals
    that did not land: a feature PR queued early holds an empty branch, and
    GitHub then refuses every goal-PR merge into it ("protected head branch
    of a queued pull request").
  - `later`: at Finish, when every feature goal landed, the router marks
    the PR ready (`gh pr ready`) and leaves it open for the user; if a goal
    did not land it stays a draft. Nobody merges it: the hook refuses the
    lander `gh pr ready` and the merge, and the router the merge.
  - `comment`: the router posts the result on the meta issue and keeps the
    PR a draft.
- **Merge commit, main merged in.** The feature PR lands as a merge commit.
  If `<main>` moves during the run, `<main>` is merged into the feature
  branch, never rebased, so goal SHAs already merged there stay unchanged.
- **Caps.** `block_bad_cmd_grind_caps.rs` refuses `gh pr merge --admin` on
  the feature PR, requires its merge to name `--merge`, lets the lander
  merge it into `<main>` only under `feature_merge: auto`, and refuses
  deleting a `grind/*` branch (including `gh api -X DELETE …/git/refs/heads/grind/*`)
  while its feature PR is open. In feature mode the lander may also
  comment on an issue (the landing marker), edit only the feature PR's
  body, and `gh run rerun`. It never creates, applies or removes a label
  (#1958).
- **Router caps.** The main session has no agent type, so while the session's run
  facts record a `feature`, the hook applies router caps to any caller that is
  not a grind role: exactly one `git worktree add` (the feature worktree),
  no issue close (`gh issue close` or `gh api … -f state=closed`), no merge
  of the feature PR, and no deletion of a `grind/*` branch. These key on the
  caller's own session, so another session's run never caps it; a crashed
  run's facts keep them on for that session until `clud grind-facts clear`
  (the denial says so) or the 72-hour staleness cutoff.
  Finish removes the run facts last, so cleanup stays guarded.

The rationale is in
[DD-095](../DESIGN_DECISIONS.md#dd-095-the-grind-feature-lands-as-a-merge-commit-and-main-is-merged-into-the-feature-branch-rather-than-rebased).

### Never losing issues in feature mode

Issue [#1393](https://github.com/zackees/clud/issues/1393).

- **Single closer.** Goal PRs into the feature branch say `Refs #N`, never a
  closing keyword. Only the feature PR carries `Closes #N` for each landed
  child plus `Closes #<meta>`, so GitHub closes an issue exactly when its fix
  merges into `<main>`. No role runs `gh issue close` on a feature child.
- **Marker, no label.** When a goal merges into the feature branch the lander
  posts one marker comment and adds the issue's `Closes #N` line to the
  feature PR:
  `<!-- grind:v1 feature-pr=#<N> branch=<feature> goal-pr=#<G> run=<run-id> -->`.
  Grind leaves no labels in the target repo (#1958): the feature PR's
  `Closes` lines make pending issues findable and the last marker names the
  feature PR. Intake and triage skip issues an open feature PR closes.
- **Reconcile.** `clud grind reconcile` (`grind_reconcile.rs`) runs at the
  start of every `/grind` run and every `/grind-cron` tick. For each issue a
  `grind/meta-*` PR's body closes whose last marker has no later
  `<!-- grind:reconcile resolved … -->` tag it reads the marker, the feature PR, and (for a closed issue) the
  GraphQL `ClosedEvent.closer`:

  | Feature PR | Issue | Action |
  |---|---|---|
  | merged into `<main>` | open | close citing the feature PR; resolve |
  | merged into `<main>` | closed | resolve |
  | closed unmerged | any | reopen if closed; resolve; comment citing `refs/pull/<N>/head` |
  | open, or merged elsewhere | closed by hand, by an unmerged PR, by a PR into a non-default base, or by a commit not on `<main>` | reopen with a comment naming the closer |
  | open, or merged elsewhere | closed by a PR merged into `<main>` or a commit on `<main>` | none |
  | open and stale (14 days idle, conflicting, or branch gone) | any | report stale; comment on the meta issue once per staleness window (a hidden `<!-- grind:reconcile … -->` tag suppresses repeats) |
  | open, not stale | any | report it (draft, ready, or waiting for review) |

  It also reopens an untracked sub-issue of a feature meta that was closed
  by hand mid-run, and closes the top meta issue of a meta of metas once
  every child is closed (follow-ups never count). Actions are applied in
  order and a pass stops at the first failure; the `resolved` tag is posted
  last, so a failed close leaves the issue tracked for the next pass.

- **Reachable commits.** A commit closer counts as landed only when
  `compare/<main>...<oid>` reports `behind` or `identical`, i.e. the commit is
  reachable from `<main>`.
- **Branches.** `grind/*` branches are not deleted while their feature PR is
  open (see the caps above and the `/clud-git` playbook), so an unmerged
  feature's commits stay reachable.

Reconcile is idempotent: a healthy open issue yields no action. It is covered
by unit tests in `grind_reconcile.rs` and by
`tests/harness/test_grind_reconcile.py`.

**Reconcile is not a launch, so it carries no harness requirement (#1803).**
It parses as `clud grind reconcile` — i.e. `Command::Grind` — but it reads
GitHub through `gh` and exits with its own status: no harness is spawned, no
`/loop` is seeded, and the `/grind` router skill never loads. The Claude
harness requirement in [`grind_launch_error`](../../crates/clud-bin/src/command/builder.rs)
therefore applies only to the interactive launch, and keys its exemption on
the same `args::is_reconcile` predicate `main.rs` dispatches on, so the gate
and the dispatch cannot drift apart. Before #1803 the gate read the *resolved*
harness — which comes from the saved global preference in
`~/.clud/settings.json` — so a user whose saved default named a non-Claude
harness was refused from inside a session that really was Claude. Its
siblings (`grind-facts`, `grind-scripts`, `clud tool run`) were unaffected
because `dispatch_fast_path_command` handles them before any backend is
resolved, which is how the `grind` family came to disagree with itself.

The rationale is in
[DD-096](../DESIGN_DECISIONS.md#dd-096-the-feature-pr-is-the-single-closer-of-grind-issues-and-clud-grind-reconcile-reopens-early-closes).

### Repository lint/test scripts

Issue [#1336](https://github.com/zackees/clud/issues/1336).

- **Detection.** The router carries a `` !`clud grind-scripts` `` line
  (`command/grind_scripts.rs`), so Claude Code renders the detected facts into
  the skill before the model sees it. The candidates are `lint`, `lint.sh`,
  `lint.bat`, `lint.ps1` and the matching `test*`. On Windows the `.bat` /
  `.ps1` form wins, with the extensionless or `.sh` script (via Git Bash) as a
  fallback. Elsewhere only the extensionless or `.sh` form counts, so a lone
  `test.bat` on Linux means nothing was detected. If a script isn't
  executable, it runs through its interpreter: `bash ./lint`,
  `cmd /c lint.bat`, `pwsh -File lint.ps1`.
- **Modes, by reading only.** For each script the output lists the files to
  read: the script and whatever it delegates to (`python -m ci.test` means
  `ci/test.py`; `bash ci/x.sh` means `ci/x.sh`). The router reads them and
  offers at most four user-facing modes, such as `--integration`, each with a
  short description. It ignores flags the script passes to its own tools
  (`uv`, `cargo`, `pip`, `pytest`). It never runs a script to find its modes,
  because a script that ignores `--help` would start the whole suite.
- **One question per run**, asked only when something was detected: lint and
  test, lint and test with each mode found, lint only, test only, or neither
  (use the planner's verify commands). If nothing was detected, there's no
  question.
- **Recording.** The answer goes into the run facts as `scripts`,
  for example `{"lint": "bash ./lint", "test": "bash ./test --integration"}`,
  and reaches the workflow as `args.scripts`. `{}` means neither.
- **Integrator.** Before **every** push it runs the goal's focused RED → GREEN
  test, then the lint script, then the multi-platform lint gate. A failure
  loops inside the integrator (fix, re-run), because nothing has been pushed
  yet. When scripts are chosen, the planner supplies only the focused test.
  A chosen `test` script runs **before every push** too, by the worker, the
  integrator and a fixing chaperone (#2873, superseding DD-205's lint-only
  gate): a local iteration costs minutes, a red PR in a merge queue an hour.
  Suites the run did not choose stay with required CI.
- **No integrator stashes (#2451 item 6).** The integrator never mutates the
  shared stash stack; only `git stash list` is allowed. Sequential integration
  records its starting HEAD, creates the goal branch there, commits the worker
  edits, then fetches and uses `git rebase --onto origin/<base> <starting-head>
  <branch>` to transplant only this goal's commits. The prior goal can still
  be awaiting merge; its commits must not enter this PR. Lint formatting needed by the goal is
  committed by named path. Unrelated formatting may be discarded with
  `git restore -- <explicit paths>` only for paths clean before lint whose
  diff is proven to come solely from that lint run. Pre-existing/carried
  edits are preserved; uncertain attribution stops integration and reports
  the paths. Resolve formatting before a push or the next goal. This removes
  lint-noise stashes rather than adding per-goal stash tracking. Only the
  router owns preflight/carry stash restoration at Finish; unrelated stashes
  must never be popped or dropped.
- **Long scripts.** Anything that may run past the Bash tool's 600-second
  limit runs in the background, and the integrator waits for its exit code.
  Never pipe a script through `tail`, which hides its exit status (#1331).
- **Main already red.** If lint already fails on `origin/main`, the
  integrator fixes that too. The fix goes in its own commit ahead of the
  goal's commit, in the same PR, titled like
  `fix: pre-existing lint failure on main`.
- **Caps.** The integrator's shell is a denylist, so the scripts run.
  `grind-editor` and `grind-reviewer` are denied them like any other build,
  lint or test command.
- **Checks are never editor tasks (#1397).** Every planned task writes at
  least one file. `grind-run.js::routeCheckTasks` moves a file-less task
  (for example "verify build and tests") into the integrator's verify
  commands, and a plan left with no file-writing tasks ends the goal
  unmerged instead of running an empty review.

The rationale is in
[DD-091](../DESIGN_DECISIONS.md#dd-091-grind-gets-repo-linttest-scripts-from-a-clud-subcommand-asked-once-per-run).

- **Failures are read, not retried (#1425).** After a failed lint or test
  run the integrator reads the failing tests first. It reruns unchanged only
  for a known infrastructure error, at most twice; the same test failing on
  two consecutive runs is real (fix it, or show it also fails on untouched
  `origin/<main>`). It waits on a background run by its exit, not in fixed
  sleep blocks. The caps hook refuses the integrator a shell loop
  (`for`/`while`/`until`) that runs a lint/test script.

### Review gate, parking and dependents (#1424)

- **"Not yet run" never rejects.** The reviewer cannot run anything, so it
  approves on reading and lists the checks it wants under `must_verify`.
  `grind-run.js` appends them to the goal's verify commands, so the first
  integration and every fix round run them. A rejection whose summary only
  says nothing has been run (`NOT_RUN` in the workflow) is overridden; the
  integrator is told so and must still refuse to push a real defect.
- **Parking.** Sequential goals share one checkout. A goal that wrote files
  and ends unmerged with nothing pushed (rejected, blocked, or its
  integration failed) gets one more integrator call, under the build lock,
  with a `PARK goal` prompt: it commits the goal's paths to a local
  `wip/grind-<goal>` branch, never the preflight's pre-run state, and
  returns the checkout to a detached `origin/<base>`. If the checkout is
  still dirty afterwards, every later goal in the run is blocked. Finish
  keeps and reports park branches.
- **Detached HEAD (#1382).** Parking leaves the shared checkout detached on
  `origin/<base>` between goals, so preflight treats a detached start as a
  fault: reachable from `origin/<main>` means `git switch <main>` and
  fast-forward; otherwise the run stops and reports the commits that exist
  only there. Finish returns with `git switch <branch>`, never
  `git checkout origin/<main>`, and lists `grind/*` and `wip/grind-*`
  branches not merged into `origin/<main>`.
- **Dependents.** `depends_on` is known only after planning, so a goal
  whose dependency already settled unmerged stops right after its plan,
  before the editor writes, with `blocked: dependency X was rejected` (or
  `did not land`, `is blocked`). In parallel mode a dependency that is still
  running is awaited before integration, as before.

### Coordinator workflow (sequential mode, #2873)

Sequential mode runs `workflows/grind-coord.js`, tailored per run by the
router ([DD-237](../DESIGN_DECISIONS.md#dd-237-sequential-grind-is-a-coordinator-over-one-central-checkout-and-its-tailored-workflow-is-linted-by-simulation)).
The router steps are in the `/grind` skill, section 4c.

```
triage (orchestrator) ─ questions ─ detect_gate ─ tailor coord.js ─ lint_workflow (static + simulated) ─ LLM review ─ launch by scriptPath
coordinator loop (one central agent at a time):
  dirty checkout? → cleanup:<n>
  chaperone reports → merged | left_in_queue | stuck | base_red | needs_fix → fixQueue | waiting/queued → watch again (bounded)
  fixQueue → fixup:<task>#k in the central checkout, then chaperone:<task>#n on the new head
  ready task and in-flight < maxInFlight → work:<task> (critical path first), then chaperone:<task>#1
  otherwise wait for the next chaperone report
```

| Label | Agent type | Model | Does |
|---|---|---|---|
| `work:<task>` | `grind-worker` | session (or `policy.workerModel`) | dedup, RED → GREEN, local gate, push, return the checkout clean on `<base>` |
| `fixup:<task>#k` | `grind-worker` | session | fix the reported problem on the PR branch in the central checkout, gate, push with a lease |
| `cleanup:<n>` | `grind-worker` | sonnet | park stray work on a branch, return the checkout to `origin/<base>` |
| `chaperone:<task>#n` | `grind-chaperone` | sonnet/haiku | foreground wait, enqueue or pinned merge, report a verdict; never edits |
| `feature-pr` | `grind-worker` | session | long-horizon only: open or update the feature PR into `<main>` |

**Invariants**, which `clud tool run grind/lint_workflow.py` checks on every
scenario's trace:

| Rule | Invariant |
|---|---|
| GS102 | one central agent at a time; no two builds share the checkout |
| GS103 | no `work:` starts while `maxInFlight` PRs are pushed and unsettled |
| GS104 | a reported problem is fixed before any new task; a stale report (old head, or a problem already fixed on this head) is never fixed again |
| GS105 | after a central agent returns `checkout_clean: false`, the next central agent is a cleanup |
| GS106 | watches, fixups and total agents stay within the policy's bounds (the watcher-storm detector) |
| GS107 | roles and models: chaperones run as `grind-chaperone` on sonnet or haiku and forbid `run_in_background`; central work runs as `grind-worker`, never on haiku |
| GS108 | a task starts only after its `after` tasks merged (an open covering PR is not merged); human-gated tasks never start |
| GS109 | every pushed head gets a chaperone |
| GS112 | a task is worked once: a PR left in the queue is never re-marked unstarted |
| GS113 | a problem already fixed on a head is never fixed again on that head |
| GS100/GS110/GS111 | the run completes, reports every task, and never waits with no agent running (deadlock) |
| GW001–GW005 | static: one pure `meta`, no `Date.now`/`Math.random`, no worktree isolation, known agent types, no nested `workflow()` |

Scenarios: `lint_workflow.py --list-scenarios`. `tests/test_grind_coord_2873.py`
runs the template through all of them, and has a one-line mutation of the
template for every rule except GS100 and GS101 (GS101 shares its mutant
with GW003).

**Label contract.** The linter reads the trace by label, so a tailored copy
keeps `work:<task>`, `fixup:<task>#<k>`, `cleanup:<n>`,
`chaperone:<task>#<n>` and `feature-pr`, and every chaperone prompt names its
head as `expected head <sha>.` (GS109 reads it). Workers return
`checkout_clean`; a `covered` worker returns `covered_state` (`merged` or
`open`). An agent call that fails returns null: its task fails or its PR is
reported stuck, and the checkout counts as dirty. After `maxCleanups`
failed cleanups the coordinator halts central work, lets the chaperones
drain and still returns its result with a `checkout` problem.

**Base branch.** `<main>` for bug work. A long-horizon plan passes
`feature: {branch}`. Tasks branch from and target it, every central agent
returns the checkout to it (`switch --discard-changes`, `fetch`,
`merge --ff-only`), and the final `feature-pr` agent merges `origin/<main>`
into it when that is clean, then opens or updates the PR into `<main>`.

**Gate & PR stacking** (`grind/detect_gate.py`, #3163, [DD-248](../DESIGN_DECISIONS.md#dd-248-grind-batches-compatible-work-into-configurable-pr-stacks-with-a-universal-combined-tip-receipt-and-zero-admin-merges)).
`detect_gate.py` runs in preflight (before the question round) and reports
`gate`, `land`, `attestation` (`enforcing` | `shadow` | `none`, `fast_path_pr`,
`binding`, `./push` flags), `ci_surface` (`pr_workflows`,
`draft_guarded_pr_workflows`, `merge_group_workflows`,
`unfiltered_push_workflows`), and `stacking` (`recommended`, `default_size`,
`holding_mode`: `draft_pr` | `branch_only` | `local_branch`). The single
`/grind` skill asks **PR stacking** (`Up to 5 at a time`, `Up to 10 at a
time`, `Just 1 at a time`, or custom `<= 20`) inside its 2×4 question round
(collapsing `Local CI` + `Scripts` into **Local gate**). `grind-coord.js`
handles `stackSize === 1` (1 PR per goal) and `stackSize > 1` (holding bay
`draft:` → `assemble:` / tail-of-1 `promote:` → `chaperone:` → `fixup:` /
`eject:` → post-merge `close-drafts:`) with the same `grind-worker` and
`grind-chaperone` roles (zero new skills, agents, or workflows). Every
`assemble:`/`fixup:`/`eject:` must return a passing SHA-bound combined-tip
verification receipt (plus `prooft` attestation when `enforcing`) before any
chaperone starts. `--admin` merge is banned universally across all grind
roles (resolving DD-241), and `clud grind reconcile` tracks both
`grind/meta-*` (feature PRs) and `grind/stack-*` (stacked rollups, with a
zero-spam marker-less happy path and `#11+` closer cleanup).

**Gate order** (`grind/detect_gate.py`; this section owns the order). `./push`
first: it proves the attested lanes and pushes, so hosted CI can reduce the
proven work. Then a Rust workspace: `soldr lint --host-only` and the
workspace tests on the host (`SOLDR_PORCELAIN=1 soldr cargo test
--workspace`); cross-target lanes stay in hosted CI. Then
`./lint`/`./test`.
`land` is `merge_queue` or `merge` from the base branch's rules. The
chaperone's `pr_merge.py` call is the same either way.

### The worker pipeline: one worker per goal, stacked dependents (#2873)

The default `pipeline: "worker"`
([DD-236](../DESIGN_DECISIONS.md#dd-236-grind-is-one-worker-per-goal-stacked-dependents-and-a-haiku-watcher-escalating-to-an-opus-fixer)).
A real run on a C++ repository with a 30-90 minute merge queue showed each
goal written in about five minutes while the run idled for hours: dependents
waited for their blocker to merge, goals ran in the graph's listed order, and
each goal crossed five agents. The shape:

```
producer (critical-path order, one worker building at a time; `workers` in parallel mode)
  grind-worker: dedup → plan → edit (RED → GREEN) → self-review → lint + test scripts → push   (never waits on CI)
    └⇒ chaperone chain per PR, unlocked:
         haiku WATCH: checks → pinned enqueue → queue; stacked: checks only, verdict green
         problem ⇒ opus FIXUP in the pool → WATCH again          (journal: watcher -> fixer -> watcher)
         stacked: parent merged ⇒ parent_merged_needs_rebase ⇒ FIXUP `git rebase --onto origin/<base> <parent head>` ⇒ WATCH enqueues
```

- **One worker per goal.** `grind-worker` owns dedup preflight, planning,
  editing, self-review, local CI and the push in one context, then returns
  `{status, pr_url, branch, head_sha, base_sha, local_ci, handoff}`;
  `covered` and `no_change` end the goal without a PR, and a `failed` worker
  that wrote files is parked like a staged goal (#1424). Its agent file is its
  preamble plus the appended `/grind-integrate` procedure from the commit on.
  The planner/editor/reviewer/integrator chain below remains as
  `pipeline: "staged"`, run-wide or per goal (`goals[].pipeline`) for a risky
  goal that should get a separate reviewer.
- **Local CI is the push gate.** The worker runs the goal's focused test, the
  run's lint **and test** scripts and the multi-platform lint gate before every
  push; so does every fixer.
- **Pushed gate, not merged gate.** Each goal has two promises: `pushed[goal]`
  (settles with its result at push, or `null`) and `landed[goal]` (at merge).
  A `merged` blocker's `edge` decides which one a dependent waits on:
  `file_overlap` (the default) and `semantic` wait on `pushed` and **stack**;
  `merge` waits on `landed`, as before. Publication conditions (`released`,
  `tag`, `published`) are unchanged. The staged pipeline keeps the merge wait.
- **Stacking.** A stacked worker branches from the parent's pushed branch,
  records the parent head it was cut from as `base_sha` (verbatim from
  `git rev-parse HEAD`), and opens its PR
  against `<base>` saying "Stacked on #P: merge after it". A `semantic`
  dependent also reads the parent's diff. A goal stacks on one parent: a
  blocker already inside another blocker's branch is dropped (transitive
  reduction), and any further parent is waited on as a `merge` edge. A
  `file_overlap` parent that pushed no PR leaves nothing to conflict with, so
  the dependent branches from `<base>` and says so; a `semantic` one blocks it.
- **The child registry and `parent_merged_needs_rebase`.** Every chain is
  registered by goal (`CHAIN_OF`). A stacked chain watches its own checks
  without enqueuing (verdict `green`; red checks still go to a fixer and are
  pushed to the stacked branch), then waits on the parent's `landed`. The
  parent's merge is the `parent_merged_needs_rebase` event: a fixer runs
  `git rebase --onto origin/<base> <base_sha>` (falling back to the parent's
  final head), verifies, force-pushes with lease, and the chain continues as
  an ordinary PR whose next watch enqueues it. A parent that ends unmerged is
  `parent_failed`: the fixer drops the parent's commits only when the change
  stands alone, else the goal is `stuck`. A parent still queued at Finish
  leaves the child `stacked`, with the exact rebase command in its note.
- **SHAs come from structured results, verbatim (#3334).** A model that
  retypes a short SHA as a full one invents a commit. The cut passed to the
  fixer is the parent's recorded `head_sha` (a full SHA), else the worker's
  own full `base_sha`; a worker SHA that disagrees with the record or is not
  a full SHA is journaled and ignored. The fixer verifies the cut with
  `git cat-file -e <sha>^{commit}` and `git merge-base --is-ancestor <sha>
  HEAD` before `rebase --onto`, copies any replacement from `gh pr view
  --json headRefOid` output, and fails closed (`pushed=false`) when nothing
  verifies.
- **A draft goal PR is not stuck (#3331).** A repository whose `./push` opens
  drafts leaves goal PRs as drafts, and GitHub refuses to merge one. The
  WATCH enqueues with `github/pr_merge.py --ready`, which readies the open
  PR at the pinned head first; in a feature stage it runs `gh pr ready` on
  its goal PR before `gh pr merge`. A watch that still stops on "still a
  draft" is watched again with the ready step (at most twice) instead of
  ending `stuck`, so stacked dependents are not failed with it.
- **Critical-path order.** The approved graph is scheduled in a topological
  order that, among ready goals, puts one waiting for a merge or publication
  last, then the head of the longest remaining chain, then the listed order.
  A stacked chain is therefore produced back to back and never queues behind
  a merge wait.
- **Human gates.** A graph goal with `gate: "human"` (and an optional
  `gate_reason`), or a router goal with `gate: "human"`, is never planned or
  scheduled; it and every goal that needs it are reported
  `{status: "waiting", gate: "human"}`. Classification (`planOnly`) still
  places it.
- **Actionable validation.** A blocker naming no goal of the graph
  (`"maintainer decision"`, `"all"`), an unknown `checkout`, `gate` or
  `edge` is rejected before any agent with the allowed values and the fix
  (for example: mark the goal `gate: "human"`).

### Integration order: one editor, one integrator, N chaperones

This is the opt-in `pipeline: "staged"`; its chaperones are the same chains
as above.

The shape ([DD-205](../DESIGN_DECISIONS.md#dd-205-grind-is-one-editor-one-integrator-and-n-chaperones)),
in `grind-run.js`:

```
plan (up to maxAgents) → editor (1) → review (up to maxAgents) → integrator (1) → push
                                                                                   └⇒ chaperone per PR, unlocked
                                                                                        checks → enqueue → queue
                                                                                        exception → fixup pool (fixupPool, 2)
```

- **One editor.** One `grind-editor` agent at a time across the run, holding
  every task of its goal. It cannot build. Planners and reviewers run at most
  `maxAgents` (4) at a time.
- **One integrator, ending at push.** Exactly one at a time. Its gate is the
  planner's focused test, `must_verify`, the run's lint script and the
  **multi-platform lint gate**: in a Rust workspace declaring
  `[workspace.metadata.soldr].targets`, Clippy and Dylint for each declared
  target through soldr. Full test suites are left to required CI, and no role
  runs the `test` script. It then pushes, opens the PR and returns with
  `head_sha` and a compact `handoff`, so nothing queues behind CI.
  **Local CI is bosn** (#2432): when the run's Local CI answer is on, it may run
  `bosn ci run|show|report|logs|cancel|runners` and `clud ci`, its own run only;
  the hook refuses other `bosn` verbs, `pkill`/`pgrep`/`killall` aimed at bosn,
  direct `act`, and `docker`/`podman`. GitHub CI on the PR is the CI of record.
- **Dependencies.** The planner declares `depends_on`. An isolated goal rebases
  onto `origin/<base>` (`<main>` in the bug stage, the feature branch in the
  feature stage). A dependent's integration waits on `landed[dep]`, which its
  dependency's chaperone settles, then rebases onto the new `origin/<base>`.
- **Dedup preflight (#2467).** The planner first searches open and merged PRs
  for `Closes #N` (and `#N` titles, `*/N-*` branches). A covered goal returns
  `covered_by` and is skipped and reported `covered by #PR`.
- **Chaperone.** At push the workflow starts one chain per PR, holding no lock;
  the next goal starts immediately. WATCH (`chaperone:<goal>#<n>`): wait for
  required checks (`pr_merge_watch --no-merge-wait`), enqueue pinned to the head
  (`github/pr_merge.py --match-head-commit`), then one bounded
  `--until merged --timeout <queueWatchSeconds, 540>`. A verdict of `queued` is
  watched again without re-enqueueing, up to 3 times. Every waiter runs in the
  foreground under the 600 s Bash cap (so `queueWatchSeconds` is at most 540):
  a Workflow subagent never receives a background completion notification, and
  a backgrounded waiter used to end the chaperone's turn unenqueued (#2732). Verdicts: `merged`,
  `queued`, `needs_fix`, `needs_fixup`, `stuck`, `base_red`, `tool_misuse`.
- **A feature-stage goal PR has no queue.** Its chaperone waits for checks,
  merges into the feature branch with `--admin --merge`, and records the landing
  (marker comment, `Closes #N` on the feature PR), per
  [never losing issues](#never-losing-issues-in-feature-mode). The final feature
  PR stays with `grind-lander`, the only thing it does in a run.
- **Fixups, by the chaperone itself.** `needs_fix` (red check or new review before
  the queue) spends one of `maxFixRounds` (10); `needs_fixup` (ejection or conflict)
  one of `queueFixups` (2). Past either: `stuck`. A tool mistake spends
  neither (`agentErrors`, 3). **Red-base breaker:** a failing required job that
  also fails on the base's latest `push`/`merge_group` run is `base_red`: no
  fixup, no rerun; the goal is reported `base-red`.
- **The fixup pool.** `fixupPool` (default 2, 1 to 8) numbered worktrees,
  `~/.clud/worktrees/<repo>-wt-grind-fixup-<n>`; at most that many fixups build at
  once, and others wait for a slot, not for the integrator. The most recently
  freed slot goes first, because its `target/` is warmest. A slot is created
  detached on first use. **Recycling:** fetch the PR branch and base, `git switch
  --detach --discard-changes origin/<branch>`, `git clean -fd`: ignored build
  caches survive (`-x` and `reset --hard` are refused). It pushes `HEAD` to the
  branch with `--force-with-lease=<branch>:<head>`, detached, so it never collides
  with the goal's own checkout. **Cleanup:** at Finish one `chaperone-cleanup`
  agent removes the used slots. A failed cleanup is logged; the daemon's worktree
  reclaim is the backstop. A slot the daemon reclaimed mid-run is re-added by
  step 1 of the next fixup. A run with no exception creates no worktree.
- **Handoff and context.** A chaperone chain runs two models (#2873): each
  WATCH runs `haiku` (`models.watcher`) and only detects and does the
  mechanical enqueue; each FIXUP runs `opus` (`models.fixer`, legacy
  `models.chaperone`). Both start from an **empty context**. Workflow `agent()`
  documents no forked-history option, and the `Agent` tool's `fork` type
  would need a parent conversation and drop the capped role, so a true fork is
  unavailable. Instead each chaperone prompt starts with a handoff built from, in
  order: the integrator's `handoff` (else its push summary), the context
  pack, the planned tasks, the reviewer's summary and the goal context.
- **Finish** awaits every chain. A still-queued PR gets one final bounded wait
  (`chaperone:<goal>#final`), then is reported `queued`, not a failure.
- **Dependents of a handed-off goal:** `landed[goal]` settles `true` on MERGED and
  `false` on any terminal failure, or once a PR is still queued after its bounded
  watches, so a dependent is blocked, never deadlocked behind Finish.
- `pr_merge_watch` exits `0` green, `1` failed, `2` new review, `3` closed,
  `4` timeout, `5` approval required (fork `action_required`; report, no
  retry), `6` never reported (required check never ran; blocked), `7` stale
  (older than 14 days; re-run once), `8` no checks (no workflows, a
  `[skip ci]` marker, or nothing registered within the grace period; the
  chaperone merges only when the base branch has no workflows and
  `mergeStateStatus` is `CLEAN`, and otherwise returns `needs_fix`, never
  `merged`, #1429), `9` conflict (back to the chaperone's fixup),
  `10` GitHub unreachable (never reported as closed), `11` queued too long
  (opt-in `--max-queued`). A `clud tool run` resumable watchdog stop exits
  `124` with `status: in-progress`; the chaperone watches again and never merges
  on that code. A chaperone passes `--timeout 540`, below its
  600 s tool cap, so the watch always exits on its own; a watch never cancels
  runs on a head SHA it did not start on (#1418). Where CodeRabbit is
  active, green waits for its review of the head (`--coderabbit-wait`,
  default 900 s, measured from the `CodeRabbit` status's creation so
  re-watches share it); a watch whose `--timeout` ends first exits `4` and
  the chaperone watches again, and a review that finishes mid-wait gets one
  more poll so its threads exit `2`. A suppressed repo
  (`reviews.auto_review.enabled: false`) or one without CodeRabbit goes green
  at once; an active one that posts no status within 180 s reads
  `coderabbit=absent`. `--coderabbit-wait 0` opts out for a head validated
  by the local bosn gate (#1332). It judges each check by the newest run of
  its workflow, so a superseded cancelled run is not a failure; the full rule
  lives in the watcher's docstring
  (`crates/clud-bin/assets/tools/github/pr_merge_watch.py`).

### Role caps

| Role | Tools (`tools:` frontmatter) | Shell (hook) |
|---|---|---|
| `grind-orchestrator` | Read, Grep, Glob, Bash | AST-validated read-only inspection; no fetch, edits, builds or checkouts |
| `grind-gate` | Bash | exactly one assigned read-only Bash check, bound to native agent identity and approved run facts; readiness requires its successful native outcome |
| `grind-planner` | Read, Grep, Glob, Bash, WebSearch, WebFetch, Skill | read-only git and `gh`; `git worktree add` in parallel mode only, never in the plan-only phase (the hook also refuses it Write/Edit); `clud grind-facts task` to record each task's files |
| `grind-prework` | Bash, Read, Grep, Glob | read-only git and `gh`; `gh issue comment` on the run facts' meta issue only, fed by `printf '%s' '<body>'`; no edits, worktrees or builds |
| `grind-editor` | Read, Edit, Write, Grep, Glob, Bash, WebSearch, WebFetch, Skill | read-only `gh`, `rg --no-config` (`--no-config` first) and `git grep` (no helper-executing options); `safe-rm` on literal paths inside its task's directories ([rm-tools.md](rm-tools.md#location-policy)) |
| `grind-reviewer` | same as editor | same as editor |
| `grind-integrator` | Read, Edit, Write, Grep, Glob, Bash, WebSearch, WebFetch, Skill | anything except non-`ci` bosn verbs, `bosn ci run` / `clud ci` when CI is off, `pkill`/`pgrep` on bosn, direct `act`/`docker`/`podman`, `git worktree add`, stash commands other than `git stash list`, and a shell loop around lint/test; `safe-rm` only inside its checkout |
| `grind-lander` (final feature PR) | Read, Grep, Glob, Bash, Skill | `gh pr view\|checks\|diff\|list\|merge`, `gh pr ready` on the feature PR under `feature_merge: auto` only, `gh run view\|list\|rerun`, read-only git, plain `git push`, `pr_merge_watch`, `pr_merge.py` (enqueue) |
| `grind-worker` | Read, Edit, Write, Grep, Glob, Bash, WebSearch, WebFetch, Skill | the integrator's shell, including its stash restriction, plus `git worktree add` in parallel mode only (its goal's worktree); `safe-rm` only inside its checkout |
| `grind-chaperone` | Read, Edit, Write, Grep, Glob, Bash (opus; the workflow runs WATCH on haiku) | the integrator's build denylist (the stash restriction applies only to the integrator and worker), plus: `git worktree add --detach\|remove` only on `.clud/worktrees/<repo>-wt-grind-fixup-<n>`; no bare force push, branch delete, `reset --hard` or `clean -x`; `gh` limited to reads, `gh run rerun --failed`, `gh pr merge` pinned with `--match-head-commit` and no `--admin` (or a goal PR into a recorded feature branch) and that feature landing's records; `gh pr ready` on a recorded stack draft or rollup, or in a feature stage on a goal PR (never the feature PR, never `--undo`, #3331); `safe-rm` only inside its checkout. The hook cannot confirm cwd, so "build only in the slot" is prompt-enforced |

Claude Code enforces the tool lists. Shell commands are enforced by clud's
native PreToolUse hook (`clud-block-bad-cmd`): the harness puts the calling
subagent's `agent_type` in the payload, and
`block_bad_cmd_grind_caps.rs` applies that role's policy. Commands it cannot
decompose (command substitution, subshells) are refused for capped roles, as
are `find -exec`/`-delete`, `tail -f`, and git global options other than
`-C`. The lander, integrator and chaperone wait on CI only through `pr_merge_watch`:
`gh run watch`, `gh run view --watch` and `gh pr checks --watch` are refused
with a message naming it (#1339). Every capped role searches with the Grep
and Glob tools: a shell `grep -r` and a `find` without `-maxdepth` are
refused, and `git grep` is a read-only git command (#1339). Every role may
run the read-only `git/state.py` and `code/outline.py` tools; the editor and
reviewers may run `code/patch.py`, which itself refuses files outside the
recorded task list. Every role may search and preview with
`code/ast_grep.py`; only the integrator and a chaperone apply a rewrite (`-U`, `-i`, `new`). The integrator's bans also look inside wrappers such as `bash -c`.
A legacy planner dependency may name only goals listed before it. An approved
run graph is validated for cycles and ordered before scheduling; the planner
cannot drop its merge dependencies. `CLUD_ALLOW_ALL_CMDS=1` turns the whole command hook off, these caps
included.
Other agents and the primary session are unaffected. The tests next to it
own the exact allowlists. On top of the table, every `grind-*` role is
denied `AskUserQuestion`, `gh issue create` and closing an issue.

No grind role may run `clud grind-facts directive` or `directives`: the main
session records [mid-run directives](#mid-run-directives-2996), and a role is
shown them by the hook.

### Mid-run directives (#2996)

A rule the user gives the main session while a run's agents are working
("no symbols in the PyPI upload") is a **run directive**. The plan cannot
carry it (it is never edited), and no message channel reaches a grind agent:
workflow agents are not addressable by `SendMessage`, their `tools:` lines
hold no board tools, and they read their issue once. So the hook delivers it
([DD-239](../DESIGN_DECISIONS.md#dd-239-mid-run-grind-directives-ride-the-run-facts-store-and-are-delivered-by-refusing-one-tool-call-not-through-the-board)).

- **Record.** The main session runs `clud grind-facts directive -- <text>`.
  It appends `{"seq", "at_ms", "text"}` to
  `~/.clud/tmp/grind/<session_id>.directives.jsonl`, beside the run facts
  and under the same lock. It is a separate file because the router rewrites
  the facts with the Write tool and would drop a key. The command exits 2
  outside a Claude Code session, when the session has no run facts (no run
  is active), for empty text, for text over 2000 characters and for a 33rd
  directive.
- **Deliver.** On PreToolUse, for a call that carries `agent_id` and a
  grind `agent_type`, the hook looks for directives that agent has not been
  shown. If there are any it refuses that one call with all of them as the
  reason, starting `[clud grind directive]`, and marks them shown
  (`<session_id>.delivered/<agent>-<seq>`). The agent applies the rule and
  repeats the call. A refusal is used, not `additionalContext`, because a
  refusal arrives before the call runs: a `git push` issued after the
  directive was recorded never runs before the agent has seen it.
- **Once per agent, per directive.** A later directive is delivered alone.
  An agent started after the directive (a fixup worker, a chaperone) gets
  every one at its first guarded call, with no change to the running
  workflow script. Two calls of one parallel tool batch race for the marker
  with `create_new`; the loser goes on. A marker that cannot be written
  still delivers: twice is acceptable, never is not.
- **Who.** Every grind role except `grind-gate`, which runs one read-only
  check and changes nothing. The main session and non-grind subagents are
  never refused. Delivery comes before the role caps, so a call the caps
  would refuse reports the directive first.
- **Cost.** A run with no directives pays one failed `open` per grind-role
  call: no daemon call, no extra process.
- **Limits.** Delivery waits for a guarded tool call (`Bash`, `Write`,
  `Edit`, `StructuredOutput`, ...): an agent inside a long command sees the
  directive when it returns, and a push already running completes. The
  router therefore checks every PR pushed before its agent received the
  directive (`clud grind-facts directives` lists who has received what). A
  directive changes how goals are done; it cannot add, drop or reorder
  goals. It lives for one run: `clud grind-facts clear` removes it, a file
  older than 72 hours is ignored, and `clud grind-facts path` keeps a live
  run's current. A multi-repository run has one session id, so a directive
  reaches every repository's agents.

Code: `crates/clud-bin/src/grind_directives.rs` (store and CLI) and
`crates/clud-bin/src/block_bad_cmd_grind_directive.rs` (delivery). The
router's side is the `grind` skill, section 4d.

## Context pack (#1339, #1344)

The planner returns `context` with its plan: the goal issue's body and
comments verbatim, and the code excerpts the goal needs (`{path, start, end,
why, text}`). `grind-run.js` renders it once per goal (`packOf`) and puts it
**first** in the editor's and the reviewer's prompt, and in every chaperone's
handoff, ending at `--- end of context pack ---`; nothing per-agent (round,
slot) may precede that line. Each agent then neither re-fetches the issue nor
re-reads the excerpted ranges. Claude Code puts system reminders ahead of each
agent's prompt, including a **git status snapshot taken when that agent
starts**, so the editor and reviewer of a goal share no cache: the editor's
changes change the snapshot, and they are different agent types.
`tests/harness/test_grind_context_pack.py` asserts the prefix on the real
Claude Code with that status block masked. The real-model cost measurement #1344 calls for stays manual.

## Tests

The workflow, the agent types and the caps run end to end on the real Claude
Code in `tests/harness/test_grind.py`
([testing-tiers.md](testing-tiers.md)). The mock backend plays each role, and
the suite checks the ordering, concurrency, fix-round and cap behavior above.
The router's questions are model behavior, which a scripted model can't
exercise, so the suite starts `grind-run` directly and pins the router text
separately.

The per-feature suites in `tests/harness/`, each named for the section above
it covers:

- `grind_launch.rs`'s
  `grind_launches_the_workflow_session_on_every_non_anthropic_claude_route`
  (Rust) — third-party routes launch the Workflow session.
- `test_grind_routing.py` — input routing and the `/do` refusal.
- `test_grind_plan_only.py` — the plan-only pass and threshold.
- `test_grind_meta_of_metas.py`, `test_grind_overlap.py` — regroup and no
  overlap.
- `test_grind_upfront.py` — preflight and the single question round.
- `test_grind_prework.py` — the plan comment.
- `test_grind_stages.py`, `test_grind_tracks.py`, `test_grind_feature.py` — stages and
  feature-branch mode.
- `test_grind_problems.py` — problem reporting.
- `test_grind_reconcile.py` — reconcile.
- `test_grind_review_gate.py` — the review gate, parking, dependents of a
  rejected goal, and the integrator's retry rules.
- `test_grind_scripts.py` — the repository lint/test scripts.
- `tests/test_grind_editor_integrator_chaperones.py` (offline host, not a
  harness suite) — the editor, integrator, chaperone and pool scheduling of
  [Integration order](#integration-order-one-editor-one-integrator-n-chaperones).
  The harness suites pin `pipeline: "staged"` (`worlds.STAGED`), since they
  script the staged roles.
- `tests/test_grind_worker_stacking_2873.py` (offline host) — the
  [worker pipeline](#the-worker-pipeline-one-worker-per-goal-stacked-dependents-2873):
  N independent goals produce N PRs before the first merge, an A → B → C
  file-overlap chain opens three stacked PRs before A merges, A's merge drives
  B's `rebase --onto` and enqueue, critical-path order, human gates, the
  validator's errors, haiku watchers and opus fixers with a watcher → fixer →
  watcher journal, and the test script before every push.
- `test_grind_facts.py` — run facts: a workflow agent's payload carries the
  parent session id, `clud grind-facts path` names the file the hook reads,
  and each session is capped by its own run's facts.
- `test_grind_e2e.py` — the three user scenarios posted on
  [#1392](https://github.com/zackees/clud/issues/1392), end to end, each
  from routing to Finish:
  1. a meta issue of unrelated bugs: every PR goes into `<main>` with
     `Closes #N`, and one problem becomes a follow-up issue that is
     not a sub-issue;
  2. a prompt with prerequisite bugs, a feature and a dirty checkout, under
     `auto`: the checkout is stashed, the bugs land first, `<main>` is
     merged into the feature branch, and the one feature merge commit closes
     the meta issue and every feature part;
  3. a regrouped epic under `later`: the user's sub-metas are rewritten in
     place, one group runs while the other is deferred, the feature PR stays
     open, the next run is bugs-only and names it, and the user's merge
     closes the group.

GitHub itself is faked (`tests/harness/fake_gh.py`), so one step stays
manual: a smoke run against a scratch GitHub repository, checking that the
closing-keyword rule closes children only when the feature PR merges into
`<main>`, that `replace_parent` moves children during a regroup, and that
a large feature PR's body stays within GitHub's closing-keyword count.

## Boundary with `clud loop`

`clud loop` remains a separate command with its own external runner,
DONE/BLOCKED contract, iteration budget, artifacts, and optional repeat
scheduler; see [the loop subsystem](loop-subsystem.md). `grind`'s cron mode
uses the harness's `/loop`, never clud's.

## Implementation review checklist

- One backend harness session per `clud grind`, launched per DD-086 (PTY
  from a console), with a prompt starting `/grind`.
- No loop markers, repeat schedule, external iteration count, or stream-json
  setting in the plan.
- Unsupported harnesses fail before a backend process is spawned.
- A new `grind-*` role needs its agent file, a `claude_files.rs` entry, and a
  policy arm plus tests in `block_bad_cmd_grind_caps.rs`.

See [DD-087](../DESIGN_DECISIONS.md#dd-087-grind-is-a-skill-dag-with-capped-agent-roles)
for the rationale; it supersedes [DD-068](../DESIGN_DECISIONS.md#dd-068-grind-delegates-looping-to-the-interactive-harness)'s
direct `/loop` prompt.
