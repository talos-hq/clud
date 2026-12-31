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

## Release preflight

The December 2026 releases exposed a gap between testing the source and
testing the packages we distribute.

- [2.8.90](https://github.com/talos-hq/clud/actions/runs/52828864453/job/163541062172)
  stopped during Windows ARM collection. Two nested pytest workers walked the
  shared Temp directory and lost unrelated files. Bounding collection to each
  fixture fixed it. A parent conftest now detects an escape deterministically.
- [2.8.91](https://github.com/talos-hq/clud/actions/runs/52846842694/job/163616175141)
  passed those tests and stopped almost an hour into the run. The Linux x64
  wheel measured 21.8 MiB against a 20 MiB project cap. The old diagnostic
  incorrectly predicted PyPI rejection. The main executable already had
  separate debug information. Optimizing the GNU x64 release for size reduced
  a local 2.8.92 build to 17.6 MiB without increasing the cap.
- [2.8.92](https://github.com/talos-hq/clud/actions/runs/52862533011/job/163667349017)
  uploaded a 17.6 MiB Linux wheel before seven jobs on two hosts lost contact
  with GitHub. Several jobs had no failed step. Check runner annotations and
  artifact inventory before changing code. Confirm fleet recovery through a
  successful build on the affected pool before scheduling another release.
- [2.8.93](https://github.com/talos-hq/clud/actions/runs/52903479292/job/163789646608)
  failed on Windows ARM with a second JSON record. A client attaching while
  the worker wrote its log could see both replay and live delivery of the
  same bytes. The host regression `attach_during_log_write_receives_each_chunk_once`
  forces that interleaving without timing assumptions. Keep the single-record
  assertion in the native integration test.
- [2.8.94](https://github.com/talos-hq/clud/actions/runs/52911331235/job/163831663355)
  passed notarization but the bare binary also passed offline. The same Mac
  had already assessed the DMG online. The log cannot distinguish a warm
  ticket from a network lookup. Run the negative control first, disable
  assessment caching, then test the stapled image and app offline before
  checking online. Rehearse on a hosted Mac using pinned 2.8.86 assets.
- [2.8.95](https://github.com/talos-hq/clud/actions/runs/52929059773/job/163892004194)
  showed that deferring the DMG assessment alone was insufficient. A fresh
  Mac rejected the reference binary. A Mac that had just stapled the app
  accepted its bare helper offline. Test the helper after notarization but
  before stapling. For the install gate require an unrelated, hash-pinned
  binary to be rejected offline and accepted online. The hosted rehearsal
  deliberately primes the candidate ticket between those checks.
- [2.8.96](https://github.com/talos-hq/clud/actions/runs/52947842521/job/163970440978)
  passed both Mac controls after a targeted zero-step provisioning retry.
  The installer catalog job then failed at collection because the clean
  Python 3.11 runner lacked PyYAML. The project environment had hidden the
  dependency. Before release, copy the `catalog-unit` test paths from
  `installer-check.yml` and run them with only its dependencies in
  `uv run --isolated --no-project --python 3.11 --with pytest==9.0.3 --with running-process==4.10.1 --with PyYAML==6.0.3 python -m pytest -q`.
  After public asset verification, use [immutable recovery](../architecture/ci.md)
  for acceptance-only fixes. Keep the tag, original run and artifact identities.
- [2.8.96 recovery](https://github.com/talos-hq/clud/actions/runs/52966812366/job/164030456263)
  reported a zero-step Mac cancellation and then failed the aggregate on
  `PUBLIC_HOST_MACOS=abandoned`. Counting both as independent errors prevented
  the bounded retry and rolled GitHub and Pages back after PyPI publication.
  Pair the dependent coverage step with its own missing Mac before deciding.
  A retry still has to pass every host and the aggregate. Recheck the saved
  prerelease IDs and all PyPI digests before resuming after a rollback.
- Checking only the job that failed first left later packaging gates untested.
  A second blind spot was checking DWARF alone. The macOS ARM wheel still
  held 209,072 local symbols alongside its separate dSYM.

Before merging the next bump, run the tests in
[clud-release-preflight](../../crates/clud-bin/assets/skills/clud-release-preflight/SKILL.md)
and rehearse the real wheel from committed HEAD with
`.venv/bin/python -m ci.release_payload`. Record the result against the SHA.
On failure, inspect the largest compressed members and compare the final
binary with its matching sidecar. Fix the first failure and exercise downstream
checks locally before spending another release run. Signing, native execution,
and public installation still need hosted evidence.
