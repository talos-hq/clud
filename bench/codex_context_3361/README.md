# Codex-via-Claude Context & Compaction Study (#3361)

Reproducible, offline, redacted research suite for
[talos-hq/clud#3361](https://github.com/talos-hq/clud/issues/3361): evaluating
context headroom (`CLAUDE_CODE_MAX_CONTEXT_TOKENS`), auto-compaction policy
(`CLAUDE_CODE_AUTO_COMPACT_WINDOW`), lifecycle synchronization, and retention
economics on `clud --codex --harness claude` across Astra (`gpt-6.3-astra`) and
Sol (`gpt-6-sol`, `gpt-6.1-sol`, `gpt-6.2-sol`).

- Full redacted report, 25-question matrix (`A1–E4`), scorecard, and decision:
  [`REPORT.md`](REPORT.md)
- Versioned synthetic fixtures (`3361-fixtures-v1`): [`fixtures.py`](fixtures.py)
- Offline paired trigger sweeps (real Claude Code vs synthetic Messages endpoint):
  [`sweep.py`](sweep.py)
- Real compiled `clud` bridge + real Claude Code lifecycle & fault-injection suite:
  [`lifecycle.py`](lifecycle.py)
- Offline held-out policy simulator & executable D1–D5 retention scoring rubric:
  [`policy_sim.py`](policy_sim.py)
- Redacted JSON results: [`results/`](results/)

## Hard Boundaries

1. **Zero production default changes** in this research suite. Every recommended
   fix is tracked in a scoped RED → GREEN follow-up issue (#3363, #3364, #3365, #3366, #3367).
2. **Zero live provider calls.** All commands below talk strictly to local
   loopback (`127.0.0.1`) synthetic servers. Live model-quality retention sweeps
   (D1–D4) require explicit owner authorization specifying endpoint, request
   count, time, and spend caps, and are marked `open` until authorized.
3. **Strict redaction.** Outputs contain only aggregate counts, timestamps,
   fixed vocabulary enums, and synthetic sentinels — never raw transcripts,
   prompts, tool payloads, credentials, or stable user/session IDs.

## Reproduction Commands

Build a debug `clud` binary (needed only for `lifecycle.py`, which uses the
debug-only `CLUD_INTEGRATION_TESTS=1` + `CLUD_TEST_CODEX_BRIDGE_UPSTREAM_URL`
seam):

```bash
SOLDR_PORCELAIN=1 soldr cargo build -p clud --bin clud
```

Run the offline phases:

```bash
# Phase 2a: paired ceiling-only & window-only sweeps + hazard traces (real Claude Code)
uv run --no-sync python -m bench.codex_context_3361.sweep --mode full \
  --output bench/codex_context_3361/results/phase2_sweep.json

# Phase 2b: exact +/-1 threshold bracket and B1/C1/A4 usage probes
uv run --no-sync python -m bench.codex_context_3361.sweep --mode bracket \
  --output bench/codex_context_3361/results/phase2_c1_bracket.json

# Phase 3: real compiled clud bridge + real Claude Code + protocol fault injection
uv run --no-sync python -m bench.codex_context_3361.lifecycle \
  --output bench/codex_context_3361/results/phase3_lifecycle.json

# Phase 4: 28-session held-out policy simulation + D1-D5 rubric self-check
uv run --no-sync python -m bench.codex_context_3361.policy_sim \
  --output bench/codex_context_3361/results/phase4_policy_sim.json
```

Phase 4 writes [scorecard.csv](results/scorecard.csv) beside its JSON.
Run it last to include the local observations. The historical threshold
table can be checked with the edge, cap, sol, small, output and pct triples
in phase2_c1_bracket.json. Use an isolated account with no provider credentials
and only the debug build above. All servers bind to loopback.

```bash
uv run --no-sync python -m bench.codex_context_3361.retention
uv run --no-sync python -m pytest -q bench/codex_context_3361
SOLDR_PORCELAIN=1 soldr cargo test -p clud --lib codex_sse
SOLDR_PORCELAIN=1 soldr cargo test -p clud --lib bridge_log
bash lint
```

Additional history and pending tool controls run with
`SOLDR_PORCELAIN=1 soldr cargo test -p clud --lib codex_history` and
`SOLDR_PORCELAIN=1 soldr cargo test -p clud --lib codex_pipeline`.
