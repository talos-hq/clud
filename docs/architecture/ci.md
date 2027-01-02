# CI architecture — build-once / run-everywhere

Status: implemented (supersedes the 24 per-platform leaf workflows + `_lint.yml` /
`_unit-test.yml` / `_integration-test.yml`).

## Current CI selection

The sole push/PR workflow is `.github/workflows/ci.yml`. A fully verified
same-repository PR runs only CI mode and CI OK, including when a matrix label
is present. CI OK independently verifies the proof. A verified queue entry
runs Linux library tests, isolated Python tests and policy checks in parallel
on the merge commit. Each result is required. Product binaries, wheel
packaging and bundle uploads stay out of these paths. On a minimal main push,
reuse requires successful queue jobs and CI OK on the exact pushed SHA.
The final gate rechecks each queue job against GitHub.

Without a trusted proof, PRs and queue entries retain hosted lint, builds,
path-sensitive checks and label selection. The `ci-test` label adds Linux
integration and the real harness. Manual full runs, nightly
and release validation retain all six build targets. A manual run requires a reachable
`candidate_sha`; its CI workflow and helper tree must match the selected
branch's workflow revision, so the same candidate can be retried after
unrelated `main` changes. Every checkout uses that SHA. The required `CI OK`
check verifies every job selected by the mode. Adding or removing a label
reruns selection on the PR head SHA. No label and no changed path adds a
Windows or macOS lane to a `pull_request` or `merge_group` run; see
[No native lanes on PRs or in the queue](#no-native-lanes-on-prs-or-in-the-queue-dd-261).

All linting runs in one `lint` job beside the builds, never inside
`_build-target.yml`. Its static half (pyrighter, repo guards)
comes first, before any Rust toolchain is installed. Then one `soldr lint rust
--check --cross-dylint` runs Ruff and shellcheck, so those fail before any
compile too, then formatting, parallel cross-target Clippy, and Dylint across
every triple in `[workspace.metadata.soldr].targets`, and a last step checks
`dylints/*` formatting. No build waits for `lint`; `CI OK` requires it. The
path-filtered `dylint-crates` job tests the lint libraries and is not a lint
job. The `pre-lint-gate` job reserves a
Signal-leased Dell runner (`source: lease`, falling back to `clud-linux-x64`)
so the unified pass benefits from persistent node caches and `soldr-cook`.
Rust doc-tests are retired; CI lint policy is Clippy + Dylint only.

The Linux x64 unit suite runs as four parallel jobs (`test-linux-x64-unit`, a
matrix over `LINUX_X64_UNIT_SHARDS` in `ci/ci_matrix.py`): the Rust harnesses
(`rust`) and each third of the pytest suite (`py1of3`..`py3of3`, split by file
with recorded weights in `ci/unit_shard_weights.json`, `ci/pytest_shard.py`).
It was one ~190 s job: ~55 s of harnesses, then ~135 s of serial pytest. The
suite is CPU-bound (every test launches real `clud` processes) and a hosted
"4 vCPU" runner is two physical cores, so in-process parallelism does not help
(pytest-xdist measured slower, 172 s against ~135 s serial, with a 2.5x
per-test slowdown from contention); separate machines do not contend, so the
split costs only the extra jobs' setup. Refresh the weights from a run's `logs/pytest-unit.xml` when
the balance drifts, or from the shard jobs' timestamped logs (`gh run view
--log --job`: each pytest progress line's timestamp minus the previous one's
is that file's time). Average at least two runs. A stale or missing entry
only costs balance, never coverage.

The macOS x64 integration suite runs as two jobs too
(`MACOS_X64_INTEGRATION_SHARDS`). The Intel runner needed ~25 min of pytest in
run 42235151834 against a 20 min job ceiling, and a raised ceiling would only
hold a scarce runner longer. Its weights share the same file, measured from a
complete run's `logs/pytest-integration-progress.jsonl`. All other lanes run the
whole suite in one job (`--shard all`).

### A release recomputes its own proof (#2202)

The release workflow's `full-ci-gate` job **runs** `ci.yml` on the exact
tagged SHA, inside the release run, as a reusable-workflow call with
`candidate_sha`. A non-empty candidate resolves the full tier (all six
triples, Dylint, unit and integration) exactly as a manual dispatch does, and
`CI OK` fails the job unless every selected job passed. No release build or
publisher starts until it succeeds. A version bump on `main` starts this release
through the [post-merge tag handoff](#automatic-version-tags-2764).

A release consults no earlier evidence: no local-gate or prooft attestation, no
default-branch reuse decision, and no earlier CI run. The reuse steps in
`ci.yml` key only on a `main` push; a call from a tag push or tag-ref dispatch is not one,
and `tests/test_release_gate.py` pins that. This
replaced a lookup of a separately dispatched `CI full <sha>` run, which
failed any tag pushed without that manual step. It is the fleet rule
REL-007 in forge-ci/ci.yml `docs/policy-general.md`.

The gate establishes complete dev-profile CI execution, not release wheel
execution: release-profile artifacts are built after it. The
target/label policy lives in `ci/ci_matrix.py`; the workflow has no preceding
matrix-planning runner job.

A failed public candidate can be resumed with Auto Release's `tag` and
`resume_run_id` dispatch inputs from `main`. `ci/release_resume.py` requires
an unchanged tag and a completed failed original release run whose full CI,
eight builds, native wheel smoke tests, signatures and anonymous byte proof
all succeeded. Its saved release ID, asset IDs, sizes and digests must still
match the public prerelease, and the prior stable release and Pages digest
must be unchanged. Code and build configuration may not differ from the immutable tag;
only reviewed CI, test, documentation and installer Pages verifier repairs
are allowed, plus independent refreshes of the two exact model-data files `openrouter-catalog.json` and
`server-settings.json` under `crates/clud-bin/assets`. Those data differences
are never built or shipped by recovery: fresh full CI and original artifacts
retain the exact tag's original data. The Pages verifier exception applies
only to `installer/verify_site.py`. The original tag still supplies the
release bytes, catalog generator and page renderer.

Recovery repeats full CI on the exact original tag inside the recovery run.
The callable CI provenance guard permits the reviewed harness difference only
for Auto Release recovery dispatched from `main`; ordinary dispatches retain
the strict matching-helper rule. Original proof establishes artifact provenance
and never waives fresh CI. Recovery downloads the original immutable build
artifacts, reconstructs and anonymously checks the six native bytes, repeats
the complete public candidate matrix, then uses the existing PyPI, promotion,
Pages, released-acceptance and rollback gates. It neither rebuilds nor uploads
release assets or candidate catalogs. Every publication job and called public
acceptance job uses an explicit `always()` status condition, refuses cancellation,
and requires each direct prerequisite to succeed. GitHub otherwise propagates
an intentional builder skip through the dependency chain even after artifact
restoration succeeds; a generic `success()` condition is insufficient. The
regression checks in `tests/test_release_recovery_dag.py` exercise this case and
reject failed, skipped or canceled proof prerequisites. Arch guests use `pacman -Syu` so their
pinned base image is fully upgraded before installing tools; partial upgrades
can mix incompatible OpenSSL ABIs from the rolling repository.

### Automatic version tags (#2764)

Merge the version-bump PR through the queue; that is the normal human release
action. `ci.yml`'s main-push-only `auto-tag` job runs after successful `CI OK`
**and** its `verified=true` output. That output is written only after the shared
**Check results** verifier succeeds. A superseded shortcut cannot tag; verified
default-branch reuse accepted by that verifier can. PR, merge-group, nightly and
candidate/reusable CI cannot execute the tagging job.

`ci/auto_tag.py` parses `[workspace.package].version` at the push event's `before`
and `after` SHAs, covering merge commits and multi-commit pushes. An unrelated
Cargo edit or unchanged version does nothing. A changed stable version requires
matching `[project].version` in `pyproject.toml` before any write. The annotated
bare `<version>` tag points to that run's validated landed SHA, never a queue
ref or moving main. Both `<version>` and `v<version>` prevent duplicate creation;
conflicting targets fail visibly. The release and installer catalog accept either
spelling, but new automatic tags consistently use bare versions. Existing tag
refs are never updated, forced, deleted or retagged, and existing releases are
left immutable.

Main-push concurrency retains up to 100 pending runs with `queue: max` instead
of replacing pending runs. Each retained event therefore gets its own exact-SHA
CI before tagging. GitHub can still cancel queue overflow or a manually canceled
run: rerun that **original push run**, retaining its event range and SHA. Do not
substitute a manual candidate dispatch. A single multi-commit push validates only
its final SHA: only the final version is eligible; intermediate commits without
successful exact-SHA post-merge CI are never tagged. If that range intentionally
contains several release versions, split them into separate main pushes before
landing. Queue validation does not replace post-merge verification.

Only `auto-tag` executes with `contents: write` and `actions: write`. Other CI
jobs retain read-only contents, including PR code. Auto Release's reusable
`full-ci-gate` caller declares the permission union (including contents write)
because GitHub validates even skipped nested jobs; that envelope gives no other
CI job write access, and candidate calls cannot execute `auto-tag`.

The default `GITHUB_TOKEN` creates the tag; its push does not trigger workflows.
The helper explicitly dispatches existing `auto-release.yml` with
`ref: refs/tags/<version>` and the matching `tag` input, requesting returned run
details. This pins workflow provenance and checkout to the tag even if main
advances. Preflight checks the input/ref agreement and tag target. The release
still recomputes full CI on that exact SHA and retains all public acceptance,
promotion/rollback and serialized Pages gates. Tag-push and manual dispatch
entrypoints remain available; automatic orchestration uses only explicit dispatch.
Failed original tag-ref-dispatched releases also support immutable acceptance
recovery under the same proofs as tag-push releases.

Tag existence and completed handoff are separate states. Reconciliation skips
creation of an existing same-SHA tag, then checks Auto Release runs by workflow,
exact SHA, tag and push/dispatch event before sending a dispatch. A second job
step automatically retries a failed handoff from freshly read remote state; a
failed-only/full rerun uses the same reconciliation. Existing runs, including
queued or failed runs, are reported rather than redispatched. A failed release
needs its original release run rerun or documented acceptance recovery, not a
new publication. Lookup errors fail closed; a 403 is never treated as absence.
GitHub dispatch has no idempotency key: an accepted POST with a lost response
and delayed run visibility can produce a duplicate run. The globally serialized
release preflight and existing-release guard still prevent a second publication.
Do not blindly retry dispatch POSTs.

For persistent tag/dispatch failure, rerun the original main CI tagging job. As
an explicit manual fallback, verify its executed post-merge gate and absent
release/run, then create a missing annotated bare tag on that exact SHA and push
only that ref with a human/App credential. If the tag already exists at the
correct SHA but no run does, use
`gh workflow run auto-release.yml --ref refs/tags/<tag> -f tag=<tag>`.
Never dispatch against moving main to recover a missing handoff. The bundled
`clud-tag-release` skill guides this recovery and generic tag-driven repositories.

On the next real bump, verify the original main-push run's **Check results** and
**Tag verified version bump**, the remote annotation's peeled target equal to the
landed SHA, and exactly one Auto Release handoff with `event=workflow_dispatch`,
that tag and SHA. Its preflight checkout and **Exact SHA full CI** must use the
same SHA before release builds/publication. Rerun reconciliation to confirm it
reports the existing run without another tag or dispatch. Do not bump or publish
solely to exercise this automation. `tests/test_auto_tag.py` covers the guards,
races and interrupted handoff; the isolated scratch proof exercises real GitHub
default-token suppression, tag-ref dispatch, advancing main and reusable CI.

### Package channels are outside the release (DD-223)

Auto Release ends at its primary artifacts: the GitHub Release (assets and
`SHA256SUMS`), PyPI and the installer Pages catalog. No job in it, in a
reusable workflow it calls or in a composite action those use may publish to
or install clud through an external package manager (Homebrew, Scoop, winget,
Chocolatey, an apt PPA, the AUR, nixpkgs, npm and similar). No release job may
`need` one or gate on one. Each channel runs in its own workflow after the
stable release exists, with a `workflow_dispatch` for repair, so a channel
failure never turns a completed release red and is retried alone. The Homebrew
tap is `homebrew-tap.yml`
([Homebrew tap](installer-pages.md#homebrew-tap)). Because promotion uses
`GITHUB_TOKEN`, which starts no `release` workflow, an automatic channel
triggers on Auto Release's completion and takes the tag from that run's
`head_branch`, never from `releases/latest`, which can lag the promotion. A
failed, proof-only or rolled-back run therefore publishes nothing new, and the
tap never moves to an older version.

`tests/test_release_package_channels.py` walks Auto Release and every local
workflow and action it reaches. It fails on any job that references a known
external channel. Runner tooling installed with a system package manager
(`apt-get`, `brew install fish`, distro test images, the Nix VM harness) does
not publish clud and is not matched. A package manager the organization runs
itself may be admitted later only through an explicit entry in that test's
`OWNED_CHANNEL_ALLOWLIST` that cites its decision; external package managers
are never eligible. This is fleet rule REL-009 in forge-ci/ci.yml
`docs/policy-general.md`.

## Local validation before remote CI

GitHub Actions is the CI of record. Run focused tests or lint locally when
useful, then push and require every selected hosted check to pass. Bosn is
optional: publishing and PR validation require no local receipt or commit
trailer. PRs and merge groups execute their selected hosted jobs.

### Two local test tiers (#2356)

| Tier | Command | Runs | When |
| --- | --- | --- | --- |
| 0 | `bash test --host` | `soldr cargo test --workspace --lib -- --skip tier1_`, then `soldr cargo test --workspace --test integration -- guards::`, plus pytest `-m "not integration and not daemon"` | Constantly, on the host |
| 1 | `bash test` / `bash test --integration`, or `clud ci` | The whole `integration` test target, which spawns a built `clud`, plus every `daemon`-marked Python test | After Tier 0 passes, at most once per PR before push, preferably in bosn |

Tier 0 runs no workspace binary and starts no daemon, so it cannot touch
the installed `clud` or its daemon. It keeps the host's build cache warm
across edits. Cargo does link the `clud` package's binaries into `target/`,
because selecting any integration target builds them; Tier 0 never executes
them.

The `guards::` filter selects the source ratchets in
`crates/clud-bin/tests/integration/guards/` (#3714), so a stale or exceeded
ceiling fails `clud pr-check` instead of a hosted run. They stay in the
`integration` harness because `ci/harness_budget.py` allows no further test
target, and they may only read source files. Hosted CI runs them again, as the
`guards` category of `ci/run_bundle.py`.

A pilot on 2026-10-29 measured the full bosn PR plan at
26.7 min cold and 9.5 min warm, mostly test execution, which no cache removes.

`tests/conftest.py` marks every test in a module that refers to a built
binary (`CLUD_TEST_BINARY`, `CLUD_TEST_MOCK_AGENT_BINARY`,
`CLUD_TEST_BLOCK_BAD_CMD_BINARY`, `target/debug`) as `daemon`. Tier 0 points
those variables at a path that does not exist. An unclassified test that
runs a binary therefore fails loudly instead of quietly reaching the
host's `clud`; the fix is to refer to the binary through one of those
variables, or to mark the module `daemon` explicitly
(`pytestmark = pytest.mark.daemon`). On the Rust side, every
`integration` category except `guards` is Tier 1. A library test that needs
a built binary is named with a `tier1_` prefix, and Tier 0 passes
`--skip tier1_` (the `daemon::http` turn tests that drive `mock-agent`
are an example). GitHub Actions still runs both tiers and remains the CI of
record.

For an isolated local replay, `bosn ci` runs supported workflow jobs under
[act2](https://github.com/zackees/act2), with a snapshot of the checkout,
including uncommitted work. It cannot prove native behavior on another OS.

**For optional replay, use `clud ci`** (#1839). It wraps the same bosn run, waits, and prints a
one-line verdict plus only the failing steps' diagnostics (rustc/clippy errors
with their `-->` location, failing tests and panics, ruff findings),
ANSI-stripped. An `incomplete` run or engine error is reported as a failed run
even when the observed jobs succeeded; missing coverage or failed cleanup
cannot supply a pass. This diagnostic command does not issue attestations:
the shared CI tool verifies eligibility separately. A stale bosn daemon gets
a one-line fix instead of a refusal.

```bash
clud ci                                          # the PR plan
clud ci build-linux-x64                          # Linux x64 build
clud ci test-linux-x64-unit --filter openrouter_free   # plus matching test lines
clud ci test-linux-x64-unit --json               # verdict, failing steps, diagnostics
```

The raw bosn commands below remain available:

```bash
docker info
bosn ci run --workspace . --trigger pr --job build-linux-x64 --wait     # Linux x64 build
bosn ci run --workspace . --trigger pr --job test-linux-x64-unit --wait # Linux unit suite
bosn ci report RUN                                         # verdict and the first failure
bosn ci logs RUN --follow                                  # live output; --job/--step narrow it
```

`--trigger pr` builds the same `pull_request` payload GitHub would. `--mode
test`/`full` select the `ci-test`/`ci-full` job sets; combine them with `--job`
(for example `--mode test --job test-linux-x64-integration`), never bare. Jobs that need a native runner (Windows, macOS, arm) are reported
`unsupported`, not run.

Lint never runs under Bosn; `soldr lint` on the host (or Dell `remote-gate.py --prooft`)
only. Never replay the `lint` job through `bosn ci run --job`,
and never run the bare plan (`bosn ci run --trigger pr` without `--job`, or with
only `--mode`), which includes it: its cached container state misbehaves on
the build hosts. `--job` takes one job, and bosn runs that job's `needs:` closure
with it.

`local-gate.toml` is retired in favor of standalone `ci-attestations.yml`
(`forge-ci/ci.yml#613`, `#621`, `#623`). Two lanes, `py-static` and `rust`,
prove every gate of the one mapped job, `ci.yml:lint`
([below](#attested-clippy-and-dylint-prooft-dd-225)). When
`./push` runs with `forge-ci/gh-runner`'s `scripts/remote-gate.py` available, it
offloads attestation directly to the warm Dell cluster via `--prooft` and
restores the attested commit with `Ci-Attestation:` trailers.

**Stock workflows, no local special cases ([zackees/ci.yml ACT-003](https://github.com/zackees/ci.yml/blob/main/docs/policy-general.md)).**
`.github/` runs under act2 exactly as written. act2 sets
`RUNNER_ENVIRONMENT=github-hosted`, so actions' hosted defaults (setup-uv's
cache) engage. It also runs job containers with an init that reaps orphans, so
daemon shutdown tests see exited PIDs. bosn's own workflow rewrites
(checkout localisation, output flushing) go to an overlay act reads, never
into the tree a job checks out, so tests that read `.github/` see this repo's
files. `ACT=true` is the local-runner signal: actions read it to tune their
caches (setup-soldr's `save-cache: auto` saves fully, and on `v0` since
setup-soldr#563). A workflow reads it only under a tracked exception;
`tests/test_ci_matrix.py` fails on any `env.ACT` without a `zackees/ci.yml#`
link above it. The one exception today is setup-uv's `prune-cache`
([ci.yml#226](https://github.com/zackees/ci.yml/issues/226)). A new local gap
gets an issue in zackees/ci.yml cross-referenced with zackees/act2 and
zackees/bosn, not a workaround here.

Caches live in bosn's machine-scoped cache volume (the Actions cache server,
fetched actions, the runner image), so the second run of a job restores what
the first saved. Each run gets its own engine, so concurrent runs from any
checkout or session never share containers, names or an action checkout.

### Local CI budget

`bosn ci` needs bosn 0.1.10 or newer (`uv tool install 'bosn>=0.1.10'`; check
with `bosn --version`). Older releases run stock nektos/act, which lacks the
runner parity and overlay above, or an act2 that rejects `concurrency.queue`
and cannot run the Pages jobs. Each engine's build storage is a disk-backed
volume sized from free disk (zackees/bosn#425), so clud's PR run needs no
`storage_gib` override.

A full minimal PR run takes about 25 minutes cold and less warm. Every clud
session on the machine shares one bosn daemon and its CPU, so each extra run
slows every other one. On 2026-10-02 a one-module fix spent about 50 minutes
in the old local act path (#1715). So:

- **If using local replay, replay each non-lint job at most once per change** (never the bare plan, which includes lint).
  Don't loop it. Formatting and lint run on the host (`soldr lint`), never
  under bosn. RED can come from that one local run or from the PR's first CI run.
  GREEN comes from the PR's CI, which is the CI of record: after a fix, push
  and watch the PR rather than rerunning locally.
- **Don't wait in the bosn queue.** If `bosn ci show RUN` stays `queued` for
  2 minutes (`bosn ci runners` shows every slot busy), the daemon is
  saturated. Cancel your run, push, and write "local CI skipped: bosn daemon
  busy" in the PR.
- **Never restart a running run because you made another commit.** Let it
  finish, or cancel it, then push.
- **Stop only your own run** with `bosn ci cancel RUN`. Never use `pkill -f`
  or `kill $(pgrep -f bosn …)`: the pattern matches every session's run.

For installer changes, run the focused jobs:

```bash
bosn ci run --workspace . --workflow .github/workflows/installer-check.yml --job resolver-unit --mode full --wait
bosn ci run --workspace . --workflow .github/workflows/installer-check.yml --job catalog-unit --mode full --wait
```

The published-candidate lane runs one matrix leg against the version in
`pyproject.toml`, once that candidate is published
([zackees/bosn#430](https://github.com/zackees/bosn/issues/430)):

```bash
V=$(sed -n 's/^version = "\([0-9][^"]*\)"/\1/p' pyproject.toml | head -n 1)
bosn ci run --workspace . --workflow .github/workflows/installer-check.yml --job public-host \
  --event workflow_call --input release_tag=$V --input mode=candidate \
  --matrix target:x86_64-unknown-linux-musl --env PYTEST_ADDOPTS=-s --wait
```

It requires a passed pytest and matching public evidence. The release workflow
still checks every required host and guest before promotion.

The Pages build jobs run locally too (zackees/bosn#438): bosn stubs
`actions/configure-pages` with the project site's URL, and
`upload-pages-artifact` uploads to act's artifact server. Only the deploy job
is GitHub-only.

```bash
bosn ci run --workspace . --workflow .github/workflows/install-pages.yml --job build-site --trigger pr --wait
bosn ci run --workspace . --workflow .github/workflows/model-pages.yml --job build-site --trigger pr --wait
```

Focused tests and lint may run directly on the host; Rust commands still
go through soldr. For optional workflow replay, run the job containing the test. act cannot execute native Windows
or macOS. For changes to Windows platform implementations or OS contracts, use the
`ci-windows` PR label for the Windows
build, unit and integration suites after the local run, and keep Windows PTY
tests enabled. A `ci-windows` run still includes the
routine Linux x64 lanes but no macOS
([What protects `main` today](#what-protects-main-today)).

`act --dryrun` is useful for planning/validation but does not run action code.
Its Docker runner is not a native macOS or Windows runner, and this workflow's
reusable jobs, artifacts, and runner environment can differ from GitHub's.
`act` creates Docker resources outside Bosn's managed registry.
Run only a representative supported job locally; do not claim that it replaces
the remote matrix. If `act` cannot model the affected path, use the relevant
native GitHub Actions lane and record what was and was not reproduced locally.

The workflow review that motivated this rule caught a real false positive: a
cache-looking input was accepted by a policy checker but did not enable the
cache in the **pinned** `setup-soldr` action. When editing third-party action
inputs, inspect that action's `action.yml` at the exact ref used by the
workflow, verify the input's effect rather than just its spelling, and add a
negative/mutation case to any policy checker. If a job approaches its timeout,
measure the slow step or cell and split work where possible instead of simply
raising the timeout.

If Docker or Bosn is unavailable, use focused host checks and hosted CI.
Do not auto-install tools or prune Docker resources. See the bundled `clud-bosn` skill for prerequisites.

### Attested Clippy and Dylint (prooft, DD-225)

A same-repo PR may prove the whole `lint` job locally with [forge-ci/prooft](https://github.com/forge-ci/prooft). Design and trust model:
[DD-225](../DESIGN_DECISIONS.md#dd-225-prooft-attestations-reduce-pr-clippy-and-dylint-in-place-the-merge-queue-still-runs-them).

```bash
git commit ...                # prooft attests commits, never a dirty tree
.venv/bin/python -m ci.attest # both lanes; or name one: ci.attest py-static
git push                      # after a pushed head: git push --force-with-lease
```

`./push` (`ci/push.py`, #2873) does all three for a committed feature
branch: it attests both lanes (`py-static`, then `rust`; `--test` runs
`bash test --host` after they pass), pushes with
`--force-with-lease`, and opens or reuses the PR. A failing lane stops the
push. It refuses `main`, a detached HEAD and a dirty tree. `/grind` uses a
repository's `./push` as its whole local gate
([grind.md](grind.md#coordinator-workflow-sequential-mode-2873)).

`ci/attest.py` runs each lane in `ci-attestations.yml` with the hosted
commands (`--list` prints them), so everything the hosted `lint` job checks has a
lane behind it:

| Lane | Runs | Gates |
| --- | --- | --- |
| `py-static` | `ci/lint.py --static-only --attested-rustfmt` (Ruff and shellcheck through `soldr lint`, then pyrighter and the guards) | `python/all/{pyrighter,ruff-check,ruff-format}`, `general/all/{shellcheck,repo-guards}` |
| `rust` | `soldr lint rust --check --cross-dylint`, then `soldr lint rust --check --host-only --only fmt` in each `dylints/*` crate | `rust/all/lint` |

A Dell gate reads the same policy file, whose lanes run through the `lint`
script (`bash lint --static-only`, `bash lint --attest-lane rust`): it syncs the
locked Python tools first, and the `rust` lane is `ci.attest --exec rust`, so a
remote pass covers Dylint on all six targets as the job does. Keep dev/test
Cargo profile settings in manifests (`Cargo.toml`,
`dylints/clud_dylints/Cargo.toml`, `clud-webterm/Cargo.toml`) rather than
workflow-only `CARGO_PROFILE_*` environment variables: `soldr` hashes
`CARGO_PROFILE_*` into both verdict and Dylint cache keys, so setting them
only in CI stops CI, Dell attestation, and local `soldr lint` from sharing
cached passes (#3482).

`py-static` declares every tracked file as input, because the repo guards scan
the whole tree. Its pass is therefore reused only on an identical tree. Unit/UI
tests of the `dylints/*` crates run in the hosted-only `dylint-crates` job when builds run. Each lane that passes adds one
`Ci-Attestation:` trailer per gate, bound to the tree and parents. The
`CI mode` job's "Verify lint attestations" step runs `ci-lint local-gate verify
--repo . --trust --github-output` against the base's standalone
`ci-attestations.yml`. When a same-repo PR head (or single-PR tree-identical
merge group) carries a valid `Ci-Attestation:` trailer for every gate mapped to
`ci.yml:lint`, `skip_lint` is set to `true` and no Lint runner is reserved and `lint` is skipped; `CI OK`
independently re-verifies the trailers via `--attested-workflow ci.yml`.

Before offloading, `./push` checks the local proof ledger. A complete hit
needs only local verification and stamping. For cold lanes it compares the
last successful client and Forge timings for that combination of lanes over
24 hours. Forge takes priority without both samples. Use `./push --local`
for an explicit local run. Timings are advisory and never prove a gate.

Missing or stale proof exits 0 with `skip_lint=false` so CI cleanly runs `lint`
in full on the Dell self-hosted pool; malformed or tampered trailers fail closed.
Forks, `[ci-full]`/`[no-attest]` titles and a 1-in-20 audit sample also run
`lint`. So does a PR touching a trust surface (`.github/workflows/`,
`Cargo.toml`, `ci.toml`, the lint scripts), unless `[lint] trusted-owners` in
the base `ci.toml` names its author
([DD-255](../DESIGN_DECISIONS.md#dd-255-the-owners-attested-pr-skips-lint-even-when-it-edits-ci)).
A PR touching `ci-attestations.yml` always runs it. Main, nightly and release
runs never skip `lint`. The `[GATE-008]` line in the `CI mode` job names the
reason whenever an attested head still runs `lint`.

`./push` offloads attestation to the Dell cluster through `remote-gate.py --prooft`
when available, falling back to `python -m ci.attest` locally. `ci/attest.py`
records each passing lane into HEAD's `Ci-Attestation:` trailers and shares a local key-indexed ledger so
unchanged inputs reuse cleanly. Bosn `local-gate.toml` receipts are retired and
deleted.

#### Retired local-gate skip: validation evidence (2026-10-03)

The warm local gate on tree `586af3c573ea` completed in **419 s** using
bosn 0.1.10 and act2 `0.2.89-act2.2` (run
`81614bb8-d59f-4a22-b5d0-2694d236b5ae`). Static checks, Clippy/doc-tests,
all three Dylint target passes, the build, the Rust and both Python unit
shards, and `CI OK` executed successfully. The gate wrote `Local-Gate:` and
all seven `Ci-Attestation:` trailers. This is one warm measurement, not a
cold-build estimate or a native Windows/macOS test result.

[PR #1781](https://github.com/zackees/clud/pull/1781)'s
[remote run](https://github.com/zackees/clud/actions/runs/37109292374)
accepted that stamp but reran the routine jobs because the workflow changed
(`surface-changed`); it passed in 5 min 37 s. An earlier local baseline
failed during Docker container removal before unit execution
([ci.yml#250](https://github.com/zackees/ci.yml/issues/250)) and earned no
stamp. A successful build alone does not justify attesting a skipped suite.

[The ordinary attested PR #1782](https://github.com/zackees/clud/pull/1782)
[passed in 20 s](https://github.com/zackees/clud/actions/runs/37110407536):
all five routine job groups skipped, and `CI OK` accepted their verified
local proof. Its own local gate had executed every selected check in 473 s.

When inspecting `bosn ci report`, also inspect the expanded matrix children
in `bosn ci show RUN` and their logs: the report can list the unexpanded
`test-linux-x64-unit` planning node as skipped even when its three children
executed. Require each actual shard and `CI OK` to pass.

### Default-branch reuse evidence (GEN-021)

The `CI mode` job probes `main` pushes with the pinned checker's
`ci-lint reuse-check --mode enforce`. It compares the merged tree with its
associated PR head and requires a successful PR run no older than 12 hours
containing the routine jobs: `Lint`, the Linux x64 build, `CI OK`, and on hosted
runners the four unit shards. A green `merge_group` run on the pushed
commit itself can also prove reuse when the queue's merged tree differs from
the PR head.

A verified decision skips only the Linux unit caller. `Lint` (both halves) and
Build linux-x64 still run as default-branch cache writers.
API errors or missing proof produce no reuse. PR and release events do not
run the probe.

The mode job exports the existing schema-1 decision as `reuse_evidence`,
using `reuse-check`'s `evidence_json` output. `CI OK` supplies this document
to `ci-lint gate --default-branch-reuse` alongside the actual needs results
and GitHub event. The shared consumer derives every selected reusable leaf's
hosted name from workflow source, then verifies distinct proving job IDs
against their live name, head SHA, run ID and successful conclusion. Missing,
ambiguous or mismatched evidence refuses the skip. Local attestations do not
provide a hosted skip path.

The schema-1 consumer contract requires `schema: 1`, `reuse: true`,
`event_name: "push"`, `sha` equal to the current push SHA, and a nonempty
`jobs` array containing `name` (hosted display name) and numeric `job_id`
(GitHub's job ID). Native-workflow verification also requires numeric
`run_id` and a proving SHA: `proving_sha`, falling back to `pr_head_sha`.
Every selected leaf must have exactly one matching entry with a distinct job
ID; its live successful job must match that name, proving SHA and run ID.
`required_jobs` is producer metadata, not a list of plan job IDs for the gate.
No lane digest is required by this native-workflow path; the separate
plan-lane path checks digest-qualified names.

When queue evidence proves the pushed commit itself, `proving_sha` is the
push SHA even if `pr_head_sha` differs (the queue merged a different tree).
Do not rename hosted evidence to plan IDs or overwrite the PR head to make
it match. The November 2026 failures instead came from ci-lint rejecting an
unrelated include-only macOS matrix while deriving all workflow names. The
shared resolver ([upstream fix](https://github.com/forge-ci/ci.yml/pull/524))
must preserve the source key order for these literal rows;
canonical identity JSON sorts keys and cannot supply GitHub's display order.

The mode job and `CI OK` record the reason, tree and proving PR/run in their
summaries. Default-branch reuse enforcement predates PR #1887, which
introduced the enforced local prerequisite. PR #1889 migrated the final
consumer to the shared verifier and passed hosted run `37699034850` with
all selected jobs executing because its CI surfaces changed. That historical enrollment is no longer a prerequisite for a PR.

### Manual Windows probes (ignored tests)

<!-- manual-windows-probes -->

Three Windows-only test files are `#[ignore]`d, with a "Run manually" note in
their module docs, because they
pin CPU cores for wall-clock seconds or time host-wide enumeration. They are the
only tests that exercise the real Win32 sampling APIs (`Toolhelp32Snapshot`,
`GetThreadTimes`, `GetProcessIoCounters`, `NtQueryInformationProcess`,
`NtQuerySystemInformation`, sysinfo's `ProcessesToUpdate`) behind the wedge
watchdog, the reaper's Job-Object diagnostics and process tier refresh. No CI
lane passes `--ignored`, so nothing runs them automatically
([#1368](https://github.com/zackees/clud/issues/1368)).

Run them on a real Windows box before cutting a release, and whenever you touch
wedge watchdog, reaper diagnostics or process tier refresh code, or bump the
`windows` / `sysinfo` crates. They are modules of the one `integration`
test target (#1726), so the filter is the probe's module path:

```bash
soldr cargo test -p clud --test integration reaper::platform::windows::wedge_watchdog_e2e -- --ignored --nocapture --test-threads=1
soldr cargo test -p clud --test integration diagnostics::platform::windows::win32_hooking_probe -- --ignored --nocapture --test-threads=1
soldr cargo test -p clud --test integration diagnostics::tier_refresh_probe -- --ignored --nocapture --test-threads=1
```

Any new test file that is `#[ignore]`d and says "run manually" must be added to
this list; `tests/test_manual_windows_probes.py` enforces it.

### Reading CI status without flooding context (#2312)

This section owns the rule; skills link here. Every CI read re-enters the
agent's context, and hand-polling repeats near-identical output.

- To **wait** on CI, use `clud tool run github/pr_merge_watch.py -- <PR>`
  (background or bounded, never a hand-written loop; DD-168). Its output is
  already compact.
- For a **one-off** read, print one summary line of counts, then only what is
  unresolved:

  ```bash
  gh pr checks N --json name,state --jq '(group_by(.state)|map("\(.[0].state // "pending")=\(length)")|join(" ")), [.[]|select(.state!="SUCCESS" and .state!="SKIPPED")|.name]'
  gh run view ID --json jobs --jq '(.jobs|group_by(.conclusion)|map("\(.[0].conclusion|if .=="" or .==null then "pending" else . end)=\(length)")|join(" ")), [.jobs[]|select(.conclusion!="success" and .conclusion!="skipped")|.name]'
  ```

  The first line is the per-state count (for example
  `SUCCESS=14 SKIPPED=6 FAILURE=1`), so you can still see which jobs ran
  without listing the passing ones. The second line lists only the
  unresolved job names. An empty list means nothing is unresolved. Drop the
  filter only when you need the full job list.
- Do not repeat an identical read; a status that has not changed is not new
  information.

### Proactive `ghd` flake-loop detection and Relaxed Merge Rules (DD-256)

When a slow workflow (`Auto Release`, `ci-full`, `schedule`, or any run
`> 15m`) hits its **first** timeout, runner-load failure, `startup_failure`, or
repeated job failure — or a PR/release hits its 2nd failure, cancellation, or
re-dispatch — do not sit in a serial retry loop or run `gh run rerun --failed`
on `pool-select` workflows (which reuses expired Signal leases). Instead:

1. Query recent runs and failing jobs proactively through `ghd`
   (`ghd gh run list`, `ghd gh run view`, `github/ci_flake_scan.py`,
   `github/ci_failure_report.py`).
2. Dispatch a full-sweep fixer subagent via `/clud-step-back` to root-cause the
   defect, grep the entire repository for every sibling occurrence, and fix
   all of them in one RED -> GREEN pass.
3. Land the CI-unblocker / flake-sweep fix under the codified **Relaxed Merge
   Rules** in [DD-256](../DESIGN_DECISIONS.md#dd-256-proactive-ghd-flake-loop-detection-and-relaxed-merge-rules-for-ci-unblocker-and-flake-sweep-fixes):
   routine CI only (never `ci-full`), skip non-blocking ceremony
   (`/clud-review`, `--coderabbit-wait 0`, draft parking), fast-track merge
   where policy and user authorization permit (or direct merge-queue admission
   on the first green required check via `pr_merge.py` / `gh pr merge --auto`),
   and fix the whole class once so one PR breaks the loop completely.

## The problem

Every push fans out to **12 heavy workflows** (6 platforms x {unit-test,
integration-test}), each of which is a *from-source native build*:

| Workflow | Full workspace compiles it performs |
| --- | --- |
| `_unit-test.yml` | `cargo clippy --workspace --all-targets` (1) + `cargo build -p clud -p mock-agent` + `cargo test --workspace --no-run` (1) |
| `_integration-test.yml` | `cargo build -p clud -p mock-agent` + `maturin build` dev wheel (1) |

So per push: **~12–18 full workspace compiles**, spread across **12 mutually
invisible cache namespaces** — every job pays its own cold-cache tax and none
of them warms another. Four of the six
platforms are macOS/Windows runners, which are the scarcest and slowest in the
pool, so the fan-out converts directly into queue depth.

On top of that, three genuinely platform-independent checks run **six times
each**: `ruff`, `cargo fmt --check`, and `ci/banned_imports.py`
(`ci/lint.py:37-43`).

## The shape of the fix

Split the two things CI conflates — *producing artifacts* and *executing them* —
and make the producer side live on Linux.

```
  ┌──────────┐  ┌──────────┐   per triple, independently:
  │  static  │  │  dylint  │
  │  ubuntu  │  │ 3 native│   ┌──────────────┐   bundle-<triple>   ┌────────────┐
  │ ruff/fmt │  │  hosts   │   │ build-<trip> │ ─────────────────►  │ test-<trip>│
  │ /banned  │  │all modes │   │  ubuntu-24   │  .tar.gz artifact   │   NATIVE   │
  └────┬─────┘  └────┬─────┘   │  clippy +    │                     │  unit +    │
       │             │         │  bins +      │                     │ integration│
       │             │         │  test bins   │                     │ no cargo,  │
       │             │         │  + wheel     │                     │ no rustc   │
       │             │         └──────────────┘                     └─────┬──────┘
       └─────────────┴────────────────────────────────────────────────────┤
                                                                          ▼
                                                                   ┌────────────┐
                                                                   │   ci-ok    │
                                                                   └────────────┘
```

Windows bundle tests default `RUST_MIN_STACK` to 4 MiB, matching the parser
thread in `main.rs::parse_args`. Argument-parser unit tests call Clap directly
and need that same budget to build the complete command tree. An explicitly
configured stack budget is preserved.

Each triple gets its **own** build job and its **own** test job, rather than one
build matrix feeding one test matrix. That is not stylistic: `needs:` on a
matrix job is all-or-nothing in GitHub Actions, so a single `test` matrix
depending on a single `build` matrix would make the Linux tests — ready first —
wait for the slowest cross-build in the set. GitHub exposes no per-leg
dependency edge, so the lanes are written out longhand. `ci/ci_matrix.py`
remains the source of truth for the triple table and
`tests/test_ci_matrix.py::test_ci_yml_covers_exactly_the_targets_table` fails if
the YAML drifts from it.

There is deliberately no separate `plan` job. The `static` job (`CI mode`)
resolves the mode before builds begin, so invalid labels or a mismatched
dispatch SHA fail before allocating cross-build runners. It installs nothing
and runs no lint, so it does not delay them either; all lint is the parallel
`Lint` job.

Three structural claims, in the order they matter:

1. **One build per triple, not three.** `clippy --all-targets`, the workspace
   binaries, the `cargo test --no-run` harness binaries, and the dev wheel are
   produced in *one job with one `target/` directory*. They already share
   ~95% of their compilation graph (every dependency rlib); today that graph
   is recompiled on three separate machines. This is the single largest win
   and it requires no cross-compilation at all.
2. **The build host is always Linux.**
   Linux runners are the cheapest and least contended, and — critically — all
   targets then share one runner class, so cache behaviour is uniform.
3. **macOS/Windows test runners never compile product artifacts.** They download a bundle and execute
   it. Their job duration collapses from "cold C++ build + test" to "test",
   which is what makes using them sparingly viable.

## Target tiers — using scarce runners sparingly

The `ci-windows` label is an iteration mode for Windows-only work (#1310): it
runs the Windows x64 build and both Windows suites, plus
every routine (`minimal`) Linux x64 lane: `Lint` on all six targets, build and
the unit shards (#1652). It skips Linux
integration, harness and the other targets. `CI OK` passes only when all of
those lanes pass; `ci-test`/`ci-full` take
precedence. The merge queue runs only the `minimal` lanes; see
[What protects `main` today](#what-protects-main-today).

`ci-macos` is the same iteration mode for macOS: every routine Linux x64 lane
plus the build and suites of both Darwin triples (`aarch64-apple-darwin` on
`macos-15`, `x86_64-apple-darwin` on `macos-15-intel`), and nothing else
native. Use it for macOS-only evidence instead of paying for ci-full's Windows
and Linux ARM lanes. `ci-windows` and `ci-macos` together are rejected; that
combination is `ci-full`.

`ci/ci_matrix.py` defines the target inventory consumed by the workflow. Not
every push needs all six targets.

| Tier | Triples | Trigger |
| --- | --- | --- |
| `minimal` | Linux Dylint (host + Windows/macOS cross-target) + `x86_64-unknown-linux-gnu` build and unit suite | ordinary PR and `main` push |
| `extended` | minimal + Linux x64 integration + harness + `x86_64-pc-windows-msvc` | PR labeled `ci-test` |
| `windows` | minimal + `x86_64-pc-windows-msvc` build, unit and integration | PR labeled `ci-windows`, or an unlabeled PR touching a path-sensitive area (DD-224) |
| `macos` | minimal + both Darwin triples' build, unit and integration | PR labeled `ci-macos` |
| `full` | extended + `aarch64-unknown-linux-gnu`, `aarch64-pc-windows-msvc`, both Darwin triples | PR labeled `ci-full` or legacy `ci:full`, source-pinned manual dispatch, the nightly `schedule` run |

`ci-test` covers Linux and Windows product build/tests. Both hosted macOS
architectures run product tests only in `ci-macos`, `ci-full` and release validation;
the macOS Dylint cross-target pass runs in every mode. Routine events use
Linux x64 for fast feedback. Nothing runs the complete matrix before merge
unless the PR carries `ci-full`; see below.

### No native lanes on PRs or in the queue (DD-261)

`compute_ci_plan` clears every Windows and macOS lane flag for
`pull_request`, `merge_group` and ordinary `push` events (GEN-047,
forge-ci/ci.yml#799); only a release run that carries a `candidate_sha`
keeps them on a push.
Cross-target `soldr lint` is their compile proof; native suites run in the
nightly `schedule` run and in the release's exact-SHA full CI, which every
publication gate requires. The `ci-windows` and `ci-macos` labels and the
DD-224 path rules still resolve the `mode` output, but add no lane there. To
run the native suites before merge, dispatch `ci.yml` with the branch
head as `candidate_sha`. A nightly failure opens or updates the
`ci-nightly-failure` issue.

The label and path-rule text below describes mode resolution; on PRs and in
the queue it no longer selects native jobs.

### When to add native CI labels

**Default to no CI label (routine `minimal` CI) and avoid `ci-full` on casual
PRs.** `ci-full` is by far the most expensive PR label in this repository: every
push to a `ci-full` PR triggers **both** the complete 6-target `ci.yml` matrix
(~200+ runner-minutes across scarce `macos-15`, `macos-15-intel`,
`windows-11-arm`, `windows-2025`, and `ubuntu-24.04-arm` runners) **and** the
entire `installer-check.yml` workflow (~20+ additional jobs: 6 standalone builds,
6 native host installs, 3 distro containers, 4 NixOS QEMU VMs, and 4 harness
checks). A single follow-up fixup push on a `ci-full` PR pays that entire cost a
second time.

Follow this escalation ladder from cheapest to most expensive:

1. **No label (`minimal`, default):** Use for all casual and routine PRs —
   shared business logic, CLI flags, bug fixes, refactors, skills, docs, tests,
   and callers of unchanged platform APIs. Path-sensitive files automatically
   add Windows x64 via DD-224 without any label.
2. **`ci-windows` / `ci-macos` / `ci-test`:** Use the narrowest single-platform
   or integration label only when the diff changes that OS's native
   implementation (e.g., `platform/windows/` -> `ci-windows`,
   `platform/unix/` macOS-specific code -> `ci-macos`, Linux integration or
   harness tests -> `ci-test`).
3. **`ci-full` (last resort, only when absolutely necessary):** Reserve strictly
   for PRs that genuinely change all six targets, cross-target CI/packaging
   wiring, or the native installer/release pipeline — or when explicitly
   requested by the user. Nightly `schedule` CI and `auto-release.yml` already
   run full 6-target validation before every release, so individual feature or
   bug-fix PRs almost never need `ci-full`.

Inspect the diff, not the filename: native API/FFI handling, platform
adapters/selectors, changed OS branches and platform-specific runtime contracts
need only the affected native lanes. Shared orchestration, stream parsing,
TLS/proxy/protocol logic, Unix-only process changes, helper extraction and calls
to unchanged platform APIs must not carry `ci-full`. Moving an existing OS
branch unchanged into a helper is not a platform implementation change.

Before adding any native CI label, identify the changed platform implementation
and the specific native behavior the extra lanes validate in the PR body. An
incomplete local test run does not justify expanding coverage: routine remote CI
supplies that evidence. When `ci-full` is genuinely required, complete local
validation first so you pay for it once rather than across iterative pushes.

PR #1769's shared pump helper extraction is a negative example (it called
existing platform code and preserved OS branches, so it belonged on routine CI),
as are historical `ci-full` PRs touching only shared protocol/proxy/flag logic
(#2501, #2633, #2829, #3026) or Unix-only code (#2928). Changing termios,
ConPTY, native console handling or the OS contract itself is a positive example
for the corresponding single-OS label (`ci-windows` or `ci-macos`).
Release/candidate full validation is unchanged. The matrix script honors
explicit labels and classifies the diff for one case only: path-sensitive areas
get the Windows lanes automatically (below). Every other selection is the
author's.

### Automatic Windows lanes for path-sensitive changes (DD-224)

On 2026-11-18 three Windows regressions merged through Linux-only PR CI and
the Linux-only merge queue, and each was first caught by a release's
exact-SHA full CI, which cost a release attempt (2.8.66 was abandoned; fix
#2831). They were #2737 (`resolvable_path` accepted only `/`-rooted words),
#2788 (`file_key` hashed raw path text), #2683 (an extensionless `gh` stub on
`PATH`) and #2827 (an assertion on POSIX execute bits). A label can only be
chosen when the PR is created, and nobody chose `ci-windows` for any of them.

So on `pull_request` (#2844) the `static` job lists the PR's changed files
(`git diff --name-only base...head`, fetching a fork's base from this
repository) and `ci/ci_matrix.py` asks `ci/windows_sensitive.py` whether any
of them needs Windows:

- **Path list.** `WINDOWS_SENSITIVE_PATHS` is the single list: the
  `block_bad_cmd*` guards, hook dispatch (`clud_hooks*`, `clud_hook_roots*`,
  `hook_payload_guard.rs`), `rm_guard.rs`/`rm_tool*`, `home.rs`,
  `path_norm.rs`, `safe_mktemp*`, `fs_private.rs`, `shim_*`, `multicall.rs`,
  `alias_link.rs`, and every crate's `src/platform/`. A test fails if a
  pattern stops matching a tracked file.
- **Content check.** A changed `tests/**/*.py` file that both makes a file
  executable (`chmod` with an execute bit) and edits `PATH`, or that tests
  execute bits (`st_mode & 0o111`, `stat.S_IX*`, `os.X_OK`), also selects
  Windows. This is a lane trigger, not a lint: about fourteen existing tests
  match, many correctly (Windows-skipped or `.cmd` shims), so a lint would
  need a guard-aware parser or an allowlist, while the Windows suite is the
  ground truth. A portable test fakes the tool's call boundary in-process
  instead of putting a script on `PATH` (#2831's `stub_gh`).

A match turns `minimal` into `windows`, exactly the lanes `ci-windows` adds,
and `ci-macos` into `full` (the only mode with both native sets).
`ci-test`/`ci-full`/`ci-windows` already include Windows. Each reason is a
`::notice` annotation on the `CI mode` job and the `auto_windows` output.
Because the result is the ordinary `mode` output, `CI OK`'s workflow-plan
gate requires the Windows jobs exactly as it does for the label.

The merge queue and `main` pushes never classify files and stay `minimal`:
the PR run on the head SHA already required Windows. A queue group that
merges a stale PR onto a newer `main` is the remaining gap, covered by the
nightly run and release validation as before. Routine PRs pay one `git diff`
in the `static` job. Over the 400 commits before this change about a quarter
touched a listed area, mostly `block_bad_cmd*`; each such PR adds one Linux
cross-build of the Windows target and the two Windows suites.

### What protects `main` today

Since 2026-10-24 (#2048, #2125) the repository lives at `talos-hq/clud`,
where `main` has a merge queue (ruleset 25798020, squash, `ALLGREEN`, up to
5 entries per group) and branch protection requires `CI OK`. Repository
admins can bypass the queue. So:

- PR CI tests the PR head SHA; the queue then tests the merged tree in a
  `merge_group` run before it lands.
- Every mode requires the routine Linux x64 lanes on the head SHA before
  `CI OK` is green (#1652). Neither PR nor queue runs carry a Windows or macOS
  lane ([DD-261](#no-native-lanes-on-prs-or-in-the-queue-dd-261)).
- A PR's superseded run (opened and labeled events firing together,
  #2273) is cancelled by the ref's concurrency group. `CI OK` keeps
  `always()`, because a skipped required check counts as success. When a
  need was cancelled and a newer run of the workflow exists on the same head
  SHA, `CI OK` passes without verifying, so no stale failure blocks the
  replacement run's verdict at `enqueuePullRequest`. A hand-cancelled run
  with no replacement, or a failed, skipped or missing lane, fails the gate.
- A `merge_group` run selects the `minimal` tier, the same lanes as a `main`
  push (#2125). Full native coverage stays on the nightly run, `ci-full`
  labels and release validation; a full queue tier would make every merge
  wait on all six targets.
- The `push` run on `main` still runs `minimal` and still saves the caches
  PRs read.
  Its concurrency group is fixed (`main-push`, never cancelled): one run is
  active and up to 100 pending pushes wait behind it (`queue: max`), so bumps
  retain their exact-SHA post-merge verification during bursts (#2764). Canceled
  or overflowed runs need their original push run rerun; nightly and
  SHA-pinned dispatch runs on `main` keep their own `run_id` groups.
  Its `Default-branch reuse` step passes `--queue-evidence`: when the merged
  tree differs from the PR head's (the queue merged a PR that was behind
  `main`), the green `merge_group` run on that exact commit proves it, so
  the push skips the lanes the queue just ran.
- A queue ref names its base commit (`gh-readonly-queue/main/pr-<N>-<sha>`),
  so when `main` moves GitHub starts a new run per queued PR that no
  concurrency group pairs with the old one. The `cancel-superseded` job
  (`ci/cancel_superseded.py`) cancels every older in-flight queue run for the
  same PR.
- A nightly `schedule` run (`41 6 * * *`, #1849) runs the `full` tier on
  `main`'s head, so a native-only regression surfaces within a day instead
  of waiting for an unrelated `ci-full` PR. It never skips or reuses a lane:
  reuse is computed only for main pushes, and the `Nightly runs skip nothing`
  step in `CI mode` fails if it is ever set on a schedule. The `nightly-report` job, the only one with
  `issues: write`, opens or comments on a `ci-nightly-failure` issue when
  `CI OK` is anything but `success` (cancelled counts as red), assigns that
  issue to the repository owner so a person is notified, and closes
  it on the next green night. Cost: about 200 runner-minutes per night.

#### `ci-windows` keeps the routine Linux lanes (#1652, decided)

`windows` mode runs every `minimal` lane on the same run, and `CI OK`
requires them through the shared verifier's source-derived workflow plan.
A green `CI OK` requires each selected lane to have passed on that head SHA
or carry a valid independently verified proof. Rejected options:

- Look up another run for the same SHA from `CI OK`. That adds a GitHub API
  dependency and ordering races: the other run may still be queued, skipped
  or cancelled. #1639 was this bug class (skipped/queued runs counted as
  passing), and `pr_merge_watch` stops at the first red `CI OK`, so a gate
  that fails "not yet" would abort the watch.
- Run only Linux build + the Rust unit shard. That saves ~3 runner-minutes
  (the two pytest shards) but leaves the Python suite and clippy unchecked,
  which a routine run would have caught.

Cost, measured on `main` minimal runs 36764898391 / 36770722764: the added
Linux lanes are ~9.7-9.9 runner-minutes (clippy 1.7, build 3.5-3.8, unit
shards 1.2-1.7 each) and ~6 minutes of wall-clock. They run beside the
Windows build/test, which is longer, so the label's feedback time does not
change. The #1310 goal of fast Windows iteration still holds; the label now
spends ~10 Linux minutes per push to keep `CI OK` honest.

#### Merge queue (#2048, decided)

Enabled on 2026-10-24 after the move to the `talos-hq` organization: GitHub
offers merge queues only on organization-owned repositories. The queue is
the only thing that tests the merged tree rather than the head SHA
([DD-132](../DESIGN_DECISIONS.md#dd-132-there-is-no-merge-queue-the-ci-windows-rationale-in-dd-088-is-corrected)).

For a GitHub PR, `clud tool run github/pr_merge.py -- <PR> --repo <OWNER/REPO>
--match-head-commit <full-head-SHA>` reads GitHub's merge queue for the actual base branch. It enqueues a queue-protected PR using the GitHub GraphQL
`enqueuePullRequest` mutation, which works even when repository auto-merge is
disabled; otherwise it invokes a normal squash merge. It checks the live head
against the required SHA and never uses admin bypass. A successful enqueue is
not a merge: follow it with `clud tool run github/pr_merge_watch.py -- <PR>
--repo <OWNER/REPO> --until merged` and verify the MERGED verdict. This mode
reports queue position and state changes, exits 13 for ejection, 14 for an
entry that remains UNMERGEABLE for two polls, and 4 on timeout. Without
`--until merged`, the watch retains its ordinary check and merge-wait behavior.
On timeout or API failure,
inspect the PR and queue state before retrying the mutation (#2235).

#### Agent landing: workers end at enqueue, chaperones own the merge

This section owns the contract; `LAND_CONTRACT`, `launch-plan.md`, `CLAUDE.md`
and [DD-192](../DESIGN_DECISIONS.md#dd-192-workers-end-at-enqueue-and-a-chaperone-owns-the-merge)
(rationale and timing evidence) link here. It is a candidate fleet policy,
[GEN-033](https://github.com/forge-ci/ci.yml/blob/main/docs/agent-guide.md).

**Scope.** The chaperone handoff applies only where a merge queue is required
and the harness can run background agents. With no required queue, or without
background agents, the agent observes the PR until it merges, per repository
policy (a repository with no hosted required checks merges after the local
gate). One checkout per worker; parallelism comes from chaperones, not
worktrees. `/grind` runs a stricter form of this contract: one large-model
chaperone per PR, handed off at push, that fixes up itself in a bounded recycled
worktree pool instead of returning `NEEDS-FIXUP` to a worker; see
[grind.md](grind.md#integration-order-one-editor-one-integrator-n-chaperones)
and [DD-205](../DESIGN_DECISIONS.md#dd-205-grind-is-one-editor-one-integrator-and-n-chaperones).

- **Worker:** fix, test, lint, push. Apply the repository's native-coverage
  labels, if any, at creation with `gh pr create --label`, never later. Wait
  for PR checks, enqueue with `github/pr_merge.py --match-head-commit`, return
  the checkout to the clean default branch and report one line: PR, head SHA,
  `enqueued|pushed`. The worker may hand off at push or at enqueue.
- **Chaperone:** no checkout, no build, cheapest capable model. Handed a PR
  at push (or after a NEEDS-FIXUP push), it first waits for the PR's required
  checks (`pr_merge_watch.py --no-merge-wait`), then enqueues with
  `pr_merge.py --match-head-commit <head>` (or merges by repository policy
  where there is no queue). Handed an already-enqueued PR it skips that step.
  Then one deadline-bounded `pr_merge_watch.py --until merged` call (exit 0 merged, 13
  ejected, 14 unmergeable, 4 timeout). It self-serves once each: `gh run rerun
  --failed` for infra or flakes, a rerun of a stale aggregate from a superseded
  run, a re-enqueue after a batch-mate ejection. Code failures go back as
  `NEEDS-FIXUP <PR> <job> <first error line>`. Maximum 2 automatic retries and
  a 90 minute cap, then `STUCK <PR> <reason>`. Success reports `MERGED <PR> <sha>`.
- **Orchestrator:** counts work done only on `MERGED`. On `NEEDS-FIXUP` the
  worker checks the branch out again, fixes and pushes, then hands it back to a
  chaperone (which waits for checks and enqueues again); these queue ahead of new work and run as an ordinary worker once
  the checkout is free. On `STUCK` it reports what remains. Review may run in
  parallel on the PR diff.
- **Branch retirement (DD-230):** a chaperone has no checkout, so on `MERGED`
  the agent holding the checkout runs `"$CLUD_EXE" gc branches --retire`
  there: back to the default branch, fast-forwarded, the landed branch
  deleted locally and on `origin`. `pr_merge_watch.py` already deletes the
  `origin` head when the repository's `delete_branch_on_merge` is off and
  prints `RETIRE-LOCAL`. See
  [gc-and-registry.md](gc-and-registry.md#local-branches-clud-gc-branches-dd-230).

macOS ARM is part of full coverage. `soldr prepare --target aarch64-apple-darwin`
provisions the target-shaped Apple SDK on the Linux builder, so the old
`MACOS_SDK_URL` gate and native macOS fallback no longer exist. The macOS
runners only execute the resulting product bundle in test jobs; Dylint checks
macOS code from Linux by cross-target check, never on a macOS runner.

Two trigger-level notes:

- `pull_request` subscribes to both `labeled` and `unlabeled` so a changed
  selection reruns against the current PR SHA.
- Push coverage narrows from "every branch" to `main`. Branches with no open PR
  no longer get CI. That was a large share of the duplicated fan-out, but it is
  a behaviour change worth knowing about.

## Cross-compilation, per triple, honestly

GitHub-hosted Linux builders reclaim the unused preinstalled Android and .NET
SDK directories before provisioning cross toolchains. `ci/hosted_disk.py` uses
a fixed allowlist and verifies GitHub-hosted Linux context before changing
anything; the build composite also gates the step. Developer and self-hosted
runners are excluded. This preserves Soldr's free-space guard rather than
lowering its threshold after the full native matrix exhausted build volumes.
The [hosted Ubuntu image inventory](https://github.com/actions/runner-images/blob/main/images/ubuntu/Ubuntu2404-Readme.md)
documents the preinstalled SDK layout.

The workspace's cross-compile surface is small. Two crates compile native code
(`Cargo.lock`): `ring` and `blake3` (both `cc`, routine to cross).
`crates/clud-bin/build.rs` is pure Rust (`protox` + `prost-build`, no `protoc`
binary), so it is not a factor. `whisper-rs-sys` (`bindgen` + a full CMake
project) used to be the third and by far the most cross-compile-hostile —
but `whisper-rs` was removed entirely (voice transcription is stubbed; see
`crates/clud-bin/src/voice/README.md`) after its vendored CMake build
repeatedly broke Windows host builds.

| Triple | Strategy | Notes |
| --- | --- | --- |
| `x86_64-unknown-linux-gnu` | **native** | the build host; also the clippy/dylint host |
| `aarch64-pc-windows-msvc` | **`soldr build`** | `soldr prepare` provisions the catalogued ARM64 MSVC CRT/SDK and the clang shim that `ring` requires. |
| `x86_64-pc-windows-msvc` | **`soldr build`** | The blessed soldr path provisions the MSVC CRT/SDK and LLVM toolchain. |
| `aarch64-apple-darwin`, `x86_64-apple-darwin` | **`soldr build` + target-shaped Apple SDK** | `soldr prepare` fetches the matching SDK and exports `SDKROOT`; there is no repo secret/variable and no native-builder fallback. |
| `aarch64-unknown-linux-gnu` | **`cargo-zigbuild`** | cleanest cross. |

### Invariant: soldr owns Apple and Windows-MSVC cross builds

**No workflow, build helper or release script may install or invoke a cross
compiler directly for a `*-apple-darwin` or `*-pc-windows-msvc` target.** That
means no `cargo xwin`, no `cargo-xwin`, no `cargo zigbuild` / `cargo-zigbuild`,
no `maturin --zig`, no `zig cc`, no `cross`, no `osxcross`, and no hand-rolled
install of any of them. `soldr prepare --target <triple>` provisions the
toolchain and `soldr build --target <triple>` links against it. Nothing else.

**Zig stays correct for Linux.** `aarch64-unknown-linux-gnu` crosses through
`cargo-zigbuild`, and the manylinux wheel links through `maturin --zig`. The
rule is target-aware, not a blanket ban — a rule that broke the Linux lanes
would be reverted within a day.

`cargo xwin` and `cargo zigbuild --target *-apple-darwin` remain *technically*
reachable, and soldr's own `docs/CROSS_COMPILE.md` documents them as legacy
passthroughs. That is the whole reason this is written down: the fast path and
the slow path are one word apart in a YAML file.

Three things enforce it, because no one of them is sufficient:

| Guard | Catches | Blind to |
| --- | --- | --- |
| `ci/banned_cross_tools.py` (runs in `bash lint` and CI's `Lint` job) | a literal command in YAML, Python, shell, PowerShell, TOML, Rust or a Dockerfile — including the argv-list form `["cargo", "xwin", ...]` and multi-line install steps | a *conditional* tool at a target held in a variable |
| `ci/xbuild.py::cargo_argv` raises on `zigbuild` + an Apple/MSVC triple | the dispatch itself, whatever the target's provenance | a caller that bypasses `cargo_argv` |
| `tests/test_ci_matrix.py` | every matrix triple's `strategy`, and the argv `cargo_argv` actually returns for it | a command path outside the matrix |

The linter's failure names the file, line, rejected tool, the target family, and
the `soldr build --target ...` replacement — a reader who has never seen this
rule should not have to go looking.

##### Two rule classes (#714)

The linter's original form required a **literal** Apple/MSVC triple on the same
line as the tool. That is right for Zig and wrong for everything else, so the
table is split:

- **Unconditional** — `cargo xwin`, the bare `xwin` CLI, `XWIN_*` /
  `CARGO_XWIN_*` env vars, `osxcross`, `cross` (build/test/run/check/rustc/
  bench/clippy), `Cross.toml`. These name an MSVC- or Apple-only toolchain by
  construction, so there is no target that makes them legal here.
  `cargo xwin build --target $TARGET` and `cargo xwin build --release` both
  fail, where before neither did. This is also the throughput fix: `cargo xwin`
  re-downloads and splats the MSVC CRT/SDK on every cold cache.

  Two shapes worth knowing about, because getting them wrong is how this rule
  goes quietly useless in one direction and gets reverted in the other. The
  `xwin` CLI pattern does **not** require the subcommand to be adjacent to the
  binary — `xwin --accept-license splat --output ...` is the form xwin's own
  README uses, and an adjacency rule would be green in the fixtures and blind
  in production. Conversely `cross` **is** anchored at a command position
  (start of line, a shell/Dockerfile continuation, a YAML `run:`, or a quoted
  argv list), because it is an ordinary English word: unanchored, `name: cross
  build matrix` and `let msg = "cross build failed";` both fail the lint.
- **Conditional on a soldr-owned target** — `cargo zigbuild`, `maturin --zig`,
  `zig cc`. Correct for `*-unknown-linux-*`, rejected at Apple/MSVC.
- **Installs**, at any target, matched against the whole file rather than line
  by line so the GitHub Actions shape (`taiki-e/install-action` with
  `tool: cargo-xwin` two lines below) is caught. Also `cargo binstall`, `brew`,
  `apt`/`dnf`/`apk`/`choco`, `pip install ziglang`, `houseabsolute/actions-rust-cross`,
  `cross-rs/cross`, `tpoechtrager/osxcross`, and a `linker =` override under a
  `[target.<apple-or-msvc-triple>]` section of a Cargo config (quoted or
  unquoted key; `linker` need not be the section's first entry).

An install **suppresses the invocation rules across every line its match
spans**. `cargo install cargo-xwin` is an install, and is also — to the
invocation rules — a mention of `cargo xwin`; reporting both counts one mistake
twice and makes the fix look bigger than it is. Spanning matters: the
`taiki-e/install-action` shape puts `uses:` and `tool: cargo-xwin` on different
lines, so suppressing only the line the match *starts* on would leave the
`tool:` line to be reported a second time. For spanning to be safe the install
match must not reach past the end of its own YAML step, so the window stops at
the next `- ` sequence item: otherwise an install-action for an unrelated tool
searches forward into the *following* step for its `cargo-xwin`, and every
genuine violation in between is silenced on the way. With that bound, a
violation elsewhere in the file is still reported.

One further trap, since it took down the whole linter rather than one rule:
line splitting must use `split("\n")`, never `splitlines()`. `splitlines()`
also breaks on form feed, vertical tab, a lone CR and U+0085/U+2028, none of
which the comment scanner preserves — so a form feed inside a Rust comment (an
Emacs page break) made the original and stripped line lists differ in length,
and `bash lint` died with a `ValueError` traceback instead of printing a
finding.

**Scope.** `.github/`, `ci/`, `bench/`, `crates/`, `dylints/`,
`testbins/`, `tests/`, `.claude/hooks/`, plus the root entrypoints `build lint
test install install.sh install.ps1 publish` and `.cargo/config.toml` — 302
files as of this writing. `crates/` covers the product source and not just the
asset scripts under it: clud shells out to build commands, so a `cargo xwin` in
Rust is a real vector. `vendor/` stays out — third-party source we do not
author. It held `whisper-rs-sys`, whose `build.rs` legitimately reasoned about
zig's C++ runtime for the Linux lanes; that tree is gone, but the exclusion
stays so a future vendored dependency is not linted for invariants that are
ours. `.claude/hooks` rather than `.claude` because the
latter also holds `worktrees/`, an ignored second checkout.

**Escape hatch.** Comments are stripped so prose explaining the ban stays legal.
For `#` languages that is a split; Rust gets a real character scanner, because
every cheap regex is wrong somewhere that matters: Rust block comments **nest**,
a `//` inside a URL must survive (a link to `cargo-xwin` is a real reference and
should be reported), and a stripper with no string awareness turns `let open =
"/*";` … `let close = "*/";` into a one-line bypass for everything between them.
It also understands char literals (`let q = '"';` must not flip its phase, while
`&'a str` is a lifetime, not a delimiter) and **raw strings** — `r"\\?\"` has no
escapes, so a scanner honouring that backslash reads past the closing quote and
treats the rest of the file as string, hiding every violation after it. Five
such literals live under `hook_health/`, and they desynced the scanner for two
review rounds without any fixture noticing; the invariant is now asserted over
every Rust file the linter walks, not just over fixtures. The scanner blanks
comment characters in place, so offsets and line numbers are unchanged by
construction. A module docstring is prose no stripper sees, so a
line carrying `cross-lint: allow` is skipped outright — read from the *original*
line, so a trailing `// cross-lint: allow` in Rust is not itself blanked before
it can be seen. It is
verbose on purpose: `rg 'cross-lint: allow'` lists every escape in the tree
(there are two, both in `tests/test_ci_matrix.py`, where the tool names *are*
the assertion's data). The marker is **strictly line-scoped**, including inside
a multi-line docstring — it must sit on the same line as the tool name, not on
the docstring's closing line.

#### Timing evidence

The blessed path is the one that has run in CI since the matrix moved to
`strategy = soldr`, and the superseded direct-wrapper path is no longer
reachable — deliberately, since making it reachable is the thing this section
forbids. So there is no honest A/B measurement to record here, and a synthetic
one would mean re-introducing the very command path the lint rejects. What can
be said from the workflow runs: the crossed Apple lanes complete in ~5 minutes
and the MSVC lane in ~20–26, all on `ubuntu-24.04`, with native runners doing
no compilation at all. Anyone wanting a genuine comparison should take it from
soldr's own benchmarks rather than from a temporary regression here.

### macOS: SDK provisioning

Linking a darwin binary needs a real macOS SDK for the system frameworks
`cpal`/`rodio`/`arboard` pull in. soldr's blessed Apple-target path resolves the
target-shaped SDK from its toolchain catalogue: the setup composite runs `soldr
prepare --target <apple-triple>` and exports `SDKROOT` plus the target-scoped
compiler and linker settings to later steps.

`ci/xbuild.py` adds nothing for darwin (#648): it used to forward `SDKROOT` as
`CMAKE_OSX_SYSROOT` and turn off ggml's BLAS/Metal backends for whisper.cpp,
which left with whisper-rs (#1207). `build` runs as `soldr build --target`, and
clippy, test harnesses and doc tests run as setup-soldr's target hook `soldr cargo
<verb> --target`. Both Darwin triples build on `ubuntu-24.04`; the native macOS
runners only download and execute the bundles. The Linux-only Dylint job is
separate.

## Cache model

The old design's caches were fragmented by *job type*; the new one is fragmented
only by *target triple*, which is the minimum possible:

- `setup-soldr` with `cache-key-suffix: build-<triple>`. Six namespaces total,
  down from twelve, and each is now written by exactly one job per run rather
  than raced by three.
- The native lane runs `soldr-cook` with flags matching the requested profile.
  Cross lanes skip the cook because setup happens before their target SDK is
  prepared; a host cook cannot be reused by a foreign target. Their per-triple
  build caches still persist the real target artifacts.
- All six build jobs run the same runner image (`ubuntu-24.04`), so host-side
  artifacts — proc-macro crates, build scripts, `protox`/`prost-build` — have
  identical fingerprints across targets. They are still stored per-triple, but
  they compile against a warm toolchain and identical glibc.
- The venv cache key drops its `runs-on` component for build jobs (one OS) and
  keeps it for exec jobs (six OSes).
- Full runs refresh every triple's cache; ordinary `main` pushes refresh only
  Linux x64. PR jobs restore compatible entries via `restore-keys`.

## Bundles: what crosses the wire

`build` uploads one artifact per triple, `bundle-<triple>`:

```
bundle/
  manifest.json         # triple, profile, git sha, test-binary list
  bin/                  # clud, clud-ctrlc-probe, mock-agent, probe-*, scan_zombies
                        # (`clud-cmd-scan`, `clud-shim` are argv[0] aliases of
                        # `clud`, linked on the exec side by ci/aliases.py)
  tests/                # every `cargo test --no-run` harness binary
  dist/                 # the dev wheel (test_trampoline.py needs it)
```

`tests/` is populated from `cargo test --workspace --no-run --message-format=json`,
filtering `reason == "compiler-artifact"` entries that carry an `executable`.

The exec job reconstructs the layout the test code expects rather than requiring
the test code to learn a new one:

- `CLUD_TEST_BINARY`, `CLUD_TEST_BLOCK_BAD_CMD_BINARY`,
  `CLUD_TEST_MOCK_AGENT_BINARY` → `bundle/bin/*`. Every Python test honours
  these first (`tests/test_hello.py:58-60`, `tests/integration/conftest.py:181-200`,
  `tests/test_hook_stdin.py:36-48`), so no `cargo` fallback fires.
- `CARGO_TARGET_DIR` → a synthesized `bundle/target/debug/` containing the
  binaries. `crates/clud-bin/tests/integration/common/mod.rs:33` reads `CARGO_TARGET_DIR` at
  *runtime*, so `mock_agent_path()` resolves for `pty_pump.rs` (13 tests),
  `pty_behavior.rs` (6) and `orphan_reap.rs` (1) with **no source change**, and
  the zombie-scan autouse fixture (`tests/integration/conftest.py:326-355`) stops
  silently degrading to a no-op.

### The one required source change

`env!("CARGO_BIN_EXE_*")` bakes the **builder's absolute path** into the test
binary at compile time, with no runtime override. That breaks 13 tests when the
binary is executed on a different machine:

- `crates/clud-bin/tests/integration/diagnostics/symbols.rs:35` (4 tests)
- `crates/clud-bin/tests/integration/diagnostics/telemetry_endpoint.rs:33` (4 tests)
- `crates/clud-bin/tests/integration/signals/platform/unix/ctrlc_signal_kinds.rs:15` (4 tests, unix)
- `crates/clud-bin/tests/integration/signals/platform/windows/ctrlc_windows_events.rs:28` (1 test, windows)

Fix: a shared `common::bin_path("clud")` helper that prefers a runtime
`CLUD_TEST_BIN_DIR` env var and falls back to the `env!` constant, so local
`cargo test` is unchanged. This is the only production/test source edit the
redesign requires; everything else is CI plumbing.

## Self-hosted Linux x64 CI pool

`Lint`, `dylint-crates`, all six Linux-hosted build jobs (Linux x64 plus the five
cross-target builds), and the Linux x64 integration/harness test suites run on
the forge-ci Dell pool when the repository variable `FORGE_POOL_LABELS` is set to
`["self-hosted","forge-pool"]`. Jobs that start right away ask Signal for a leased
runner. Signal declines every pull request, and a declined lease queues on the
shared pool labels rather than on a hosted runner. A lease is one runner and
expires after about two minutes, so integration, harness and the release wheel
matrix always use the shared labels. On the Dell pool, `Build linux-x64` runs the full unsharded
Linux x64 unit suite inline (`run-unit-tests: true`, staging `bundle/` locally
via `ci.bundle stage`) and skips `test-linux-x64-unit`, eliminating the bundle
pack/upload and four-way shard download/unpack roundtrip over WAN. Outside
`extended`/`full` mode (where integration and harness tests still consume the
uploaded bundle), Dell `Build linux-x64` skips packing and uploading the bundle
entirely. Fork runs, fork PRs, `pull_request_target`, and release candidate
calls use hosted runners (where `test-linux-x64-unit` keeps its four parallel
hosted shards). Unset `FORGE_POOL_LABELS` or set
`CLUD_LINUX_X64_POOL_MODE=hosted` to use hosted runners.

The native non-x64-Linux test jobs, tag publication, and CI control jobs use
GitHub-hosted runners. An attested `Lint` is skipped and takes no runner. Merge groups can use Dylint proofs from a
GitHub-verified, allowlisted signer when the head and queue trees match and the
base-owned policy permits forwarding
([DD-227](../DESIGN_DECISIONS.md#dd-227-a-merge-queue-entry-may-inherit-its-pr-heads-attestations-behind-a-base-owned-switch-that-ships-off)).

The build retries compilation once with the compiler cache disabled if Soldr
disconnects on a Dell runner. The retry still uses Soldr's toolchain.
If the build still fails, Linux unit tests skip because they have no bundle.
The Dell Linux x64 build prefers long-window zstd for its test bundle when the
tool is available. It reduced a sample bundle from 174.2 MB to 135.9 MB. Linux
x64 test runners can unpack either encoding, while cross-target Dell builds and
hosted builders keep gzip so non-Linux test runners do not need `zstd`.
A main run that reuses the queue's unit-test results packs and uploads the
bundle only in extended or full CI, where integration and harness tests
still consume it. All modes compile the same inputs to warm the build cache.
When a Dell Linux x64 build misses its local Rust dependency archive,
setup-soldr tries the exact key in the other Talos slot on the same Dell
(`local-cook-peer` stays scoped to `x86_64-unknown-linux-gnu`).
The existing runner cache mount gives both slots access to this archive.
Soldr loads the peer copy into the build's own workspace. If the peer has no
usable archive, setup-soldr tries the Actions cache. Each slot keeps its own
compiler cache.
Dell CI builds a fresh Python environment from a repository-scoped
uv package cache under the persistent runner tool directory. A warm slot can
reuse the packages even though every job starts with a clean checkout.
On a cold slot, Linux builds can use a shared wheelhouse archive on the Dell's
existing assets mount. The repository ID, exported locked requirements and
Python platform identify the archive. One slot downloads and publishes a
verified archive. Other slots install from it offline and verify the wheel
hashes against the lock. Verified reads refresh the archive's age for the
existing assets collector. A cold slot rebuilds an invalid archive under the
publication lock. If the mirror is unavailable, the build uses regular uv sync.

### Artifact upload compression on self-hosted runners

`actions/upload-artifact` with `compression-level: 0` was originally adopted
for GitHub-hosted Azure runners, which sit on multi-Gbps Azure-to-Azure links
where single-threaded Node.js zlib compression costs more wall-clock time than
transferring raw bytes. Self-hosted Dell runners sit behind a shared ~30–35 Mbps
site WAN uplink, so uploading raw uncompressed binaries inside a
`compression-level: 0` zip turns every build job into a severe WAN bottleneck.

Rule for every build/test bundle and binary artifact uploaded from CI:

1. **Pre-compress before upload.** Never upload uncompressed binaries with
   `compression-level: 0`.
2. **Prefer `soldr archive` when `soldr` is installed** — it streams a staging
   directory through soldr's in-process multithreaded `tar` + `zstd` encoder
   across all available cores at near-theoretical speed (and extracts in-process
   without requiring external `tar`/`zstd` binaries):
   - Pack: `soldr archive --stage-dir <DIR> --output <FILE.tar.zst>`
   - Extract: `soldr archive --input <FILE.tar.zst> --extract-dir <DIR>`
   (`soldr archive` writes deterministic GNU tar headers at zstd level 19 and
   sets executable mode `0o755` on binaries while keeping `manifest.json` and
   `.pdb` at `0o644`.)
3. **Otherwise compress with `zstd` level 9** (e.g. `zstd -9 -T0` or
   `tar -cf - <DIR> | zstd -9 -T0 -o <FILE.tar.zst>`), when `soldr` is not
   present on the runner or when explicit level-9 / long-window tuning is
   needed.
4. **Keep `compression-level: 0` on `actions/upload-artifact` once
   pre-compressed.** That avoids wasting single-threaded Node.js CPU trying to
   re-compress an already-compressed `.zst` payload.

## Release profile containment

Installer acceptance on a PR runs only while it has the `ci-full` label
(legacy `ci:full` is equivalent); routine PR commits start no installer jobs.
Adding or removing the label re-evaluates the gate, and subsequent commits on
a labeled PR rerun it. The release workflow call remains independent of PR
labels. Labeled PR acceptance builds six direct `clud` candidates from the
exact PR head with `soldr` in the dev profile. `_build-target.yml` uploads one
binary and a provenance record for each target. `ci/installer_candidate.py` checks
source SHA, target format, size, and digest before assembling the six-asset
candidate catalog. Each native Windows, macOS, and Linux runner downloads its
own artifact, installs it, and reports the installed digest and fresh
name-based lookup. The always-run aggregate checks all six host records
against the uploaded binary provenance and fails on a skipped or missing
lane. A fixture-only Cargo feature supplies a local copy of the candidate
catalog and asset bytes through the normal parser and transaction verifier;
release and default builds omit that feature. The fixture includes the
published 2.8.13 wheel row to exercise older-version selection. Both PR and
release acceptance now exercise the native installer.

The PR gate also runs the exact uploaded x64 musl candidate in clean Arch,
Fedora, and Alpine containers. Arch uses fish as the user's default shell;
each distribution creates a fresh nonroot user and proves name-based lookup,
version, and digest. Pinned NixOS 25.05 VM fixtures run on native x64 and
ARM64 Ubuntu runners. They disable both the default stub ELF loader and
`nix-ld`, assert no conventional GNU loader or ELF interpreter, and prove a
fresh nonroot install plus rejection of the historical GNU-only release.
Both matrices are hard dependencies of the always-run aggregate. The ARM64
guest script completed in about 270 seconds on the hosted runner in the first
green run; the job allows 30 minutes including Nix setup and closure download.
The public prerelease and stable workflow calls run matching six-host, three
distribution, and two NixOS lanes from anonymous HTTPS URLs. The NixOS guests
fetch both catalog and binary inside the VM. A separate aggregate rejects a
missing host record, changed digest, failed matrix, or skipped lane. The PR
fixture remains local to the candidate workflow.

`auto-release.yml` snapshots the previous latest release and canonical Pages
digest, publishes final assets as a public prerelease, and attaches a
versioned candidate catalog. Its direct reusable workflow call tests public
candidate bytes before PyPI or stable promotion. Promotion checks unchanged
GitHub asset IDs, then Pages deployment and a second direct reusable call
test the canonical `latest-stable` path. If the post-promotion path fails,
the rollback job demotes the release and redeploys the previous pointer.
The release and both Pages workflows share a serialized queue; each release
rechecks public state before mutation.
Reusable installer jobs select release mode from the required `release_tag`
input. A called workflow inherits the tag push as `github.event_name`, so an
event-name check for `workflow_call` would skip every public lane. Explicit
always-run caller gates reject a skipped candidate or released matrix; the
released gate stays red even when rollback restores the previous pointer.
After the first native candidate and stable public gates passed, APE build,
publication, and acceptance jobs were retired. Existing release assets remain
available from their historical tags.

Native Linux downloads use two additional release-profile jobs, one for each
`*-unknown-linux-musl` architecture. Both build on x64 Ubuntu because soldr's
musl compiler bundles are x64-hosted. The ARM artifact is then downloaded and
executed on a native ARM Ubuntu runner before either publication path starts.
The jobs use `soldr prepare` and `soldr build`, and stage only a `clud` ELF in
`standalone/`. The existing six wheel jobs still produce all PyPI
wheels and the sdist. `installer/release_assets.py` extracts the four Windows
and macOS direct downloads from those wheels; it never relabels a GNU Linux
wheel executable as musl. `installer.verify_native_assets` checks the exact
six-file direct-download set before checksums and release upload. The musl
assets must have the expected ELF machine and no `PT_INTERP` or `DT_NEEDED`.
Release packaging strips embedded debug sections from a staged copy before
verifying and hashing the standalone ELF. The Cargo output retains its debug
data.

The static musl build artifacts use `standalone-musl-*`, outside the `wheels-*`
pattern consumed by PyPI. The release publisher downloads them from the same
candidate SHA as the wheel jobs. Host and NixOS installation checks must use
the uploaded bytes; see [installer Pages](installer-pages.md) for catalog
compatibility rules.

Requirement: nothing builds `--release` except the release pipeline.

- `_build-target.yml` takes `profile` (`dev` | `release`), defaulting to `dev`.
- `ci.yml` never passes `profile`, and has no input that could set it.
- `_build-target.yml` opens with a guard step that fails when
  `profile == 'release'` and `github.workflow != 'Auto Release'`. A reusable
  workflow sees the *calling* workflow's name, so this is enforceable in YAML
  and cannot be bypassed by a `workflow_dispatch` on the template.
- The 24 deleted leaf workflows each carried a `build-mode: [dev, release]`
  dispatch choice — six user-reachable paths to a release build outside the
  release pipeline. Deleting them closes that surface.
- `--zig --compatibility manylinux2014` (`ci/build_wheel.py:48-51`) stays on the
  release path only; CI dev wheels are plain `--profile dev`.

### Debug info goes to a sidecar, not into the wheel

PyPI caps a project's individual files at 100 MB. `[profile.release]` set
`debug = "line-tables-only"` with no `split-debuginfo`, and on ELF that DWARF is
embedded in the binary while Windows/macOS write it to a `.pdb` / `.dSYM` the
wheel never sees. That asymmetry made the manylinux wheel ~7x the others; it
crossed 100 MB at 2.7.2 and killed the PyPI upload for 2.7.2, 2.7.3 and 2.7.4.
Because `publish-pypi` failed, the dependent `publish-release` job was skipped,
so those tags produced no GitHub release either — the pipeline was silently
broken for three tags.

REL-009 (forge-ci/ci.yml#573, #2995) replaced the `.dwp` with a post-link
split. `[profile.release]` keeps `debug = "line-tables-only"`, sets
`split-debuginfo = "off"` (a `.dwp` duplicates DWARF the binary still carries,
soldr#3038) and no longer sets `strip = "debuginfo"`, which threw away exactly
what a sidecar must carry. `ci/symbols.py::split_wheel` then rewrites the final
wheel's `clud`: `objcopy --only-keep-debug` to `clud.debug`, `strip
--strip-unneeded`, `objcopy --add-gnu-debuglink=clud.debug`. The sidecar
keeps the static symbol table and the shipped ELF keeps its dynamic symbols.
ELF shims also use `--strip-unneeded`. The release checks reject static symbol tables and debug
sections and enforce a 20 MiB cap on the x86_64 Linux wheel before PyPI upload.
For that GNU target, `ci.xbuild.build_env` sets the release optimization level
to `s` for both binary and wheel builds to limit code size.

The Linux x64 rehearsal is `.venv/bin/python -m ci.release_payload`. It uses an
isolated archive of HEAD and the same size cap as the release plan. See the
[release retrospective](../knowledge/ci-attestations-and-stop-the-line.md#release-preflight).

After staging the dSYM and before signing, `llvm-strip -x` removes Mach-O
local symbols from both macOS scripts while retaining external symbols.
PE files keep CodeView references to their separate PDBs. Embedded COFF
symbols fail the release gate.

MSVC always writes `clud.pdb`. Apple gets `.dSYM` from
`CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO=packed` in `ci/xbuild.py::build_env`,
because a profile key cannot differ per target. `soldr prepare` still exports
`-Csplit-debuginfo=off` for Apple triples when dsymutil is missing on the cross
host, which outranks it, so those lanes may stage no `.dSYM`.

The sidecars are attached to the GitHub release, and the routing is the part to
not break:

- `ci/xbuild.py::collect_debuginfo` stages `clud-<triple>.debug` / `.pdb` /
  `.dSYM` under `dist-debuginfo/`, **never** `dist/`. `_build-target.yml`
  uploads `dist/*` as the `wheels-*` artifact and `publish-pypi` hands that to
  twine as `packages-dir`; a non-package file there fails the upload.
- It ships as its own `debuginfo-<triple>` artifact, which `wheels-*` cannot
  match. Only `publish-release` downloads that pattern.
- `publish-release` runs `python -m ci.symbols pack debuginfo --version <v>`,
  which turns each staged file into `clud-v<version>-<triple>-symbols.tar.zst`
  before the checksums step, so `SHA256SUMS` lists every sidecar. It fails the
  release when a target in `ci.symbols.REQUIRED_TARGETS` (both Linux GNU
  triples) staged nothing. A `.pdb` / `.dSYM` that exists is packed too.
- Beside each `.debug`, `ci/build_ids.py` stages a `clud-<triple>.build-id`
  fragment read from the shipped wheel's `clud`. `publish-release` folds them
  into a `BUILD-IDS.txt` asset before the checksums step, so `SHA256SUMS`
  covers it; `clud symbols install` pairs a report to a sidecar through it
  ([crash-reports.md](crash-reports.md#sidecar-pairing-by-published-build-id-1016))
  and installs `clud.debug` from the archive, falling back to the legacy
  `clud-<triple>.dwp` for releases before #2995. No PR workflow runs
  `publish-release`, so this path is exercised only by a release.

Only `clud` itself gets a sidecar. It is the sole binary that installs the
crash reporter, and the shims currently share its whole dep tree, so
publishing all five would put ~900 MB of near-duplicate DWARF on every release
page.

Maturin's binary binding includes every enabled Cargo `[[bin]]`. The wheel
packer removes `clud-ctrlc-probe` after packaging because it is a real-signal
test fixture, not a production command; CI bundles retain it for those tests.

### The manylinux glibc floor is `--compatibility`, not `--target`

The release branch of `ci/xbuild.py::cmd_wheel` owns this and is the only place
that should.

The platform tag selects the floor: `--compatibility manylinux2014` asks
maturin to audit for glibc 2.17. `--target` remains the ordinary Rust triple;
it must not carry a synthetic `.2.17` suffix. `soldr prepare` supplies the
matching catalogue GNU sysroot and linker to every Linux release lane, so no
zig toolchain or environment scrubbing is involved.

None of this is exercised by `ci.yml` — `_build-target.yml` refuses
`profile: release` outside Auto Release — so the release wheel path is only
ever proven by a real tag. Treat the release-wheel unit tests in
`tests/test_ci_xbuild.py` — `test_release_linux_wheel_builds_without_zig` and
`test_release_linux_wheel_env_sets_no_whisper_vars` — as the standing contract.

#### The static C++ runtime link is gone (#1207)

soldr's catalogue GNU toolchain pins *glibc* at 2.17 through its sysroot but
does not pin the *C++* runtime, so while whisper.cpp was in the graph the
release wheel appended `-static-libstdc++`/`-static-libgcc` to soldr's
exported `CARGO_ENCODED_RUSTFLAGS` and set `WHISPER_LINK_CXX_STATIC=1` — the
load-bearing half, because whisper-rs-sys emitted an explicit
`cargo:rustc-link-lib=dylib=stdc++` that a driver flag for the *implicit*
libstdc++ cannot override. whisper-rs was removed (and `vendor/` with it), and
`Cargo.lock`'s only native dependencies are now `ring` and `blake3`, both C.
Nothing links libstdc++, so the whole mechanism was inert and is deleted.

What remains dynamic is Rust's own unwinder importing `libgcc_s.so.1`, which
the manylinux_2_17 policy whitelists at the `GCC_3.x`/`GCC_4.2.0` symbol
versions Rust references. Nothing here is taken on faith, and nothing here is
provable by unit test either: the release wheel build audits itself
(`--compatibility manylinux2014`), so a green

```
python -m ci.xbuild wheel --target x86_64-unknown-linux-gnu --strategy soldr --profile release
```

is the gate — for #1207's removal of `-static-libgcc` and for any later change
to these flags. `_build-target.yml` refuses `profile: release` outside Auto
Release, so CI will not run it for you; run it before merging such a change.
If the audit ever rejects a too-new `libgcc_s` import, restore `-static-libgcc`
alone — never `WHISPER_LINK_CXX_STATIC`, which has no build script left to
talk to — and amend this subsection.

### Reproducing a wheel locally

The same driver builds a wheel on a developer machine (#1017):

```
python -m ci.xbuild wheel --target x86_64-unknown-linux-gnu --strategy soldr --profile release
```

Module form only: `python ci/xbuild.py` is rejected at entry, because running
the file by path shadows `ci/` with any `ci` distribution in site-packages.

CI persists the target toolchain env with `soldr prepare --target <t>
--github-env "$GITHUB_ENV"` in `setup-build`, a mechanism with no local
counterpart. So outside GitHub Actions, `ci/xbuild.py::prepare_toolchain_locally`
runs that same `soldr prepare` into a temporary file and applies every exported
variable in-process before dispatching, which every cargo/soldr/maturin child
then inherits. It is inert under `GITHUB_ACTIONS=true`, skippable with
`CLUD_XBUILD_SKIP_PREPARE=1`, and silently absent when no `soldr` is on PATH
or in the repo `.venv` —
in which case `cross_toolchain_preflight` names the missing cross compiler at
entry rather than letting `ring`'s build script discover it minutes later.
Wheel sizes are then checked by `python -m ci.check_wheel_size --dist-dir dist/`.

### No empty test harnesses (#1714)

`cargo test --workspace --no-run` builds one harness per target whose `test`
setting is on, and each harness statically links the whole workspace. zccache
never caches harness link products (zackees/zccache#1525), so an empty one
costs its full compile and link on every run and ships in every bundle. A
target with no `#[test]` in its module tree (the `clud` bin, the probe and
stub testbins, `clud-ctrlc-probe`) declares `test = false`;
`ci/banned_empty_harnesses.py` fails `bash lint` otherwise. Bins stay built
for `CARGO_BIN_EXE_*` and the bundle: `test = false` only drops the harness.

### Two harnesses in the `clud` package (#1726)

Removing the empty harnesses did not shorten the harness step: the cost was
the harnesses that link the whole workspace. The `clud` package now builds
two, its lib unit tests and one `integration` target
(`crates/clud-bin/tests/integration/main.rs`, one module per category), down
from eight (the lib, six category targets and `clud-kittyterm-paste`, whose
logic and tests moved into `clud::paste_image`). `ci/harness_budget.py`
fails `bash lint` on a third. `ci/run_bundle.py` keeps the old isolation: each
category of `integration` runs in its own process, selected by exact test
name (`ci/harness_plan.py`), and each `pty::` test in its own
pseudo-terminal. The remaining floor is the lib's unit-test harness, a full
compile of the 212K-line crate in test mode (about 40 s alone; type check and
borrow check are single-threaded).

When `cargo test --no-run` fails, `ci/xbuild.py` prints the rendered compiler
errors from its JSON output and the captured stderr, newline-terminated.

### Wheel script modes and the release-wheel smoke (#1545)

pip installs each `.data/scripts/*` entry with the Unix mode in its zip
`external_attr`; 2.8.14 and 2.8.20 shipped them 0644 (#1544). Three guards:

- **One writer.** `ci/wheel_rewrite.py` (`rewrite_wheel` / `write_wheel`) is
  the only code in `ci/` that writes a zip. Kept entries reuse their original
  ZipInfo; added entries state a mode (`.data/scripts/*` defaults to 0755);
  RECORD is regenerated once. prune, the release ELF strip, the windows-gnu
  repair, the Kitty bundle and the webterm companion all go through it.
  `ci/banned_wheel_writes.py` fails `bash lint` on `extractall(` or a
  write-mode `ZipFile` anywhere else in `ci/`.
- **Static gate.** `python -m ci.check_wheel_modes --dist-dir dist/` (stdlib
  only, copyable to other maturin repos) fails a non-Windows wheel whose
  scripts are not executable regular files. `_build-target.yml` runs it after
  "Check wheel size" for bundle and release builds; `xbuild wheel` runs it too.
- **Release install smoke.** `auto-release.yml`'s `wheel-smoke` job calls
  `_run-tests.yml` with `suite: wheel-smoke` on each native Linux/macOS exec
  runner (`ci_matrix.wheel_smoke_matrix`). `ci/wheel_smoke.py` pip-installs
  the exact release wheel into a fresh venv and runs
  `verify_installed_scripts` (exec bits via `os.access`, `clud --version`, hook
  smokes). Both publish jobs `need` it.

### Authenticode signing of Windows release wheels

Release builds of the two `*-pc-windows-msvc` triples are Authenticode-signed
through Azure Artifact Signing (talos-hq org secrets `AZURE_*`, OIDC via
`azure/login`, no client secret). `_build-target.yml` runs
`python -m ci.sign_windows_release sign --dist-dir dist/` right after
"Build wheel" when `auto-release.yml` passes `sign-windows: true`: a pinned
jsign jar signs every PE in the wheel that has no signature yet (`clud.exe`,
`clud-webterm.exe`, the bundled Kitty terminal binaries), keeps
vendor-signed ones (Microsoft `conpty.dll`, `OpenConsole.exe`), and the wheel
is rewritten through `ci/wheel_rewrite.py`. PyPI, the standalone `.exe`
assets (extracted from these wheels) and `SHA256SUMS` therefore all carry
signed bytes. A structural post-check fails the step on any unsigned PE.
`windows-signature-smoke` then requires `Get-AuthenticodeSignature` = `Valid`
for every PE on native Windows x64/ARM64 and runs `clud.exe --version`; both
publish jobs `need` it. Azure trusts the OIDC subject only for
`refs/heads/main` and tags, so a release can be a tag push, an exact-tag dispatch,
or an explicitly validated recovery dispatch from `main`.

### Developer ID signing and notarization of macOS release wheels

Release builds of the two `*-apple-darwin` triples are signed with the team's
Developer ID Application certificate (hardened runtime, secure timestamp) and
notarized by Apple, so Macs that only run notarized software accept them
([DD-214](../DESIGN_DECISIONS.md#dd-214-macos-release-binaries-are-signed-and-notarized-on-linux-with-rcodesign),
[DD-220](../DESIGN_DECISIONS.md#dd-220-macos-notarization-uses-notarytool-with-an-apple-id-on-a-macos-runner)).
Three jobs in `auto-release.yml` run one leg per macOS wheel:

1. **`sign-macos`** (`ubuntu-24.04`, after `build`) runs
   `python -m ci.sign_macos_release sign --dist-dir dist`. A SHA-256-pinned
   rcodesign re-signs every Mach-O in the wheel (`clud`, `clud-webterm`). The
   job rewrites the wheel through `ci/wheel_rewrite.py`, checks the signature
   structure, and re-uploads it under the **same artifact name**
   (`overwrite: true`). This is the only job that writes the published macOS bytes.
2. **`notarize-macos`** (`macos-15`, after `sign-macos`) runs
   `python -m ci.sign_macos_release notarize --dist-dir dist`. It re-checks
   the signature structure and `ditto`-zips the signed Mach-O files, because
   Apple refuses a bare Mach-O. It submits them with `xcrun notarytool submit
   --apple-id --password --team-id --wait --output-format json` and fails
   unless the status is `Accepted`, printing `notarytool log <id>` otherwise.
   The submission IDs go to the job summary. The job uploads nothing:
   notarization records the signatures' code-directory hashes, so the bytes
   signed on Linux are the bytes that ship. A bare executable cannot be
   stapled, so Gatekeeper looks its ticket up online; step 4 builds the
   containers that carry a stapled ticket.
3. **`macos-signature-smoke`** (native `macos-15` arm64 and `macos-15-intel`
   x86_64, after `notarize-macos`) requires, for every Mach-O:
   - `codesign --verify --strict`;
   - the Developer ID authority, the `runtime` flag and a timestamp;
   - `spctl --assess --type install` reporting `Notarized Developer ID`
     (an online ticket lookup).

   It then runs `clud --version`.
4. **`package-macos`** (`macos-15`, after `notarize-macos`; #2863) runs
   `python -m ci.macos_package build`. It `lipo`s the two notarized thin
   `clud` executables into `clud-<v>-universal-apple-darwin` and proves each
   slice is byte-identical to its wheel executable, then signs the universal
   file as one (identifier `clud`, hardened runtime): `lipo`'s per-slice
   signatures run standalone but fail `codesign --verify` as nested code in
   the app. The app's notarization covers that file. It assembles `Install clud.app` with that
   universal binary as `Contents/MacOS/clud` and, unchanged, as
   `Contents/Helpers/clud` (the copy that gets installed: the bundle
   signature binds the main executable to the app), signs it from a throwaway
   keychain (`codesign --options runtime --timestamp`), notarizes and
   staples it, puts it with `READ ME if blocked.txt` on
   `clud-<v>-macos.dmg` (`hdiutil`, UDZO), then signs, notarizes and staples
   the image. It uploads both as the `macos-installer` artifact.
5. **`macos-installer-gate`** (native `macos-15` and `macos-15-intel`, no
   secrets) runs `python -m ci.macos_package gate`: it quarantines the files
   as a browser download would and points Gatekeeper's ticket service
   (`api.apple-cloudkit.com`) at localhost. The bare universal binary must
   **not** assess as notarized there (a negative control that proves the
   block, and the reason the bare binary alone is not the macOS download);
   the stapled image (`spctl --type open`) and app (`--type execute`) must.
   The mounted app's `clud` then prints a read-only `--installer-plan-json`,
   installs itself with `--installer --install-current --yes`, and resolves
   by name in a fresh zsh login shell.

`wheel-smoke`, both publish jobs and `installer.release_assets` read the
signed artifact. PyPI, the Windows standalone assets, `SHA256SUMS`, the Pages
catalog and the Homebrew formula therefore all carry signed bytes; the macOS
standalone assets are the `macos-installer` artifact. Both publish jobs
`need` all five jobs, and release recovery requires each job's original
proof. The Pages catalog still resolves macOS to the per-architecture wheels:
installed clud versions reject any catalog row they cannot name, and they
name only thin `<arch>-apple-darwin` binaries
([DD-231](../DESIGN_DECISIONS.md#dd-231-macos-ships-one-universal-binary-inside-a-stapled-disk-image-and-the-catalog-keeps-the-wheels)).

Credentials live only in the talos-hq/clud `release-signing` environment.
Only `sign-macos`, `notarize-macos`, `macos-signature-smoke` and
`package-macos` declare it, so the Rust build job never sees the
credentials:

| Secret | Value | Used by |
| --- | --- | --- |
| `MACOS_SIGNING_CERT` | base64 of the Developer ID Application `.p12` (key + cert) | sign, package |
| `MACOS_SIGNING_CERT_PASSWORD` | the `.p12` password | sign, package |
| `MACOS_SIGNING_IDENTITY` | the certificate common name, `Developer ID Application: <name> (<TEAMID>)` | sign, notarize, smoke, package |
| `APPLE_NOTARY_USER` | the Apple ID email | notarize, package |
| `APPLE_NOTARY_PASSWORD` | an app-specific password for that Apple ID (appleid.apple.com) | notarize, package |
| `APPLE_TEAM_ID` | the Developer team ID; must equal `<TEAMID>` in the identity | notarize, package |

A missing secret fails its job with one error naming every absent secret. That
blocks both publish jobs; there is no unsigned or unnotarized fallback.

**Proving the chain without a release.** Dispatch the workflow from any ref
with `notarize_only`:

```bash
gh workflow run auto-release.yml --ref <branch> -f notarize_only=true
```

`preflight` skips its tag and published-release checks, and `full-ci-gate`
is skipped. `release-matrix` emits only the macOS wheels
(`ci_matrix --release --macos-only`). The run then executes `build`,
`sign-macos`, `notarize-macos`, `macos-signature-smoke`, `package-macos`,
`macos-installer-gate` and `wheel-smoke`,
in its own concurrency group. Every snapshot, publish, promote,
Pages and rollback job is skipped; `tests/test_sign_macos_release.py`
checks each job's `if:`. It uses real secrets and Apple's notary service. A
dispatch from a branch can read them only while the `release-signing`
environment has no deployment-branch policy.

## Deduplicated checks

| Check | Before | After |
| --- | --- | --- |
| `ruff` | 6x | 1x (`lint`) |
| `cargo fmt --check` | 6x | 1x (`lint`) |
| `ci/banned_imports.py` | 6x | 1x (`lint`) |
| `ci/banned_cross_tools.py` | — (#637; new) | 1x (`lint`) |
| `cargo clippy --workspace --all-targets` | 6x native | 2x, both on Linux |
| dylint | 2x per PR (`push` + `pull_request` both fire) | 1 Linux job per PR: host + Windows/macOS cross-target passes |
| Rust doc-tests | 6x | 0x (retired; Clippy + Dylint only) |

`ci/lint.py` has `--static-only`, and the checks inside it are ordered
cheapest-first (Ruff, shellcheck and formatting through `soldr lint` → pyrighter → repo
guards) so the most common failure reds out in seconds. The hosted `lint` job
runs the last two before it installs a Rust toolchain. `bash lint` with no
flags runs the whole suite including host Dylint after Clippy.

**Clippy runs on two triples, not six.** It is worth stating why, because the
obvious intuition is wrong: clippy is *not* nearly free once the dependency
graph is warm. `cargo clippy` builds a **Check-mode** unit graph, emitting
`.rmeta` under a different unit hash than the `.rlib` that `cargo build` and
`cargo test --no-run` need. Cargo's unit mode is part of the fingerprint, so
there is no reuse in either direction and reordering the steps does not help —
clippy is a second full pass over all ~429 dependencies. Since the platform
gating in this workspace is by OS rather than architecture, `x86_64-unknown-linux-gnu`
plus `x86_64-pc-windows-msvc` type-check every `cfg(windows)` / `cfg(unix)`
branch. The other four triples would pay a full extra pass for no new coverage.

**Unified Rust Lint (`soldr lint --check --cross-dylint`) is required in every
mode.** The retired 4-shard `_dylint.yml` matrix, separate `lint-linux-x64` job,
and the per-target build Clippy passes are replaced by one `lint` job on
Signal-leased Dell runners (reserved by `pre-lint-gate`, falling back to `clud-linux-x64`). Soldr (>= 0.9.66)
runs rustfmt, Clippy, and Dylint in parallel across host and all six shipped
targets declared in `[workspace.metadata.soldr].targets`, sharing one embedded
`soldr-daemon` and zccache instance, followed by `dylints/*` formatting. The
crate tests run in the separate `dylint-crates` job.

**Doc-tests are retired.** CI lint policy is Clippy + Dylint only; no workflow
runs `cargo test --doc`.

## Template inventory

Deliberately small, to keep the ~60 lines of soldr/uv boilerplate that is
currently copy-pasted four times in exactly one place.

| File | Role |
| --- | --- |
| `.github/actions/setup-build/action.yml` | composite: python + uv + venv cache + `setup-soldr` + `uv sync`. Used only by build-side jobs. |
| `.github/actions/setup-exec/action.yml` | composite: python + uv + `uv sync --group test`, then **deletes** the Rust toolchain. Used by exec jobs. |
| `.github/workflows/_build-target.yml` | reusable: one triple → one bundle (+ optional wheel/sdist artifact). Called by `ci.yml` and `auto-release.yml`. |
| `.github/workflows/_run-tests.yml` | reusable: one triple × one suite → test execution. |
| `ci-attestations.yml` | standalone client-optional lint attestation policy (lanes `py-static` and `rust` -> `ci.yml:lint`). |
| `.github/workflows/ci.yml` | push/PR/queue CI; main-only verified version-tag and release handoff. |
| `.github/workflows/auto-release.yml` | tag push/tag-ref dispatch release entrypoint; sole caller allowed to pass `profile: release`. |
| `ci/auto_tag.py` | exact push-range version comparison, immutable annotation and idempotent release dispatch. |
| `ci/ci_matrix.py` | the triple table, shared by CI and the release matrix. |
| `ci/xbuild.py` | every cargo/maturin invocation + the per-strategy cross environment. |
| `ci/bundle.py`, `ci/run_bundle.py` | pack the bundle / execute it on the exec runner. |

Deleted: 24 `{linux,macos,windows}-{x86,arm}-{build,lint,unit-test,integration-test}.yml`,
plus `_lint.yml`, `_unit-test.yml`, `_integration-test.yml`, `_build.yml`,
`dylint.yml`.

### When a job hits the 20-minute ceiling

`_run-tests.yml` caps every exec job at 20 minutes, on the assumption that
pytest-timeout (`timeout = 90`, thread method, plus `faulthandler_timeout`)
names a hung test long before that. #1168 showed the gap: a wedged Windows
integration job was cancelled at the ceiling and GitHub kept **no log at all**
for the cancelled step, so neither the `-v` progress nor any stack dump
survived. Two things close it:

- `ci/run_bundle.py::run_streamed` runs pytest through running-process,
  echoes each line and tees it to `logs/pytest-<suite>.log`, flushed per
  line, with `PYTHONUNBUFFERED=1` on the child.
- `ci/pytest_progress.py` also flushes test start/finish records to
  `logs/pytest-<suite>-progress.jsonl`. An unmatched start identifies the test
  active when pytest exits before writing a summary or JUnit XML (#1178).
  The plugin reads `CLUD_PYTEST_PROGRESS_LOG` once at import, before
  `tests/conftest.py` scrubs `CLUD_*` from the environment test children
  inherit (#1625).
- The `Upload failure logs` step runs on `failure() || cancelled()`, so that
  file reaches the artifact even when the step log did not.

On the clud side, `CLUD_EXIT_TIMING_FILE` (set by the integration harness on
every launch, see `tests/integration/_daemon_helpers.py::run_clud`) records
`launch-stage` breadcrumbs (`backend_run`, `child_wait`, `child_teardown`,
`runtime_drop`, `cpu_banner_stop`, …) ahead of the `exit-stage` ones from #594, so a process the
harness had to kill names the stage it was in; implementation in
`crates/clud-bin/src/stage_trace.rs`.

### pytest temp retention (#1686)

`tmp_path_retention_policy = "failed"` in `pyproject.toml` removes a passing
test's `tmp_path` at once and a passing run's base temp at session end, so
harness worlds (repo, bare origin, Claude config) no longer pile up under
`$TMPDIR` (`~/.clud/tmp` inside a clud session) until the 72 h sweep.
`ci/pytest_tmp_retention.py`, loaded by `tests/conftest.py`, redoes that
removal with a handler that clears the read-only bit (pytest's own `rmtree`
ignores errors and leaves git object stores behind on Windows) and, on a
failed run, prints the kept base temp's path. An explicit `--basetemp` is
never removed. Covered by `tests/test_pytest_tmp_retention.py`.

### Two traps worth naming

**Never use bare `uv run` in a workflow step.** `pyproject.toml` sets
`build-backend = "soldr"`, so bare `uv run` (without `--no-project`,
`--no-sync`, or `--no-install-project`) syncs the *project*, which triggers a
full PEP 517 maturin build of the Rust binary before your command starts. On a
build job that is a wasted host-wheel build; on an exec job it hits the removed
toolchain and fails every test. Instead:

- Prefer `uv run --no-project --python 3.13 python ...` for standalone/stdlib
  CI scripts (such as `ci.cancel_superseded`, `ci.forge_env`, and the scheduled
  refresh bots). `--no-project` bypasses `pyproject.toml` completely, pins one
  deterministic Python version, and runs natively on `forge-quick` via
  allowlisted `astral-sh/setup-uv`.
- Use `uv run --no-sync` / `uv run --no-install-project` — or `$VENV_PY`
  exported by both composite actions after `uv sync --no-install-project` —
  when a step needs synced `.venv` dev/test dependencies (`pytest`, `ruff`,
  `maturin`). The repo's `lint` script (`lint:12-35`) follows this same
  pattern.

**Shadowing cargo on PATH is not enough on Windows.** Rust's
`Command::new("cargo")` goes through `CreateProcess`, which only appends
`.exe` — a `cargo.cmd` shim is skipped and the real `cargo.exe` found. Since the
test suite spawns cargo from Rust (`crates/clud-bin/tests/integration/common/mod.rs:78-116`),
`setup-exec` deletes the toolchain binaries outright and then installs failing
shims for the error message. Runner VMs are ephemeral, so this is safe.

## Expected effect

Per PR push, `core` tier:

| | Before | After |
| --- | --- | --- |
| Workflows triggered | 12 | 1 |
| Full workspace compiles | ~12–18 | 3 |
| Clippy passes | 6 | 2 |
| Cache namespaces | 12 | 3 (of 6) |
| macOS runner jobs | 4 cold builds | 2 exec only |
| Windows runner jobs | 4 cold builds | 2 exec only |
| Platform-independent lint runs | 18 | 3 |
| dylint runs | 2 | 1 Linux job (host + 2 cross-target passes) |

Critical path is `build-<triple>` → `test-<triple>` per lane, in parallel across
lanes, with `static` failing fast alongside. The Linux lane reports red/green
roughly 15 minutes before the slowest lane finishes, because no lane waits on
another.

### Known remaining costs

Not fixed here, recorded so they are not rediscovered:

- **Cross-lane cold starts.** The native lane can reuse `soldr-cook`, but cross
  lanes prepare their SDK after setup-soldr and deliberately skip a host-only
  cook. A miss in the per-triple target/build cache still means compiling the
  foreign dependency graph once.
- **The 10 GB per-repo Actions cache quota.** Six per-triple `target/` caches
  plus the dylint cache plus the venv caches plausibly exceed it, and eviction
  is silent — `restore-keys` simply miss and the job rebuilds cold.
  `CARGO_INCREMENTAL=0` (set in `_build-target.yml`) is the cheap mitigation
  already applied; splitting deps from workspace crates in the cache key, and
  sharing the host-side proc-macro/build-script units across all six triples,
  are the next steps.
- **The linux-x86 lane still round-trips through an artifact** even though its
  build and exec runners are the same class. Running its suites inline would
  save ~3–5 minutes at the cost of the uniform template and the structural
  "exec cannot compile" guarantee.
- **Bundle size.** Each harness statically links the whole workspace; per-OS
  filtering is applied in `ci/bundle.py`, but splitting the debug info out
  (as the release wheel does, `ci/symbols.py`) and excluding it from the
  bundle would cut substantially more.
