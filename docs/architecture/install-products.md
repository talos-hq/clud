# `clud install <product>` — installing other agent products

`clud install hermes`, `clud install hermes-slim` and `clud install talos`
install a *product*: a separate
agent application that clud does not own but must hand a working
configuration to. `clud setup` (#2219,
[setup-command.md](setup-command.md)) sets up **clud**; `clud install` puts a
**product** on the machine and then configures it. The two never merge: a bare
`clud setup` keeps its current meaning, and `clud setup <product>` is an exact
alias of `clud install <product>`.

Canonical spelling is `install`. The command's job is installing a product, and
`install` reads correctly in the log lines an operator looks for
(`install: fetched hermes bootstrap`, `install: migrated 1 provider`). `setup`
stays as the alias because the products' own entry points are called
`setup` (`hermes setup clud`), and an operator who has just read that page
should find the clud side under the same word.

## Products

The registry is a table in `crates/clud-bin/src/install/products.rs`; it holds
no logic beyond product identity, so adding a product does not touch the
runner.

| Target | Product | Bootstrap | Default dir | Config the configure step writes |
| --- | --- | --- | --- | --- |
| `hermes` | official Nous Research Hermes Agent | `https://hermes-agent.nousresearch.com/install.sh` — clone plus bootstrap | `$HERMES_HOME/hermes-agent` (`~/.hermes/hermes-agent`) | `$HERMES_HOME/config.yaml` |
| `hermes-slim` | Hermes Slim (`talos-hq/hermes-slim`) | `slim/install.sh` — downloads one prebuilt bundle and checks its `.sha256` | `~/.hermes-slim` | `$HERMES_HOME/config.yaml` |
| `talos` | talos (`talos-hq/talos`) | `scripts/install.sh` — clone plus bootstrap | `~/.hermes` | `$HERMES_HOME/config.yaml` |

