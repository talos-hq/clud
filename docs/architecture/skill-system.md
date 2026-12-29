# Skill System

Skills are slash-command playbooks (`/clud-issue`, `/clud-review`, etc.) that ship
embedded inside the `clud` binary as compile-time string assets. Every real
launch installs supported assets before the backend starts (DD-259).
Dry runs do not install anything.

Claude skills are written under `~/.claude/skills/`. Codex skills are
written under `~/.codex/skills/`, mirroring Claude's layout; clud-managed
copies that an older build wrote to `~/.agents/skills/` are purged
best-effort during Codex setup without
touching Antigravity's skills. Antigravity skills are written under
`~/.gemini/config/skills/` (Antigravity Priority 3 global discovery); clud never mutates
`~/.gemini/config/skills.json` (DD-049, DD-243).

Each target in `SKILL_TARGETS` declares a `TargetPresence`, a skills directory,
an `InvocationPolicyWriter`, and its `HarnessCapability` set
(`ClaudeGrindRuntime`, `GoalStopHook`, `CuaMcp`). Bundled skills are filtered
by `required_capabilities` so harness-specific skills (such as `/grind` and its
8 leaf skills) are only installed on targets that provide the required runtime,
and previously installed clud-managed copies of now-unsupported skills are
purged safely on upgrade (`purge_unsupported_bundled_skills`).

Remote-only skills declare `HarnessCapability::RemoteSession` (which no local
`SKILL_TARGETS` entry provides). Local installs (`supported_skills`) exclude
them and purge any stale clud-managed copies from `~/.claude/skills/`,
`~/.codex/skills/`, and `~/.gemini/config/skills/` while preserving user-owned
copies. Ephemeral `clud remote` sessions deploy them via
`supported_remote_skills(spec)` when `SessionProxy::seed_agent_config` seeds
an isolated `$CLAUDE_CONFIG_DIR` (e.g., `clud-hermes-install`).

Repo-local codebase playbooks in `.claude/skills/` are bridged into
Antigravity workspace discovery via `.agents/skills.json`.

## One Source Of Truth

There is exactly **one** skill source tree and **one** installer:

- Source tree: `crates/clud-bin/assets/skills/<name>/SKILL.md`
- Installer: `crates/clud-bin/src/skills.rs`

This is load-bearing, not incidental. clud previously had a second registry
(`skill_install.rs`) reading a second tree at the repo root, and both wrote the
same `~/.claude/skills/` files during the same startup. Each pass compared the
file on disk against *its own* embedded copy, classified the other's output as
drift, and rewrote it — so every launch printed `updated /clud-pr` and
`updated /clud-issue`, the newer `assets/` bodies were silently reverted to
older root copies, and Codex ended up with different content than Claude.

