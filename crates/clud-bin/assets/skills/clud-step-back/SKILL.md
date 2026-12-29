---
name: clud-step-back
description: Conservative root-cause sweep for stalled sessions, slow-CI or release failures, repeated CI retries, flake loops, or narrow edit-fail cycles. Stops serial retry roulette, proactively queries CI failure history via ghd, fans out parallel read-only investigators alongside a full-sweep fixer subagent, and lands fixes under Relaxed Merge Rules (RED -> GREEN) or rolls systemic failures into a meta-issue via /clud-meta-issue (or /clud-issue).
triggers:
  - When the user says "/clud-step-back" or asks to step back and investigate repeated flakes or non-convergence
  - When a slow workflow (Auto Release, ci-full, schedule, or any run > 15m) hits its first timeout, runner-load failure, startup_failure, or repeated job failure
  - When a "[clud stall-hint]" advisory note fires after sustained CI retries, push+watch churn, narrow edit-verify whack-a-mole, or consecutive tool failures
  - When a PR or release has hit >=2 failures/cancels/dispatches, >=3 fix-push-fail cycles, >=2 `gh run rerun` retries, or repeated symptom-suppression workarounds without root cause
  - When `main` CI or a shared workflow gate is red across open PRs, PRs are evicted from the merge queue (`cancelled` / `BLOCKED`), or multiple fix PRs hit a circular CI deadlock
---
<!-- managed-by: clud -->

# /clud-step-back

Keep tool output bounded (narrow searches, capped lists, ranged reads, bulk on disk, no identical repeats): https://github.com/zackees/clud/blob/main/docs/architecture/bounded-output.md

Root-cause sweep for sessions stuck in serial retry roulette, slow-CI /
release failures, recurring "flake" dismissals, or narrow edit-verify
whack-a-mole. Its job is to stop low-signal churn immediately, proactively
query recent CI failure history via `ghd`, replace guesswork with parallel
evidence gathering plus a full-sweep fixer subagent, and land direct
RED -> GREEN root-cause fixes under codified Relaxed Merge Rules — or file a
researched meta-issue when failures are systemic.

## When to activate

### Early Circuit-Breaker for Slow CI & Release Runs

Do **not** wait 3 cycles on 20–90 minute workflows. Activate **immediately** on:

- The **first** timeout, runner-load failure, `startup_failure`, or repeated
  job failure inside a slow workflow (`Auto Release`, `ci-full`, `schedule`,
  or any run `> 15m`).
- The **2nd** failure, cancellation, or manual re-dispatch on the same PR or
  release.

### Sustained Non-Convergence on Routine Runs

Also activate when sustained non-convergence is present on normal runs:

- A `[clud stall-hint]` advisory note fired on repeated `gh run rerun`,
  workflow dispatch/cancel churn, push+watch churn, narrow edit-verify cycles,
  or consecutive tool failures.
- A PR has hit `>= 3` fix-push-fail cycles or `>= 2` `gh run rerun` calls
  without converging.
- You catch yourself suppressing symptoms instead of fixing causes (sweeping
  or deleting `rustc-ice-*` files, bumping timeouts blindly, retrying
  `--failed` jobs after multiple distinct failures).
- You have run `4-5+` narrow edit-verify cycles on the same `1-2` files
  without advancing past the failure.

## When NOT to activate

Do **not** activate `/clud-step-back` during normal, healthy progress:

- A single long first build, test suite, or CI run (including a first
  `ci-full` run) that is still running or completed cleanly.
- One legitimate review fix + push + CI watch cycle (`1-2` pushes, `0`
  reruns) on routine CI.
- Active forward progress across distinct files, stages, or requirements.

## Queue-Watch & Red-PR Stop-the-Line Protocol

1. **Stop-the-Line when `main` CI or a shared workflow gate is red:** Before
   opening or pushing new feature/refactor PRs, inspect `main` CI and open PRs.
   When `main` or a shared gate (e.g. `CI mode`) is failing across open PRs,
   **halt opening or pushing new feature PRs** — fix and unblock the pipeline
   first so doomed runs do not starve scarce runners and pile up red PRs.
