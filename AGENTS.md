# AGENTS.md

Canonical agent instructions for `talos-hq/clud` (`CLAUDE.md` imports `@AGENTS.md`, `GEN-044`).
**Keep this file thin (`<= 16 KiB` / `<= 300 lines`).** Per-directory `README.md` files, subsystem docs under [`docs/architecture/`](docs/ARCHITECTURE.md), and the OKF wiki under [`docs/knowledge/index.md`](docs/knowledge/index.md) own the deep detail.

CLI syntax: [`docs/cli-grammar.md`](docs/cli-grammar.md) (generated). Agent index: [`llms.txt`](llms.txt).

> [!IMPORTANT]
> **Do not add new GitHub Actions workflow files** (`.github/workflows/*.yml` or `*.yaml`) unless the user specifically requests them; extend the existing entrypoints instead.

## Essential Commands

```bash
bash build                    # Dev wheel (Rust binary + Python package)
bash lint                     # Basedpyright, repo guards, then `soldr lint` (Ruff, shellcheck, fmt, Clippy, Dylint) — MANDATORY after code edits
bash lint --host-only         # Skip cross-target Clippy for fast local iteration
bash test --host              # Tier 0: Rust lib tests, source guards + Python unit tests (runs no built binary/daemon)
bash test                     # Rust + Python unit tests
bash test --integration       # Adds integration tests with mock-agent
./push                        # PIPE-001 Stop-the-Line check, prooft lint attestation, push, open/reuse PR
```

