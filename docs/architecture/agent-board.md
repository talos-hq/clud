# Agent bulletin board

clud agents can be messaged while they run. The clud daemon hosts a small
bulletin board; clud, Hermes and other agents post to it, and each agent
launched with clud's MCP bridge reads its own mail.

## Pieces

| Piece | Where | Role |
| --- | --- | --- |
| Board store + routes | `crates/clud-bin/src/daemon/board.rs` | `POST/GET /v1/board/messages`, `GET/POST /v1/board/agents`, `DELETE /v1/board/agents/<id>/lease`, `GET /v1/board/repos`, bearer-authenticated like `/v1/sessions` |
| Agent directory & leases | `crates/clud-bin/src/daemon/board_agents.rs` & `board_location.rs` | Worktree-scoped occupancy, pure-filesystem `.git` metadata probe, time-bounded activity leases, and daemon turn fencing |
| Foreground & hook client | `crates/clud-bin/src/daemon/board_client.rs` | Bounded-timeout HTTP registration/release for foreground `clud` / Antigravity sessions (`antigravity_cli.rs`), centralized/detached daemon workers (`worker.rs` / `WorkerBoardPresence` + `server.rs` kill release, #3055), and `SubagentStart`/`SubagentStop` hooks |
| Operator CLI | `crates/clud-bin/src/board_cli.rs` | `clud board repos`, `clud board agents`, and `clud board release <id>` backed by `daemon::ApiClient` |
| Dashboard view | `crates/clud-bin/src/daemon/http_dashboard_state.rs` & `assets/dashboard/index.html` | Additive `board_repos` snapshot in `DashboardState` (`/state.json`, zero extra I/O) rendered in the `Repos` tab with active/idle badges, lease countdowns, sub-agent nesting, and conflict highlights |
| MCP tools | `src/clud/mcp_server.py` | `board_whoami`, `board_post(to, body)`, `board_read(after=-1)`, `board_status(working_on, lease_seconds?)`, `board_agents(parent?, repo?, cwd?, active_only?)`, `board_repos(repo?, cwd?, active_only?)` |
| Subagent lifecycle | `crates/clud-bin/src/board_subagent.rs` | `SubagentStart` / `SubagentStop` hooks: mint a Claude Code subagent's board id, register/release its worktree lease, and warn when a sibling or unrelated agent already occupies the worktree |
| Interactive PTY hooks | `crates/clud-bin/src/board_hooks.rs` | `UserPromptSubmit`, throttled `PostToolUse`/`PostToolUseFailure` (60s per-session stamp), `Stop`/`SessionEnd` immediate release, and `CwdChanged` worktree move + advisory conflict notice (#3054) |
| Directive | `crates/clud-bin/src/command/mcp_config.rs` (`BOARD_DIRECTIVE`) & `crates/clud-bin/src/antigravity_cli/mcp.rs` | Appended to the system prompt of every Claude launch that registers the bridge, to `developer_instructions` of every Codex launch, and to `.agents/rules/AGENTS.md` in every Antigravity launch overlay |
| Codex registration | `mcp_config::codex_bridge_overrides` | The same server entry as `-c mcp_servers.clud.{command,args,env}` overrides, so codex agents (including `session_start` sub-agents) get the board tools. Skipped when codex is a Windows batch wrapper (npm's `codex.cmd`): cmd.exe's 8191-char command-line cap would cut codex's trailing flags |
| Antigravity registration | `crates/clud-bin/src/antigravity_cli/mcp.rs` | Materializes a temporary `--add-dir` overlay with `.agents/mcp_config.json` (`timeoutSeconds: 600`, `cwd`, `CLUD_BIN`) and `.agents/rules/AGENTS.md` for both foreground `clud --antigravity` launches and daemon `session_start(backend="antigravity")` turns, cleaned up on exit |
| Registration | `crates/clud-bin/src/command/mcp_config.rs` | A wheel install uses the `python` beside `clud`. A native install (`install.sh`) unpacks the bridge sources embedded in the binary to `~/.clud/state/mcp-bridge/<version>/` and runs them from a venv that `uv` builds once (DD-250). With no `uv`, a launch at a terminal first installs clud's pinned one (`uv_install.rs`, DD-260); if that fails it prints how to get one and registers nothing |

## Addressing

An agent's board id is `CLUD_BOARD_ID` when set, otherwise the
`CLUD_SESSION_ID` clud mints for every launch, otherwise (for standalone MCP
clients like Hermes launched outside `clud`, `#3056`) a stable per-process
fallback `mcp-<pid>-<hex>` whose lease is released on bridge shutdown via the
cached daemon endpoint without spawning a stopped daemon. A spawner that wants
a stable name sets `CLUD_BOARD_ID` in the child's environment. A turn the daemon
runs for an API session (the bridge's `session_start`) gets `CLUD_BOARD_ID`
set to that session's id, so the creator can steer the agent with
`board_post(to=session_id, ...)`. The recipient `all`
reaches every reader.

## Repo occupancy, leases and anti-stomping (#3049)

Every agent card carries `cwd`, canonical `worktree` (git worktree top-level,
else normalized `cwd`), `repo`, `branch`, `working_on`, and server-computed
lease fields (`state`: `"active"` | `"idle"`, `lease_remaining_ms`, `idle_ms`).

- **Conflict boundary is `worktree`:** two active agents in subdirectories of
  the same git checkout share one `worktree` and trigger `conflicts` on
  `POST /v1/board/agents` / `board_status`. Sibling git worktrees of the same
  `repo` have distinct `worktree` values (zero conflict), while both appear
  under `board_repos(repo=...)`.
- **Bounded leases — idle agents never hold a checkout forever:**
  - Default TTL is 5 minutes (`DEFAULT_LEASE_TTL_MS = 300_000`), clamped to
    `1 s .. 15 m` (`MAX_LEASE_TTL_MS = 900_000`).
  - `board_status(working_on=<non-empty>)` acquires or renews the lease;
    `board_status(working_on="")`, `release: true`, or
    `DELETE /v1/board/agents/<id>/lease` releases immediately. Passive release
    (`release: true` / turn end / `DELETE .../lease`) preserves `working_on` as
    last-task context without holding occupancy.
  - `board_read` (including long-polling `wait_seconds`) and `board_post`
    **never** renew a lease.
  - Idle cards are lazily pruned after 4 hours (`IDLE_RETENTION_MS`), and
    eviction at `MAX_AGENTS = 512` always drops the stalest `idle` card before
    any `active` card.
- **Automatic lifecycle across main agents and sub-agents:**
  - **Daemon sessions (`session_start`):** created `idle`, activated with a
    turn-fenced lease on turn launch (re-hydrating metadata if pruned),
    throttled-renewed while streaming output, and released immediately on turn
    completion, `interrupt`, or `kill`.
  - **Claude Code subagents:** `SubagentStart` registers an active lease (15 m
    cap) and warns in `additionalContext` if another active agent (excluding
    the subagent's own `parent`) already occupies the worktree; `SubagentStop`
    releases the lease immediately on exit. `/grind` subagents are also
    registered/released for visibility while keeping `grind_context()`.
  - **Foreground `clud` & Antigravity sessions (`#3055`):** direct foreground
    launches (including `clud --antigravity` in `antigravity_cli.rs`) align
    `CLUD_SESSION_ID` and `CLUD_BOARD_OWNER` (minting a child id +
    `CLUD_BOARD_PARENT` when nested under `IN_CLUD=1`), register a bounded 5 m
    lease on start, renew throttled while streaming output in non-interactive
    runs, and release on exit.
  - **Centralized / detached daemon workers (`#3055`):** `worker.rs` registers a
    bounded lease (`WorkerBoardPresence`), stamps `CLUD_BOARD_ID` /
    `CLUD_BOARD_OWNER` / `CLUD_BOARD_PARENT` onto the worker child env, renews
    throttled on output, and releases immediately on child exit, Ctrl+C
    interrupt, daemon-gone shutdown, or `clud kill` (`server.rs`).
  - **Interactive PTY turn hooks (`#3054`):** `board_hooks.rs` keeps interactive
    terminals accurate across long turns and idle prompts — `UserPromptSubmit`
    renews the lease and refreshes `cwd`; `PostToolUse` / `PostToolUseFailure`
    renew at most once per 60 s via a per-session stamp (fast-path no-op when
    `daemon.json` is absent); `Stop` / `SessionEnd` release immediately while
    preserving `working_on`; and `CwdChanged` (registered unconditionally on
    supported Claude Code versions) updates `cwd`/`worktree` with
    `LeaseIntent::Preserve` and emits an advisory stderr notice if another
    unrelated active agent occupies the newly entered worktree. Subagent
    payloads resolve to their own subagent board id (never touching the parent).
- **Pre-edit advisory stomp warning (`#3056`):** `block_bad_cmd_stomp.rs`
  inspects `PreToolUse` on file-mutating tools (`Write`, `Edit`, `MultiEdit`,
  `NotebookEdit`, `apply_patch`), resolves target file path(s) to their
  canonical worktree, and queries
  `GET /v1/board/agents?cwd=<worktree>&active_only=true` (150ms connect / 300ms
  timeout, 10s per-worktree cache, bounded cache/dedup pruning). When another
  active unrelated agent (excluding self and own `parent`) occupies that
  worktree, it emits a single deduplicated `additionalContext` notice per
  `(session, worktree, peer_ids)` — strictly advisory (always exits 0, even in
  `--unsafe` mode).
- **Relationship to [checkout claims](checkout-claims.md):** `checkout_claims`
  (`clud claim`, `clud grind/do/fix`) remains the hard exclusive git-mutation
  lock for foreground `clud` sessions; board leases provide the advisory
  cross-harness activity map across Claude, Codex, Antigravity, Hermes, and
  subagents.

## Sub-agents and the agent directory

Every agent can file a **card**: `id`, `parent` (the board id of the agent
that spawned it), `cwd`, `kind`, `repo` (GitHub `owner/repo`), `branch` and
`working_on`, the "what I'm working on now" slot. `board_agents(parent=<id>)`
lists one agent's children, so a main agent sees which sub-agent works in which
repo, branch and directory, and on what.

Two kinds of sub-agent get a pre-populated identity:

- **Daemon sessions** (`session_start`, e.g. a codex sub-agent). The bridge
  sends its own board id as `board_parent` when it creates the session; the
  daemon files the card at once (id = session id, parent, cwd, backend, repo
  slug and branch from the cwd's git checkout) and runs each turn with
  `CLUD_BOARD_ID=<session id>` and `CLUD_BOARD_PARENT=<parent>`. The sub-agent's
  own bridge then speaks as itself, and `board_status` keeps the parent.
- **Claude Code subagents** (the Agent tool). They share the parent's MCP
  connection, so the bridge cannot tell them apart. clud's `SubagentStart`
  hook mints `<parent>/<agent_type>-<agent id prefix>` and gives it to the
  subagent as context with its cwd and parent; the subagent passes it as
  `agent_id` to every board tool. The bridge keeps a separate read cursor per
  `agent_id`, and `board_status(agent_id=...)` files the card under the
  bridge's own id. The hook line rides the same client-version gate as the
  worktree hooks.

`/grind` agents are the exception: their `tools:` lines hold no board tools,
so they are not steered through the board. A rule the user adds mid-run
reaches them as a [run directive](grind.md#mid-run-directives-2996). The
`SubagentStart`/`SubagentStop` hooks still register and release a board card
for worktree visibility, while `additionalContext` omits board-tool
instructions and delivers `grind_context()` instead.
For every other subagent the hook's text is conditional on the agent holding
the `mcp__clud__board_*` tools, because the hook cannot see a subagent's
`tools:` line.

Both the daemon (`board_location.rs`) and bridge read `repo`/`branch`/`worktree`
from `.git` files directly (no git process). Cards live in daemon memory like
messages: idle cards are lazily pruned after 4 hours, and at most 512 cards are
kept (evicting stalest `idle` cards before ever evicting an `active` card).

`tests/integration/test_board_subagent_a2a.py` and
`tests/integration/test_board_antigravity_daemon.py` demonstrate the round
trips: the real bridge as the main agent, `session_start(backend="codex")`, the
mock agent (`MOCK_AGENT_BOARD=1`), real `SubagentStart`/`SubagentStop` hooks,
foreground `clud` / Antigravity presence, and centralized/detached daemon
workers (including `clud kill` release) against an isolated daemon.

## Wire

- `POST /v1/board/messages` with `{"to", "body", "from"?}` returns `201` and
  the stored message (`cursor`, `at_ms`, `from`, `to`, `body`).
- `GET /v1/board/messages?to=<id>&after=<cursor>&limit=<n>` returns
  `{"messages", "next_cursor"}`: messages to `<id>` or `all`, oldest first.
  Pass `next_cursor` back as `after`. A short page advances the cursor past
  other agents' messages; a full page stops at its last message so nothing
  is skipped. Optional event-delivery parameters (#2955):
  - `wait_ms=<0..60000>`: parks an empty read off the HTTP loop on a daemon
    `Condvar` (capped at 64 concurrent waiters) and wakes immediately on
    `POST /v1/board/messages`.
  - `direct_only=true`: excludes broadcasts (`all`), returning only messages
    directly addressed to `to`.
  - `claim=true` (with optional `allow_from=<csv>`): atomically claims
    attributed non-self direct messages into the daemon's per-recipient
    `delivered_direct` set so racing hooks never double-deliver.
  - `dedup_direct=true` (sent by `board_read` when `after < 0`): skips
    direct messages already claimed by hooks while preserving broadcasts and
    records returned direct messages so later hooks never duplicate them.
  - `peek=true`: read-only check that never advances `delivered_direct`.
- `POST /v1/board/agents` with
  `{"id", "parent"?, "cwd"?, "worktree"?, "kind"?, "repo"?, "branch"?, "working_on"?, "lease_ttl_ms"?, "active"?, "release"?}`
  returns `200` with the flat `AgentCardView` (`state`, `lease_remaining_ms`,
  `idle_ms`, `worktree`, ...) plus `"conflicts"` when other active agents
  occupy the same worktree.
- `GET /v1/board/agents?parent=&repo=&cwd=&worktree=&active_only=&state=`
  returns `{"agents", "active_count", "idle_count"}` sorted active-first.
- `GET /v1/board/agents/<id>` returns `200` with the flat `AgentCardView` or
  `404`.
- `DELETE /v1/board/agents/<id>/lease` releases an active lease without wiping
  `working_on` (returns `200` with the idle view or `404`).
- `GET /v1/board/repos?repo=&cwd=&worktree=&active_only=&state=` returns
  `{"repos": [{"repo", "worktree", "occupied", "active_count", "idle_count", "agents"}]}`
  grouped by canonical worktree, occupied-first.

The bridge keeps the cursor per process, so `board_read()` returns only what
arrived since the previous call.

A fresh process starts at cursor zero, which re-delivered the whole backlog:
measured 2026-11-02, 38-39 unrelated progress broadcasts (~26 KB) in every new
session. So the bridge's **first** read keeps every message addressed to that
agent — the steering channel is never capped — plus the newest
`CLUD_BOARD_FIRST_READ_BROADCASTS` broadcasts (default 8). Withheld broadcasts
are reported as `skipped_broadcasts` with a `note`; they stay on the board and
`board_read(after=0)` replays them. Set the variable to a negative value to
replay the full backlog on the first read (the pre-cap behaviour); `0` means
"no broadcasts on the first read". Board pages are serialized without
indentation — they are parsed, not read (10.2% measured on a 39-message page).

## Event-driven delivery & fewer model polls (#2955)

Three coordinated mechanisms reduce empty `board_read` polls while keeping
steering timely and duplicate-free (verified end-to-end in
`tests/integration/test_board_event_delivery.py`):

1. **Daemon `Condvar` long-polling (`?wait_ms=`):** `board_read(wait_seconds=N)`
   passes `wait_ms` in 15 s slices (safely under the 20 s HTTP timeout) instead
   of sleeping 1 s between polls, falling back to a 1 s tick only if an older
   daemon ignores `wait_ms`. Measured across 10 trials against the local daemon:
   **1.10 ms median** (1.55 ms max) from `POST` to wakeup (vs ~500 ms average /
   1000 ms worst-case with 1 s polling), and a 120 s idle wait drops from **120
   HTTP polls to 8** (15x fewer polls).
2. **Opt-in `PostToolUse` direct delivery (`CLUD_BOARD_HOOK_DELIVER=1`):**
   `crates/clud-bin/src/block_bad_cmd_board_deliver.rs` atomically claims unread
   attributed direct messages (optionally restricted by
   `CLUD_BOARD_HOOK_SENDERS=<csv>`) at tool completion and injects them into
   `hookSpecificOutput.additionalContext` on the existing model turn (0 added
   model requests vs 1 extra `board_read` turn in the baseline). Measured across
   10 trials: **16.6 ms median** with **0 stdout bytes** when empty, **10.8 ms
   median** when delivering pending mail, and **0 duplicates / 0 drops** across
   6 parallel `PostToolUse` hooks racing with a simultaneous manual
   `board_read()`. Broadcasts and unlisted senders remain explicitly readable
   via `board_read()`, untyped subagents never claim their parent's mail, and
   hook delivery requires daemon `claimed: true` acknowledgement (so rolling
   upgrades against an older daemon safely no-op). `PostToolUse` hooks are
   compiled on standard safe launches (and `--unsafe` launches declaring
   `PostToolUse` project hooks); `board_read` remains the fallback whenever no
   `PostToolUse` hook is registered.
3. **Piggybacked unread hint on `session_wait` / `session_wait_any`:** when a
   child wait finishes, the bridge performs a non-destructive `peek=true` direct
   check and attaches `"board_unread"` (`count`, `senders`, `latest_cursor`)
   only when direct mail is waiting (omitted when empty).

## Limits

In daemon memory only: a restart forgets the board, the same as session
flags. At most 1024 messages are kept (oldest dropped); bodies are capped at
16 KiB. `board_read(wait_seconds=N)` uses server-side `Condvar` long-polling
(15 s slices up to 540 s, below the client's tool-call deadline) and wakes the
moment a message arrives, so an idle supervisor spends one turn per N seconds
instead of one turn per poll. Measured 2026-11-08: 173 of 352 `board_read`
calls in 24 h returned `messages: []`, each one a full model turn. The wait
defaults to 0 (return immediately) and an empty result carries
`next_wait_seconds` so the caller re-arms with a wait instead of spinning.

The board is the soft channel: the agent reads it only when it polls. To
put a message in front of a daemon session as a user turn it cannot skip,
use [session injection](session-inject.md) (`session_inject` / `clud inject`).
