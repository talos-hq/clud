# Codex model publication and selection

Issue #1476 separates current Codex model discovery from clud releases. The
strict, small `https://talos-hq.github.io/clud/models/manifest.json` document
contains the latest verified stable Astra, Sol, Luna, and Terra wire IDs, the
active Codex default model and effort (configured via
`models/selection-policy.json` or `workflow_dispatch` inputs, currently Astra
6.3 at medium effort), source, and check time. It is not the installer
`manifest.json` catalog.

`models/publish.py` reads OpenRouter's public OpenAI namespace and
models.dev's public OpenAI catalog; no key is needed. Only exact stable
`gpt-N[.N]-astra`, `gpt-N[.N]-sol`, `gpt-N[.N]-luna`, and `gpt-N[.N]-terra` IDs
can be selected. `python -m models.refresh_openrouter` refreshes the checked-in
`crates/clud-bin/assets/codex-models.json` from the public OpenRouter models
endpoint, and `python -m models.refresh_server_settings` keeps
`crates/clud-bin/assets/server-settings.json` (`sections.codex`) and
`codex-models.json` synchronized on the daily `refresh-model-contexts.yml` run.
The runtime embeds this snapshot and uses its models only when the installed
Codex App Server lists them as locally available. A snapshot newer than the
published document advances an older model version; a later server publication
can still roll a model back. New observations are merged with the last published document, so one or both catalogs
disappearing cannot erase a family or fail the model check. A first
publication has the reviewed bundled snapshot and fallback IDs. The nightly
publisher also applies `models/selection-policy.json`: a model rejected by
the ChatGPT Codex backend is excluded even if public catalogs and the previous
manifest still list it. This permits a Pages rollback for installed clients;
public API availability alone does not prove ChatGPT backend availability. The
workflow skips when a successful manual publication is less than 24 hours old;
manual dispatch always checks. An unchanged selection does not redeploy. A
failed installer-site fetch or invalid prior document also leaves Pages
untouched. Its Pages artifact copies the installer renderer's tested published
file inventory byte-for-byte, including any future static assets.
Conversely, installer publication copies the existing validated model document
into its full-site artifact. The workflows use one deployment concurrency
group, and a model-only change never triggers the expensive release-history
build. Both deployments smoke their own and the other public manifest.

`codex_runtime.rs` fetches that document with a bounded request, parses it
strictly, and checks each advertised ID against the installed Codex App
Server's paginated `model/list` result for local, visible low-effort
availability. A row without valid low-effort metadata is ineligible without
invalidating other rows. The raw published document is cached at
`~/.clud/cache/models/manifest.json`; independently validated last-good Astra, Sol, Luna,
and Terra IDs live at `~/.clud/cache/models/last-good.json`. An older manifest
cache seeds that per-family state during migration. The effective choice is
immutable for a process. Each family independently selects an account-available published ID or
last-good ID. A newer snapshot can advance an older publication when its
version is higher and the account lists it; a later publication can roll back
the selection. If none is usable, the reviewed fallback is used. An
unavailable Luna cannot downgrade Sol. Explicit CLI and saved provider
selections continue to outrank this default. The stable Claude discovery ID
`clud-claude-codex-sol` maps to the current wire ID; the Claude argv remains
synthetic while bridge requests and native Codex argv carry the real model.
The direct Claude bridge preserves the launch's resolved wire ID when Claude
sends that selection's discovery ID, so `--model` does not get replaced by a
later dynamic family lookup.
`--dry-run` includes the selected family's actual `codex_model_source` for a
dynamic Astra, Sol, Luna, or Terra selection.

## Verify a Claude launch and promote a release

Run this before opening a session to distinguish a server default from a
saved model or an explicit override.

```sh
clud --codex --harness claude --dry-run | jq '{codex_model, codex_model_source, model_selection}'
```

Claude keeps the synthetic ID in its banner. The model picker and initial
status line show the resolved wire ID. After a request returns usage, the
status line shows the last main request as `last gpt-6.3-astra@medium`
and counts tokens from recognized side calls and agents without replacing
the main label. The separate effort control can
change before the next turn. These labels describe the request sent by the
bridge and do not attest to the provider's internal deployment.

For a rolling default, set `default_codex_family` to `astra` and
`default_codex_effort` to `medium` in `models/selection-policy.json`, without
a fixed `default_codex_model`. This follows stable releases within that family.
For a promotion or rollback, use the
[server settings refresh](server-settings.md#the-codex-section) and review
the resulting policy, snapshot and `sections.codex` together. A valid remote
server setting takes precedence over the Pages manifest on normal launches.
Changing Pages alone may leave that setting in effect. Verify a fresh launch
after cache refresh and check a real turn. Adding a new family requires
client catalog and validator support.

For local verification, run `bosn run --task model-manifest-test`,
`bosn run --task codex-all-lib-test`, and
`bosn ci run --workspace . --workflow .github/workflows/model-pages.yml --job build-site --trigger pr --wait`
(bosn stubs `actions/configure-pages`); only the Pages deployment API needs
GitHub.
