# skills/

Claude Code and Codex skills bundled into the `clud` binary as compile-time
assets. During global launch setup, the installer copies each skill into the
selected backend's skill directory (`~/.claude/skills/` for Claude,
`~/.codex/skills/` for Codex when Codex is present). Session-only launches
do not write persistent skill files. Stale clud-managed copies under
`~/.agents/skills/` are purged only during Codex global setup.

Investigation skills link to
[bounded-output.md](../../../../docs/architecture/bounded-output.md) in one
line instead of copying the practice.

Retired skills are listed in `skills::PURGED_BUNDLED_SKILLS` and swept out of
every backend's skills dir on launch. `clud-loop` was retired once
`clud --codex --harness claude` gave Codex models the harness's native `/loop`.

## Skills

- [clud-secret/](clud-secret/SKILL.md) - Masked credential acquisition with
  direct sinks and optional full-value regex validation.
- [clud-dell-idrac/](clud-dell-idrac/SKILL.md) - Dell PowerEdge/VxRail access
  recovery, live hardware reports, and verified agent console control through
  iDRAC/Redfish. Uses local profiles and credential sinks without bundling
  machine-specific data.

- [grind/](grind/SKILL.md) - Router for the `/grind` DAG: intake, mode,
  per-role models and local-CI questions, then the bundled `grind-run` workflow.
  Leaves: [grind-intake/](grind-intake/SKILL.md),
  [grind-prework/](grind-prework/SKILL.md),
  [grind-plan/](grind-plan/SKILL.md), [grind-edit/](grind-edit/SKILL.md),
  [grind-review/](grind-review/SKILL.md),
  [grind-integrate/](grind-integrate/SKILL.md),
  [grind-land/](grind-land/SKILL.md), [grind-cron/](grind-cron/SKILL.md).
  Integrators commit goal formatting or restore verified formatter-only paths; they never mutate stashes.
  Contract: [grind.md](../../../../docs/architecture/grind.md). It replaces
  the retired `clud-meta-work`.
- [clud-issue/](clud-issue/README.md) - File a researched GitHub issue without
  an interview (defers meta/parent-issue hierarchies to `clud-meta-issue`).
- [clud-meta-issue/](clud-meta-issue/README.md) - Create or organize a meta
  issue, parent issue, epic, or roll-up using verified native GitHub sub-issues
  (forbids Markdown-only checklists, documents cross-org same-owner limits, and
  verifies both `/sub_issues` and `/parent`).
- [clud-issue-triage/](clud-issue-triage/README.md) - Triage GitHub issues:
  close ones that are clearly resolved and silently file follow-ups for
  un-addressed CodeRabbit comments; supports single, last-week, or all.
- [clud-pr-stack/](clud-pr-stack/SKILL.md) - Reduce hosted CI validation runs
  from `N` down to `N/5` by attesting and holding up to 5 individual sub-PRs as
  drafts, then landing one stacked rollup PR per batch through normal CI and
  merge-queue flow to auto-close every sub-PR and issue on merge (never
  admin-merge).
- [clud-tag-release/](clud-tag-release/README.md) - Observe automatic clud
  releases, recover missing handoffs, or manually tag other tag-driven repos.
- [clud-docker-rust-app-dev/](clud-docker-rust-app-dev/README.md) - Build a
  Rust app inside Docker for development iteration, not deployment. It uses
  fast incremental cargo builds via named volumes for `target/` + `CARGO_HOME`
  + `RUSTUP_HOME`, source bind-mounted, soldr-wrapped cargo, and a Python
  orchestrator.
- [clud-improve/](clud-improve/SKILL.md) - File concrete clud improvement
  reports directly as GitHub issues against `zackees/clud`; ask for details
  only on a bare manual `/clud-improve` invocation.
