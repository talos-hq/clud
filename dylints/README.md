# dylints/

Custom Dylint lints for clud. Dylint crates are excluded from the stable
workspace build because they use rustc internals and pin their own nightly.

- `ban_manual_slash_normalize` bans hand-rolled `.replace('\\', "/")` path
  separator rewrites and directs callers to `clud::path_norm`.
- `ban_dirs_home_dir` bans `dirs::home_dir`, `std::env::home_dir` and their
  kin outside `crates/clud-bin/src/home.rs`, directing callers to
  `clud::home::user_home` (#1836). `ci/banned_home_dir.py` enforces the same
  rule in `bash lint` on every PR, because this lane runs off the PR path.
- `ban_untimed_blocking` requires deadlines for raw synchronization,
  child waits, socket I/O and directly awaited network/IPC/child operations.
  The rollout covers the GH broker, daemon HTTP modules, daemon board, and
  daemon client lease registry, checkout claims and session flags, TCP request and response handling, and broker
  frame client, worker and client TCP attach, worker shared state, API session lifecycle, daemon worker registry, and child supervision in `clud-bin`
  (#3212, #3213). Use `clud::sync`
  for blocking waits and `tokio::time::timeout` for async I/O. The lint
  resolves method calls, UFCS and function items. The shared gateway socket
  registry, Codex bridge and conversation history, toast and statusline state, the remote model bridge, Codex upstream target state, and shared streaming redaction state are also covered.
  Backend bootstrap, Ctrl+C telemetry and computer-use worker waits are also covered.
  Remote-shell and sudo-cache Unix socket operations use the deadline boundary.
  Launch logging, verbose logging, and crash-report registration are covered.
  The daemon GC registry worker and purge pool also use timed receives.
  PTY session input, recovery, session indexing, and tool preflight waits are covered.
  The daemon activity, event writer, handover, login environment, and process sampler are covered.
  Remote relay DNS, TLS, and verified-peer state also use bounded operations.
  The runner, PTY output, CLI parser, watchdogs, and installer child waits are covered.
  Voice capture, transcription, Unix terminal resize, and dashboard diagnostics use bounded waits.
  As in Soldr, production targets are linted and test harnesses are exempt.
- `enforce_lokr_boundary` denies direct `sudo`/`gsudo`/`doas`/`pkexec`
  spawning or lookups, OS keyring / ad-hoc secret-prompt crate usage
  (`keyring`, `secret_service`, `rpassword`, `rprompt`), and direct `lokr::*`
  crate calls outside `crates/clud-bin/src/secret_prompt/`,
  `crates/clud-bin/src/secrets_catalog.rs`, and their host transport helpers
  under `crates/clud-bin/src/platform/{unix,windows,linux,macos}/{lokr_session,sudo_broker,sudo_cache}.rs`
  (#3103).
- `enforce_platform_boundary` denies naming a host outside a platform
  boundary, the same rule soldr, zccache and fbuild enforce (#1946, #1953).
  It covers host keys (`windows`, `unix`, `target_os`, ...) in
  `#[cfg]`/`#[cfg_attr]`/`cfg!`/`cfg_if!`/`cfg_select!`, and paths into
  `libc`, `windows_sys`, `windows`, `winapi`, `nix` and `mach2`.
  - **Where a host may be named:** only in a `platform/mod.rs` selector and
    the `windows/`/`unix/`/`linux/`/`macos/` trees under it, whether that is
    a crate's `src/platform/` or a `platform/` directory in a test suite.
  - **No exceptions:** there is no baseline and no allowlist, and tests are
    not exempt.
  - **Pre-expansion:** inactive host branches count, so the Linux run checks
    Windows and macOS code too.
  - **Tests:** `ui/boundary.rs` pins the rule against real rustc
    diagnostics. See
    [`docs/architecture/platform-boundary.md`](../docs/architecture/platform-boundary.md).

Run locally on the host (lint never runs under Bosn):

```bash
soldr lint                  # fmt, Clippy, then every library here
soldr lint --cross-dylint   # plus a Dylint pass per declared cross target
```

`[workspace.metadata.soldr.lint] steps` in the root `Cargo.toml` includes
`dylint`, so `soldr lint` (and `bash lint`, which calls it) runs these
libraries; local-gate.toml's `dylint` lane runs `soldr lint rust --check
--cross-dylint`. Hosted CI (`_dylint.yml`) still calls `soldr dylint` directly.

A late lint only sees code compiled for the checked target, so CI also runs a
check-only pass per OS from Linux (`--target x86_64-pc-windows-msvc` and
`--target aarch64-apple-darwin`). `soldr dylint prepare --target <triple>`
installs that target's nightly `rust-std` first.

Soldr's verified 6.2.0 Dylint lane supplies precompiled `cargo-dylint`,
`dylint-link`, and the matching nightly driver for each supported host. Keep `dylint_linting` at
**6.2.0** with those tools, and keep the nightly above matched to
`ban_manual_slash_normalize/rust-toolchain.toml`. `tests/test_dylint_stack.py`
asserts that lockstep.

Each library pins its nightly in `rust-toolchain.toml`, the file Soldr's
Dylint preparer reads, so `soldr lint` selects the matching verified tool,
linker and driver set with no extra environment. Hosted CI also sets
`SOLDR_DYLINT_TOOLCHAIN=nightly-2026-08-15` and clears an inherited
`RUSTUP_TOOLCHAIN` for `soldr dylint prepare`, so CI's stable selector cannot
override the pin. (The pre-6.0.4 bare `rust-toolchain` filename is gone:
Dylint 6.2.0 reads `rust-toolchain.toml`.)

`.cargo/config.toml` in the lint crate is load-bearing, not boilerplate. It
routes linking through `dylint-link`, the wrapper that names the cdylib
`lib<name>@<toolchain>.so` -- the exact filename Dylint looks up after building.
Without it the build succeeds and emits a plain `lib<name>.so`, and Dylint
fails with "Could not find ... despite successful build".

That was the real cause of the failure CI used to work around by copying the
artifact to the suffixed name and re-running Dylint. It read as an upstream
artifact-naming gap; it was a missing linker config here, absent because this
crate was not created from Dylint's template. The linker config is required for the blessed 6.2.0 path.

If the missing-alias failure ever recurs, check `.cargo/config.toml` before
suspecting Dylint.


## Untimed blocking negative proof

Append the function below to `crates/clud-bin/src/gh_broker/service.rs`
in a disposable checkout.

```rust
#[expect(dead_code)]
fn prove_untimed_blocking(cv: &std::sync::Condvar, guard: std::sync::MutexGuard<'_, ()>) {
    drop(std::sync::Condvar::wait(cv, guard));
}
```

Run `soldr lint rust --host-only -p clud`. The Dylint step must exit
nonzero with `ban_untimed_blocking` on the call. Remove the probe and
rerun the gate for the clean build.

## Local attestation cost

`./push` runs `ci.attest clippy dylint`. The local `dylint` lane prepares the
verified tools and runs the guarded workspace pass. Lint-library formatting
and unit/UI tests belong to `_dylint.yml`'s hosted-only `crates` leg; workspace
trailers cannot reduce it. This includes `ban_dirs_home_dir`, previously
missing from the producer's two-entry `DYLINT_CRATES` list and CI's test list.

The November 22 investigation found these distinct costs:

- `soldr --version` reported **0.9.54**. `target/attest/dylint.log:1-9`
  promptly resolved prebuilt cargo-dylint/link 6.2.0 and the matching driver.
- The uncached manual-slash test finished in **11.80 s** (line 80), whereas
  the platform-boundary test compiled `dylint`/`dylint_testing` and finished
  its test build in **19m49s** (line 324). Its nested UI build finished in
  **15m28s** (line 402). Counters are scoped to different commands; these
  timestamps are not one cumulative clock.
- Each crate has its own empty `[workspace]` and lockfile. The first test
  used its default target directory with caching disabled; the UI test used
  `target/dylint-tests`. Its graph has 123 packages versus 61 for each other
  lint. Thus the first two crates do not depend on the whole testing stack.
  UI nesting, test builds, release cdylibs and workspace checks have different
  fingerprints. Sharing a target directory only shares compatible units.
- `--no-cache` originated in `f31368f7` (#487), alongside `ZCCACHE_DISABLE=1`,
  hand-built drivers and alias retries. It survived `4c177b50` (#577) and
  `5c1f4e5b` (#611), then `291b4c22` (#2847) copied it into `ci.attest`.
  No test-specific cache correctness requirement is documented there.
  [Issue #911](https://github.com/talos-hq/clud/issues/911) requested retiring
  compatibility machinery; `00afefac` (#951) fixed the missing linker config,
  and `b47c84c5` documented an old soldr 0.9.10 driver-version mismatch.
  Those do not justify disabling today's test cache. Soldr's CLI source
  describes `--no-cache` as a deprecated compilation-cache kill switch.

There is an independent cold workspace-pass cost. In the same log, line 438
rejects a verdict replay without library-load evidence; the real retry builds
`ban_dirs_home_dir`'s release cdylib in **31m02s** (line 735), then builds the
other libraries. The inspected log ends before that pass finishes. Removing
UI tests cannot guarantee a cold lane finishes in minutes. The existing
empty-pass/replay guard stays intact: a fast hollow pass earns no trailer.

`soldr dylint prepare` provides tools and the driver, not clud's source-specific
lint cdylibs. For fast cold clones, soldr/soldr-toolchain or setup-soldr must
restore compatible dependency cooks or cache/publish these libraries keyed
by lint sources and lockfiles, Dylint version, exact nightly/compiler identity,
host ABI, profile, features and rustflags. Artifacts must retain
`lib<lint>@<toolchain>.so` names from `dylint-link` in the consumer's expected
layout. Nightly workspace check artifacts form a separate cache from test
harnesses and release libraries. That upstream cache/payload work is outside
this patch; the lane still builds what it needs to prove workspace linting.
