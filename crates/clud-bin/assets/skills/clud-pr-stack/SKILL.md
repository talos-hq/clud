---
name: clud-pr-stack
description: Reduce hosted CI validation runs from N down to N/5 by attesting and holding up to 5 individual sub-PRs as drafts, then sending one stacked rollup PR down normal CI validation to close all sub-PRs and issues on merge. Use when catching up a queue of sequential small/medium PRs; skip for single PRs, unrelated risky changes, or breaking releases. Never admin-merge.
triggers:
  - When the user invokes "/clud-pr-stack"
  - When landing a queue or batch of 2-5+ sequential or dependent PRs to avoid N serial CI or merge-queue round-trips
  - When the user asks to "stack PRs", "batch PRs", "create a rollup PR", or "combine draft PRs into one stacked PR"
  - When catching up a backlog of small or medium fixes that are individually validated and attested
---
<!-- managed-by: clud -->

# /clud-pr-stack

**Core value: reduce hosted CI validation runs from `N` down to `N/5`.** Instead of sending `N` individual PRs serially down the full CI validation and merge-queue path, you locally verify, attest, and hold up to **5 sub-PRs as draft PRs**, then assemble and send **1 stacked rollup PR per 5 sub-PRs** down the normal CI validation path. When that single rollup PR passes CI and merges, it automatically closes all 5 draft sub-PRs and their originating issues.

Proven 5-at-a-time on `forge-ci/soldr` and `obs-rust` catch-ups: you cut CI round-trips by 5× (`N -> N/5`) without weakening validation or bypassing protections, while keeping every individual sub-PR's diff, review context, attestation trail, and issue link clean and auditable.

The launcher exports `CLUD_EXE` as its own absolute path. Examples below use Bash quoting; in PowerShell use `& $env:CLUD_EXE`, and in cmd use `"%CLUD_EXE%"`. Outside a clud-launched session, set `CLUD_EXE` to the intended binary first.

## When to use vs when NOT to use

**Use `/clud-pr-stack` when:**

- You are catching up a queue of **2–5+ small or medium sequential/dependent PRs** where running `N` serial CI validation and merge-queue cycles is the bottleneck (batching 5 at a time cuts CI runs from `N` down to `N/5`).
- **Circular CI Deadlock on a red `main`:** two or more open fix PRs unblock separate required gates (PR A fixes Gate 1, PR B fixes Gate 2) so none can clear the merge queue individually — combine them immediately into ONE attested pipeline-unblock rollup PR.
- Every item in the batch is independently scoped, locally testable, and passes repo lint, tests, and local attestation before stacking.
- You want clean per-issue PR diffs and auditability without paying N× hosted CI cycles.

**Do NOT use `/clud-pr-stack` when:**

- **Single PR** — open and land a normal PR (or use `/clud-fix-quick` / `/goal`).
- **Unrelated risky changes** — high-risk refactors, subtle concurrency or security changes, or work likely to need an independent revert belong in standalone PRs so one failure never stalls or reverts unrelated work.
- **Breaking releases or version bumps** — releases, tag bumps, and irreversible migrations ship alone (see `[[clud-tag-release]]`).
- **More than 5 PRs in one rollup** — cap each rollup at **5 sub-PRs** (sweet spot for conflict surface, reviewability, and blast radius). For 8–10 ready items, ship two sequential stacks of up to 5 rather than one 10-PR mega-rollup.

## Hard rules

