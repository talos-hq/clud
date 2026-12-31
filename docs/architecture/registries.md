# Cross-Cutting Registries & Engineering Principles

Extracted from root agent instructions under `GEN-044`. Update every required
registry whenever extending `clud`; omitting one causes silent misbehavior
(passthrough instead of dispatch, stale skill drift, or lint failures).

## Cross-Cutting Registries

### New top-level `Command` subcommand (3–4 places)

1. `Command` enum variant in `crates/clud-bin/src/args.rs`.
2. Dispatch arm in `crates/clud-bin/src/main.rs`.
3. `TOP_LEVEL_SUBCOMMANDS` in `args.rs` (read by `split_known_unknown`); also extend
   `SPLITTER_VALUE_FLAGS` / `SPLITTER_BOOL_FLAGS` for new flags and regenerate
   [`docs/cli-grammar.md`](../cli-grammar.md).
4. `SEPARATOR_OWNING_SUBCOMMANDS` in `args.rs` — required whenever the subcommand
   takes a trailing raw command after `--` (omitting it silently forwards everything
   after `--` as backend passthrough).

### New bundled skill (`crates/clud-bin/assets/skills/*/SKILL.md`)

- Register in `BUNDLED_SKILLS` in `crates/clud-bin/src/skills.rs`; frontmatter must
  parse via a real YAML parser (`soldr cargo test -p clud --lib skills::`).
- `assets/skills/` is the single source of truth (`ci/banned_skill_sources.py`, DD-039).
- When retiring a bundled skill, delete its dir, remove it from `BUNDLED_SKILLS`, and
  add its name to `PURGED_BUNDLED_SKILLS` (DD-040).
- Ask the user whether a new/updated skill should be automatically invocable or
  explicit-only (`disable-model-invocation` / `agents/openai.yaml`); keep
  `managed-by: clud` on patched installs (#2483).

### New bundled tool / hook (`crates/clud-bin/assets/tools/<group>/*.py`)

- Register in `BUNDLED_TOOLS` (`crates/clud-bin/src/tools.rs`) with `include_str!`.
- Add a `bundled_includes_<tool>` guardrail test.
- When retiring a managed bundled tool, add its old relative path to `PURGED_TOOLS`
  in `crates/clud-bin/src/tool_install.rs`.

### New server-side setting (`crates/clud-bin/assets/server-settings.json`)

- Add a `Section` type and `SectionSpec::of::<T>()` entry in `SECTIONS`
  (`crates/clud-bin/src/server_settings/sections.rs`), plus its default in JSON.
- Never bump `schema_version` for additive changes; older builds fetch `main`
  directly. See [`server-settings.md`](server-settings.md).

### New interactive selector / picker

- Implement `selector::Selector` (`crates/clud-bin/src/selector.rs`) and let
  `selector::run` own raw mode and rendering (avoiding POSIX `OPOST` staircase bugs,
  #1063/#1195, DD-073). Register the module in
  `migrated_selectors_never_drive_the_terminal_themselves`.

### New Anthropic-compatible model provider (5 places)

1. `ModelProvider` variant + `ALL` entry in `crates/clud-bin/src/backend.rs`.
2. `--<provider>` clap flag in `args.rs`, symmetric `conflicts_with_all`, `AuthProvider`,
   and `split_known_unknown` flag list.
3. Descriptor row in `provider_registry::ANTHROPIC_COMPAT_PROVIDERS` with frozen
   vault identifier constants and test.
4. Catalog rows in `provider_catalog::MODELS`.
5. Unified gateway probe in `foreground_runtime.rs`, `ConversationRoute`, and
   `failover::route_for` (DD-093).

### Process reaping & raw `std::process::Command` test exemptions

- Express reap/spare decisions against injected `ProcessFacts` in
  `job_orphan_reaper::lifecycle_tests` first (asserting spare + reason).
  Never delete `RUNNING_PROCESS_IS_DAEMON` handling — external tools (`zccache`,
  `soldr`) set it via `running-process`. See [`process-reaping.md`](process-reaping.md).
- Tests genuinely requiring raw `std::process::Command` (because `NativeProcess`
  Job Object containment would alter the subject under test) require a filename-specific
  exemption with rationale in `ci/banned_imports.py`.

### Rolling-latest `soldr` & cross-compilation tools

- Never pin numeric `soldr` versions (`pyproject.toml`, workflows, `./install`,
  Docker helper `ARG SOLDR_VERSION=latest`; DD-120 / DD-173).
- `soldr` owns Apple, Windows-MSVC, and Linux-GNU cross builds. `ci/banned_cross_tools.py`
  bans `cargo xwin`, `xwin`, `XWIN_*`, `osxcross`, `cross build`, `Cross.toml`,
  `cargo zigbuild`, `maturin --zig`, `zig cc`, and hand-rolled `[target.<triple>] linker =`
  for soldr-owned triples. Put `cross-lint: allow` on the exact line for prose docstrings
  that mention a banned name.

## Key Design Decisions Summary

- **YOLO by default:** permission-bypass auto-injected unless `--safe` (DD-002).
- **Backend agnostic:** Claude and Codex via `--claude` / `--codex` (DD-004).
- **Single `LaunchPlan`:** `command::build_launch_plan_for_target`, inspectable via
  `--dry-run` (DD-005, [`launch-plan.md`](launch-plan.md)).
- **Unknown flag passthrough:** unrelated flags forward unchanged; near misses fail
  with clap suggestions; `--` escapes explicitly.
- **OpenRouter:** defaults to DeepSeek (`deepseek/deepseek-v4.1-flash-1214`, DD-249);
  live gateway discovery adds rows to Claude Code's `/model` picker (DD-054,
  [`provider-selection.md`](provider-selection.md)).

## Fleet Design Principles (zackees/ci.yml#163)

### Rust JSON: parse typed records at the boundary

Deserialize known schemas eagerly into Serde structs and enums, including in log
readers and tests. Check typed fields and match variants; do not decode a record
to `serde_json::Value` and discover misspelled keys or missing required fields
through indexing. Keep opaque provider payloads at the wire boundary.
`ci/banned_untyped_json.py` runs under `bash lint` and ratchets explicit
`serde_json::from_{str,slice,reader,value}` decodes into `Value` (type arguments
and annotated bindings) by file and function. It is a syntax guard, not type
inference. Remove migrated entries from `ci/banned_untyped_json.json`; never
raise the budget for new code.

1. **Search before you add.** Reuse existing resolvers, guards, and helpers.
2. **Conflicting implementations get a research issue, not an inline winner.**
3. **Keep behavior changes and refactors apart.**
4. **Refactor first only when you would grow a >200-line function by >50 lines.**
5. **Follow the complexity ratchet (`RUST-018`).** Never split files with `include!`.
6. **Fail fast, and delete before you abstract.** No trait until two real implementations.
7. **Existing boundaries beat generic DRY.** Respect platform/Dylint/crate boundaries.
