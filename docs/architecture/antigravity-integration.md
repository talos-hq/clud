# Antigravity integration

Work through this checklist in order. The acceptance target is a clud backend
with the same entry points and explicit policy semantics as the managed Claude
Code and Codex backends.

- [x] Normalize model, effort, prompt, history, and explicit resume. Accept
  Antigravity-native options and commands directly, preserve their argv, and
  keep existing calls using the separator working. Check collisions such as
  `--mode`, native command names, and option values that resemble clud flags.
  Accept `--agy` as a visible alias for `--antigravity`.
- [x] Pass `--dangerously-skip-permissions` by default on Antigravity session
  launches and managed headless turns with `--safe` as the opt-out (DD-002);
  never inject it for native subcommands. Reject `--unsafe` and other
  unsupported clud-only options clearly.
- [x] Register the backend for managed sessions. Exercise start, send, resume,
  cancel, and failure handling. Decode native NDJSON into clud events and
  preserve Google's conversation ID, errors, and usage.
- [x] Verify multi-turn JSON from stdin and evaluate ACP for approvals and
  machine-readable history. Prefer stable conversation IDs for automation and
  retain the interactive picker.
- [x] Integrate executable discovery, trusted installation, and diagnostics.
  Keep Google sign-in native and verify the available hook and policy surfaces.
- [x] Wire session-scoped MCP connectors (`clud` bridge, `cua` computer use,
  and `lokr` secret catalog) via temporary `--add-dir` overlays with
  `.agents/mcp_config.json`, `.agents/rules/AGENTS.md`, and bundled skills,
  matching Claude and Codex capabilities without mutating
  `~/.gemini/config/mcp_config.json` or the workspace.
- [x] Route interactive `clud --antigravity` / `--agy` sessions through clud's
  PTY pump (`NativePtyProcess`) with clipboard-image Ctrl+V expansion (legacy
  `0x16`, Kitty CSI-u, xterm `modifyOtherKeys`, Windows native console input),
  bracketed-paste dropped-path normalization and whitespace quoting, Windows
  OLE drag-and-drop, and full terminal-mode restoration on Ctrl+C exit (#3034).
- [x] Update the command grammar and integration docs.

Delivery requires the repository's local and hosted checks and a completed
merge through the PR queue.

The installed `agy` 1.5.20 responded to sequential ACP `initialize` and
`session/list` requests for this workspace. The list returns `sessionId`,
`cwd`, `title`, and `updatedAt`. Wait for the initialize response before
writing the list request. Google documents ACP approval round trips and
cancellation of pending requests. clud uses ACP for history discovery and
NDJSON for managed turns, which continue to follow Google's headless policies.

The local daemon smoke verified start, a second turn using the same Google
conversation ID, interruption, and an invalid-model failure. Two JSON stdin
turns sent through direct clud flags also used one conversation and retained
context.

Google documents native permission and sandbox settings plus `PreToolUse`
and `PostToolUse` lifecycle hooks in `.agents/hooks.json`. These have their
own event schema and decision rules. clud passes `--dangerously-skip-permissions`
by default unless `--safe` is set, reports `--unsafe` as unsupported for
Antigravity, and leaves Google's hook and sandbox configuration in place.

A Linux smoke test installed Google CLI 1.5.20 into an isolated home using
the pinned vendor script. The diagnostic command found the installation with
Google's binary directory outside `PATH` and reported its version.
