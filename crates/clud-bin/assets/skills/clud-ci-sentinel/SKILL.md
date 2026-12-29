---
name: clud-ci-sentinel
description: Proactively detect CI jams, repeating failing tests, merge-queue ejections, and stale-base PR pileups ahead of feature work via a periodic read-only sentinel subagent, claim a single RED -> GREEN unjam fixer on the agent board, rebound stranded PRs, and hand off clean batches to /clud-pr-stack. Use before launching multi-PR waves, during long /goal runs, or when multiple open PRs are failing on the same check.
triggers:
  - ci jam
  - ci sentinel
  - detect ci break
  - failing test across prs
  - merge queue jammed
  - pr list red
  - unjam ci
  - periodic ci watch
---
<!-- managed-by: clud -->

# /clud-ci-sentinel

Keep tool output bounded (narrow searches, capped lists, ranged reads, bulk on disk, no identical repeats): https://github.com/talos-hq/clud/blob/main/docs/architecture/bounded-output.md

Proactive CI-health sentinel for multi-PR waves, long `/goal` runs, and
high-throughput merge queues. Detects repo-wide CI jams **before** feature
agents burn runner minutes on doomed builds, deduplicates the unjam fix onto a
single owner through the agent bulletin board (`board_read` / `board_status`),
rebounds stranded PRs once `main` recovers, and hands clean attested batches
off to `[[clud-pr-stack]]`.

The launcher exports `CLUD_EXE` as its own absolute path. Examples below use
Bash quoting; in PowerShell use `& $env:CLUD_EXE`, and in cmd use `"%CLUD_EXE%"`.

## When to activate vs when NOT to activate

**Activate `/clud-ci-sentinel` when:**

- You are about to launch a `/goal` session or multi-PR agent fan-out and want
  a fast pre-flight health check on `main`, `merge_group`, and open PRs.
- A long `/goal` or multi-agent session is running — schedule a periodic
  read-only sentinel check every **15–20 minutes** via `schedule` (with an
  explicit `MaxIterations` cap) so newly broken checks are caught before a
  whole wave piles up.
- `>= 2` open PRs are failing checks, PRs are being evicted from the merge
  queue, or you notice repeating failures across sibling PRs.

**Do NOT activate `/clud-ci-sentinel` when:**

- A **single PR** has an isolated test failure, lint error, or slow-CI flake
  unrelated to `main` or sibling PRs — use `[[clud-step-back]]` (for repeated
  retries, slow-CI failures, or flake sweeps) or `[[clud-fix-quick]]` (for a
  small, well-understood standalone fix).
- All open PRs and `main` are green and no multi-PR wave is underway.

## Three Jam Classes Detected Ahead of Feature Work

The sentinel classifies every non-clear scan into one or more actionable jam
classes before any new feature PR is opened or pushed:

1. **Class 1 — Shared Failing Test / Check Cluster:**
   `>= 2` ready PRs (or `>= 3` total PRs, or `main` / `merge_group` plus
   `>= 1` PR) failing the same check name or test signature. Halt new feature
   pushes immediately and dispatch **one** single-owner unjam fixer.
2. **Class 2 — Merge-Queue Eviction & Stranded Green PRs:**
   Green ready PRs with `autoMergeRequest == null` stranded after a merge-queue
   eviction (GitHub clears auto-merge on eviction), or ready PRs that are red
   solely because their base commit predates an already-landed fix on `main`.
3. **Class 3 — Stale-Base Draft-Wave Pileup:**
   `>= 3` draft PRs failing early (`CI mode`, lint, or workflow-plan checks)
   solely because they branched off a stale base predating a landed fix. Rebase
   or stack them onto fresh `origin/<default-branch>` instead of debugging
   already-solved failures.

## 3-Phase Protocol

### Phase 1 — Periodic Read-Only Sentinel Subagent (Zero Polling Loops)

Spawn a lightweight **read-only** sentinel subagent (never create a worktree
for scanning). During long `/goal` runs, pair it with a bounded `schedule`
cron/timer (every 15–20 minutes, always setting `MaxIterations`) instead of a
shell polling loop.

In **one bounded turn**, the sentinel inspects `main`, recent `merge_group`
runs, and open PR check rollups via `ghd` / `gh`:

```bash
# 1. Inspect main + merge_group recent runs (cached & rate-limit-safe via ghd)
ghd gh run list -R <owner/repo> --branch main --limit 10 \
  --json databaseId,workflowName,event,status,conclusion,headSha,createdAt

# 2. Snapshot open PRs (draft status, auto-merge state, check rollup, head SHA)
ghd gh pr list -R <owner/repo> --state open --limit 40 \
  --json number,title,isDraft,headRefOid,autoMergeRequest,statusCheckRollup

# 3. Inspect annotations FIRST on any 0-line, cancelled, startup_failure, or MQ-evicted job
gh api repos/<owner>/<repo>/check-runs/<id>/annotations

# 4. Cluster repeating workflow failures & extract bounded failing-job summaries
"$CLUD_EXE" tool run github/ci_flake_scan.py -- --repo <owner/repo> --workflow <wf> --limit 15
"$CLUD_EXE" tool run github/ci_failure_report.py -- --repo <owner/repo> --run <run> --job <job>
```

- If the repository ships a local read-only health probe (for example
  `ci_jam_scan.py` or `pipeline_health.py`), run it via `uv run` / `python` as
  part of the single scan pass.