- [clud-step-back/](clud-step-back/SKILL.md) - Root-cause sweep and slow-CI
  early circuit-breaker for stalled sessions, slow-CI/release failures,
  repeated CI retries, flake loops, or narrow edit-fail cycles: stops serial
  retry roulette, proactively queries recent CI failure history via `ghd`,
  fans out parallel read-only root-cause investigators alongside a full-sweep
  fixer subagent, and lands fixes (RED -> GREEN) under codified Relaxed Merge
  Rules ([DD-256](../../../../docs/DESIGN_DECISIONS.md#dd-256-proactive-ghd-flake-loop-detection-and-relaxed-merge-rules-for-ci-unblocker-and-flake-sweep-fixes))
  or files a meta-issue via `/clud-meta-issue` (or `/clud-issue`).
- [clud-ci-sentinel/](clud-ci-sentinel/SKILL.md) - Proactive CI-jam detector
  and periodic read-only sentinel subagent ahead of multi-PR waves and long
  `/goal` runs: classifies shared failing test/check clusters, merge-queue
  evictions/stranded green PRs, and stale-base draft pileups, claims a single
  RED -> GREEN unjam fixer on the agent bulletin board (`board_read` /
  `board_status`), rebounds stranded PRs once `main` recovers, and hands off
  clean batches to `/clud-pr-stack`.
- [clud-omarchy/](clud-omarchy/SKILL.md) - Route Omarchy and Hyprland desktop
  configuration tasks to current official documentation and maintained agent
  skills without bundling a stale copy of their configuration syntax.
- [clud-docker-recover/](clud-docker-recover/SKILL.md) - Diagnose and recover
  a wedged Docker Desktop (engine pipe/socket absent, WSL/Docker startup
  failures) via the bundled `docker/docker_recover.py` tool. Read-only
  `doctor` first; confirmation-gated `restart`/`reset`; Windows storage disks
  resolved from Docker Desktop's real config (never the assumed C: default)
  and never compacted or deleted automatically.
- [clud-computer-use/](clud-computer-use/SKILL.md) - Automatically invocable
  guide to the built-in `mcp__cua__*` computer-use tools: the per-OS shell
  commands to use instead for opening URLs/files/apps, clipboard and downloads,
  the window/act/verify
  loop, recovering a missing driver with `clud computer-use`, macOS TCC,
  Windows sessions, Linux X11 vs Wayland limits, and safety rules. Contract:
  [computer-use.md](../../../../docs/architecture/computer-use.md).
- [clud-hermes-install/](clud-hermes-install/SKILL.md) - Remote-only
  (`HarnessCapability::RemoteSession`), automatically invocable playbook for
  installing, configuring, launching, and troubleshooting official Nous
  Research Hermes Agent inside `clud remote` sessions (Hermes Slim only when
  the user names it, #3709): scrubs child-process proxy env
  vars and strictly forbids deleting, wiping, resetting, or overwriting
  existing user settings or credentials without an explicit user request.
  Deployed only when `SessionProxy::seed_agent_config` seeds an isolated
  `$CLAUDE_CONFIG_DIR` — never installed into local homes (stale clud-managed
  local copies are purged on upgrade).
- [clud-mcp/](clud-mcp/SKILL.md) - Automatically invocable Chief-of-Staff MCP
  playbook for Hermes and other orchestrator agents delegating coding sessions,
  bulletin-board coordination, and local gateways through `clud mcp serve --stdio`.
  Synced into `$HERMES_HOME/skills/clud-mcp/` by `clud install hermes`. Guide:
  [mcp-chief-of-staff.md](../../../../docs/mcp-chief-of-staff.md).
- [clud-local-endpoint/](clud-local-endpoint/SKILL.md) - Connect clud to a raw
  local model endpoint (llama.cpp, vLLM, Ollama): serve a GGUF on a local GPU,
  probe `/v1/messages` with a real tool call, and launch with per-process
  variables so ordinary sessions keep their provider.
- [clud-ghd/](clud-ghd/SKILL.md) - What to do when ghd or GitHub refuses a call
  (cooldown, empty quota), and how to size a bulk GitHub read so it does not
  spend the hourly quota that every session on the account shares.
- [video-use/](video-use/SKILL.md) - Explicit-only `/video-use` bridge to the
  pinned browser-use/video-use checkout via `clud video --path`; no context
  cost until invoked. Contract:
  [launch-targets.md](../../../../docs/architecture/launch-targets.md#clud-video-video-use-as-a-session-scoped-plugin-1851).

## Platform coverage selection

Planning, review, git and integration skills default to routine CI (no extra
labels) and avoid expensive `ci-full` labels on casual PRs. Additional native
coverage is selected strictly from changed platform implementations — not
callers, available target lists, or incomplete local test runs — using the
narrowest affected single-OS tier (`ci-windows`, `ci-macos`, `ci-test`) and
reserving `ci-full` only when all six targets or the installer/release pipeline
are directly affected (or explicitly requested by the user). The integrator's
`git/ci_targets.py` result is an inventory; it does not require checking every
target for shared business-logic changes. Keep the repository's routine checks
and complete nightly/release validation. Repository-local PTY skills follow
[the same selection rule](../../../../docs/architecture/ci.md#when-to-add-native-ci-labels).

Implementation skills follow the [shared landing contract](../../../../docs/architecture/launch-plan.md#landing-preference).
Filing and build skills offer scoped next steps; their invocation policies are unchanged.

## How Skills Ship

Each `SKILL.md` here is embedded into the binary via `include_str!` and written
out during global setup. One installer, registered behind `launch_setup.rs`:

- **`crates/clud-bin/src/skills.rs`** - selected-backend global setup
  (`~/.claude/skills`, `~/.codex/skills` gated by `~/.codex`), never
  overwrites user edits, reads from this directory.

See
[docs/architecture/skill-system.md](../../../../docs/architecture/skill-system.md)
for the installer model and rationale.

## Adding a Skill

See the checklist in
[docs/architecture/skill-system.md](../../../../docs/architecture/skill-system.md#adding-a-skill).
Register in `skills.rs::BUNDLED_SKILLS`.

`clud-secret` acquires credentials through the masked native prompt and direct
sinks; see [secret-prompt.md](../../../../docs/architecture/secret-prompt.md).
