---
type: concept
title: "Version-Gated Ratchets, Atomic State & Scaled Test Timeouts"
description: "SemVer-gated lint/feature-flag ratchets (GEN-046), atomic daemon/Python state writes, and CLUD_TEST_TIMEOUT_SCALE coverage"
---

# Version-Gated Ratchets, Atomic State & Scaled Test Timeouts

## Version-Gated Lifecycle (`GEN-046`)

- [`ci/version_ratchet.py`](../../ci/version_ratchet.py) binds [`ci/py_lint_baseline.json`](../../ci/py_lint_baseline.json) burn-down milestones and [`ci/feature_flags.json`](../../ci/feature_flags.json) promotion/GC deadlines to typed numeric `SemVer` parsed from `Cargo.toml` / `pyproject.toml`.
- Never compare versions lexicographically, and never silently defer an expired milestone.

## Atomic Persistent State Writes

- Rust daemon writers (`shim_hints`, `checkout_claims`, `*_sweep`, `fs_backstop`, `scan_queue`) write through `daemon::io_helpers::write_bytes_atomic` / `write_json_file` (`<name>.<pid>.<seq>.tmp`, `sync_all`, atomic rename + Windows fallback) so concurrent readers never observe truncated files.
- Python state/cursor/metadata writers (`notify/bus.py`, `computer_use/ensure.py`, `ci/forge_env.py`, `ci/xbuild.py`) write to a unique sibling temp file and swap via `os.replace`.

## Scaled Integration Test Timeouts

- [`tests/_timeouts.py`](../../tests/_timeouts.py) (`scaled`, `scaled_deadline`, `scaled_urlopen`, `scaled_http_conn`) and `RunningChild.next_stdout`/`next_stderr` apply `CLUD_TEST_TIMEOUT_SCALE` consistently across integration suites.
- Replace fixed settle sleeps with condition polls; leave intentional wall-clock idle-expiry dwells unscaled.