- **Fast exit on `CLEAR`:** If `main` and `merge_group` are green and none of
  the 3 jam classes match, report `CLEAR` with a 1-line summary and exit
  immediately in **1 turn**.
- On any jam match, return a structured summary: `Jam Class`, `Signature`
  (workflow/check/test name), `Affected PRs / Runs`, `Representative Check-Run
  ID + Annotation`, and `Recommended Action`.

### Phase 2 — Single-Owner `RED -> GREEN` Unjam Fixer (Bulletin-Board Dedup)

When Phase 1 reports a **Class 1** jam (or a shared workflow break), **stop
opening or pushing new feature PRs** and deduplicate the fix across all active
agents before writing any code:

1. **Check the bulletin board first:** Call `board_read` and `board_repos` to
   verify whether a sibling agent already holds a lease or posted a fix in
   flight for the same failure signature. If another agent already owns it, do
   **not** duplicate work — wait for their recovery broadcast or assist only if
   asked.
2. **Claim the jam signature:** Call `board_status` with the failure signature
   and isolated worktree path (and announce briefly via `board_post` if a
   multi-agent wave is active) so sibling sessions see the active owner.
3. **Spawn ONE focused Fixer subagent in an isolated worktree** (under
   `~/.clud/worktrees/`):
   - Reproduce the exact failing test or lint check locally first (**RED**).
   - Grep the repository for sibling occurrences of the same broken pattern so
     one fix clears the entire failure class.
   - Implement the minimal fix and prove it locally (**RED -> GREEN**) with
     the repo's focused test + lint gates.
   - Open a normal fix PR through routine CI and the merge queue — **never**
     use `--admin` on protected branches. Honor Relaxed Merge Rules
     (`[[clud-step-back]]` / DD-256: routine CI only, `--coderabbit-wait 0`,
     no unnecessary `ci-full`) only where repository policy permits.
   - If two separate required gates are deadlocked on a red `main`, escalate
     immediately to `[[clud-pr-stack]]`'s **Pipeline-Unblock Rollup** to land
     zero-overlap unblocking fixes in one attested rollup PR.
4. **Broadcast recovery & release lease:** Once the unjam PR merges to `main`,
   post the landed fix commit SHA and cleared signature via `board_post`, then
   clear the claim with `board_status(working_on="")`.

### Phase 3 — Post-Fix Rebound & 5-PR Stacked Train Handoff

Once `main` is green (or when Phase 1 detected only **Class 2** / **Class 3**
jams whose fix already landed):

1. **Re-arm stranded green PRs (Class 2):** For every green ready PR whose
   `autoMergeRequest` was cleared by a merge-queue eviction, re-enqueue it
   cleanly with its verified head SHA:

   ```bash
   "$CLUD_EXE" tool run github/pr_merge.py -- <PR> --repo <owner/repo> --match-head-commit <sha>
   ```

2. **Rebase / re-trigger stale-base ready PRs (Class 2):** For ready PRs that
   failed solely on the now-fixed signature because their base predates the
   fix commit, rebase onto fresh `origin/<default-branch>`, re-verify local
   attestation/gates, and push so they re-enter CI cleanly.
3. **Drain attested PR batches 5-at-a-time (Class 3 & backlog):** Hand off
   remaining attested draft PRs and clean ready queues to `[[clud-pr-stack]]`
   so up to 5 verified PRs land in a single normal CI and merge-queue cycle
   (`N -> N/5`).

## Anti-patterns (explicitly forbidden)

- **Opening a parallel agent wave while `main` or `>= 2` ready PRs share a
  failing check.** Always clear Class 1 jams first so doomed runs do not starve
  runners and multiply red PRs.
- **Watching only your own PR while siblings hit the same failure.** Tunnel
  vision hides repo-wide jams; scan the PR list and `main` together.
- **Hand-written `sleep` polling loops.** Never poll CI or the board in a shell
  loop — use bounded `schedule` timers (`MaxIterations`), `board_read` with
  `wait_seconds`, or `"$CLUD_EXE" tool run github/pr_merge_watch.py`.
- **Multiple agents fixing the same CI break concurrently.** Always check
  `board_read` + `board_repos` and claim via `board_status` before spawning a
  fixer.
- **Re-resolving `clud` from `PATH`, invoking version-suffixed `python`
  binaries, or passing `--admin` on protected branches.** Always invoke bundled
  tools via `"$CLUD_EXE" tool run ...`, use `python`, and land every unjam PR
  through normal CI and the merge queue.
- **Guessing or blindly rerunning 0-line / `cancelled` / `startup_failure`
  jobs.** Always read `gh api repos/<owner>/<repo>/check-runs/<id>/annotations`
  first.

## Related

- `[[clud-step-back]]` — deep single-PR / slow-CI root-cause sweep, `ghd`
  history analysis, and Relaxed Merge Rules (DD-256).
- `[[clud-pr-stack]]` — 5-at-a-time attested stacked rollup trains (`N -> N/5`)
  and Pipeline-Unblock Rollups for circular CI deadlocks.
- `[[clud-git]]` — worktree policy, PR publication, and `"$CLUD_EXE" gc branches --retire`.
- `[[clud-fix-quick]]` — fast path for a single small, isolated fix.
- `[[clud-review]]` — pre-push code review gate for source-code changes.
- `[[clud-issue-triage]]` — read-only GitHub issue triage without worktrees.
