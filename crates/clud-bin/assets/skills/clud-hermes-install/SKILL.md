---
name: clud-hermes-install
description: Install, configure, launch, and troubleshoot Hermes Agent (Nous Research) or Hermes Slim from clud and clud remote sessions while strictly preserving user settings and credentials. Use whenever installing Hermes, launching `hermes setup`, running or fixing `hermes desktop`, migrating credentials with `clud install hermes`, or diagnosing Hermes environment/provider issues. Never delete, wipe, reset, or overwrite existing user settings, credentials, or Hermes installations without an explicit user request.
triggers:
  - When asked to install Hermes Agent, Hermes Slim, or Hermes Desktop
  - When asked to launch or assist with `hermes setup`, `hermes model`, `hermes doctor`, or `hermes desktop`
  - When troubleshooting Hermes provider, credential, Telegram/gateway, or config issues (especially inside `clud remote`)
  - When running `clud install hermes` or `clud setup hermes`
---
<!-- managed-by: clud -->

# Installing & Configuring Hermes

## Hard Directive: Never Delete or Overwrite User Settings Without Explicit Request

**NEVER delete, wipe, blank, reset, or overwrite existing user settings, credentials, or Hermes installations unless the user explicitly asks you to remove or reset that specific item.**

This applies unconditionally across `~/.hermes/`, `$HERMES_HOME/`, `~/.hermes-slim/`, and `~/.hermes/profiles/*/`:

- **Never strip or clear keys from `.env`** (`$HERMES_HOME/.env`, `~/.hermes/.env`) — including `OPENROUTER_API_KEY`, `TELEGRAM_BOT_TOKEN`, `TELEGRAM_ALLOWED_USERS`, `TELEGRAM_HOME_CHANNEL`, Discord/Slack/WhatsApp/messaging tokens, or any other provider key — unless the user explicitly names the key and asks to delete it.
- **Never clear or remove entries from `auth.json`**, credential pools (`hermes auth remove`), `state.db`, memory, skills, or profiles without an explicit request.
- **Never overwrite user choices in `config.yaml`** — in particular, never reset `model.default`, `model.provider`, or gateway settings (for example, do not replace a user's selected DeepSeek model with Claude Opus or another default).
- **Never run destructive "clean reinstall" or reset commands** (`rm -rf ~/.hermes`, `Remove-Item`, deleting config dirs, or rewriting `.env` / `config.yaml` "backup-free") to troubleshoot a launch, UI, gateway, or provider problem.
- **Never assume an existing credential or model setting was "leaked from the harness/session environment."** After the user runs `hermes setup` (or on a machine that already has Hermes configured), treat everything in `$HERMES_HOME/.env`, `$HERMES_HOME/config.yaml`, and `$HERMES_HOME/auth.json` as **user-owned ground truth**.

### If you suspect a stray remote-proxy artifact in Hermes files

Inside `clud remote`, the operator shell exports ephemeral proxy variables (`OPENAI_BASE_URL`, `OPENAI_API_KEY=ct_...`, `ANTHROPIC_BASE_URL`, `ANTHROPIC_AUTH_TOKEN=ct_...`). If a previous un-scrubbed launch accidentally persisted one into Hermes config:

1. **Verify before accusing** — without printing any secret value, check whether the specific entry *actually matches* the active `clud remote` proxy (e.g., `OPENAI_BASE_URL` pointing to `http://127.0.0.1:<port>/api/proxy/v1` or `OPENAI_API_KEY` matching the session's `ct_...` bearer). User tokens like `OPENROUTER_API_KEY` or `TELEGRAM_BOT_TOKEN` are **never** injected by `clud remote`.
2. **Ask the user first** — name the exact file and key that looks like a temporary proxy artifact and wait for explicit confirmation before modifying anything.
3. **Always back up first** — copy the file to a timestamped backup before editing, leave the backup intact, and touch **only** the confirmed key. Leave every other key and setting untouched.

## Prevent Remote-Session Environment Leakage at Launch Time

The right way to keep `clud remote` proxy variables out of Hermes is to **scrub the child process's launch environment** before invoking any Hermes installer, `hermes setup`, `hermes`, or `hermes desktop` — never by deleting persisted user config files afterward.

Unset these harness/proxy variables in the child command whenever `CLUD_REMOTE_PROXY_ORIGIN` is set:

- `OPENAI_API_KEY`, `OPENAI_BASE_URL`
- `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_API_KEY`, `ANTHROPIC_BASE_URL`
- `ANTHROPIC_MODEL`, `ANTHROPIC_DEFAULT_OPUS_MODEL`, `ANTHROPIC_DEFAULT_SONNET_MODEL`, `ANTHROPIC_DEFAULT_HAIKU_MODEL`
- `CLAUDE_CODE_SUBAGENT_MODEL`, `CLAUDE_CODE_MAX_CONTEXT_TOKENS`, `CLAUDE_CODE_AUTO_COMPACT_WINDOW`
- `CLAUDE_CONFIG_DIR`, `ANTHROPIC_CONFIG_DIR`, `CODEX_HOME`
- `CLUD_REMOTE_PROXY_ORIGIN`, `CLUD_REMOTE_PROXY_TOKEN`, `CLUD_REMOTE_PROXY_MODEL`, `CLUD_REMOTE_PROXY_BRIDGE`

### Unix (Linux / macOS)

Scrub inside the spawned shell itself so D-Bus terminal servers (like `gnome-terminal`) cannot re-inject inherited env vars:

```bash
# Example: launching hermes setup in a new terminal window with a clean env
setsid gnome-terminal --window --title="Hermes Setup" -- bash -lc '
  unset OPENAI_API_KEY OPENAI_BASE_URL \
    ANTHROPIC_AUTH_TOKEN ANTHROPIC_API_KEY ANTHROPIC_BASE_URL \
    ANTHROPIC_MODEL ANTHROPIC_DEFAULT_OPUS_MODEL ANTHROPIC_DEFAULT_SONNET_MODEL ANTHROPIC_DEFAULT_HAIKU_MODEL \
    CLAUDE_CODE_SUBAGENT_MODEL CLAUDE_CODE_MAX_CONTEXT_TOKENS CLAUDE_CODE_AUTO_COMPACT_WINDOW \
    CLAUDE_CONFIG_DIR ANTHROPIC_CONFIG_DIR CODEX_HOME \
    CLUD_REMOTE_PROXY_ORIGIN CLUD_REMOTE_PROXY_TOKEN CLUD_REMOTE_PROXY_MODEL CLUD_REMOTE_PROXY_BRIDGE
  export PATH="$HOME/.local/bin:$PATH"
  hermes setup
  printf "\n— hermes setup exited. Press Enter to close. —\n"
  read -r _
' >/dev/null 2>&1 &
```

For headless checks (`hermes doctor`, `hermes desktop`), wrap with `env -u ...` for the same list (never `-u OPENROUTER_API_KEY` or `-u TELEGRAM_BOT_TOKEN` unless you mean to hide a shell override — Hermes reads its own `$HERMES_HOME/.env`).

### Windows (PowerShell)

Clear those variables inside the child PowerShell script block (`Remove-Item Env:OPENAI_API_KEY, Env:OPENAI_BASE_URL, ... -ErrorAction SilentlyContinue`) before invoking `install.ps1`, `hermes setup`, or `hermes desktop`.

## Installation & Setup Procedure

1. **Check what is already installed first** — check `which hermes` / `Get-Command hermes`, `hermes --version`, and whether `$HERMES_HOME` (`~/.hermes`) or `~/.hermes-slim` already exists. If a working install or config already exists, preserve it.
2. **Choose the right installer**:
   - **Nous Research Hermes Agent**:
     - Linux / macOS: `curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash` (inspect before executing when appropriate).
     - Windows: use Nous Research's official `install.ps1` from `NousResearch/hermes-agent`. Do **not** install unrelated third-party winget repacks (such as `fathah.HermesDesktop`).
   - **Hermes Slim via clud**: `clud install hermes` (or `clud setup hermes`; preview with `--dry-run`, reconfigure without reinstalling via `--configure-only`).
3. **Interactive setup (`hermes setup`)**:
   - Open `hermes setup` (or `hermes setup model` / `hermes setup --portal`) in a clean-env desktop terminal so the user enters their own API keys, OAuth login, and messaging tokens directly.
   - Never type, read, print, or delete the user's secrets.
   - Once the user completes `hermes setup`, **do not "clean up" or revert what they configured**.
4. **Configuration edits (only when explicitly requested)**:
   - Prefer `hermes config set KEY VAL` over hand-editing `config.yaml` so formatting and comments stay intact.
   - Only change the exact setting the user asked to change.
5. **Launching & troubleshooting `hermes desktop`**:
   - Launch with the scrubbed child environment above.
   - On Linux, if the Electron window paints a frozen splash/first frame, relaunching with `HERMES_DESKTOP_DISABLE_GPU=1` fixes GPU compositing without touching any user config.
   - On Windows, Hermes refuses to run interactive TUI/desktop sessions from an elevated (Administrator) shell; launch non-elevated. If a corporate TLS proxy breaks `uv` downloads, use `UV_NATIVE_TLS=1` / `UV_SYSTEM_CERTS=1` rather than resetting Hermes state.

## Code Changes

If implementing a change to Hermes install scripts, skills, or `clud` remote session wiring, preserve focused RED -> GREEN regression evidence covering non-destructive config handling and clean environment propagation.
