---
type: concept
title: "Multicall Binary & Cross-Cutting Registries"
description: "Why clud ships one argv[0] multicall executable and which registries must stay in lockstep when adding subcommands, skills, tools, or providers"
---

# Multicall Binary & Cross-Cutting Registries

## Multicall Invariant

`clud` ships a single executable dispatched on `argv[0]` (`clud-cmd-scan`, `clud-shim`, `python`, `pip`, `rm`, `gh`, …). `tests/test_build_wheel.py` fails if a second shipped `[[bin]]` appears (`DD-121`).

## Lockstep Registries

Forgetting a companion registry fails silently (passthrough instead of dispatch, or skill drift). See [`docs/architecture/registries.md`](../architecture/registries.md) for the full checklists covering:

- `Command` + `TOP_LEVEL_SUBCOMMANDS` + `SEPARATOR_OWNING_SUBCOMMANDS` (`args.rs` / `main.rs` + [`docs/cli-grammar.md`](../cli-grammar.md))
- `BUNDLED_SKILLS` / `PURGED_BUNDLED_SKILLS` (`skills.rs`, `ci/banned_skill_sources.py`)
- `BUNDLED_TOOLS` / `PURGED_TOOLS` (`tools.rs` / `tool_install.rs`)
- `SECTIONS` (`server_settings/sections.rs`) and `ANTHROPIC_COMPAT_PROVIDERS` (`provider_registry.rs`)
- `selector::Selector` (`selector.rs`, preventing POSIX `OPOST` staircase bugs)
