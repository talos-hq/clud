# Research Report: Codex on Claude Code Context Headroom, Compaction & Task Retention (#3361)

**Date:** 2026-12-22
**Baseline commit:** `e408e36a` (`clud 2.8.83`, post-#3360)
**Tested local harness/CLI versions:** Claude Code `2.1.355`, `codex-cli 0.179.0`, native `models_cache.json` fetched `2026-12-22T07:26:21Z`
**Live provider calls made:** **0** (strictly offline synthetic endpoints and controlled local Responses upstream; no live sweep authorization requested or assumed).
**Production default changes made:** **None** (per #3361 scope; all recommended implementation fixes are filed as scoped RED → GREEN follow-up issues: [#3363](https://github.com/talos-hq/clud/issues/3363), [#3365](https://github.com/talos-hq/clud/issues/3365), [#3364](https://github.com/talos-hq/clud/issues/3364)).

---

## Decision

Keep the shared 872,000 maximum and 180,000 window provisionally. **The baseline
fails the full deterministic suite. No candidate is certified safe.** Changing
either number alone does not address missing usage or lifecycle failures.
Reject any oversized attempt (including concealed retries), broken tool pair,
lost critical constraint or repeated effect. Among survivors compare task success
and retention before latency, subscription consumption and cache reuse.

The legacy control follows the pre-#3360 launch (1,050,000 / unset). Compare
`git diff e408e36a^ e408e36a -- crates/clud-bin/src/provider_catalog.rs docs/architecture/codex-via-claude.md`.
All runs here use the same newer harness. The historical 2.1.353 replay is a
comparator only. Reproduce via [README](README.md). The evidence below uses
[S](results/phase2_sweep.json), [B](results/phase2_c1_bracket.json),
[L](results/phase3_lifecycle.json) and [P](results/phase4_policy_sim.json).

S holds 180K fixed. All five ceilings triggered on the 150,000 sample,
sent a 32K output cap and shrank from eight to five Messages entries.
At 872K fixed, 160K, 180K and 200K triggered at 131,403, 150,000 and 166,216.
Unset, 220K and 258,400 hit the historical 14-message guard first, as did
legacy. Its synthetic 400 is separate from the independent input budget.
B isolates the 475K comparator as well.

B `burst_missing_True` and `False` script independent input sizes 140K, 165K,
260K. With usage present Claude summarized before the third full request.
Omitting only the second usage let that request through (−1,600 against
258,400). The server records the attempt and accepts it. No actual provider
rejection is inferred. A smaller ceiling with the same trigger offers no
demonstrated remedy. For missing, stale or falling usage, treat fit as unknown
until the same scope's canonical prefix, pending growth and output reserve can
be bounded. Recheck before a downgrade or resume, even on a pinned route.
Do not rely on live environment changes. Track this in [#3366](https://github.com/talos-hq/clud/issues/3366).
Retain the shared policy pending that guard, hook repair (#3363), telemetry
(#3364) and active-model routing (#3365).

## Exact Reverse-Engineered Compaction Formula (Claude Code `2.1.355`)

Boundary replay (`bench/codex_context_3361/results/phase2_exact_thresholds.json`) checked at the predicted input and ±1 in B on real Claude Code `2.1.355` (`at_trigger = True`, `at_trigger_minus_1 = False` on all 13 arms):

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

- **Extended-context opt-in:** `codex_translate.rs:425` (`ResponsesRequest`) sends **only** `model`, `input`, `stream`, `store: false`, `include`, `instructions`, `tools`, `tool_choice`, `parallel_tool_calls`, `reasoning`, `prompt_cache_key`, `service_tier`. `codex_upstream.rs:58` sends `OpenAI-Beta: responses=experimental` and `version: 0.171.0`. The bridge **never** sends any extended-context opt-in parameter or `max_output_tokens` cap.
- **Silent Sol generation shifts (A2):** `codex_runtime::active_choice()` resolves `codex-sol` (`clud-claude-codex-sol`) to `gpt-6.2-sol` when `server-settings.json` / `codex-models.json` (`checked_at: 2026-12-15`) and `codex app-server` agree, but falls back to `FALLBACK_SOL = "gpt-6-sol"` (`272K` default vs `500K`!) if offline/stale without `prefer_server_settings` or `last-good.json`. Static rows `codex-sol-6.1` (`gpt-6.1-sol`) and `codex-terra-6.1` (`gpt-6.1-terra`) never shift. Role aliases pin `opus → clud-claude-codex-astra` (`gpt-6.3-astra`) and `sonnet → clud-claude-codex-terra` (`gpt-6.1-terra`).

---

## Configuration Precedence Table (A4)

Source audit for `target/debug/clud` (`e408e36a`) via `--dry-run` and code inspection of `route_plan.rs`, `launch_context.rs`, and `remote_connect/proxy.rs`:

| Route | `CLAUDE_CODE_MAX_CONTEXT_TOKENS` | `CLAUDE_CODE_AUTO_COMPACT_WINDOW` | `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE` | `DISABLE_AUTO_COMPACT` | Consistency / Gaps |
|---|---|---|---|---|---|
| `CodexBridge` (`--codex --harness claude`) | **`set(872000)`** — overwrites ambient (even lower user cap `258400` or invalid string) | **`set(180000)`** — overwrites ambient (even lower `120000`) | **Passthrough** (ambient active; scales `180K` window) | **Passthrough** (disables auto-compact completely!) | Direct overlay, lower user cap silently raised (#3365) |
| `Direct` (`--deepseek`, `--kimi`, `--openrouter`) | **`set_default(catalog/served)`** — ambient wins (invalid non-numeric string blocks default!) | Scrubbed then **`set(catalog)`** | Passthrough | Passthrough | Consistent negative control |
| `Unified` unpinned (`--unified`) | **`set_default` skipped** (`None`) — ambient or Claude 200K fallback | **Unset** (`None`) | Passthrough | Passthrough | Switching to Codex mid-session lacks `872K/180K` |
| `Unified` pinned (`--unified --allow-model ...`) | **`set_default`** from `effective_context_window` | **`set`** from static `model_by_wire_id` (**`None` for dynamic `gpt-6.2-sol`!**) | Passthrough | Passthrough | `launch_context.rs` disagrees (`Unset` vs `Unknown`); `gpt-6.2-sol` drops `180K` (#3365) |
| `Remote` (`SessionProxy::environment`) | Drops blank; keeps ambient; else `built_in_context_policy` (**`None` for `gpt-6.2-sol`!**) | Scrubs ambient; sets `built_in_context_policy` (**`None` for `gpt-6.2-sol`!**) | **Scrubbed** | Passthrough | Missing dynamic `gpt-6.2-sol` coverage (#3365) |
| `Native` (`--claude` / `--codex` native) | Untouched (ambient passes through) | Untouched | Untouched | Untouched | Source control |

---

### Identification and accounting

The native percentage gives a stress comparator. Whether input shares a
negotiated budget with reasoning and output remains unknown. Experimental
support does not establish activation. The inferred 22-token residual above
fits this fixed Read fixture. It is not a universal tool cost.

L protocol_driver records the actual default roles and gateway display rows.
The architecture guide's Opus → Sol description conflicts with the Astra
overlay in route_plan.rs and L. In that isolated catalog a Sol request gets
400. In L a5_switch_and_reactive the enabled picker sends Astra → Sol 6.2 →
Sol 6.2 compact → Sol 6.2 retry → Astra compact, all on one scope. The second
turn returned 200 despite an injected context error. Distinguish the requested
synthetic ID and displayed label from these upstream requests. A Claude-named
fallback uses the launch default or explicit pin. Ordinary effort uses
output_config.effort and native none uses a suffix. No live returned ID was
observed. Gateway discovery cannot establish provider entitlement.

In codex_sse.rs, message_start zeros are provisional. absorb_usage updates
each present unsigned field independently. Final delta emits max(input −
cached, 0), cached if positive and output. There is no bridge cache-creation
charge. For valid totals the first two sum to input. Inconsistent partial
fields with cached > input would overstate it. Claude also consumes creation
usage on the synthetic path. S at 0/50/95% cache triggered identically.
L at request three shows 22K + 130K = 152K current input and 302K cumulative.
Count every attempt in economics and only the last applicable response for
occupancy. transcript_report.analyze groups assistant blocks by message ID,
takes fieldwise maxima and records explicit boundaries and positive jumps.
test_transcript_correlation reproduces one jump, one boundary and four
responses from five assistant rows. It cannot see upstream retries or decide
whether a smaller total represents a smaller canonical history.

### Ownership and fault evidence

In both real Claude C3 arms L recorded two 401 bearer mismatches, six Responses
requests and zero provider compacts. The script returns a summary marker at
request four after 152K. Both subsequent requests carry origin and summary
markers (11 and 14 canonical items). The origin can also recur through a
retained tool result. This rules out two successful summary calls on that
path. It does not prove full prefix preservation or isolate which hook failed.
The configured 503 was unreachable there. S independently observes PreCompact
and PostCompact with no compact-finished callback on the automatic replay.

The authenticated protocol driver exercises serve_context_compact and
serve_context_compact_finished separately. At seq 4–7 the origin gives way
to the provider marker, first real turn and provider marker, then only the
second turn and provider marker after late finish. The first turn vanished.
PostCompact returned 400. Main, side and agent requests at 8–10 had three
distinct local scope numbers. After clear, 11–12 each carried one item.
Two concurrent manual deliveries returned 204 twice and issued two compact
calls at 13–14. The second consumed the first provider marker. This is a
duplicate-delivery hazard, distinct from automatic double summarization.
Without finish the next requests grew from two to five items. In protocol_503
seq 10–12 retried compact, 13 retained origin and 14 lost the first turn.
A separate reactive recovery failed with 502. See #3363 for prevention.

## Question register

| ID | Status | Evidence and next experiment where unresolved |
|---|---|---|
| A1 | open | Metadata table above. Seek owner-capped endpoint evidence for negotiated input/output allocation per wire ID. |
| A2 | open | L and route audit above. Replay stale, pinned and suffix combinations with controlled returned ID and interactive display capture. |
| A3 | open | S ceiling pair establishes equal triggers and allocation. Repeat under a PTY near each ceiling for display, warnings and preflight refusals. |
| A4 | open | Precedence table and L child environment. Cross explicit harness settings with inherited values on dry-run, unified and remote children. |
| A5 | contradicted | L stale compact model and P downgrade rule out assuming safe switches. Repeat both directions on changed route and restart after #3365. |
| B1 | answered | SSE audit, S cache pairs, B zero_and_omitted_after_140k and duplicate-block test above. |
| B2 | open | B reset pairs hold reports fixed at both drops. Reset vs continued growth after 167,425 changes violations from zero to one. Both 108,512 cases fit. Correlate scoped request sizes, resets and totals after #3364. |
| B3 | open | L isolates keys. Reverse completion order with unequal usage and a fork, then bracket the main trigger. |
| B4 | open | L input_kinds and S message_count are separate observations. Capture all three stages on identical schema, image, reasoning, repeated and opaque prefixes and calibrate against authorized usage. |
| B5 | answered | codex_pipeline assembles canonical plus pending history with store false. Warm cache still counts in S. Cache lifetime requires authorized timed trials. |
| C1 | answered | B edge, cap, output, pct and sol triples bracket the post-tool decision for this build. |
| C2 | open | S burst reaches 237K from 142K. B missing pair violates budget. CSV gives synthetic growth and error tails. Measure actual pending and summary overhead by item class. |
| C3 | answered | L sentinel paths above distinguish observed automatic failure and repeated manual provider compaction. Rerun successful automatic synchronization after #3363. |
| C4 | open | L scripted 152K → 24K → 28K gives 128K freed and 4K rebound by construction. Measure calibrated empty, short, normal and previously compacted floors. |
| C5 | contradicted | L late finish loses work. Repeat interrupted summaries with pending tool pairs across restart and verify one prefix after #3363. |
| C6 | open | L six low-growth ticks, zero compacts. P idle sessions model work every fifth tick. Vary wall-clock gaps through cache expiry and restart. |
| D1 | open | No live sessions. Run paired cycle and natural arms below. |
| D2 | open | Score F01–F08 by offset and category on held-out permutations. |
| D3 | open | Compare fresh summaries with untouched history at 50/120/180/240K. |
| D4 | open | Grade ordered T14–16 ledger and tool pairing before and after restart. |
| D5 | open | Compare blinded unaided and recovered answers across four storage conditions. |
| E1 | open | P models reuse. Obtain authorized first-token latency, billed output, rewarm and quota deltas per success. |
| E2 | open | CSV idle streaks and savings. Test mandatory compact at a high pinned floor and calibrate hysteresis on a disjoint idle trace. |
| E3 | open | P excludes unsafe policies. B also disqualifies baseline. Repeat all arms with #3366 prevention and held-out tasks. |
| E4 | contradicted | bridge_log.rs DEFAULT_MAX_BYTES is 1 MiB. byte_cap_leaves_visible_truncation_marker verifies saturation. No durable counters there. After #3364 compare counts and timing under saturation with logging disabled and enabled. |

## Scorecard and uncertainty

[Full table](results/scorecard.csv) separates exact IDs, harness, route,
policy and workload. Messages IDs are advertised labels only. Protocol rows
partition calls within a shared scenario and cannot be pooled as independent
sessions. Blank means unmeasured, including live quality, TTFT and cost per
success. Nonzero exit codes remain in the table. S/B elapsed time includes
process startup. Trigger is reported input on the observed path, decision
occupancy in P. S/B use scripted main inputs and the independent override
where specified. Their summary token sizes are uncalibrated.

| P original 28 sessions | Sessions over | Minimum input slack | Cycles | Mean reuse |
|---|---:|---:|---:|---:|
| legacy | 22 | −230351 | 0 | .88 |
| shared 872K/180K | 0 | 11739 | 56 | .75 |
| common 258400/180K | 0 | 11739 | 56 | .75 |
| 872K/200K | 1 | −95433 | 41 | .79 |
| fixed 320K proxy for larger pinned window | 22 | −99523 | 15 | .84 |
| high-water plus reduced growth | 0 | 51465 | 44 | .78 |

CSV expands P by rerunning identical workloads per model. P assumes a
synchronized pair of calls per cycle, a 6500-token increment over pinned floor,
88% warm reuse and one cold turn. Growth includes history additions. Output
counts cover work only. Summary input is checked before reset. Simulated
context errors use a hypothetical extra 13600 tokens, never actual errors.
The 0.82 growth multiplier is sensitivity analysis, with no measured byte-cap
equivalence. Reject live mutation and any minimum-savings rule that defers a
mandatory compact. Quantiles are nearest-rank p50/p95/p99/max. Intervals
between cycles omit censored ends. Session mean bounds are approximate.
Error upper bounds use Wilson for nonzero counts and 1 − .05^(1/N) for zero
(.950 for one, .1015 for 28). Deterministic repetitions supply no population
guarantee. No turn-level independence is assumed.

## Retention protocol

Run retention.py to generate a randomized four-block pilot plan. No model
requests are performed. Only after owner approval of endpoint, requests,
time and spend, run independent sessions with identical task inputs within
each block. Balance fact offsets across blocks, freeze the prompt and vary
effort separately. Force 0/1/3/5/10 logical boundaries on matched content,
then separately let each default run naturally for equal useful work.
Record actual returned model, cycles and occupancy. Compare raw history,
bounded tools, structured checkpoints and summary-only recovery. Freeze the
unaided answer before permitting rereads. Map answers blind to canonical
fact values, flag stale decisions and unsupported confidence independently.
Persist a simulated action ledger across restart. grade requires ordered
completion and exactly one pending call/result pair. Use confirmation_size
on paired pilot differences for a 10-point effect with 80% power. Preselect
a primary contrast and reserve new tasks and seeds for confirmation. If caps
are insufficient, report the pilot as inconclusive. Neither quality gains
at matched cycles nor benefits at natural settings have been demonstrated.

### Revalidation Triggers & Rollback Criteria
- **Revalidate** (`sweep.py --mode bracket` + `lifecycle.py`) whenever:
  1. Claude Code upgrades past `2.1.355` or changes hook names / env-var scrubbing / compact reserve.
  2. `server-settings.json` or `codex-models.json` promotes a new Astra or Sol wire ID or changes `context_window` / `max_context_window`.
  3. Bounded `BridgeLog` counters (#3364) observe `>0` reactive `context_length_exceeded` recoveries, `>1` steep uncompacted usage drop per 20 sessions, or `>6` compact cycles per 100 useful turns.
- **Rollback criteria** for any future policy change: revert immediately to `872,000 / 180,000` upon **any** confirmed non-synthetic `context_length_exceeded` (including hidden reactive recoveries), broken tool-call pairing, lost critical constraint in D4 exact-once checks, or `>25%` regression in sustained cache reuse.
- **Ownership:** Maintainer of `codex_bridge` / `codex_runtime` re-runs `bench/codex_context_3361` on model-family or Claude Code major updates.

---

## Scoped RED → GREEN Follow-Up Issues Filed

| Issue | Priority | Scope |
|---|---|---|
| [#3363](https://github.com/talos-hq/clud/issues/3363) | **P1** | Fix `PreCompact`/`SessionStart` HTTP hook auth (`$CLUD_GATEWAY_TOKEN` instead of scrubbed `$ANTHROPIC_AUTH_TOKEN`), register & accept `PostCompact`, and guard `finish_compaction` against truncating completed post-compact turns |
| [#3365](https://github.com/talos-hq/clud/issues/3365) | **P2** | Resolve dynamic Codex wire IDs (`gpt-6.2-sol`) for `auto_compact_window` & remote proxy context, align `launch_context` unified attribution, use active model on `PreCompact`, and honor strictly lower ambient compact caps |
| [#3364](https://github.com/talos-hq/clud/issues/3364) | **P2** | Detect negative context drops and bridge `context is too long` errors in `transcript_report.py`, and persist bounded summary counters past `BridgeLog` 1 MiB truncation |
| [#3366](https://github.com/talos-hq/clud/issues/3366) | Prevention | Guard actual dispatch after missing usage, bursts, switches and resume |
| [#3367](https://github.com/talos-hq/clud/issues/3367) | Prevention | Coalesce concurrent manual deliveries against unchanged history |