1. **Every sub-PR is self-contained, RED -> GREEN verified, and attested before stacking.** Never stack unverified, half-finished, or "will fix in the rollup" branches.
2. **Draft-PR-First & Stop-the-Line:** Open every sub-PR as a draft PR (`gh pr create --draft`) at work start for isolated diffs and traceability. Hold marking ready (`gh pr ready`) and halt opening/pushing new feature PRs whenever `main` CI or a shared workflow gate is red across open PRs — unblock the pipeline first so doomed runs do not starve scarce runners.
3. **Cap each rollup batch at 5 sub-PRs.** Split larger queues into sequential batches.
4. **Always re-verify and re-attest the combined rollup tip (with `merge_group` parity).** Independent sub-PRs can interact (shared registries, imports, counts, fixtures); local gates must pass on the exact combined tree before opening the rollup PR. Verify `GITHUB_EVENT_NAME=merge_group` parity and ensure fast required `merge_group`-gating lanes (such as `Python tests` and local lint/unit suites) are locally executed and attested at `./push` so `merge_group`-only failures are caught before merge-queue eviction.
5. **Every sub-PR and originating issue must appear in the rollup PR's `Closes #...` block.** GitHub only auto-closes references listed in the PR that actually merges to the default branch.
6. **Keep CI labels narrow.** Never add `ci-full` casually to draft sub-PRs or rollups; default to routine CI and apply the narrowest single-OS label (`ci-windows`, `ci-macos`, `ci-test`) only when a sub-PR in the stack changes OS-specific platform implementation code.
7. **Never admin-merge (`--admin`).** Stacking exists so normal CI, reviews, and merge queues run **once** for the whole batch — never bypass branch protections or required checks with `gh pr merge --admin`.
8. **Retire merged and closed stack branches cleanly afterward** using `"$CLUD_EXE" gc branches --retire` and explicit verification that every sub-PR closed.

## Merge-queue push vs ambiguous intent

- **If the user asks to push a change (or push a PR / PR stack):** push it **all the way into the merge queue** — never leave the stacked rollup PR parked in draft. Open the rollup PR as ready (or flip an existing draft rollup with `gh pr ready <rollup>`), watch required checks to green (`"$CLUD_EXE" tool run github/pr_merge_watch.py -- <rollup> --repo <owner/repo>`), fix any failures, and submit it into the merge queue (`"$CLUD_EXE" tool run github/pr_merge.py -- <rollup> --repo <owner/repo> --match-head-commit <head-sha>` or `gh pr merge <rollup> --auto --squash`). Individual sub-PRs remain drafts so they auto-close when the rollup merges.
- **If delivery intent is ambiguous** (the user did not clearly state whether to hold attested draft PRs or land them into the merge queue): **raise an explicit question to the user before finishing**:

  > Do you want to push this PR (or PR stack(s)) to the merge queue?

## Circular CI Deadlock -> Immediate Pipeline-Unblock Rollup

When `main` CI is red across multiple required gates — for example PR A fixes Gate 1 and PR B fixes Gate 2 — neither PR can pass all required merge-queue checks individually.

1. **Roll up immediately with zero `--admin` bypass:** Do not wait or retry deadlocked PRs serially. Cherry-pick all zero-overlap unblocking fixes onto a single fresh rollup branch from `origin/<default-branch>`, verify `GITHUB_EVENT_NAME=merge_group` parity (including fast required lanes like `Python tests`), re-attest the combined tip, and push ONE pipeline-unblock rollup PR that clears every required gate through the merge queue.
2. **Immediate superseded sub-PR hygiene:** As soon as `#<rollup>` is open, immediately post a clear superseded banner (`> **Superseded by rollup PR #<rollup>**`) on every rolled-up sub-PR and convert any ready-for-review superseded sub-PR back to Draft (`gh pr ready --undo <sub-pr>`). Close any remaining open superseded sub-PRs promptly on rollup merge so operators never see a wall of stale red PRs.
3. **Continuous queue-watch & MQ-eviction re-arming:** Watch the rollup PR continuously until `MERGED` — never let a bounded watcher or cron silently expire while red or queued PRs remain. On any `cancelled`, `startup_failure`, `BLOCKED`, or merge-queue-evicted run, inspect `gh api repos/<owner>/<repo>/check-runs/<id>/annotations` before guessing or rerunning. Because GitHub disables auto-merge on merge-queue eviction, explicitly re-arm `gh pr merge --auto` (or re-enqueue via `pr_merge.py`) after pushing the fix.

## Phase 1: Prepare and open attested draft sub-PRs (1..N, max 5)

Work through each item cleanly on its own branch (`fix/<issue>-<slug>`, `feat/<issue>-<slug>`, `chore/<issue>-<slug>`):

