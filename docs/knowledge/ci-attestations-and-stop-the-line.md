---
type: concept
title: "CI Attestations, Cross-Compile & Stop-the-Line (GATE-019, PIPE-001)"
description: "How per-target local lint attestations, Linux-once cross builds, PIPE-001 Stop-the-Line, and DD-256 Relaxed Merge Rules keep CI fast and green"
---

# CI Attestations, Cross-Compile & Stop-the-Line

## Invariants

- **Build once on Linux:** `.github/workflows/_build-target.yml` cross-compiles all 6 shipped targets on Linux through `soldr`; native runners only execute prebuilt bundles.
- **Per-target local lint attestations (`GATE-019`):** [`ci-attestations.yml`](../../ci-attestations.yml) maps `rust/<target>/clippy` and `rust/<target>/dylint` for every target in [`ci.toml`](../../ci.toml) to the `rust` lane (`soldr lint rust --check --cross-dylint`).
- **Pre-push Stop-the-Line (`PIPE-001`):** `./push` runs [`ci/push_pipeline_guard.py`](../../ci/push_pipeline_guard.py) (`CB-1..CB-6`, 5 s timeout, fail-open offline) so feature pushes halt when `main` CI or `Auto Release` is red unless `--pipeline-fix`, `CLUD_ALLOW_RED_MAIN=1`, or a `fix/ci-*` branch is active.
- **Fleet build cache parity (`RUST-035`, `RUST-041`–`043`, `CACHE-038`):** Root `Cargo.toml` uses the canonical fleet `[profile.dev*]` block, `.cargo/config.toml` sets `rustflags = ["--cfg", "tokio_unstable"]`, `[lib] doctest = false`, and `ci.toml` declares `[publish.release] channels = ["github-release", "pypi"]`.
- **Relaxed Merge Rules (`DD-256`):** Flake-sweep and CI-unblocker PRs fix the whole failure class in one pass and fast-track on routine CI (`--coderabbit-wait 0`). See [`docs/architecture/ci.md`](../architecture/ci.md).
