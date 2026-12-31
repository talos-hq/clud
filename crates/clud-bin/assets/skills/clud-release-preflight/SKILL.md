---
name: clud-release-preflight
description: Test a talos-hq/clud release candidate locally before a version PR lands, or diagnose failed Auto Release gates without spending another hosted matrix run.
triggers:
  - Before landing a clud version bump or preparing release packages
  - On a failed Auto Release, oversized wheel, or debug-symbol leak
---
<!-- managed-by: clud -->

# Clud release preflight

Use in the clud repository before landing a release bump and on the first
failed release job. This skill runs local checks only. Publication and
immutable-tag recovery belong to `clud-tag-release`.

## Rehearse the candidate

1. Record `git status --short --branch` and `git rev-parse HEAD`. Confirm the
   intended changes are committed. The rehearsal builds **committed HEAD**.
   A dirty tree can test the wrong candidate. Preserve other people's changes.
2. From a Linux x64 checkout with the development environment and Soldr,
   run the inexpensive release tests first.

   ```bash
   .venv/bin/python -m pytest -q tests/test_check_wheel_size.py tests/test_symbols.py tests/test_macos_package.py tests/test_sign_macos_release.py tests/test_check_windows_wheel.py tests/test_rel_009_pkg_007_rel_002_004.py tests/test_ci_xbuild.py tests/test_run_bundle_exit.py tests/test_unit_shards.py
   ```

3. Run `.venv/bin/python -m ci.release_payload` once on that candidate.
   It exports HEAD to a fresh directory, builds the real Linux x64 GNU wheel
   through Soldr, and checks compressed size against the workflow's cap,
   script modes, glibc, symbol exclusion and the sidecar's DWARF and build ID.
   Save the SHA, measured size, largest members and result in the PR.
   Reuse passing evidence for unchanged inputs. This simulation covers
   neither native execution nor signing, notarization or registry acceptance.
4. If a required check fails, reproduce it locally before another release.
   Keep limits and verification intact. Use RED -> GREEN. Add a failing regression case, fix the cause,
   rerun the affected checks, then rehearse the corrected candidate. If the
   fix changes another platform, inspect the matching wheel and sidecar too.

## Stop a release loop

Read the first failed job and its artifacts. Separate a failed test or build
from downstream jobs that reject a skipped dependency. Check the last good
release and the current tag, SHA, run attempt and publication state. Follow
the retry rules in `clud-tag-release`. A new patch tag costs a full release
run. Never use one as a diagnostic probe.

- **Size** — Compare compressed members with `unzip -lv`. Check ELF sections
  in the shipped executable and companion separately. Retain runtime exports,
  build IDs and debug links. A large executable can already be stripped.
- **Symbols** — Check `ci.check_dist_symbols` on final distributions, match
  ELF build IDs, Mach-O UUIDs and PDB references, and confirm the eight
  targets in `ci.symbols.REQUIRED_TARGETS` have separate debug artifacts.
  Preserve signed bytes. Strip before signing.
- **Test collection** — Inspect failure XML and reproduce the filesystem
  boundary with fixtures. Run sibling tests that use the same mechanism.
- **Offline Gatekeeper** — For changes to the macOS installer gate, check
  the hosted macOS unit job's rehearsal of the pinned reference DMG before
  merging. It must reject the bare control and install the stapled helper.
  Check both the pre-stapling control and the independent offline/online
  control. A clean Mac alone cannot simulate packaging on a warm Mac.
  Never run the ticket service block on a workstation.
- **External gate** — Record the exact job URL and missing evidence. If an
  external prerequisite blocks verification, report it and stop before
  another dispatch. Never bypass a publication or acceptance gate.

See the release retrospective in
[CI knowledge](https://github.com/talos-hq/clud/blob/main/docs/knowledge/ci-attestations-and-stop-the-line.md#release-preflight).