1. **Branch and implement one logical unit.** Follow `[[clud-git]]` (branch in place by default; only create a worktree under `~/.clud/worktrees/` for a named allowed condition).
2. **Prove RED -> GREEN locally.** Write or run the focused test that fails before the change (RED) and passes after it (GREEN).
3. **Run local validation and attestation.** Run the repository's lint, targeted/unit tests, and local attestation flow (e.g. `prooft` / `Ci-Attestation` trailers, `./push --local --no-pr`, `soldr ci-test`, or `bash lint && bash test`). Record the verified commit SHA, tree SHA (if attested), and exact gate summary.
4. **Push and open as a draft PR:**

   ```bash
   git push -u origin <sub-branch>
   gh pr create --draft --base <default-branch> \
     --title "<type>(<scope>): <concise summary> (#<issue>)" \
     --body "<draft body below>"
   ```

### Draft sub-PR body convention

Keep the draft body concise, auditable, and clearly marked as queued for the stack:

```markdown
> **Stack status:** Attested; queued for stacked rollup PR.

## Summary
- <1-3 bullets explaining the scoped change>

## Verification & Attestation
- RED -> GREEN: `<focused test command>` (passed)
- Local gates / attestation: `<lint / test / attestation command>` on commit `<sha>` (tree `<tree-sha>` if attested)

Refs #<issue>
```

Once the rollup PR `#<rollup>` exists, optionally update the status line to `Attested; queued in stacked rollup PR #<rollup>.` so anyone browsing open drafts immediately sees where it lands.

## Phase 2: Assemble the stacked rollup PR

Once 2–5 attested draft sub-PRs are ready:

1. **Sync the default branch and start a fresh rollup branch:**

   ```bash
   git fetch origin <default-branch>
   git switch -c stack/<batch-slug> origin/<default-branch>
   ```

2. **Apply each sub-PR branch in deterministic stack order** (foundational dependencies first, leaf changes last):
   - **Linear / squash-merge repos (default):** cherry-pick each sub-PR's commits in order onto the rollup branch:

     ```bash
     git cherry-pick origin/<default-branch>..<sub-branch-1>
     git cherry-pick origin/<default-branch>..<sub-branch-2>
     # ... up to 5 sub-PRs
     ```

   - **Merge-preserving repos (when exact per-PR commit SHAs / trailers must stay intact):** use `git merge --no-ff <sub-branch-i>` in order only if repository history policy allows merge commits.
3. **Verify and attest the combined rollup tip.** Run the repository's lint, tests, and local attestation on the combined tip (cherry-picking or rebasing produces new commit/tree SHAs, so prior sub-PR attestations do not attest the combined tree). Fix any cross-PR integration issue before pushing.
4. **Push and open the ready-for-review rollup PR** (do NOT mark the rollup as draft unless you are still waiting to add remaining items):

   ```bash
   git push -u origin stack/<batch-slug>
   gh pr create --base <default-branch> \
     --title "stack(<scope>): <batch summary> (#<p1>, #<p2>, ...)" \
     --body "<rollup body below>"
   ```

### Rollup PR body convention

List the stack order, attestations, and explicit `Closes #...` / `Fixes #...` links for **every** sub-PR and originating issue:

```markdown
## Stacked Rollup Summary
Combines <N> individually verified and attested draft sub-PRs onto `<default-branch>` so CI and merge queue run once.

| Order | Draft PR | Issue | Sub-PR Head | Attestation / Local Gates |
|---:|---|---|---|---|
| 1 | #<p1> | #<i1> | `<sha1>` | Attested (`<gate summary>`) |
| 2 | #<p2> | #<i2> | `<sha2>` | Attested (`<gate summary>`) |
| 3 | #<p3> | #<i3> | `<sha3>` | Attested (`<gate summary>`) |

## Combined Tip Verification
- Rollup tip commit: `<rollup-sha>`
- Local gates / attestation on combined tip: `<commands + pass summary>`

## Closes
Closes #<p1>
Closes #<p2>
Closes #<p3>
Fixes #<i1>
Fixes #<i2>
Fixes #<i3>
```

Verify the rollup PR head matches the pushed commit SHA (`gh pr view <rollup> --json state,headRefName,headRefOid,url`) and hand off to the repository's CI / merge mechanism per `[[clud-git]]`.

## Phase 3: Handling conflicts, fixups, and ejections

