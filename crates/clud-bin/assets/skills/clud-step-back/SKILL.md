---
name: clud-step-back
description: Conservative root-cause sweep for stalled sessions, repeated CI retries, flake loops, or narrow edit-fail cycles. Stops serial retry roulette, inventories all failing runs and local crash artifacts, fans out parallel read-only root-cause investigators, and either fixes root causes (RED -> GREEN) or rolls systemic failures into a meta-issue via /clud-meta-issue (or /clud-issue).
triggers:
  - When the user says "/clud-step-back" or asks to step back and investigate repeated flakes or non-convergence
  - When a "[clud stall-hint]" advisory note fires after sustained CI retries, push+watch churn, narrow edit-verify whack-a-mole, or consecutive tool failures
  - When a PR has hit >=3 fix-push-fail cycles, >=2 `gh run rerun` retries, or repeated symptom-suppression workarounds without root cause
---
<!-- managed-by: clud -->

# /clud-step-back

Keep tool output bounded (narrow searches, capped lists, ranged reads, bulk on disk, no identical repeats): https://github.com/zackees/clud/blob/main/docs/architecture/bounded-output.md

Conservative root-cause sweep for sessions stuck in serial retry roulette,
recurring "flake" dismissals, or narrow edit-verify whack-a-mole. Its job is
to stop low-signal churn, replace guesswork with parallel evidence gathering,
and produce either direct RED -> GREEN root-cause fixes or a researched
meta-issue when failures are systemic.

## When to activate (conservative)

Activate **only** when sustained non-convergence is present:

- A `[clud stall-hint]` advisory note fired on repeated `gh run rerun`,
  push+watch churn, narrow edit-verify cycles, or consecutive tool failures.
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
  reruns).
- Active forward progress across distinct files, stages, or requirements.

## Procedure

### 1. Stop the serial retry / watch loop

Do **not** issue another `gh run rerun`, another speculative single-line tweak,
or another blind CI watch. Freeze the branch state so every investigator reads
the exact same evidence.

### 2. Build a complete failure and artifact inventory

Inspect **every** distinct failure across recent runs/attempts — not just the
latest red job — and check local crash/diagnostic artifacts:

- Recent PR/branch runs and failed job names/conclusions (use bounded failure
  summaries such as `"$CLUD_EXE" tool run github/ci_failure_report.py` when
  available; never dump raw multi-megabyte job logs into context).
- Local crash or diagnostic artifacts that may have been produced or swept
  aside (`rustc-ice-*`, daemon/broker/hook logs, core dumps, test output
  logs).
- Group symptoms by distinct failure domain (e.g., compiler/ICE, daemon/IPC,
  flaky timing/race, platform-specific path/process handling, CI runner
  environment).

### 3. Fan out parallel read-only root-cause investigators

Launch parallel read-only subagents — **one per distinct failure domain** — so
all domains are traced concurrently instead of serially:

- Each investigator reads the exact failing log excerpt, traces the real code
  path with file paths and line numbers, explains the concrete mechanism (why
  it fails, not just what failed), and checks open GitHub issues/PRs for
  existing tracking or duplicates.
- Require code proof before calling anything a "flake": if a timing/race
  condition is suspected, cite the exact race (locks, channels, timeouts,
  shared temp paths, port/socket collisions).

### 4. Synthesize and decide

Combine all investigator reports into one root-cause table (`Domain`, `Root
cause (file:line)`, `Mechanism`, `Existing issue`, `Fix scope`) and choose
the path that matches the blast radius:

- **1-2 small, in-scope root causes:** Fix them directly using strict
  **RED -> GREEN** (write or run a focused failing test reproducing the exact
  root cause first, implement the minimal fix, verify GREEN, run repo lint,
  then push once).
- **>= 3 systemic or cross-cutting root causes (or regressions outside the
  PR's scope):** Use `/clud-meta-issue` (or `/clud-issue`) to file a researched
  meta-issue with native sub-issues (or link existing ones), attach exact
  evidence and `file:line` traces, and either pause to report clearly or farm
  out isolated worktree fixes instead of burning credits in serial CI roulette.

## Anti-patterns (explicitly forbidden)

- **Dismissing `> 1` failure as "intermittent under CI load" without code
  proof.** Repeated failures on the same PR are evidence of a real bug until
  proven otherwise in code.
- **Hiding or sweeping crash artifacts** (`rm` / moving `rustc-ice-*`,
  wiping daemon logs before reading them). Crash artifacts are primary
  evidence — inspect and preserve the relevant trace.
- **Repeatedly running `gh run rerun --failed`** on a PR that has already
  failed multiple distinct jobs. Rerunning hides multi-bug regressions and
  burns hours of CI and context tokens.
- **Speculative micro-patches without a local reproduction.** Never push a
  guess to "see if CI turns green" after multiple failed rounds; reproduce
  locally (RED -> GREEN) or prove the mechanism from code first.
