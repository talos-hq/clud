# Crush harness

`clud --crush` (or `--harness crush`) launches [Charm's Crush](https://github.com/charmbracelet/crush).
Crush is a harness with its own providers. clud routes no model provider to it and
writes no Crush configuration. Code: `crates/clud-bin/src/crush_harness/`.

## Usage

```sh
clud --crush                      # interactive Crush, --yolo unless --safe
clud --crush -p "Fix the tests"   # crush run --yolo -- "Fix the tests"
clud --crush -c                   # crush --yolo --continue
clud --crush -- login             # native Crush subcommand, argv: crush --yolo login
```

First-time setup: run `clud --crush` interactively and pick a provider inside Crush.
Or pass a native Crush subcommand after `--`, such as `clud --crush -- login`. Crush
owns the credentials either way.

## Download

The pinned release archive is fetched lazily, and only when a real launch selects Crush.

- `--dry-run` never downloads and creates nothing under `~/.clud/harnesses`.
- The download needs no prompt. Selecting `--crush` is the consent. Only Crush skips the
  install prompt; other harnesses still ask.
- The archive is checked against its pinned SHA-256 and size before anything is published.
  A failed check publishes nothing.
- The managed copy lives at `~/.clud/harnesses/crush/<version>-<sha16>/`, for example
  `1.2.1-08ce8cb885c354d0/` on Linux x64. A later launch finds it with one file check and
  does not hash it again.
- Redirects may stay on the pinned release URL or go to GitHub's release asset CDN.
- On a host with no pinned archive, clud stops with an error that names
  `npm install -g @charmland/crush`.

The pins are in `crush_harness/pin.rs`: version `1.2.1`, six targets (linux x64 and
arm64, darwin x64 and arm64, win32 x64 and arm64). To bump the pin, change the version,
asset names, sizes and digests in that file together, then rerun the pin unit tests.

## Argument mapping

| clud | Crush |
| --- | --- |
| `-p PROMPT` or `fix`/`up`/`rebase`/`do` prompts | `run --yolo <passthrough> -- PROMPT` |
| interactive | `--yolo <passthrough>`, or `--normal` with `--safe` |
| `-c` / `--continue` / `--last` | `--continue` |
| `--resume=ID` | `--session ID` |
| `-- ARGS` | passed before the `--` that precedes the prompt |

The prompt is always last, after `--`. Native flags after clud's `--` go before it.
Crush's short forms `-s` (`--session`), `-D` (`--data-dir`), `-c` (`--cwd`) and `-m`
(`--model`, `run` only) are Crush's own options, and they apply when passed after `--`.

## Refused options

These fail before launch, and each message names the native route:

- `--message`, and bare `--resume` (Crush needs `--resume=<session>`)
- `--model`, `--allow-model`, `--effort`, `--context-window`
- `--unattended`, `--allow-plan-mode`, Codex config overrides
- `clud loop`, because its verifier needs structured output that Crush does not emit
- `--safe` with a headless prompt, because `crush run` approves every permission

## What Crush does not get

Crush runs without clud's command and deletion hooks, the MCP bridge, bundled skills,
soul, and model routing. Its permissions are its own.

## Verified

On Linux x64, on 2026-12-31, against the real binary in an isolated home:

- `--dry-run` created nothing under `~/.clud/harnesses`.
- The first `clud --crush -p hi` downloaded 31.8 MiB, installed to
  `~/.clud/harnesses/crush/1.2.1-08ce8cb885c354d0/`, and started Crush.
- A second launch reused the installed copy with no download.
- With no provider configured, Crush printed: "No providers configured - please run
  'crush' to set up a provider interactively."

Not verified: macOS, Windows and arm64 archives. Their pins come from the release digests
only. A live model reply was not tested.

## Licence

Crush 1.2.1 is licensed under FSL-1.1-MIT, a source-available licence that restricts
competing commercial use. clud downloads the binary from Charm's GitHub release and does
not redistribute it. The licence file is unpacked beside the binary. Check it again when
bumping the pin.