Neither installer was wrong in isolation; nothing enforced that they owned
disjoint names. Full rationale in
[DD-039](../DESIGN_DECISIONS.md#dd-039-bundled-skills-have-exactly-one-source-of-truth).

`ci/banned_skill_sources.py` (run by `bash lint`) enforces the invariant:

1. Skill bodies may only be `include_str!`'d from `assets/skills/`.
2. Only `skills.rs` may build a backend skills path; it joins onto `home::user_home` (#1836).
3. No second skill source tree at the repo root.

Rule 1 alone would have caught the original bug. A line-scoped
`skill-source-lint: allow` marker exempts prose and test assertions that name
these shapes without being writers; `rg 'skill-source-lint: allow'` lists every
escape in the tree.

## Component Map

| Component | Path | Role |
|---|---|---|
| Installer | `crates/clud-bin/src/skills.rs` | Installs selected-backend skills; refreshes stale clud-managed copies, never touches user-owned ones. |
| Source tree | `crates/clud-bin/assets/skills/<name>/` | Holds `SKILL.md` plus contributor `README.md` files. The only source of skill bodies. |
| `BUNDLED_SKILLS` | `skills.rs` | Compile-time `include_str!` registry of every shipped skill. |
| `PURGED_BUNDLED_SKILLS` | `skills.rs` | Retired names swept from *every* backend's skills dir. |
| Home resolution | `crates/clud-bin/src/home.rs` | clud's one home resolver, which `skills.rs` joins onto (#1836). |
| Launch setup gate | `launch_setup.rs` | Selects session-only vs global setup and dispatches setup actions. |
| Source lint | `ci/banned_skill_sources.py` | Fails `bash lint` if a second tree or installer appears. |

Installation is non-fatal. A failure logs a `[clud] note: ...` line and launch
continues.

## Explicit do launches

`clud do` classifies its target and calls `command::do_prompt::render_current`
before launch setup. That is also the renderer used by `clud do-prompt` for
an explicitly entered `/do`. The CLI passes the resulting procedure as the
text of `/goal`, preserving the harness's persistent goal without asking it
to expand a nested slash command or invoke an explicit-only Skill tool.
Missing preparation yields a stop instruction.

A meta issue keeps the live starting-branch verdict and hands off through
Read to the installed grind router, using the install registry's absolute
path and the router's directory for leaf paths. This avoids duplicating the
router or placing its entire body on the process command line. It requires
the Claude harness, a foreground interactive launch, Workflow and bundled
grind agents. Missing capabilities or unreadable assets stop work. Ordinary
prompt invocation policies are unchanged. See
[DD-180](../DESIGN_DECISIONS.md#dd-180-explicit-do-launches-render-the-goal-contract-before-the-harness).

## Launch Setup Flow

`main()` resolves the backend, asks `launch_setup.rs` for a setup scope, and
then builds the final `LaunchPlan`. If `~/.clud/settings.json` contains a
backend-level global preference, future launches for that backend run global
setup without prompting. Otherwise automation, piped stdin, `--dry-run`, and
one-shot prompt launches default to session-only. Bare interactive launches can
opt into global setup; choosing global persists that preference, while choosing
session-only remains per-launch.

Under either scope, `BundledSkillsAction` runs
`launch_setup::sync_global_skills_at()` for the selected target plus every
sibling target already opted into `Global` in `~/.clud/settings.json`'s
`launch_setup` map — a single pass with deduplicated `[clud] updated /<name>`
notices, which keeps the steady state silent and eliminates cross-harness
staleness drift:

- For Codex it first purges stale clud-managed `~/.agents/skills/` copies, then
  purges any unsupported clud-managed skills (such as prior `grind*` copies and
  their `agents/openai.yaml`), writes missing/stale supported skills to
  `~/.codex/skills/`, and writes managed `agents/openai.yaml` policies for
  supported `ExplicitOnly` skills (`do`, `video-use`).
- For Antigravity it writes compatible skills into `~/.gemini/config/skills/`,
  never writing `skills.json`.
- For Claude it installs supported skills into `~/.claude/skills/` and refreshes
  `~/.claude/{agents,workflows}/`.
- Every target sync sweeps `PURGED_BUNDLED_SKILLS` out of *every* target's
  skills dir, so a retired skill disappears even if the user switched harnesses.

## Install Contract

`install_to` classifies each `<name>/SKILL.md` into one of four states, and
only one of them writes to an existing file:

| On-disk state | Action | Report field |
|---|---|---|
| Missing | Write the embedded copy | `installed` |
| Empty | Repair an interrupted installation | `refreshed` |
| Nonempty, marker stripped (user-owned) | Never touched — deleting `managed-by: clud` is how a user claims a copy | `skipped_existing` |
| Marker present, semantically stale | Overwrite with the embedded copy | `refreshed` |
| Current (modulo whitespace) | **No write at all** | `skipped_existing` |

Comparison collapses whitespace runs (`normalize()`), so an LF-vs-CRLF
difference is not a change — the deliberate price is that a whitespace-only
edit to a bundled skill does not propagate to installed homes
([DD-040](../DESIGN_DECISIONS.md#dd-040-clud-pr-clud-fix-clud-do-and-clud-pr-merge-are-retired-in-favor-of-goal)).
`BundledSkillsAction` announces `[clud] updated /<name>` only for `refreshed`
entries; `installed` and `skipped_existing` are silent, so a repeat launch
prints nothing. `real_bundle_install_is_idempotent` and
`line_ending_drift_is_not_a_refresh` (in `skills_tests.rs`) pin both halves.

## Adding Or Retiring A Skill

1. Add `crates/clud-bin/assets/skills/<name>/SKILL.md` with YAML frontmatter
   and the `<!-- managed-by: clud -->` marker. There is no second tree to
   choose between, and putting the file anywhere else fails `bash lint`.
2. Register it in `BUNDLED_SKILLS` in `skills.rs`.
3. Link contributor docs from `crates/clud-bin/assets/skills/README.md`.
4. To retire a skill after users may have installed it, delete its bundle entry
   *and* add the old name to `PURGED_BUNDLED_SKILLS`. Removing the entry alone
   stops new installs but leaves every existing copy in place. Purge deletes
   only directories whose `SKILL.md` still carries `managed-by: clud`.
5. Run `bash lint` and `bash test`. Bundle tests assert non-empty content,
   unique names, valid frontmatter, the managed marker, and the
   RED -> GREEN code-change rule.

## Key Types / Constants

- `SkillTarget`, `SkillTargetSpec`, `SKILL_TARGETS`, `TargetPresence`,
  `HarnessCapability`, `InvocationPolicy`, `InvocationPolicyWriter`
  (`skills.rs`): strongly typed target registry and capability-filtering model
  decoupled from provider-routing `Backend` (DD-243).
- `BundledSkill` (`skills.rs`): public struct with `name`, `skill_md`,
  `required_capabilities`, and `invocation_policy`.
- `InstallReport`, `LegacyPurgeReport`, and `TargetSyncReport` (`skills.rs`):
  install, stale/retired/unsupported cleanup, and per-target sync summaries.
- `PURGED_BUNDLED_SKILLS` (`skills.rs`): retired names. Deliberately an
  explicit list rather than "sweep anything not in `BUNDLED_SKILLS`" — an
  orphan sweep would delete still-used skills installed by a since-removed
  bundler, and would delete newer skills whenever an older binary ran.
  Retirement is a decision, not an inference.

## Worktree policy (#1971)

Bundled skills default to the current checkout, on a branch. A skill may
create a worktree only for concurrent writers that must build at once (such
as `/grind` parallel mode), an explicit user request, or a main checkout that
holds someone else's work when the task must build or test; it names the
condition. Read-only skills such as `/clud-issue-triage` read at a revision
with `git show` / `git grep` instead. `/clud-git` owns the condition list; the
cost behind it is measured below.

## Worktree Cargo targets (#1685)

`/clud-git` offers an opt-in shared `CARGO_TARGET_DIR` for sequential Rust
work. `/grind` keeps targets private when different branches may build or test
concurrently. A shared target saves dependency compilation and disk space, but
Cargo serializes its writers and a workspace binary may belong to whichever
branch built last. Integration tests that discover that binary from the target
directory need a private target unless all builds and tests are serialized.

Measurement on Linux, clud `b10ff1fa`, `soldr cargo check -p clud --lib`,
October 2026, run sequentially with no host tests or lint:

| Fresh worktree | Target | Wall time | Target size |
| --- | --- | ---: | ---: |
| Seed | private new target | 71.8 s | 889 MB |
| Second, with soldr cache warm | private new target | 45.7 s | 889 MB |
| Third, same source | seed's shared target | 2.25 s | shared 889 MB |
| Third, after a source comment change | seed's shared target | 16.8 s | shared target |

The same-source run reused Cargo's existing outputs. A source change rebuilt
the workspace crate, so the 2.25 s result is not a promise for active branch
development. These checks do not exercise build-script differences, native
builds, or concurrent tests. Shared targets remain opt-in; the default stays
private until a safe concurrent test strategy is measured.

## See Also

- `../../crates/clud-bin/assets/skills/README.md`
- `launch-setup.md`
- `../DESIGN_DECISIONS.md` (DD-008, DD-039, DD-040 — the retirement of
  `clud-pr`, `clud-fix`, `clud-do`, `clud-pr-merge` in favor of `/goal`)