2. **Inspect check-run annotations before guessing or rerunning:** On any
   0-line, `cancelled`, `startup_failure`, `BLOCKED`, or Merge Queue-evicted
   job, immediately read its annotations before guessing or rerunning:
   `gh api repos/<owner>/<repo>/check-runs/<id>/annotations`.
3. **Continuous queue-watch & MQ-eviction recovery:** Monitor active PRs and
   Merge Queue entries continuously until landed (0 red PRs remaining). Never
   let a bounded watcher or cron silently expire while red PRs or queued
   entries remain — resume or renew observation immediately on timeout or
   iteration cap. Because GitHub clears auto-merge upon Merge Queue eviction,
   explicitly re-arm `gh pr merge --auto` (or re-enqueue via `pr_merge.py`)
   immediately after pushing the fix.
4. **Circular CI Deadlock escalation:** When PR A fixes Gate 1 and PR B fixes
   Gate 2 on a red `main` so neither can pass all required Merge Queue gates
   individually, do **not** retry serially — immediately escalate to
   `/clud-pr-stack`'s **Pipeline-Unblock Rollup** to combine all zero-overlap
   unblocking fixes into ONE attested rollup PR.

## Procedure

### 1. Stop the serial retry / watch loop

Do **not** issue another `gh run rerun`, another blind slow-workflow
re-dispatch, another speculative single-line tweak, or another blind CI watch.
Freeze the branch state so every investigator reads the exact same evidence.

### 2. Proactive `ghd` failure-history query & artifact inventory

Before retrying or waiting on slow CI, query recent workflow runs and job
failures through `ghd` (cached, batched, rate-limit-safe) and inspect **every**
distinct failure across recent runs/attempts — not just the latest red job:

```bash
# 1. Cluster recent workflow outcomes (cached & batched via ghd)
ghd gh run list -R <owner/repo> --workflow <wf> --limit 15 \
  --json databaseId,headBranch,event,status,conclusion,createdAt

# 2. Extract only non-success, non-skipped jobs for each failing run
ghd gh run view <run-id> -R <owner/repo> --json jobs \
  --jq '[.jobs[] | select(.conclusion != "success" and .conclusion != "skipped") | {name, conclusion, databaseId}]'

# 3. Inspect PR / queue state without raw GraphQL spam
ghd pr view <num> -R <owner/repo> --json state,mergeable,mergeStateStatus,headRefOid
# (or `ghd api graphql` for batched queue / check queries)

# 4. Run bounded flake clustering & job failure summaries (never dump raw logs)
"$CLUD_EXE" tool run github/ci_flake_scan.py -- --repo <owner/repo> --workflow <wf> --limit 15
"$CLUD_EXE" tool run github/ci_failure_report.py -- --repo <owner/repo> --run <run> --job <job>
```

Also inspect local crash or diagnostic artifacts that may have been produced
or swept aside (`rustc-ice-*`, daemon/broker/hook logs, core dumps, test
output logs) and group symptoms by distinct failure domain (e.g.,
compiler/ICE, daemon/IPC, flaky timing/race, timeout-scale mismatch,
platform-specific path/process handling, CI runner environment).

### 3. Fan out parallel read-only investigators AND dispatch a full-sweep fixer subagent

Launch **parallel read-only** root-cause investigators — **one per distinct
failure domain** — so all domains are traced concurrently instead of serially:

- Each investigator reads the exact failing log excerpt, traces the real code
  path with file paths and line numbers, explains the concrete mechanism (why
  it fails, not just what failed), and checks open GitHub issues/PRs for
  existing tracking or duplicates.
- Require code proof before calling anything a "flake": if a timing/race
  condition is suspected, cite the exact race (locks, channels, timeouts,
  shared temp paths, port/socket collisions).

**Immediate full-sweep fixer subagent dispatch:** As soon as `ghd` data or an
investigator confirms a concrete flake, timeout-scale mismatch, or
deterministic CI/harness bug, immediately launch a write-enabled
**full-sweep fixer subagent** (alongside any remaining parallel read-only
investigators). Give it an explicit brief to:

1. Trace the exact root cause (`file:line`) and reproduce it locally first
   (**RED**).
2. **Grep the entire repository** for every sibling occurrence of the same
   flake, timeout, race, or workflow pattern — not just the one failing test
   or file.