- **Soldr wrapper:** All `cargo` / `rustc` / `rustfmt` calls MUST go through `soldr` (enforced by `.claude/hooks/check-soldr.py`). Install with `./install` (`.venv`) or `./install --global`.
- **Bounded agent validation:** Use `SOLDR_PORCELAIN=1 soldr cargo test ...` — prints one JSON line (`verdict`, `exit_code`, counts, `log_path`); open `log_path` only on non-zero `exit_code`. If stdout is not JSON, the installed `soldr` predates the mode, so read stdout normally.
- **Batch calls:** Run one `soldr lint` and one `SOLDR_PORCELAIN=1 soldr cargo test -p a -p b` with filters rather than separate per-crate calls. Lint never runs under Bosn (`bosn ci run` skips lint jobs).
- **Local CI replay (optional):** GitHub Actions (`CI OK`) is the CI of record. Optional `bosn ci run --workspace . --trigger pr --job JOB` requires `bosn 0.1.10 or newer`; replay each non-lint job at most once per change (never the bare plan). Never use `pkill` or `pgrep -f` against Bosn runs; cancel only your own run. See [`docs/architecture/ci.md#local-ci-budget`](docs/architecture/ci.md#local-ci-budget).

## Task-to-Doc Routing

| Working on | Read first |
| --- | --- |
| Exact CLI commands & flags (generated) | [`docs/cli-grammar.md`](docs/cli-grammar.md) · [`llms.txt`](llms.txt) |
| Subsystem architecture index | [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) |
| Durable traps, post-mortems & enforced checks (OKF) | [`docs/knowledge/index.md`](docs/knowledge/index.md) |
| Cross-cutting registries (subcommands, skills, tools, providers, selectors, settings) | [`docs/architecture/registries.md`](docs/architecture/registries.md) |
| ADR-style design decisions (`DD-001` … `DD-264`) | [`docs/DESIGN_DECISIONS.md`](docs/DESIGN_DECISIONS.md) |
| Which Rust file owns a subcommand/module | [`crates/clud-bin/src/README.md`](crates/clud-bin/src/README.md) |
| CI architecture, `ci-attestations.yml`, label selection, `DD-256` | [`docs/architecture/ci.md`](docs/architecture/ci.md) |
| Terminal / PTY path (load OS skill first: `terminal-pty-{linux,macos,windows}`) | [`docs/architecture/terminal-pty.md`](docs/architecture/terminal-pty.md) |
| `clud grind` execution contract & `/grind` DAG | [`docs/architecture/grind.md`](docs/architecture/grind.md) |
| Credentials & `mcp__lokr__secret_status` contract | [`docs/architecture/secret-catalog.md`](docs/architecture/secret-catalog.md) |
| OpenRouter / model provider selection | [`docs/architecture/provider-selection.md`](docs/architecture/provider-selection.md) |
| Process reaping & Job Object / orphan rules | [`docs/architecture/process-reaping.md`](docs/architecture/process-reaping.md) |
| Performance & idle-CPU benchmarks | [`bench/README.md`](bench/README.md) |
| Rust integration tests & `mock-agent` | [`crates/clud-bin/tests/README.md`](crates/clud-bin/tests/README.md) · [`testbins/mock-agent/README.md`](testbins/mock-agent/README.md) |

## Hard Universal Invariants

- **Process execution (`running-process` only):** Python's `subprocess` module and Rust's `std::process` APIs are banned everywhere (`ci/banned_imports.py`). Narrow test-only Rust exemptions live in `ci/banned_imports.py`.
- **Host-specific code (`platform/` only):** Never use `#[cfg(windows)]`, `cfg!(unix)`, `target_os`, `libc`, or `windows_sys` outside `src/platform/` (`enforce_platform_boundary` Dylint — zero baseline, zero exemptions; [`docs/architecture/platform-boundary.md`](docs/architecture/platform-boundary.md)).
- **Home directory (`home::user_home` only):** Never call `dirs::home_dir`, `std::env::home_dir`, or read `USERPROFILE` directly (`ci/banned_home_dir.py` + `ban_dirs_home_dir` Dylint, DD-161).
- **One multicall binary:** `clud` ships one executable dispatching on `argv[0]` (`clud-cmd-scan`, `clud-shim`, `python`, `pip`, `rm`, `gh`, …); never add a second shipped `[[bin]]` (`tests/test_build_wheel.py`, DD-121).
- **Interpreter name:** Write `python` everywhere — never the version-suffixed name (`ci/banned_python3.py`; mark external distro/package exceptions with `python-name-lint: allow`).
- **Complexity ratchet (`RUST-018` / `PY-004`):** Keep Rust functions under `too_many_lines` (100) and `cognitive_complexity` (25), and Python under Ruff `C901` (10). Existing waivers use `#[expect(..., reason = "...")]` or `# noqa: C901`; never add new waivers and delete fulfilled ones.
- **Rust JSON (typed records at the boundary):** Deserialize known schemas eagerly into Serde structs/enums, including in log readers and tests; keep opaque provider payloads at the wire boundary. `ci/banned_untyped_json.py` ratchets explicit `serde_json::from_{str,slice,reader,value}` decodes into `Value` by file and function under `bash lint` — remove migrated entries and never raise the budget for new code.
- **Python records and closed sets (zero baseline, DD-264):** Parse JSON and strings into frozen dataclasses, concrete `TypedDict`s or plain `Enum`s in a `parse_*` edge; `.github/scripts/lint_stringly.py` (its docstring lists the rules) and pyrighter fail on violations, with nothing baselined.
- **No hand-written polling loops:** Use session/background waits or bounded tools (`clud ci`, `bosn ci run --wait`, `pr_merge_watch`); `block_bad_cmd` refuses sleeping loops (DD-168, [`docs/architecture/hook-dispatch.md`](docs/architecture/hook-dispatch.md)).
- **Version-gated ratchets (`GEN-046`):** Tighten `ci/py_lint_baseline.json` and retire flags in `ci/feature_flags.json` via `ci/version_ratchet.py` on SemVer milestones; never defer milestones silently.
- **Atomic persistent state writes:** Daemon files route through `io_helpers::write_bytes_atomic` / `write_json_file`; Python state files use temp-file + `os.replace`. Integration test waits scale via `tests/_timeouts.py`.
- **Credentials (`--allow-secrets`):** Call `mcp__lokr__secret_status` before declaring a key missing; never expose secret values ([`docs/architecture/secret-catalog.md`](docs/architecture/secret-catalog.md)).
- **`grind` contract:** `clud grind` opens one interactive PTY session seeded with `/grind`; never add an external clud relaunch loop or headless fallback ([`docs/architecture/grind.md`](docs/architecture/grind.md)).
- **Rolling-latest `soldr`:** Never pin a numeric `soldr` version (`pyproject.toml`, workflows, `./install`; DD-120 / DD-173). `soldr` owns Apple, Windows-MSVC, and Linux-GNU cross builds (`ci/banned_cross_tools.py` bans `xwin`, `zigbuild`, `zig cc`, `cross`, `osxcross`).

## CI, Attestations & Landing Policy

- **Build once on Linux, execute on native runners** (no Rust toolchain on exec runners; only `auto-release.yml` builds `--release`; never use bare `uv run` in workflows — use `uv run --no-project --python 3.13 python` or `$VENV_PY`).
- **Pre-push Stop-the-Line (`PIPE-001`):** `./push` runs `ci/push_pipeline_guard.py` (`CB-1..CB-6`, fail-open on timeout; override with `--pipeline-fix`, `CLUD_ALLOW_RED_MAIN=1`, or `fix/ci-*` / `fix/release-*` / `fix/pipeline-*`), then attests `py-static` and per-target `rust` lint gates (`ci-attestations.yml`) so `ci.yml:lint` skips cleanly on same-repo PRs.
- **Routine CI by default (avoid `ci-full`):** Routine PRs and `main` merge-queue (`merge_group`) runs execute the `minimal` Linux x64 tier (#2048, #2125). They never build or test Windows or macOS, with any label or changed path (DD-261, GEN-047); native suites run nightly and in the release's exact-SHA full CI. Dispatch `ci.yml` with `candidate_sha` to test a native change before merge.
- **Proactive `ghd` flake-loop & Relaxed Merge Rules ([DD-256](docs/DESIGN_DECISIONS.md#dd-256-proactive-ghd-flake-loop-detection-and-relaxed-merge-rules-for-ci-unblocker-and-flake-sweep-fixes)):** On repeated slow-workflow failures, query `ghd`, fix the whole class in one sibling sweep, and fast-track under Relaxed Merge Rules (routine CI only, `--coderabbit-wait 0`, immediate queue/merge where permitted).
- **Merge queue submission:** Use `clud tool run github/pr_merge.py -- <PR> --repo <OWNER/REPO> --match-head-commit <full-head-SHA>` and `github/pr_merge_watch.py`. Pre-compress self-hosted artifacts with `zstd -9` (`soldr archive`) before `actions/upload-artifact` (`compression-level: 0`).

## Where to Put New Docs & Design Principles

1. **Tiered docs (never duplicate):** Per-directory `README.md` (local files/callers) → `docs/architecture/<topic>.md` (cross-directory subsystem, registered in [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)) → `docs/DESIGN_DECISIONS.md` (`DD-NNN` rationale) → `docs/knowledge/<note>.md` (durable traps, indexed by `ci-lint agent-docs --fix`).
2. **Fleet engineering principles:** Search before adding; file a research issue for conflicting implementations; separate behavior changes from refactors; extract before growing >200-line functions; fail fast with typed errors; respect platform/crate boundaries over generic DRY. See [`docs/architecture/registries.md`](docs/architecture/registries.md).