Never silently lose individual sub-PR traceability:

- **Conflict while stacking sub-PR `k`:**
  1. First check whether the conflict is a clean rebase against sub-PR `k-1`. Prefer fixing on the sub-PR branch itself (`git rebase` / edit, re-run its focused `RED -> GREEN` test + attestation, push the sub-PR branch), then restack the rollup cleanly.
  2. If the conflict is strictly mechanical glue between two independent sub-PRs (for example both add an entry to the same registry or count assertion), commit a small, explicitly labeled integration commit on the rollup branch (`chore(stack): reconcile <file> between #<p1> and #<p2>`) and re-verify the combined tip.
- **CI or review fixup after the rollup PR is open:**
  - If the defect lives inside sub-PR `k`, fix it on sub-PR `k`'s branch first (re-verify `RED -> GREEN`, push), then update the rollup branch so the sub-PR diff stays accurate.
  - Re-verify the combined rollup tip and re-check the PR head SHA after pushing.
- **One sub-PR is blocked or flaky:**
  - **Eject, don't stall the stack.** Rebuild the rollup branch without the blocked sub-PR, remove its `Closes #<blocked-pr>` and `Fixes #<blocked-issue>` lines from the rollup PR body, and post a short comment on the blocked draft PR noting it was deferred to the next stack.
- **Force-push discipline:** never force-push the default branch. Only use `--force-with-lease` on an unreviewed private rollup branch during restacking; once review starts, prefer normal follow-up commits unless repo policy requires linear history.

## Phase 4: Merge and post-merge cleanup

1. **Push through normal CI into the merge queue — never admin-merge.** Follow the [shared landing contract](https://github.com/talos-hq/clud/blob/main/docs/architecture/launch-plan.md#landing-preference): if the rollup PR was opened as draft while assembling, flip it to ready with `gh pr ready <rollup>`, wait for required checks to pass, and submit it into the repository's merge queue (`"$CLUD_EXE" tool run github/pr_merge.py -- <rollup> --repo <owner/repo> --match-head-commit <head-sha>` or `gh pr merge <rollup> --auto --squash`). Never pass `--admin` to `gh pr merge`. If whether to enqueue is ambiguous, ask the user: `Do you want to push this PR (or PR stack(s)) to the merge queue?`
2. **Verify every sub-PR and originating issue closed cleanly:**

   ```bash
   for pr in <p1> <p2> <p3>; do
     gh pr view "$pr" --json number,state,closedAt --jq '[.number, .state, .closedAt] | @tsv'
   done
   ```

   If any draft sub-PR stayed `OPEN` (for example due to a typo or cross-repo reference), close it explicitly once the rollup merge SHA is on `<default-branch>`:

   ```bash
   gh pr close <sub-pr> --delete-branch \
     --comment "Landed via stacked rollup PR #<rollup-pr> (<merge-sha>)."
   ```

3. **Retire landed branches and return to the default branch** (`[[clud-git]]`):

   ```bash
   "$CLUD_EXE" gc branches --retire
   ```

   Note that `"$CLUD_EXE" gc branches --retire` automatically retires the merged rollup branch and switches back to the default branch. For any draft sub-PR branches whose PR closed as `CLOSED` rather than `MERGED`, confirm their changes are in `origin/<default-branch>` (via `git log` or patch check), then delete those retired draft branches locally (`git branch -D <sub-branch>`) and on `origin` (`git push origin --delete <sub-branch>`) if still present.
4. **Confirm clean checkout:** `git status --porcelain` is empty and `HEAD` is on `origin/<default-branch>`.

## Related

- `[[clud-ci-sentinel]]` — proactive cross-PR CI-jam detection, single-owner unjam fixer, and post-fix rebound before stacking batches.
- `[[clud-git]]` — PR publication, worktree policy, and `"$CLUD_EXE" gc branches --retire` branch-retirement playbook.
- `[[clud-review]]` — pre-push code review gate for source-code changes before stacking.
- `[[clud-fix-quick]]` — fast path for a single small, well-understood change (no stack needed).
- `[[clud-tag-release]]` — release tagging and version bumps (keep separate from feature/fix stacks).
