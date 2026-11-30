# Antigravity integration

Work through this checklist in order. The acceptance target is a clud backend
with the same entry points and explicit policy semantics as the managed Claude
Code and Codex backends.

- [x] Normalize model, effort, prompt, history, and explicit resume. Accept
  Antigravity-native options and commands directly, preserve their argv, and
  keep existing calls using the separator working. Check collisions such as
  `--mode`, native command names, and option values that resemble clud flags.
- [x] Reject clud safety options on the standalone launch with an explicit
  diagnostic. Google owns permission enforcement on this path. Report
  unsupported clud-only options clearly.
- [x] Register the backend for managed sessions. Exercise start, send, resume,
  cancel, and failure handling. Decode native NDJSON into clud events and
  preserve Google's conversation ID, errors, and usage.
- [ ] Verify multi-turn JSON from stdin and evaluate ACP for approvals and
  machine-readable history. Prefer stable conversation IDs for automation and
  retain the interactive picker.
- [ ] Integrate executable discovery, trusted installation, and diagnostics.
  Keep Google sign-in native and verify the available hook and policy surfaces.
- [ ] Update the command grammar and integration docs. Run local and hosted
  validation and land the changes through the merge queue.

The installed `agy` 1.5.20 responded to sequential ACP `initialize` and
`session/list` requests for this workspace. The list returns `sessionId`,
`cwd`, `title`, and `updatedAt`. Wait for the initialize response before
writing the list request.

The local daemon smoke verified start, a second turn using the same Google
conversation ID, interruption, and an invalid-model failure. Two JSON stdin
turns sent through direct clud flags also used one conversation and retained
context.