3. Fix **all** sibling occurrences together in one **RED -> GREEN** pass,
   verifying focused tests and scoped lint (`bash lint --static-only` /
   `bash lint --host-only`).

### 4. Synthesize, decide, and land under Relaxed Merge Rules

Combine all investigator and fixer reports into one root-cause table
(`Domain`, `Root cause (file:line)`, `Mechanism`, `Existing issue`,
`Fix scope`) and choose the path that matches the blast radius:

- **1-2 small, in-scope root causes (or a confirmed flake/CI-unblocker class):**
  Land the full-sweep fixer subagent's **RED -> GREEN** fix immediately under
  the **Relaxed Merge Rules** below.
- **>= 3 systemic or cross-cutting root causes (or regressions outside the
  PR's scope):** Use `/clud-meta-issue` (or `/clud-issue`) to file a researched
  meta-issue with native sub-issues (or link existing ones), attach exact
  evidence and `file:line` traces, and either pause to report clearly or farm
  out isolated worktree fixes instead of burning credits in serial CI roulette.

## Relaxed Merge Rules for CI-Unblocker / Flake-Sweep Fixes

Codified repository policy ([DD-256](https://github.com/talos-hq/clud/blob/main/docs/DESIGN_DECISIONS.md#dd-256-proactive-ghd-flake-loop-detection-and-relaxed-merge-rules-for-ci-unblocker-and-flake-sweep-fixes)):

1. **Routine CI only — never `ci-full`**: Never attach `ci-full` or unrelated
   OS matrix labels unless native OS platform implementation code changed;
   prove via focused local RED -> GREEN reproduction + scoped lint
   (`bash lint --static-only` / `bash lint --host-only`) + routine CI.
2. **Skip non-blocking ceremony**: Skip `/clud-review`, CodeRabbit wait
   (`--coderabbit-wait 0`), optional/advisory checks, and draft parking when
   mechanically proven by a focused RED -> GREEN test and `bash lint`.
3. **Fast-track merge**: Push directly or merge immediately
   (`gh pr merge --admin --squash --delete-branch`) wherever repository policy
   and user authorization permit; on repos with mandatory branch
   protection/merge queue, admit directly into the merge queue on the first
   green required check (`pr_merge.py` / `gh pr merge --auto`) with zero extra
   polling cycles.
4. **Fix the whole class once, not one symptom per PR**: Grep the entire
   repository for every sibling instance of the same flake/timeout/workflow
   pattern before merging so one fast-tracked PR breaks the loop completely.

## Anti-patterns (explicitly forbidden)

- **Waiting 3 slow-CI cycles before investigating.** A single timeout,
  `startup_failure`, or runner-load failure in a `> 15m` workflow (`Auto
  Release`, `ci-full`, `schedule`) triggers `/clud-step-back` immediately.
- **Dismissing `> 1` failure as "intermittent under CI load" without code
  proof.** Repeated failures on the same PR or across recent `ghd` runs are
  evidence of a real bug until proven otherwise in code.
- **Hiding or sweeping crash artifacts** (`rm` / moving `rustc-ice-*`,
  wiping daemon logs before reading them). Crash artifacts are primary
  evidence — inspect and preserve the relevant trace.
- **Repeatedly running `gh run rerun --failed`** on a PR that has already
  failed multiple distinct jobs or on `pool-select` workflows (where rerunning
  reuses expired Signal leases). Rerunning hides multi-bug regressions and
  burns hours of CI and context tokens.
- **Patching one test at a time instead of sweeping sibling instances.**
  Always grep the entire repository so one fast-tracked PR kills the entire
  flake class.
- **Speculative micro-patches without a local reproduction.** Never push a
  guess to "see if CI turns green" after multiple failed rounds; reproduce
  locally (RED -> GREEN) or prove the mechanism from code first.

## Related

- `[[clud-ci-sentinel]]` — proactive periodic cross-PR CI-jam detection, bulletin-board deduped single-owner unjam fixer, and stranded-PR rebound ahead of multi-PR waves.
- `[[clud-pr-stack]]` — 5-at-a-time stacked rollup trains and Pipeline-Unblock Rollups for circular CI deadlocks.
