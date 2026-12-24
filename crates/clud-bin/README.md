# clud-bin

Main Rust binary crate for the `clud` project. Builds the `clud` executable
(a fast CLI for running Claude Code and Codex in YOLO mode) plus small helper
binaries, and is distributed as a Python wheel via maturin with
`bindings = "bin"` — installing the wheel drops those native commands onto
`PATH`.

The crate also exposes a `clud` library target (`src/lib.rs`) so integration
tests can exercise internals directly.

Provider and harness identity is documented in
[`docs/architecture/provider-selection.md`](../../docs/architecture/provider-selection.md).
The launch-scoped `clud --unified` routing and credential boundary lives in
[`docs/architecture/unified-gateway.md`](../../docs/architecture/unified-gateway.md).

## Layout

- [`src/`](src/README.md) — binary entry point, library modules, platform code
- [`tests/`](tests/README.md) — integration tests (PTY behavior, etc.)
- [`assets/`](assets/README.md) — bundled non-code resources
- `Cargo.toml` — crate manifest (package `clud`, binary `clud`, library `clud`)

## Build

From the repo root:

```bash
bash build                       # dev wheel (Rust binary + Python package)
soldr cargo build -p clud-bin    # bare Rust binary only
```

All `cargo` / `rustc` / `rustfmt` invocations must go through
[`soldr`](https://github.com/zackees/soldr) — see the project `CLAUDE.md`.

## Test

```bash
bash test                        # Rust unit tests + Python unit tests
bash test --integration          # adds end-to-end tests with mock agents
soldr cargo test -p clud-bin     # crate-level Rust tests only
```

## Key deps

- `clap` (derive) — CLI argument parsing with passthrough for unknown flags
- `crossterm` / `vt100` / `vte` — terminal I/O and PTY stream parsing
- `running-process` terminal graphics capability metadata plus
  `icy_sixel` / `image` — conservative Sixel PTY header rendering
- `rusqlite` — bundled SQLite WAL store for tracked-entry, resurrect, and
  gh-broker caches (centralized via `sqlite_open`, RUST-036 / RUST-039, #3412)
- `kernal-api` (`fs`) — cross-platform advisory file lock serializing
  concurrent session-cap checks (issue #138)
- `windows` / `windows-core` — Win32 console drag-and-drop (`IDropTarget`)
  and related shell integration (issue #79)
- `cpal` + `rodio` (non-Linux) and `whisper-rs` (off on Windows ARM) —
  voice-mode capture and transcription (issue #13); Linux capture shells
  out to `arecord` to keep libasound off the hot path
- `ureq` + `sha2` + `dirs` — sync model auto-downloader with hash verify
- `ignore` — gitignore-aware repo walk for the large-file startup guard
  (issue #132)

## Distribution

Packaged as a Python wheel via maturin (`[tool.maturin] bindings = "bin"`,
`manifest-path = "crates/clud-bin/Cargo.toml"` in the root `pyproject.toml`).
The wheel installs exactly one executable, `clud`, onto the user's `PATH`
(`clud-cmd-scan`, `clud-shim`, `python`, `rm`, `gh`, ... are argv[0] aliases it
links at launch; see DD-121) — no Python runtime code ships beyond a thin
version shim and compatibility hook shims.

CI builds across 6 platforms: Linux x86 + ARM, Windows x86 + ARM, macOS
ARM + x86. The Windows ARM target stubs out `whisper-rs` because the
vendored C++ source does not compile on `aarch64-pc-windows-msvc`.
