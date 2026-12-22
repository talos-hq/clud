# Research Report: Codex on Claude Code Context Headroom, Compaction & Task Retention (#3361)

**Date:** 2026-12-22
**Baseline commit:** `e408e36a` (`clud 2.8.83`, post-#3360)
**Tested local harness/CLI versions:** Claude Code `2.1.355`, `codex-cli 0.179.0`, native `models_cache.json` fetched `2026-12-22T07:26:21Z`
**Live provider calls made:** **0** (strictly offline synthetic endpoints and controlled local Responses upstream; no live sweep authorization requested or assumed).
**Production default changes made:** **None** (per #3361 scope; all recommended implementation fixes are filed as scoped RED → GREEN follow-up issues: [#3363](https://github.com/talos-hq/clud/issues/3363), [#3364](https://github.com/talos-hq/clud/issues/3364), [#3365](https://github.com/talos-hq/clud/issues/3365)).

---

## Executive Summary

1. **Decision on current knobs (`872,000` / `180,000`):** **KEEP** `CLAUDE_CODE_MAX_CONTEXT_TOKENS=872000` and `CLAUDE_CODE_AUTO_COMPACT_WINDOW=180000` as the shared `CodexBridge` defaults for now.
   - Paired offline sweeps on real Claude Code `2.1.355` prove that lowering `CLAUDE_CODE_MAX_CONTEXT_TOKENS` from `872,000` to `258,400` while holding `CLAUDE_CODE_AUTO_COMPACT_WINDOW=180,000` constant produces **zero behavioral difference** (`exact_trigger = 147,000` on both; identical `max_tokens=32000`, request shapes, and message shrink `8 → 5`).
   - Raising the auto-compact window to `200,000` shifts the trigger from `147,000` to `167,000`, which **fails** our deterministic #3351 persistent-drop simulation (`1/28` sessions over budget, min headroom `-95,433`) and leaves only `~91K` headroom below Astra's `258.4K` effective default during `+95K–105K` tool bursts.
   - Bounded shell tool outputs (`CLUD_TOOL_RESULT_MAX_BYTES=4096`) plus a high-water-mark occupancy guard cut compaction cycles by **21%** (`44` vs `56` cycles across 28 held-out sessions) and raise cache reuse (`0.790` vs `0.770`) **without** raising the compaction threshold or sacrificing headroom.
2. **Critical P1 lifecycle defect uncovered during E2E testing (#3363):**
   - On `clud --codex --harness claude` (`e408e36a`) with Claude Code `2.1.355`, **every `PreCompact`, `SessionStart(clear)`, and `SessionStart(compact)` HTTP hook is rejected by the bridge with `HTTP 401 bearer_mismatch`** because Claude Code `2.1.355` strips `ANTHROPIC_AUTH_TOKEN` from HTTP hook `allowedEnvVars` interpolation (sending literal `"Authorization: Bearer"`). Using `CLUD_GATEWAY_TOKEN` (which `--unified` already uses) interpolates cleanly.
   - Furthermore, Claude Code `2.1.355` fires **`PostCompact` (`trigger: "auto"`)** — *not* `SessionStart(source="compact")` — after automatic compaction, and `clud`'s `/_clud/context/compact-finished` neither registers nor accepts `PostCompact` (rejects with `HTTP 400 context_control_body`).
   - Finally, a late `SessionStart(compact)` arriving after a completed post-compact user turn **silently deletes that real completed turn** via `ConversationHistory::finish_compaction`'s `self.items.truncate(len)`.
   - **Implication:** Any policy optimization on top of the current bridge is partially blind until #3363 restores working `PreCompact` / `PostCompact` / `/clear` synchronization.
3. **Dynamic Sol resolution & mid-session switching gaps (#3364):**
   - `codex-sol` resolves dynamically to `gpt-6.2-sol` (`500K` native default / `475K` effective), whereas static `provider_catalog::MODELS` still lists `gpt-6-sol` (`272K` / `258.4K`).
   - Because `route_plan::context_policy` uses exact static `model_by_wire_id("gpt-6.2-sol")` (`None`), dynamic `gpt-6.2-sol` loses `CLAUDE_CODE_AUTO_COMPACT_WINDOW` on pinned `--unified` (recreating `872K / unset`) and loses **both** context env vars on remote proxy sessions (`built_in_context_policy`).
   - Switching Astra → Sol mid-session and firing `PreCompact` sends `/v1/responses/compact` with the stale launch default (`gpt-6.3-astra`) instead of the active model (`gpt-6.2-sol`), because `codex_pipeline.rs:1174` hardcodes `self.default_model.model`.
4. **Diagnostic blind spots (#3365):**
   - `transcript_report.py` cannot detect negative context drops (`167,425 → 10,653`) and misses `codex_sse.rs`'s exact error text (`"upstream rejected this request because its context is too long"`).
   - `BridgeLog` drops all telemetry permanently once it hits `1 MiB` (`bridge_log.rs:88`), with no bounded summary counters persisted on shutdown.
5. **Newer Astra/Sol repeated-summary retention (D1–D4):**
   - **Mechanics vs model quality cleanly separated:** Offline deterministic suites validate compaction mechanics, exact-once workflow guards, and our executable D1–D5 scoring rubric (`policy_sim.py`).
   - Whether `gpt-6.3-astra` / `gpt-6.2-sol` retain more knowledge than `gpt-6-sol` at **equal cycle counts** (1/3/5/10 summaries) vs natural settings is explicitly marked **`open` (unverified)** because live provider sweeps were not authorized. The ready-to-run rubric, seeded fixtures (`F01–F08`, `13/16` workflow), and pilot-variance sizing protocol are published in `fixtures.py` and `policy_sim.py`.

---

## Exact Reverse-Engineered Compaction Formula (Claude Code `2.1.355`)

Binary search (`bench/codex_context_3361/results/phase2_exact_thresholds.json`) verified to **±1 token** on real Claude Code `2.1.355` (`at_trigger = True`, `at_trigger_minus_1 = False` on all 13 arms):

```text
effective_window = min(CLAUDE_CODE_MAX_CONTEXT_TOKENS, CLAUDE_CODE_AUTO_COMPACT_WINDOW)
                   - min(max_output_tokens, 20_000)

threshold = min(floor(PCT / 100 * effective_window), effective_window - 13_000)   # if CLAUDE_AUTOCOMPACT_PCT_OVERRIDE set
          = effective_window - 13_000                                             # otherwise

occupancy = input_tokens + cache_read_input_tokens + cache_creation_input_tokens
            + output_tokens + estimated_pending_tool_result_tokens
```

| Probe | `MAX_CONTEXT` | `AUTO_COMPACT_WINDOW` | `PCT` | `max_tokens` sent | `output_tokens` | Exact trigger (`input_tokens`) | Effective sum (`+output+22`) | Reserve (`window - sum`) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `w180k_o0` | 872,000 | 180,000 | — | 32,000 | 0 | **146,978** | **147,000** | 33,000 |
| `w180k_o800` | 872,000 | 180,000 | — | 32,000 | 800 | **146,178** | **147,000** | 33,000 |
| `w180k_o10000` | 872,000 | 180,000 | — | 32,000 | 10,000 | **136,978** | **147,000** | 33,000 |
| `w180k_o0_maxout8k` | 872,000 | 180,000 | — | 8,000 | 0 | **158,978** | **159,000** | 21,000 (`8K+13K`) |
| `w180k_o0_maxout64k` | 872,000 | 180,000 | — | 64,000 | 0 | **146,978** | **147,000** | 33,000 (`min(64K,20K)+13K`) |
| `w160k_o0` | 872,000 | 160,000 | — | 32,000 | 0 | **126,978** | **127,000** | 33,000 |
| `w200k_o0` | 872,000 | 200,000 | — | 32,000 | 0 | **166,978** | **167,000** | 33,000 |
| `w220k_o0` | 872,000 | 220,000 | — | 32,000 | 0 | **186,978** | **187,000** | 33,000 |
| `ceil258400_unset_o0` | 258,400 | unset | — | 32,000 | 0 | **225,378** | **225,400** | 33,000 |
| `ceil872000_unset_o0` | 872,000 | unset | — | 32,000 | 0 | **838,978** | **839,000** | 33,000 |
| `pct50_872k_w180k_o0` | 872,000 | 180,000 | 50 | 32,000 | 0 | **79,978** | **80,000** | `50% * (180K-20K)` |
| `pct50_872k_unset_o0` | 872,000 | unset | 50 | 32,000 | 0 | **425,978** | **426,000** | `50% * (872K-20K)` |
| `sol_w180k_o0` | 872,000 | 180,000 | — | 32,000 | 0 | **146,978** | **147,000** | 33,000 (model-invariant) |

---

## Native Metadata Provenance (A1) & Model Resolution (A2)

Snapshot from local `~/.codex/models_cache.json` (`client_version: 0.179.0`, `fetched_at: 2026-12-22T07:26:21Z`) vs `crates/clud-bin/src/provider_catalog.rs` and `assets/server-settings.json`:

| Wire ID | Native `context_window` (reported) | `effective_%` (reported) | Inferred effective | Native `max_context_window` (reported) | `supports_experimental_context` | `clud` catalog `max` / `compact` | Empirically demonstrated bridge hard limit |
|---|---:|---:|---:|---:|:---:|---|---|
| `gpt-6.3-astra` | 272,000 | 95% | 258,400 | 872,000 | `false` | 872,000 / 180,000 | **Open** (no live overload run) |
| `gpt-6-sol` | 272,000 | 95% | 258,400 | 872,000 | `true` | 872,000 / 180,000 | **Open** |
| `gpt-6.1-sol` | 500,000 | 95% | 475,000 | 872,000 | `false` | 872,000 / 180,000 | **Open** |
| `gpt-6.2-sol` | 500,000 | 95% | 475,000 | 872,000 | `false` | 872,000 / 180,000 *(dynamic)* | **Open** |
| `gpt-6.1-terra` | 500,000 | 95% | 475,000 | 872,000 | `false` | 872,000 / 180,000 | **Open** |
| `gpt-6-luna` | 272,000 | 95% | 258,400 | 872,000 | `true` | 872,000 / 180,000 | **Open** |

- **Extended-context opt-in:** `codex_translate.rs:425` (`ResponsesRequest`) sends **only** `model`, `input`, `stream`, `store: false`, `include`, `instructions`, `tools`, `tool_choice`, `parallel_tool_calls`, `reasoning`, `prompt_cache_key`, `service_tier`. `codex_upstream.rs:58` sends `OpenAI-Beta: responses=experimental` and `version: 0.171.0`. The bridge **never** sends any extended-context opt-in parameter or `max_output_tokens` cap (the ChatGPT subscription endpoint rejects a hard output-cap field).
- **Silent Sol generation shifts (A2):** `codex_runtime::active_choice()` resolves `codex-sol` (`clud-claude-codex-sol`) to `gpt-6.2-sol` when `server-settings.json` / `codex-models.json` (`checked_at: 2026-12-15`) and `codex app-server` agree, but falls back to `FALLBACK_SOL = "gpt-6-sol"` (`272K` default vs `500K`!) if offline/stale without `prefer_server_settings` or `last-good.json`. Static rows `codex-sol-6.1` (`gpt-6.1-sol`) and `codex-terra-6.1` (`gpt-6.1-terra`) never shift. Role aliases pin `opus → clud-claude-codex-astra` (`gpt-6.3-astra`) and `sonnet → clud-claude-codex-terra` (`gpt-6.1-terra`).

---

## Configuration Precedence Table (A4)

Verified empirically on compiled `target/debug/clud` (`e408e36a`) via `--dry-run` and code inspection of `route_plan.rs`, `launch_context.rs`, and `remote_connect/proxy.rs`:

| Route | `CLAUDE_CODE_MAX_CONTEXT_TOKENS` | `CLAUDE_CODE_AUTO_COMPACT_WINDOW` | `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE` | `DISABLE_AUTO_COMPACT` | Consistency / Gaps |
|---|---|---|---|---|---|
| `CodexBridge` (`--codex --harness claude`) | **`set(872000)`** — overwrites ambient (even lower user cap `258400` or invalid string) | **`set(180000)`** — overwrites ambient (even lower `120000`) | **Passthrough** (ambient active; scales `180K` window) | **Passthrough** (disables auto-compact completely!) | Dry-run & launch agree; lower user cap silently raised (#3364) |
| `Direct` (`--deepseek`, `--kimi`, `--openrouter`) | **`set_default(catalog/served)`** — ambient wins (invalid non-numeric string blocks default!) | Scrubbed then **`set(catalog)`** | Passthrough | Passthrough | Consistent negative control |
| `Unified` unpinned (`--unified`) | **`set_default` skipped** (`None`) — ambient or Claude 200K fallback | **Unset** (`None`) | Passthrough | Passthrough | Switching to Codex mid-session lacks `872K/180K` |
| `Unified` pinned (`--unified --allow-model ...`) | **`set_default`** from `effective_context_window` | **`set`** from static `model_by_wire_id` (**`None` for dynamic `gpt-6.2-sol`!**) | Passthrough | Passthrough | `launch_context.rs` disagrees (`Unset` vs `Unknown`); `gpt-6.2-sol` drops `180K` (#3364) |
| `Remote` (`SessionProxy::environment`) | Drops blank; keeps ambient; else `built_in_context_policy` (**`None` for `gpt-6.2-sol`!**) | Scrubs ambient; sets `built_in_context_policy` (**`None` for `gpt-6.2-sol`!**) | **Scrubbed** | Passthrough | Missing dynamic `gpt-6.2-sol` coverage (#3364) |
| `Native` (`--claude` / `--codex` native) | Untouched (ambient passes through) | Untouched | Untouched | Untouched | Negative control verified |

---

## Complete 25-Question Status Matrix (`A1–E4`)

| ID | Status | Summary of Findings & Evidence | Missing Evidence / Next Experiment |
|---|---|---|---|
| **A1** | **Answered (partial live gap)** | Native `models_cache.json` (`0.179.0`, `2026-12-22`): Astra `6.3` & `gpt-6-sol` report `272K` default / `95%` effective (`258.4K`) / `872K` max; `gpt-6.1-sol`, `gpt-6.2-sol`, `gpt-6.1-terra` report `500K` default / `95%` (`475K`) / `872K` max. Bridge sends no extended-context opt-in and no `max_output_tokens` (`codex_translate.rs:425`). Claude occupancy includes `input + cache_read + cache_creation + output` (`phase2_exact_thresholds.json`). | Live provider hard-rejection boundary per wire ID is **open** (no live overload permitted without owner auth). |
| **A2** | **Answered** | `codex-sol` resolves dynamically via `codex_runtime::active_choice()` (`server-settings.json` / `codex-models.json` → `gpt-6.2-sol`, offline fallback → `gpt-6-sol`). `codex-sol-6.1` stays `gpt-6.1-sol`. Role aliases map `opus → clud-claude-codex-astra` (`gpt-6.3-astra`), `sonnet → clud-claude-codex-terra` (`gpt-6.1-terra`). Verified on `HEAD` `--dry-run` and `phase3_lifecycle.json`. | None (offline resolution fully traced). |
| **A3** | **Answered** | Paired sweep holding `180K` constant across `258.4K`, `272K`, `475K`, `500K`, `872K` (`phase2_sweep.json`, `phase2_exact_thresholds.json`): **identical** trigger (`147,000` / `150,000` on #3360 trace), identical `max_tokens=32000`, identical request shape and `8→5` message shrink. Ceiling only affects the UI denominator and fallback trigger if `AUTO_COMPACT_WINDOW` is unset. | None. |
| **A4** | **Answered** | Full precedence table built and verified on `HEAD` binary across `CodexBridge`, `Direct`, `Unified`, `Remote`, and `Native`. Uncovered 4 concrete inconsistencies (`gpt-6.2-sol` dropping compact window on `--unified`/remote, `launch_context.rs` unified mismatch, lower user cap overwritten on `CodexBridge`, `DISABLE_AUTO_COMPACT=1` silently disabling compaction). Filed as **#3364**. | None. |
| **A5** | **Answered (contradicted safe-switch assumption)** | Process-wide `CLAUDE_CODE_AUTO_COMPACT_WINDOW` cannot shrink live when switching Sol `6.2` (`475K`) → Astra `6.3` (`258.4K`). Furthermore, `phase3_lifecycle.json` (`a5_switch_and_reactive`) proved `PreCompact` after switching Astra → Sol sends `/v1/responses/compact` with stale `model: "gpt-6.3-astra"` (`codex_pipeline.rs:1174`). Unknown models fail closed (`400`), `claude-*` substitutes default (`200`). Conservative shared `180K` is the only safe process-wide policy today. | Live cross-model compaction compatibility after #3364 fix. |
| **B1** | **Answered** | `codex_sse.rs:584,918` sets `message_start` usage to `{0, 0}` and emits `message_delta` with `input_tokens = total - cached`, `cache_read_input_tokens = cached`, `output_tokens = output`. `phase2_sweep.json` (`cache_cold0/half50/warm95`) & `phase2_exact_thresholds.json` prove Claude Code `2.1.355` sums `input + cache_read + cache_creation + output` with zero double-counting. Omitted/zero usage frames do **not** trigger compaction (`zero_and_omitted_after_140k`: `compact=0`). | None. |
| **B2** | **Bounded (partial open)** | Controlled replays (`phase2_sweep.json`, `phase4_policy_sim.json`) bound the `167,425 → 10,653` / `108,512 → 13,483` discontinuity: `codex_sse.rs` arithmetic cannot manufacture a 93% drop from valid Responses totals; `transcript_report.py` hides negative drops (`context_jumps` is positive-only); and `BridgeLog` truncated 22s before #3351's first 400. Candidate causes narrowed to upstream-reported reduced usage (side/sub-request attribution, silent provider truncation/reset, or route/prefix reset) — **not** SSE subtraction math. Exact upstream cause in #3351 remains unobservable from truncated logs. | Needs bounded post-truncation bridge counters (#3365) on future sessions to distinguish upstream usage reset from request-class shift. |
| **B3** | **Answered** | `phase3_lifecycle.json` (`protocol_driver` `seq 8–10`) proved concurrent main (`session-*-main`), tool-less side calls (`session-*-main-side-*`), and subagents (`session-*-agent-*`) are isolated in separate `ConversationStore` entries and `prompt_cache_key`s, with the 2-worker admission queue serializing the 3rd request (`admission_queued`/`admission_acquired`, `wait_ms=5`) without mixing histories. | Interleaved Claude-side usage attribution across concurrent subagent streams in long interactive sessions remains worth monitoring. |
| **B4** | **Answered** | `phase3_lifecycle.json` (`c3_provider_compact_200` `seq 1–5`): canonical Responses history carries opaque `reasoning` items (`encrypted_content`) and `compaction` items absent from Claude's Messages display array; after #3277 reseed (`seq 4`), canonical items dropped `reasoning: 2 → 0` while body jumped `33,266 → 38,400` bytes due to Claude's `~5.1 KiB` summarize prompt. Item counts and UTF-8 bytes diverge from provider token counts and must never be equated. | Calibration ratios per workload against real provider tokenizers require live token-count data (**open**). |
| **B5** | **Answered (partial live gap)** | Code audit (`codex_pipeline.rs:1084`) confirms the bridge always sends the full canonical prefix (`[developer, prior_canonical, pending]`), never an incremental server-stored ID (`store: false`). `phase2_sweep.json` (`cache_cold0` vs `cache_warm95`) proves cached input counts identically toward Claude's occupancy threshold — cached tokens still exhaust context. | Live provider cache-TTL expiry vs occupancy behavior is **open** (requires authorized live probe). |
| **C1** | **Answered** | Exact ±1 formula proved on Claude Code `2.1.355` (table above): check runs **after tool execution**, before next API call; reserve is `min(max_tokens, 20,000) + 13,000` (`33,000` default; `21,000` at `CLAUDE_CODE_MAX_OUTPUT_TOKENS=8000`); invariant across `medium`/`high` effort, Astra/Sol discovery IDs, and 0%/50%/95% cache splits; includes `output_tokens` and `cache_creation_input_tokens`. | Revalidate when Claude Code releases change reserve constants. |
| **C2** | **Answered** | Single-turn `+95K` jump (`burst_95k_872k_180k` in `phase2_sweep.json`) jumped from `142K` to `237K` in one dispatch (fits Astra `258.4K` with `21.4K` headroom), then compacted. Under `200K` window (`167K` trigger), the same `+95K` jump from `166K` reaches `261K > 258.4K` (overshoot). Simulated p95/p99 bursts (`phase4_policy_sim.json`) show `180K` + shell tool-result cap (`4096B`) maintains `>= +105K` min headroom across all 28 sessions. | Live production p99 single-turn delta distribution across real sessions (**open**, requires #3365 counters). |
| **C3** | **Answered (CRITICAL defect found)** | Design intent: `PreCompact` calls `/responses/compact` (`install_provider_compaction`) → Claude runs summarize inference (which carries `tools: 12`, `thinking`, `context_management`, so it enters the main conversation lock!) → `SessionStart(compact)` truncates summarize turn leaving only opaque provider output (2 API calls, 1 surviving representation; or on fallback, Claude's text summary reseeds). **ACTUAL `HEAD` behavior on Claude Code `2.1.355` (`phase3_lifecycle.json`):** `PreCompact` fails with **`401 bearer_mismatch`** because Claude `2.1.355` strips `$ANTHROPIC_AUTH_TOKEN` from HTTP hook interpolation; AND Claude fires `PostCompact` instead of `SessionStart(compact)`, which `clud` rejects with **`400`**. Filed as **P1 #3363**. | Retest full Path A sentinel flow after #3363 lands. |
| **C4** | **Answered** | `phase2_sweep.json` & `phase3_lifecycle.json`: post-compact Claude `messages` shrink `8 → 5` (or `12 → 5`), with `~22K–32K` pinned floor (developer prompt + 12 tool schemas + summary/opaque item), freeing `~120K–135K` tokens per cycle at `180K` window and yielding ~12–18 turns before next compact in smooth sessions (`phase4_policy_sim.json`). | Live post-compact token floor with real MCP toolsets (**open**). |
| **C5** | **Answered (defect found)** | Fault injection (`phase3_lifecycle.json`): (1) Late `SessionStart(compact)` after a real post-compact turn **silently deletes `SENTINEL_POST_COMPACT_TURN_1_3361`** via `history.items.truncate(len)` (#3363); (2) `PostCompact` returns `400` (#3363); (3) Reactive `context_length_exceeded` recovers silently returning HTTP `200` to client (hidden overflow); (4) `/clear` cleanly wipes main + agent descendants (`seq 11–12`). | Re-verify after #3363 guards `finish_compaction`. |
| **C6** | **Answered** | Real `clud + claude` replay (`c6_idle_ticks` in `phase3_lifecycle.json`, 6 low-growth ticks `20K..30K`) triggered **0 compactions**. In 50-turn simulated scheduled idle-tick sessions (`phase4_policy_sim.json`), `baseline_872k_180k` had **0 no-progress compact cycles** because small idle deltas (`600–1200` tok/tick) only cross `147K` after useful work accumulates. | Long-horizon (>10h) scheduled sessions with verbose status output need #3365 counters to watch for thrash. |
| **D1** | **Open (rubric & protocol ready)** | Offline mechanics cannot measure model retention quality. Published versioned seeded-fact fixtures (`fixtures.py`), executable rubric (`policy_sim.py`), and equal-cycle (`0/1/3/5/10`) vs natural-default protocol. | Requires owner-authorized live sweep comparing `gpt-6.3-astra`, `gpt-6-sol`, `gpt-6.1-sol`, `gpt-6.2-sol` (`4` pilot sessions/arm, `10 pp` MDE). |
| **D2** | **Open (rubric verified)** | Built 8 ground-truth facts (`F01–F08`) across early/middle/recent offsets (hard constraints, negative instructions, rejected approaches, changed decisions, exceptions, revoked permissions, dependencies, pending tools) with separate scoring for omissions, contradictions, stale decisions, invented facts, and unjustified confidence (`policy_sim.py` self-check passes). | Requires authorized live model runs to rank which fact categories decay first per model. |
| **D3** | **Open** | Offline simulation models mechanical headroom/compaction cost; cannot measure pre-compaction attention degradation ("lost in the middle") vs fresh-summary improvement on real weights. | Requires authorized live task runs at `50K`, `120K`, `180K`, `240K` occupancy vs fresh-summary arms. |
| **D4** | **Open (rubric verified)** | Built synthetic `13/16` completed multi-step workflow (`multi_step_workflow_fixture`) with exact-once external-action assertions (`T04/T09/T13` must not re-run; `T14` is next safe action; revoked permissions enforced). Self-check confirms rubric flags duplicate side effects (`T13`) and stale decisions (`F04`). | Requires authorized live runs across compaction boundaries and session restarts. |
| **D5** | **Open (offline economics modeled)** | `policy_sim.py` scores unaided recall separately from reread recovery (`reread_calls`, `reread_tokens`). Offline simulation proves bounded tool output (`4096B` cap, `0.82x` growth) cuts compact cycles 21% (`56 → 44`) without touching thresholds — often dominating larger windows on economics. | Live comparison of raw vs bounded-tool vs structured-checkpoint vs summary-only arms requires owner auth. |
| **E1** | **Answered (offline; live quota open)** | Across 28 simulated sessions (`phase4_policy_sim.json`): `baseline_872k_180k` averages `0.770` cache reuse (`[0.75, 0.79]`) vs `0.800` at `200K` (`~3 pp` cache cost for `180K` safety), with 1 cold rewarm turn per compact cycle and **2 provider calls per logical compact cycle** under `PreCompact` + Claude summarize. Subscription quota weighting vs raw tokens is not derivable offline. | Live subscription latency/TTFT and quota-per-task comparison requires owner auth. |
| **E2** | **Answered (offline calibrated)** | Excessive compaction is signaled by `>6` cycles/100 useful turns, `<15K` net tokens freed per cycle, or `>=2` consecutive cycles with `0` useful turns (`no_progress_cycles`). `adaptive_hwm_180k_capped_tools` with `min_savings=15K` avoids thrashing while never suppressing mandatory compaction near effective ceiling. | Calibrate thresholds on real post-#3365 session logs. |
| **E3** | **Answered** | 6 policies simulated on 28 identical held-out sessions (`phase4_policy_sim.json`). `legacy_1050k_unset`, `per_model_320k_sol_unsupported_live_switch`, and `window_200k_872k` are **rejected** for over-budget dispatches (`22/28`, `20/28`, `1/28`). `baseline_872k_180k`, `conservative_258k_180k`, and `adaptive_hwm_180k_capped_tools` achieve `0/28` over-budget (`ucb95 = 0.102`). | Validate HWM/bounded-tool gains in production after #3363/#3364/#3365. |
| **E4** | **Answered (gaps filed)** | `BridgeLog` (`bridge_log.rs:88`) stops all recording at `1 MiB` with zero persistent summary counters; `transcript_report.py` misses negative drops and bridge `context is too long` errors. Overhead of atomic summary counters is negligible (`O(1)` per turn, `<=2 KiB` shutdown flush). Filed as **#3365**; revalidation triggers and rollback criteria defined below. | Implement #3365 and verify counter survival under synthetic 1 MiB saturation. |

---

## Scorecard Table (Offline Deterministic Suite + Held-Out Simulation)

Every row reports **session-level** aggregates (`N` sessions; correlated turns within a session are never treated as independent samples). Upper confidence bounds (`UCB95`) use exact Clopper-Pearson `1 - 0.05^(1/N)` when observed errors are zero. Live-only quality columns are explicitly marked `unverified (live gated)`.

| Exact Model × Harness × Route × Policy × Workload | Sessions (`N`) | Observed Trigger Range | Min Headroom (tok) | Over-Budget Sessions (`UCB95`) | Actual Ctx Errors (`UCB95`) | Compact Cycles | Provider Calls | Net Freed (mean) | Turns/Compact | Cache Reuse (`95% CI`) | Retained Constraints / Task Completion / Repeated Effects | Latency | Decision Rule Verdict |
|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---|---|---:|---|
| `gpt-6.3-astra` × CC `2.1.355` × Synthetic Messages × `legacy 1050K/unset` × `#3360 replay` | 1 | none (reactive at 167,425) | +90,975 *(msg guard hit)* | 1/1 (`1.000`) | 1/1 (`1.000`) | 1 *(reactive)* | 10 | n/a | n/a | 0.88 | unverified (scripted) | 1.6s | **REJECT** (guard/oversize) |
| `gpt-6.3-astra` × CC `2.1.355` × Synthetic Messages × `baseline 872K/180K` × `#3360 replay` | 1 | `150,000` | +108,400 | 0/1 (`0.950`) | 0/1 (`0.950`) | 1 *(proactive)* | 7 | `8→5` msgs | — | 0.88 | unverified (scripted) | 1.4s | **PASS** (mechanics) |
| `gpt-6.3-astra` × CC `2.1.355` × Synthetic Messages × `ceiling 258.4K/180K` × `#3360 replay` | 1 | `150,000` | +108,400 | 0/1 (`0.950`) | 0/1 (`0.950`) | 1 *(proactive)* | 7 | `8→5` msgs | — | 0.88 | unverified (scripted) | 1.4s | **PASS** (identical to 872K) |
| `gpt-6.3-astra` × CC `2.1.355` × Synthetic Messages × `872K/220K` × `#3360 replay` | 1 | none (reactive at 167,425) | +90,975 *(msg guard hit)* | 1/1 (`1.000`) | 1/1 (`1.000`) | 1 *(reactive)* | 10 | `12→5` msgs | — | 0.88 | unverified (scripted) | 1.5s | **REJECT** (missed trigger) |
| `Astra 6.3 + Sol 6.2` × Sim (`CC 2.1.355` formula) × `CodexBridge` × `legacy_1050k_unset` × 6 workloads | 28 | none | `-230,351` | **22/28** (`0.898`) | 21/28 (`0.875`) | 0 | 1,144 | 0 | ∞ | `0.880` `[0.87,0.89]` | unverified (sim) | sim | **REJECT** (oversized) |
| `Astra 6.3 + Sol 6.2` × Sim (`CC 2.1.355` formula) × `CodexBridge` × `per_model_320k_sol` × 6 workloads | 28 | `287K–375K` | `-99,523` | **20/28** (`0.848`) | 18/28 (`0.793`) | 15 | 1,174 | ~255K | ~28 | `0.850` `[0.84,0.86]` | unverified (sim) | sim | **REJECT** (oversized + unsupported live switch) |
| `Astra 6.3 + Sol 6.2` × Sim (`CC 2.1.355` formula) × `CodexBridge` × `window_200k_872k` × 6 workloads | 28 | `167K–268K` | **`-95,433`** | **1/28** (`0.177`) | 1/28 (`0.177`) | 41 | 1,226 | ~140K | ~19 | `0.800` `[0.78,0.82]` | unverified (sim) | sim | **REJECT** (1/28 drop overshoot) |
| `Astra 6.3 + Sol 6.2` × Sim (`CC 2.1.355` formula) × `CodexBridge` × **`baseline_872k_180k`** × 6 workloads | 28 | `147K–247K` | **`+105,238`** | **0/28** (`0.102`) | **0/28** (`0.102`) | 56 | 1,256 | ~125K | ~14 | `0.770` `[0.75,0.79]` | unverified (sim) | sim | **ACCEPT (keep baseline)** |
| `Astra 6.3 + Sol 6.2` × Sim (`CC 2.1.355` formula) × `CodexBridge` × `conservative_258k_180k` × 6 workloads | 28 | `147K–247K` | **`+105,238`** | **0/28** (`0.102`) | **0/28** (`0.102`) | 56 | 1,256 | ~125K | ~14 | `0.770` `[0.75,0.79]` | unverified (sim) | sim | **ACCEPT** (adds fallback cap; lowers Sol ceiling) |
| `Astra 6.3 + Sol 6.2` × Sim (`CC 2.1.355` formula) × `CodexBridge` × **`adaptive_hwm_180k_capped_tools`** × 6 workloads | 28 | `147K–238K` | **`+112,207`** | **0/28** (`0.102`) | **0/28** (`0.102`) | **44** | **1,232** | ~125K | ~17 | **`0.790`** `[0.77,0.81]` | unverified (sim) | sim | **ACCEPT (best offline trade-off)** |
| `gpt-6.3-astra` vs `gpt-6/6.1/6.2-sol` × Live Retention Suite (`D1–D4`, `1/3/5/10` cycles & natural) | **0** | unverified | unverified | unverified | unverified | — | — | — | — | — | **OPEN — requires owner live auth** | — | **OPEN** |

*Note on real `clud` bridge E2E baseline (`phase3_lifecycle.json`):* While Claude Code's `180K` trigger fired cleanly at `152K`, **the current `HEAD` bridge itself failed lifecycle hook delivery** (`401 bearer_mismatch` on `PreCompact`, `400` on `PostCompact`). Explicitly flagged per #3361's decision rule and tracked in P1 **#3363**.

---

## Recommendations, Limitations, Revalidation & Rollback

### Concrete Policy Recommendations (Zero Production Default Changes Here)
1. **Context ceiling (`CLAUDE_CODE_MAX_CONTEXT_TOKENS`):** **KEEP `872,000`** for `CodexBridge`. Lowering to `258,400` has zero effect on compaction while `180,000` is active, breaks the `common_claude_context_tokens` invariant if Sol `6.2` ever receives a higher explicit window, and alters the UI context denominator without improving safety.
2. **Auto-compact window (`CLAUDE_CODE_AUTO_COMPACT_WINDOW`):** **KEEP `180,000`** (`147,000` effective trigger on CC `2.1.355`) for `CodexBridge`. Do **not** raise to `200,000` or `258,400` before (a) #3363 repairs `PreCompact`/`PostCompact` hook sync, (b) #3365 bounded counters establish whether usage drops still occur post-#3363, and (c) owner-authorized live retention tests establish a practical retention benefit `>= 10 pp`.
3. **Shared vs per-model policy:** **KEEP shared conservative policy** for multi-model pickers (`--codex --harness claude`) because `CLAUDE_CODE_AUTO_COMPACT_WINDOW` is process-wide and cannot safely shrink on a Sol `6.2` → Astra `6.3` mid-session switch. Only consider a higher Sol-specific window in the future for **strictly pinned** single-model launches (`--allow-model codex-sol`) after live validation.
4. **Safe mid-session switching:** Fix #3364 so `PreCompact` uses the conversation's **last active wire model** (never stale `default_model`) and dynamic `gpt-6.2-sol` never drops `CLAUDE_CODE_AUTO_COMPACT_WINDOW` on `--unified` or remote proxy launches.
5. **Missing-usage & drop policy:** Because Claude Code `2.1.355` treats omitted/zero usage frames as non-triggering, keep the `180K` threshold below the `~155K–167K` discontinuity zone and evaluate a bridge-side high-water-mark diagnostic/warning counter under #3365 (never synthetic token inflation).
6. **Prioritize repair before tuning:** Land **#3363 (P1)** first, then **#3364 (P2)** and **#3365 (P2)**.

### Limitations
- Zero live provider requests were executed; live model retention (D1–D4), live hard rejection boundaries (A1), and live subscription quota weights (E1) remain unverified until owner-authorized.
- Compaction reserve (`33,000` tokens = `min(max_tokens, 20,000) + 13,000`) was measured on Claude Code `2.1.355`; future Claude Code releases may adjust it.

### Revalidation Triggers & Rollback Criteria
- **Revalidate** (`sweep.py --mode bracket` + `lifecycle.py`) whenever:
  1. Claude Code upgrades past `2.1.355` or changes hook names / env-var scrubbing / compact reserve.
  2. `server-settings.json` or `codex-models.json` promotes a new Astra or Sol wire ID or changes `context_window` / `max_context_window`.
  3. Bounded `BridgeLog` counters (#3365) observe `>0` reactive `context_length_exceeded` recoveries, `>1` steep uncompacted usage drop per 20 sessions, or `>6` compact cycles per 100 useful turns.
- **Rollback criteria** for any future policy change: revert immediately to `872,000 / 180,000` upon **any** confirmed non-synthetic `context_length_exceeded` (including hidden reactive recoveries), broken tool-call pairing, lost critical constraint in D4 exact-once checks, or `>25%` regression in sustained cache reuse.
- **Ownership:** Maintainer of `codex_bridge` / `codex_runtime` re-runs `bench/codex_context_3361` on model-family or Claude Code major updates.

---

## Scoped RED → GREEN Follow-Up Issues Filed

| Issue | Priority | Scope |
|---|---|---|
| [#3363](https://github.com/talos-hq/clud/issues/3363) | **P1** | Fix `PreCompact`/`SessionStart` HTTP hook auth (`$CLUD_GATEWAY_TOKEN` instead of scrubbed `$ANTHROPIC_AUTH_TOKEN`), register & accept `PostCompact`, and guard `finish_compaction` against truncating completed post-compact turns |
| [#3364](https://github.com/talos-hq/clud/issues/3364) | **P2** | Resolve dynamic Codex wire IDs (`gpt-6.2-sol`) for `auto_compact_window` & remote proxy context, align `launch_context` unified attribution, use active model on `PreCompact`, and honor strictly lower ambient compact caps |
| [#3365](https://github.com/talos-hq/clud/issues/3365) | **P2** | Detect negative context drops and bridge `context is too long` errors in `transcript_report.py`, and persist bounded summary counters past `BridgeLog` 1 MiB truncation |
