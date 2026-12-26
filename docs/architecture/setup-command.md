# `clud setup`

`clud setup` takes a machine from a downloaded `clud` to a working one in one
command (#2219). It owns no install logic of its own; each step calls the code
another entry point already uses.

| Step | What it does | Implementation |
| --- | --- | --- |
| 1. Aliases | Links the interpreter aliases (`python`, `pip`, ...) under the per-build `shims` directory (DD-203) to the running `clud` | `shim_install::extract_shims_at`, the same call every launch makes |
| 2. Provider | OpenRouter, Claude, Codex, or Antigravity; stores an OpenRouter key; picks an OpenRouter model; saves the default launch target | `self_install::setup` (the flow drafted in #2223) |
| 3. Bundled assets | Installs [supported skills](skill-system.md) for the selected frontend, plus Claude agents and workflows where applicable | `skills::install_primary_at` |
| 4. Shell activation | Only with `--write-profile`: runs the native installer for this version, which owns every shell-profile and PATH edit | `self_install::entry::install_current_with_profile` |

Code: [`setup_command.rs`](../../crates/clud-bin/src/setup_command.rs),
[`self_install/setup.rs`](../../crates/clud-bin/src/self_install/setup.rs).

The private Hermes integration boundary also exposes reference-only personality
resolution for opt-in launches; see [optional context](optional-context.md).

## Flags and exit codes

```
clud setup [--dry-run] [--yes|-y] [--provider claude|codex|openrouter|antigravity] [--write-profile] [--import-hermes]
clud setup --check
```

- `--dry-run` prints every step and what is already in place, and writes
  nothing (no aliases, settings, credential or lock files). It works without a
  terminal.
- `--yes` runs without prompts. Without `--provider` it keeps the saved
  provider; with none saved it prefers OpenRouter when an OpenRouter key is
  stored or exported (#2752), else Claude. An OpenRouter key then comes from
  the vault or `OPENROUTER_API_KEY`; with neither, setup exits 2 and says so.
- Without a terminal and without `--yes`, setup exits 2 at once with a
  message naming `--yes`. It never waits for input it cannot get.
- `--provider` skips the provider menu.
- After the provider step, setup checks the frontend that provider launches
  through: Claude Code for `claude` and `openrouter`, Codex for `codex`
  (#2755). A missing frontend is installed with the same bootstrap the launch
  path uses (`backend_bootstrap::resolve_backend_path`): interactive setup
  asks first, `--yes` installs without asking, `--dry-run` only reports it,
  and a failed or declined install exits 1 with the manual install command.
  `--check` also exits 3 when the saved provider's frontend is missing.
- `--check` changes nothing and prompts for nothing. It exits 0 when a
  provider is saved (and, for OpenRouter, a key is stored or exported) and 3
  when setup still needs to run. `installer/install.sh` uses it to ask
  `Set up clud now? [y/n]` on the terminal right after installing, then runs
  the installed binary's `clud setup` by full path (`--no-setup` skips the
  offer; without a terminal it is never asked). The OpenRouter model menu
  lists `deepseek/deepseek-v4.1-flash-1017` first, as the default.

Exit 0 on success, 2 for a refused request, 1 when a step fails.

## Idempotency

Each step checks first and reports what it found: `aliases: all N already
installed`, `credentials: OpenRouter key already stored`, `provider: already
claude`. A rerun changes nothing that is already in place.

## What it does not touch

Without `--write-profile`, setup never edits a shell profile, the User PATH,
or anything outside `~/.clud`, matching the installer's
`--no-modify-path` contract ([native-installer.md](native-installer.md)).
Claude and Codex keep their own subscription logins; setup stores no
credential for them. A credential value is never printed: the OpenRouter key
goes from the masked prompt or the environment straight into the existing
credential store (`provider_auth`).

## The installer runs the same provider step

After a complete interactive install (not `--yes`, not `--installer-json`,
and only with a terminal), the native installer calls
`setup_command::run_provider_step_interactive`, which runs `clud setup`'s
step 2 unchanged: one implementation, two entry points. #2223 drafted this
chaining with its own copy of the flow, plus a "Start right now?" launch
offer that was not carried over.