**Hermes means official Hermes Agent** (#3657, #3709). `hermes` never resolves
to Slim, never offers it and never falls back to it; Slim needs its own name.

> **Changed meaning.** Up to clud 2.8.96, `clud install hermes` and
> `clud setup hermes` installed Hermes Slim. A script that relied on that must
> now say `hermes-slim`. Nothing is migrated or removed: an existing
> `~/.hermes-slim` stays where it is, and existing settings in `~/.hermes` are
> kept. Both products provide a `hermes` command, so check
> `command -v hermes` after installing one beside the other.

On Windows, `clud install hermes` names the official installer and exits `2`:
clud runs shell bootstraps only, and choosing between the Store, the MSIX and
`install.ps1` is #3657. `--dry-run` and `--configure-only` still work there.

The `hermes-slim` and `talos` bootstraps are fetched from the product's
repository at a ref, the `hermes` one from its vendor URL. All are shell scripts
cached under `~/.clud/cache/install/<product>/`. The fetch is
capped, and the script's sha256 is printed so an operator can compare it with
the repository's own copy. `--ref` chooses another ref; the default is the
product's default branch. There is no compiled-in version of the product:
`--version` is passed straight through to the product's own installer.

`hermes` refuses `--ref` and `--version` with exit `2` before fetching: its
installer is one published script without a version flag. It installs the latest
stable release by default; `-- --channel main` and `-- --commit SHA` hand the
installer its own selectors.

## Grammar

```
clud install [--dry-run] [--yes|-y] [--dir DIR] [--target DIR] [--ref REF]
             [--version V] [--no-configure] [--configure-only]
             [--migrate-credentials] [--migrate-provider ID]... <PRODUCT> [-- INSTALLER_ARGS...]

clud setup   ... same options ... <PRODUCT> [-- INSTALLER_ARGS...]
```

Exit codes match `clud setup`: `0` success, `2` refused or impossible request
(unknown product, no terminal without `--yes`, missing prerequisite), `1` a step
failed. Every step reports what it found, so a rerun is safe.

- `--dry-run` prints the resolved product, the bootstrap URL, the target
  directory, and the provider settings that would be migrated. It fetches
  nothing, runs nothing, and writes nothing. Works without a terminal.
- `--configure-only` skips the bootstrap and runs only the configure step.
  This is what `hermes setup clud` and `talos setup clud` call.
- `--configure-only --target DIR` writes `DIR/config.yaml`: the explicit
  Hermes home takes precedence over `HERMES_HOME`, then the default `~/.hermes`.
  For example, `--target /path/to/desktop-hermes` configures the desktop home.
  Without `--configure-only`, `--target` keeps its installer-directory meaning.
  `--dir` always selects the bootstrap installation directory, not the config
  home. It remains mutually exclusive with `--target`; normal installation
  config still uses `HERMES_HOME` or `~/.hermes`. Dry runs print both paths.
- `--no-configure` installs and stops. It also skips the product's own setup
  where its installer has a flag for that: `--non-interactive` for `hermes`,
  `--no-setup` for `hermes-slim`. `talos` is unchanged.
- `--yes` runs without prompts; it never migrates credentials unless
  `--migrate-credentials` or `--migrate-provider ID` is also given. For `hermes`
  it also passes `--non-interactive`, because the official wizard reads
  `/dev/tty` even when stdin is not a terminal; run `hermes setup` afterwards.
- Without a terminal and without `--yes`, the command exits `2` at once naming
  `--yes`. It never waits for input it cannot get.

## Steps

1. **Resolve.** Unknown target exits `2` and lists the known targets.
2. **Fetch.** Download the bootstrap into the cache, refusing anything larger
   than the size cap, and record its digest.
3. **Install.** Run the bootstrap with the caller's terminal inherited, so the
   product's own setup wizard sees a tty, with `INSTALLER_ARGS` appended.
   `--dir` is translated into the product's own directory variable
   (`HERMES_SLIM_DIR` / `HERMES_INSTALL_DIR`), never into a flag the product
   might not have. The script runs through its own shebang — hermes-slim's is
   `#!/bin/sh`, talos' is `#!/usr/bin/env bash`, so naming one interpreter would
   break the other — and the extra arguments are appended as-is, because a bare
   `--` is hermes-slim's "hand the rest to setup" but an error for talos. The
   child's exit status is the step's verdict; its output is the caller's
   terminal, so clud reports the status and does not re-read it. The child runs
   through `running-process`, like every other spawn in clud. Inside a
   `clud remote` session the session's proxy and harness variables are removed
   from its environment, so a product's setup cannot save a session token.
4. **Configure.** This is clud's own work, below.
5. **Report.** Print the command for a later reconfigure:
   `clud install hermes --configure-only`, since official Hermes has no `clud`
   setup section, or `<product> setup clud` for the other two.

## Configure: migrating clud's provider credentials

Zach's requirement: if clud already holds provider credentials, the user is
asked whether to migrate them into the freshly installed product; if it holds
none, the step is skipped and says so.

- **What is offered.** Every provider clud can read a stored key for —
  `openrouter`, `deepseek`, `kimi` — plus the provider clud is currently
  configured to use. Claude subscription credentials are not migrated.
- **The Codex gateway.** When clud holds a Codex credential that
  `clud serve --codex` accepts, the offer also lists `clud-codex`. Migrating
  it writes `providers.clud-codex` with `base_url: http://127.0.0.1:8317/v1`,
  `api_mode: chat_completions`, and clud's durable serve client token as
  `api_key`, created on first use. The Codex subscription credential itself
  never leaves clud: the product reaches Codex only through `clud serve
  --codex`, which must be running on the default port for the entry's models
  to appear in the product's model picker.
- **Provider selection.** Interactive configuration shows a checkbox list of
  available provider IDs, initially unchecked. Space toggles, Enter copies only
  the selected providers, and Esc cancels. Credentials for unselected providers
  are never copied. `--yes` alone still leaves every provider alone.
  `--yes --migrate-credentials` retains the all-provider migration behavior.
  `--migrate-provider ID` is repeatable and explicitly opts into only those
  providers, even if `--migrate-credentials` is also present. Unknown IDs or
  unavailable requested credentials fail before copying any provider.

  To configure only the subscription gateway without importing OpenRouter:

  ```sh
  clud install hermes --configure-only --yes --migrate-provider clud-codex
  ```

  On Linux this also installs and enables the persistent user gateway; see
  [managed Codex gateway](standalone-gateway.md#managed-codex-gateway-for-hermes).
- **What is written.** The product's own config format, never another file of
  clud's: `providers.<name>.base_url` and `providers.<name>.api_key`. Model
  selection stays the product's own choice: clud has no saved model to hand
  over on this path, so guessing one would be worse than leaving it. The write is
  an edit of an existing document, not a replacement: unknown keys, comments
  and other providers are preserved, an existing value is replaced in place,
  and a parse failure aborts with the file left byte-identical. The edit is
  staged to `config.yaml.clud-new` and renamed, so a partial write cannot
  leave a broken config.
- **A secret is never printed.** It goes from the credential store straight into
  the written file, and the report names the file and the provider, never the
  value. `--dry-run` names the file and the keys it would set.
- **A launch never migrates.** This extends the boundary in
  [setup-command.md](setup-command.md): only `setup`/`install` may read provider
  settings or another product's config. A normal launch, `run`, `serve`, the
  daemon and `doctor` read no product config.

## The product side: `hermes setup clud`, `talos setup clud`

This applies to hermes-slim and talos. Each gains a `clud` section in its own `setup`, next to
`model|tts|terminal|gateway|tools|telemetry|agent`:

```
hermes setup clud [--print] [--yes]
talos  setup clud [--print] [--yes]
```

It does not reimplement configuration. It checks `clud` on `PATH` and runs
`clud install <product> --configure-only --target <dir>` with the terminal
forwarded, so migration, prompting and writing stay in one implementation and
cannot drift from `clud install`. `--print` shows the command and the clud
version it would call, and changes nothing. Without clud on `PATH` the section
prints the install line and exits `2` rather than guessing a config format.

## Why the product does not read clud's state itself

Reading `~/.clud` from a product would put clud's credential store, its
settings schema and its versioning into two more codebases, which is how the
two-sided `clud setup` import (#2606) is already kept in one place. The single
door is the clud binary the user installed.

## Code

[`install/products.rs`](../../crates/clud-bin/src/install/products.rs) (the
registry), [`install/command.rs`](../../crates/clud-bin/src/install/command.rs)
(resolve, fetch, run), [`install/configure.rs`](../../crates/clud-bin/src/install/configure.rs)
(the vault read and the config editor), and
[`install/migration.rs`](../../crates/clud-bin/src/install/migration.rs)
(provider selection before credential values are copied).

## Testing

Unit tests live with the code and run in the `clud` lib target:

- `install::products` — every target resolves to itself, lookup ignores case,
  targets are unique and lowercase, `hermes` resolves to the vendor URL on every
  host family and `hermes-slim` to its repository at a ref.
- `install::command` — unknown target refused with the known ones, `--dry-run`
  reporting the plan and writing nothing, a terminal-less install refused before
  any fetch, `--dir` and `--target` mutually exclusive, `--configure-only`
  installing nothing, the bootstrap executing through its own shebang with the
  directory variable and the extra arguments set, a failing bootstrap reporting
  its exit status, `--no-configure` and `--yes` reaching the product's setup,
  official Hermes refusing `--version` and `--ref`, and the remote session's
  proxy variables staying out of the bootstrap.
- `install::configure` — the OpenAI-compatible URL derived from the registry's
  Anthropic one, an empty document gaining a `providers:` block, a new provider
  joining an existing mapping with comments intact, an existing provider's
  values replaced in place, a missing key added, a document that does not parse
  refused byte-identical, the offer summary secret-free, and nothing stored
  writing nothing.

- `install::migration` — an empty interactive selection, selecting only Codex,
  cancellation, repeatable explicit subsets, and the migrate-all opt-in.
- `tests/test_install_migration.py` — subprocess checks for provider selection
  and explicit Hermes home precedence without changing a live gateway.

- `tests/integration/cli/install_products_cli.rs` drives the command as a
  process: `--help` naming every product and the configure flags, `clud setup
  hermes --dry-run` producing byte-identical output to `clud install hermes
  --dry-run`, an unknown product refused with exit 2, a dry run writing nothing,
  a configure-only run leaving the config alone when clud holds no credentials,
  a migration writing `providers.openrouter` into a comment-bearing
  `config.yaml` while never printing the key, `--yes` declining to migrate,
  and an unparseable config left byte-identical.
