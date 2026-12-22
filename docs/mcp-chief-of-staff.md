# Using clud as an MCP Server for Hermes & Chief-of-Staff Agents

`clud` ships a native stdio Model Context Protocol (MCP) server:

```bash
clud mcp serve --stdio
```

This lets **Hermes** and any other Chief-of-Staff agent (Claude Desktop, Antigravity, Cursor, OpenCode, custom orchestrators) delegate real repository engineering—edits, tests, git workflows, and parallel coding sessions—directly to `clud` without wrapping shell scripts or fighting PTYs.

## Quick Setup

### Standard MCP hosts (`mcpServers`)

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

### Hermes (`~/.hermes/config.yaml`)

```yaml
mcp_servers:
  clud:
    command: clud
    args: ["mcp", "serve", "--stdio"]
```

When you run `clud install hermes` (or `clud install hermes --configure-only`), `clud` also installs the bundled `clud-mcp` skill into `$HERMES_HOME/skills/clud-mcp/SKILL.md` without modifying your existing `.env`, `config.yaml`, or credentials.

## Available MCP Tools

| Tool | Purpose |
|---|---|
| `dry_run` | Preview the resolved harness, model, and argv without running. |
| `list_models` | List server-updated provider models and defaults. |
| `run` | Execute a bounded coding prompt synchronously and return output text. |
| `run_json` | Execute a prompt synchronously and return structured JSON. |
| `session_start` | Start a durable background coding session managed by the `clud` daemon. |
| `session_status` | Probe session state, active turn, and completion status. |
| `session_wait` | Block until a single session's active turn seals. |
| `session_wait_any` | Block until any session in a parallel fan-out seals (no polling loops). |
| `session_inject` | Steer or send a follow-up prompt into an active or idle session. |
| `session_result` | Fetch the sealed result text from a completed session turn. |
| `session_kill` | Terminate a session and cleanly reap its process tree. |
| `board_whoami` | Return the calling agent's bulletin-board identity and directory card. |
| `board_repos` | List active worktree/repo leases held by running agents. |
| `board_status` | Claim or clear (`working_on=""`) a repo/worktree lease. |
| `board_agents` | List peer and child agents active on the bulletin board. |
| `board_read` | Read new board messages (pass `wait_seconds` to block reactively). |
| `board_post` | Post a message to `"all"` or a specific agent ID. |
| `serve_start` | Start a local Claude/Codex OpenAI-compatible gateway for Hermes. |
| `serve_status` | Inspect the local gateway URL, protocol, and client token. |
| `serve_stop` | Stop and reap the local gateway cleanly. |

## Bundled Agent Skill

The companion `clud-mcp` skill lives at [`crates/clud-bin/assets/skills/clud-mcp/SKILL.md`](../crates/clud-bin/assets/skills/clud-mcp/SKILL.md) and is installed automatically for Claude Code, Codex, Antigravity, and `clud install hermes`.
