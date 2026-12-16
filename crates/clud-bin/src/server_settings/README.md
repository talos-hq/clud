# server_settings/

Server-side settings (#1192). clud bakes one JSON document into the binary,
refreshes it from `main`, and falls back section by section to the last value
that validated. The end-to-end behaviour is described in
[docs/architecture/server-settings.md](../../../../docs/architecture/server-settings.md),
and the reasoning in
[DD-072](../../../../docs/DESIGN_DECISIONS.md#dd-072-server-side-settings-are-one-baked-in-json-document-with-per-section-last-known-good).

## Files

- `mod.rs` - the public API:
  - the `Section` trait and the `SectionSpec` registry entry;
  - `Document::parse`, which checks `schema_version`;
  - `merge`, the per-section last-known-good fallback;
  - `Snapshot` and `snapshot()`, the values fixed for one process;
  - `built_in()`;
  - the `CLUD_SERVER_SETTINGS*` environment controls.
- `json.rs` - the strict JSON parser. It enforces the size cap and UTF-8,
  strips a byte-order mark, and rejects duplicate keys and trailing content.
- `store.rs` - cache reads and atomic writes, the background refresh the
  caller waits on for a bounded time, the backoff after a failure, and the
  `ureq` fetch.
- `sections.rs` - the `SECTIONS` registry and the section types:
  `CodexSettings`, with `codex()`, `provider_default_model()`, and
  `provider_default_effort()` (server-side Codex "King Champion" default model,
  effort, and latest family map); `CodexCompatibility`;
  `DeepSeekSettings` (`deepseek()`) and `OpenRouterSettings` (`openrouter()`, #3252),
  both wired into `provider_default_model()` and `provider_subagent_model()`;
  `ModelContexts` (#1258), with
  `model_contexts()` and `effective_context_window()`, the exact context
  window for a wire ID (catalog `claude_max_context_tokens` wins, then the
  served OpenRouter datasheet row); and `PerTurnEffort` (#1528), with
  `per_turn_effort()` and `per_turn_effort_enabled()`, the ship-dark flip for
  the direct-route `CLAUDE_CODE_MODEL_CAPABILITIES` injection.

## Callers

- `main.rs` and `daemon/api_session_http.rs` call `provider_default_model` /
  `provider_default_effort` (and `codex_runtime::active_choice()`) for direct
  launches when neither CLI nor saved settings name a model.
- `daemon/http.rs` (`GET /v1/models`, consumed by MCP `list_models`) and
  `codex_bridge.rs` read `codex()` / `codex_runtime` so MCP and gateway clients
  pick up server-side Codex upgrades without a release.
- `foreground_runtime.rs` calls `provider_subagent_model`,
  `effective_context_window`, and `per_turn_effort_enabled` when it builds the
  child environment for an Anthropic-compatible provider — the latter two
  teaching the harness an uncataloged wire ID's exact context window (#1258)
  and enabling the per-turn-effort capability (#1528).

## Adding a section

Follow
[docs/architecture/server-settings.md#adding-a-setting](../../../../docs/architecture/server-settings.md#adding-a-setting).
