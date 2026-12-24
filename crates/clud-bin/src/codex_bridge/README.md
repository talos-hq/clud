# Gateway submodules and tests

The core gateway server, configuration, and routing live in `../codex_bridge.rs`,
with cohesive submodules alongside it in this directory:

- `cache_notices.rs` — `StatusUsageState`, usage publication, `CacheHealthTracker`
  bridge adapter, toast/notice emission, and forensic cache-health event logging.
- `context_control.rs` — `/_clud/context/{compact,compact-finished,clear}` handlers
  and lifecycle body parsing.
- `proxy.rs` — unified Anthropic proxy forwarding, streaming relay, and stall reporting.
- `codex_chat.rs` — Codex chat-completions adapter.
- `socket.rs` — loopback socket wrapper.
- `tests.rs` — unit and HTTP integration tests (with child modules in `tests/`).

`tests/redaction_http.rs` is a child of `tests.rs` and reuses the local
fake HTTP upstream, request builder and transport assertions. It verifies
redaction on actual gateway requests without external providers or credentials.

`tests/route_history_http.rs` covers side-call isolation before unified routing,
opaque Codex reasoning across proxy failover/recovery, intervening proxy replay,
Codex quota failures, and compaction while proxy replay is pending. Genuine user
provider switches remain covered by the
provider-switch tests in `tests.rs`.
