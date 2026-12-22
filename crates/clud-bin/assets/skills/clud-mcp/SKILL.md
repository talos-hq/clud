---
name: clud-mcp
description: Delegate coding tasks, parallel agent sessions, and multi-agent coordination from Hermes or other Chief-of-Staff agents to clud over MCP (`clud mcp serve --stdio`). Covers MCP server registration, tool selection (`dry_run`, `list_models`, `run`, `run_json`, `session_*`, `board_*`, `serve_*`), non-polling wait patterns, and RED -> GREEN verification.
triggers:
  - When connecting Hermes, Claude Desktop, Cursor, OpenCode, or another Chief-of-Staff agent to clud over MCP
  - When delegating repository coding, debugging, refactoring, or verification tasks through clud MCP tools
  - When orchestrating parallel background clud sessions or reading/posting on clud's agent bulletin board over MCP
  - When starting or inspecting clud's local model gateway (`serve_start`) for Hermes
---
<!-- managed-by: clud -->

# Delegating Work to clud over MCP (Chief-of-Staff Playbook)

Use `clud`'s built-in stdio MCP server (`clud mcp serve --stdio`) whenever **Hermes** or another Chief-of-Staff agent needs to delegate real software-engineering work—edits, builds, tests, git workflows, or multi-agent coordination—without shelling out ad-hoc or managing raw PTYs.

## 1. Registering the MCP Server

Point any MCP host at the single stable native entrypoint (never pin an internal Python virtualenv path):

```json
{
  "mcpServers": {
    "clud": {
      "command": "clud",
      "args": ["mcp", "serve", "--stdio"]
    }
  }
}
```

### Hermes (`$HERMES_HOME/config.yaml`)

Add `clud` under `mcp_servers:` while preserving every existing user key, provider, and credential in `$HERMES_HOME/config.yaml` and `$HERMES_HOME/.env` (never delete, wipe, or overwrite existing user settings):

```yaml
mcp_servers:
  clud:
    command: clud
    args: ["mcp", "serve", "--stdio"]
```

`clud mcp serve --stdio` automatically delegates to a newer running daemon binary when present so the bridge and daemon versions stay aligned without restarting active sessions.

## 2. Complete MCP Tool Reference

Every tool below is registered by `clud mcp serve --stdio` (`src/clud/mcp_server.py`):

| Tool | Category | When to use |
|---|---|---|
| `dry_run` | Discovery | Inspect the exact resolved launch argv/model/harness before executing. |
| `list_models` | Discovery | List current provider models and defaults (e.g. Claude, Codex, DeepSeek, OpenRouter). |
| `run` | One-shot | Run a single bounded prompt synchronously and return text output. |
| `run_json` | One-shot | Run a single prompt synchronously and return structured JSON output. |
| `session_start` | Sessions | Launch a durable background coding session on a repo/worktree; returns `session_id`. |
| `session_status` | Sessions | Probe a session's state, active turn, and whether it has sealed. |
| `session_wait` | Sessions | Block on one session until its turn seals (never poll in a tight loop). |
| `session_wait_any` | Sessions | Block across multiple `session_ids` until the first session finishes a turn. |
| `session_inject` | Sessions | Steer or send a follow-up prompt into an existing session without restarting it. |
| `session_result` | Sessions | Read the final sealed output/transcript from a completed session turn. |
| `session_kill` | Sessions | Terminate a session and cleanly reap its child process tree. |
| `board_whoami` | Bulletin board | Discover this agent's bulletin-board address and directory card. |
| `board_repos` | Bulletin board | Inspect active repo/worktree leases before editing a repository. |
| `board_status` | Bulletin board | Claim a worktree lease (`working_on="..."`) and clear it (`working_on=""`) when idle. |
| `board_agents` | Bulletin board | List peer/child agents currently registered on the board. |
| `board_read` | Bulletin board | Read new messages; pass `wait_seconds` (e.g. `120`) to block instead of polling. |
| `board_post` | Bulletin board | Send a directive or progress update to `"all"` or a specific agent ID. |
| `serve_start` | Local gateway | Start a local Claude/Codex OpenAI-compatible model API for Hermes. |
| `serve_status` | Local gateway | Inspect the running MCP-owned model gateway's URL, protocol, and token. |
| `serve_stop` | Local gateway | Stop and reap the MCP-owned local model gateway cleanly. |

## 3. Chief-of-Staff Orchestration Patterns

### Pattern A: Single bounded task
1. Optionally call `list_models` or `dry_run` to confirm the target harness and model.
2. Call `run` (or `run_json` when parsing structured output) with an explicit `cwd` and clear acceptance criteria.

### Pattern B: Parallel coding workers (non-polling)
1. Check `board_repos` so workers do not collide on the same worktree.
2. Launch 2+ independent coding tasks with `session_start` (assigning each worker an isolated worktree or disjoint scope).
3. Wait with **one blocking call** to `session_wait_any(session_ids=[...])` — never spin-poll `session_status` in a loop.
4. Collect output via `session_result`, send follow-ups via `session_inject`, and clean up finished or abandoned sessions with `session_kill`.

### Pattern C: Quality gate for delegated code changes
Whenever delegating a bug fix or feature implementation to a `clud` coding session, require **RED -> GREEN** verification in the prompt:
1. Reproduce the bug or missing behavior with a focused failing test first (**RED**).
2. Implement the minimal fix/feature and prove the test passes (**GREEN**) alongside repo lint/test gates before reporting completion.
