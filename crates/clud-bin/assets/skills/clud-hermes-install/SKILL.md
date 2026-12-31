---
name: clud-hermes-install
description: Install, configure, launch, and troubleshoot official Nous Research Hermes Agent from clud remote sessions while strictly preserving user settings and credentials. "Hermes", "Hermes Agent" and "Hermes Desktop" always mean the official product. Never installs Hermes Slim unless the user explicitly asks for it by name. Routes Windows 11 (Microsoft Store / MSIX), Windows 10 (CLI installer), macOS (official DMG or source installer) and Linux, and reports unsupported systems instead of switching products. Never delete, wipe, reset, or overwrite existing user settings, credentials, or Hermes installations without an explicit user request.
triggers:
  - When asked to install Hermes, Hermes Agent, or Hermes Desktop
  - When asked to launch or assist with `hermes setup`, `hermes model`, `hermes doctor`, or `hermes desktop`
  - When troubleshooting Hermes provider, credential, Telegram/gateway, or config issues (especially inside `clud remote`)
  - When running `clud install hermes` or `clud setup hermes`
---
<!-- managed-by: clud -->

# Installing & Configuring Hermes

## Hard Rule: Never Install Hermes Slim Unless the User Explicitly Asks for It by Name

**NEVER install, offer, suggest or fall back to Hermes Slim unless the user explicitly asked for "Hermes Slim" by name.** If the request is ambiguous, install the official product.

- "Hermes", "Hermes Agent" and "Hermes Desktop" always mean the official Nous Research Hermes Agent, from `https://hermes-agent.nousresearch.com/`, the Microsoft Store listing by Nous Research, or `NousResearch/hermes-agent`. Do not ask which Hermes the user wants.
- Hermes Slim is a separate product. "Fast", "prebuilt", "lightweight", "small", an unsupported system, a failed official install or an existing `~/.hermes-slim` does not count as asking for it. Only when the user names Slim themselves, use the last section of this skill.
- **Before installing, tell the user the product and its source**, for example: "Installing official Nous Research Hermes Agent from https://hermes-agent.nousresearch.com/install.sh".
- **In the final report, name the product and its source again**, with the installed version and directory. "Hermes installed" alone is not enough.
- When no official channel supports the machine, say that official Hermes does not support this system and stop. If an official installer fails, report the failure and its cause.
- `clud install hermes` installs official Hermes Agent on Linux and macOS (`clud setup hermes` is the same command). Check the plan first with `--dry-run`: the `bootstrap` line must name `hermes-agent.nousresearch.com`. A clud older than this rule prints another source there; then use the official installer command below directly.
  - `--yes` installs without prompts and leaves out the setup wizard; `--no-configure` also leaves out clud's configure step. Run `hermes setup` afterwards.
  - It takes no `--version` or `--ref`. Pass the official installer's own flags after `--`, such as `-- --channel main` or `-- --commit SHA`.
  - On Windows it names the official installer and exits; use the Windows steps below.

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

## Platform-Tiered Installation Matrix

Always **check what is already installed first** (`which hermes` / `Get-Command hermes -All`, `hermes --version`, and whether `$HERMES_HOME` / `~/.hermes` / `%LOCALAPPDATA%\hermes` / `~/.hermes-slim` already exists). If a working install or config already exists, preserve it.

### Windows

On Windows, always launch installers and Hermes commands from a **non-elevated** PowerShell session (Hermes refuses interactive TUI/desktop sessions from an Administrator shell) after scrubbing `clud remote` proxy environment variables (`OPENAI_API_KEY`, `OPENAI_BASE_URL`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_API_KEY`, `ANTHROPIC_BASE_URL`, `CLUD_REMOTE_PROXY_*`). Check for an existing install first (`Get-Command hermes -All -ErrorAction SilentlyContinue`, `%LOCALAPPDATA%\hermes`, `%LOCALAPPDATA%\hermes-slim`) and never delete or overwrite existing user settings.

#### 1. Detect the Windows OS Tier First

Run this PowerShell snippet to determine `Major`, `Minor`, and `Build` before choosing an installer:

```powershell
$envVer = [System.Environment]::OSVersion.Version
$os = if (Get-Command Get-CimInstance -ErrorAction SilentlyContinue) {
    Get-CimInstance Win32_OperatingSystem
} else {
    Get-WmiObject Win32_OperatingSystem
}
$build = [int]$os.BuildNumber
$major = if ($build -ge 10240) { 10 } else { $envVer.Major }
$minor = if ($build -ge 10240) { 0 } else { $envVer.Minor }
New-Object PSObject -Property @{
    Caption = $os.Caption
    Version = $os.Version
    Major   = $major
    Minor   = $minor
    Build   = $build
    Tier    = if ($major -eq 10 -and $build -ge 22621) { "Tier 1: Windows 11 22H2+ (Store / MSIX)" }
              elseif ($major -eq 10)                  { "Tier 2: Windows 10 / Win11 < 22H2 (CLI install.ps1)" }
              elseif ($major -eq 6 -and $minor -eq 1) { "Unsupported: Windows 7 SP1" }
              else                                    { "Unsupported Windows version" }
}
```

#### 2. Tier 1 — Windows 11 22H2+ (`Major == 10 && Build >= 22621`)

- **Primary (Microsoft Store edition of Hermes Desktop)**: Install **Hermes Agent** from the Microsoft Store (`NousResearchInc.HermesAgent`, Publisher **Nous Research** / `Nous Research Inc.`). Launch the Store search directly:
  ```powershell
  Start-Process "ms-windows-store://search/?query=Hermes%20Agent"
  ```
- **Official signed MSIX / `.appinstaller` fallback** (x64 and ARM64): Open `https://hermes-assets.nousresearch.com/releases/win32/stable/stable.appinstaller` with Windows App Installer to install the signed bundle and register automatic updates, or sideload a downloaded `HermesBundled-*-win.msixbundle` directly:
  ```powershell
  Add-AppxPackage -Path .\HermesBundled-*-win.msixbundle
  ```
- **Forbid third-party repacks**: Never install unrelated third-party winget repacks (such as `fathah.HermesDesktop`).
- **App Execution Aliases & data directory**: The MSIX package exposes `hermes`, `hermes-agent`, and `hermes-acp` via Windows App Execution Aliases (check for PATH shadowing with `Get-Command hermes -All`; toggle in **Settings → Apps → Advanced app settings → App execution aliases**) and shares `$HERMES_HOME` at `%LOCALAPPDATA%\hermes`.
- **Build floor (`22621`)**: Windows 11 builds `< 22621` (such as Windows 11 21H2 build `22000`) do **not** satisfy the MSIX `minVersion` (`10.0.22621.0`) and **must** fall through to Tier 2 (the Windows 10 CLI installer).

#### 3. Tier 2 — Windows 10 & Windows 11 `< 22621` (`Major == 10 && Build < 22621`)

- **Primary (Nous Research native PowerShell CLI installer)**: Run non-elevated with the full remote-proxy variable list above scrubbed:
  ```powershell
  Remove-Item Env:OPENAI_API_KEY, Env:OPENAI_BASE_URL, Env:ANTHROPIC_AUTH_TOKEN, Env:ANTHROPIC_API_KEY, Env:ANTHROPIC_BASE_URL, Env:ANTHROPIC_MODEL, Env:ANTHROPIC_DEFAULT_OPUS_MODEL, Env:ANTHROPIC_DEFAULT_SONNET_MODEL, Env:ANTHROPIC_DEFAULT_HAIKU_MODEL, Env:CLAUDE_CODE_SUBAGENT_MODEL, Env:CLAUDE_CODE_MAX_CONTEXT_TOKENS, Env:CLAUDE_CODE_AUTO_COMPACT_WINDOW, Env:CLAUDE_CONFIG_DIR, Env:ANTHROPIC_CONFIG_DIR, Env:CODEX_HOME, Env:CLUD_REMOTE_PROXY_ORIGIN, Env:CLUD_REMOTE_PROXY_TOKEN, Env:CLUD_REMOTE_PROXY_MODEL, Env:CLUD_REMOTE_PROXY_BRIDGE -ErrorAction SilentlyContinue
  iex (irm https://hermes-agent.nousresearch.com/install.ps1)
  ```
  Pass installer flags (e.g. `-NonInteractive`) via a scriptblock: `& ([scriptblock]::Create((irm https://hermes-agent.nousresearch.com/install.ps1))) -NonInteractive`.
- **Corporate TLS proxy fallback**: If a corporate proxy breaks `uv` downloads, set `UV_NATIVE_TLS=1` and `UV_SYSTEM_CERTS=1` (`$env:UV_NATIVE_TLS = "1"; $env:UV_SYSTEM_CERTS = "1"`) before running the installer instead of wiping or resetting Hermes state.
- **Optional WSL2 alternative**: If the user prefers WSL2 (isolated data in `~/.hermes`, coexisting with native `%LOCALAPPDATA%\hermes`), run inside WSL2:
  ```bash
  curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash
  ```

#### 4. Windows 7, 8 & 8.1 — Unsupported (`Major == 6`)

Official Hermes Agent supports Windows 10 and 11. On anything older, say that official Hermes does not support this system and stop. The options to give the user are a newer Windows, or connecting to a Hermes backend on another machine.

#### 5. Verify Installation (All Windows Tiers)

Open a new non-elevated PowerShell terminal, scrub any `clud remote` proxy variables, and run:

```powershell
Remove-Item Env:OPENAI_API_KEY, Env:OPENAI_BASE_URL, Env:ANTHROPIC_AUTH_TOKEN, Env:ANTHROPIC_API_KEY, Env:ANTHROPIC_BASE_URL, Env:ANTHROPIC_MODEL, Env:ANTHROPIC_DEFAULT_OPUS_MODEL, Env:ANTHROPIC_DEFAULT_SONNET_MODEL, Env:ANTHROPIC_DEFAULT_HAIKU_MODEL, Env:CLAUDE_CODE_SUBAGENT_MODEL, Env:CLAUDE_CODE_MAX_CONTEXT_TOKENS, Env:CLAUDE_CODE_AUTO_COMPACT_WINDOW, Env:CLAUDE_CONFIG_DIR, Env:ANTHROPIC_CONFIG_DIR, Env:CODEX_HOME, Env:CLUD_REMOTE_PROXY_ORIGIN, Env:CLUD_REMOTE_PROXY_TOKEN, Env:CLUD_REMOTE_PROXY_MODEL, Env:CLUD_REMOTE_PROXY_BRIDGE -ErrorAction SilentlyContinue
Get-Command hermes -All
hermes --version
hermes doctor
```

### macOS & Legacy Mac OS X

Always preserve existing user state (`~/.hermes/`, `$HERMES_HOME/`, `~/.hermes-slim/`) before installing or upgrading. Choose the install tier strictly from the Mac's OS version and **real** CPU architecture.

#### 1. Detect macOS Version & Real Architecture First (Rosetta-Safe)

Inside a Rosetta 2 shell on Apple Silicon, `uname -m` reports `x86_64`. Always check `sysctl -n hw.optional.arm64` too so Apple Silicon Macs never fall onto translated Intel bundles:

```bash
OS_VER="$(sw_vers -productVersion)"
UNAME_ARCH="$(uname -m)"
IS_ARM64="$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)"
if [ "$IS_ARM64" = "1" ] || [ "$UNAME_ARCH" = "arm64" ]; then
  REAL_ARCH="arm64"
else
  REAL_ARCH="x86_64"
fi
printf 'macOS=%s uname=%s real_arch=%s\n' "$OS_VER" "$UNAME_ARCH" "$REAL_ARCH"
```

#### 2. Tier 1 — Modern Apple Silicon macOS (macOS 13 Ventura+, `arm64`) — All-in-One Bundled Package (Fastest)

- **Primary (GUI + CLI all-in-one, signed & notarized, zero compilation):** install Nous Research's official **`HermesBundled-*-mac-arm64.dmg`** from `https://hermes-assets.nousresearch.com/releases/darwin/stable/` (or the latest `NousResearch/hermes-agent` release table, e.g., `HermesBundled-1.1.2-mac-arm64.dmg`), which pre-bundles all dependencies:
  ```bash
  DMG_URL="https://hermes-assets.nousresearch.com/releases/darwin/stable/HermesBundled-1.1.2-mac-arm64.dmg"
  DMG_PATH="/tmp/$(basename "$DMG_URL")"
  curl -fsSL "$DMG_URL" -o "$DMG_PATH"
  MOUNT_DIR="$(hdiutil attach "$DMG_PATH" -nobrowse -readonly | awk '/\/Volumes\// {print substr($0, index($0, "/Volumes/"))}' | tail -1)"
  ditto "$MOUNT_DIR/Hermes Agent.app" "/Applications/Hermes Agent.app"
  hdiutil detach "$MOUNT_DIR"
  ```
- **CLI only, or no desktop app wanted:** use the source installer in the next tier.

#### 3. Tier 2 — Intel Macs, and macOS 11–12 (Official Source Installer)

Nous Research no longer builds an Intel desktop `.dmg` (`#148622`), and the bundled app needs macOS 13. Its documented route for these Macs is the source installer, with the remote-proxy variables scrubbed as shown above:

```bash
curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash
```

It installs a checkout in `~/.hermes/hermes-agent` and the `hermes` command in `~/.local/bin`. Tell the user before starting that an Intel Mac can be slow: PyPI has no `x86_64` macOS wheel for `cryptography==50.0.2`, so it may compile Rust and OpenSSL and need a toolchain. If that build fails, report the cause and stop.

#### 4. Legacy Mac OS X (`10.x`) — Unsupported

The official prebuilt runtimes target macOS 11 (`minos=11.0`). On `10.x`, say that official Hermes does not support this system and stop. The options to give the user are a newer macOS, or connecting to a Hermes backend on another machine.

#### 5. Verify Under a Scrubbed Environment

Run verification with `clud remote` proxy variables unset so nothing leaks into Hermes diagnostics or config:

```bash
env -u OPENAI_API_KEY -u OPENAI_BASE_URL \
  -u ANTHROPIC_AUTH_TOKEN -u ANTHROPIC_API_KEY -u ANTHROPIC_BASE_URL \
  -u ANTHROPIC_MODEL -u ANTHROPIC_DEFAULT_OPUS_MODEL -u ANTHROPIC_DEFAULT_SONNET_MODEL -u ANTHROPIC_DEFAULT_HAIKU_MODEL \
  -u CLAUDE_CODE_SUBAGENT_MODEL -u CLAUDE_CODE_MAX_CONTEXT_TOKENS -u CLAUDE_CODE_AUTO_COMPACT_WINDOW \
  -u CLAUDE_CONFIG_DIR -u ANTHROPIC_CONFIG_DIR -u CODEX_HOME \
  -u CLUD_REMOTE_PROXY_ORIGIN -u CLUD_REMOTE_PROXY_TOKEN \
  -u CLUD_REMOTE_PROXY_MODEL -u CLUD_REMOTE_PROXY_BRIDGE \
  hermes --version && \
env -u OPENAI_API_KEY -u OPENAI_BASE_URL \
  -u ANTHROPIC_AUTH_TOKEN -u ANTHROPIC_API_KEY -u ANTHROPIC_BASE_URL \
  -u ANTHROPIC_MODEL -u ANTHROPIC_DEFAULT_OPUS_MODEL -u ANTHROPIC_DEFAULT_SONNET_MODEL -u ANTHROPIC_DEFAULT_HAIKU_MODEL \
  -u CLAUDE_CODE_SUBAGENT_MODEL -u CLAUDE_CODE_MAX_CONTEXT_TOKENS -u CLAUDE_CODE_AUTO_COMPACT_WINDOW \
  -u CLAUDE_CONFIG_DIR -u ANTHROPIC_CONFIG_DIR -u CODEX_HOME \
  -u CLUD_REMOTE_PROXY_ORIGIN -u CLUD_REMOTE_PROXY_TOKEN \
  -u CLUD_REMOTE_PROXY_MODEL -u CLUD_REMOTE_PROXY_BRIDGE \
  hermes doctor
```

### Linux

- **Official Nous Research Hermes Agent**:
  - `clud install hermes` (`--dry-run` to preview, `--configure-only` to reconfigure without reinstalling), which runs the official installer with the remote-proxy variables removed.
  - Or the official CLI installer directly: `curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash` (scrub remote-proxy env vars first; inspect before executing when appropriate). Both install a checkout in `~/.hermes/hermes-agent` and keep existing settings.
  - When the installer refuses a directory that is not a Hermes checkout, leave that directory alone and pass another one with `--dir`.
  - Bundled desktop AppImage: `HermesBundled-*-linux-x86_64.AppImage` (x64, glibc 2.35+) or `HermesBundled-*-linux-arm64.AppImage` (arm64, glibc 2.39+).

## Interactive Setup, Configuration & Desktop Launch

1. **Interactive setup (`hermes setup`)**:
   - Open `hermes setup` (or `hermes setup model` / `hermes setup --portal`) in a clean-env desktop terminal so the user enters their own API keys, OAuth login, and messaging tokens directly.
   - Never type, read, print, or delete the user's secrets.
   - Once the user completes `hermes setup`, **do not "clean up" or revert what they configured**.
2. **Configuration edits (only when explicitly requested)**:
   - Prefer `hermes config set KEY VAL` over hand-editing `config.yaml` so formatting and comments stay intact.
   - Only change the exact setting the user asked to change.
3. **Launching & troubleshooting `hermes desktop`**:
   - Launch with the scrubbed child environment above.
   - On Linux, if the Electron window paints a frozen splash/first frame, relaunching with `HERMES_DESKTOP_DISABLE_GPU=1` fixes GPU compositing without touching any user config.
   - On Windows, Hermes refuses to run interactive TUI/desktop sessions from an elevated (Administrator) shell; launch non-elevated. If a corporate TLS proxy breaks `uv` downloads, use `UV_NATIVE_TLS=1` / `UV_SYSTEM_CERTS=1` rather than resetting Hermes state.

## Code Changes

If implementing a change to Hermes install scripts, skills, or `clud` remote session wiring, preserve focused RED -> GREEN regression evidence covering non-destructive config handling and clean environment propagation.

## Hermes Slim: Only When the User Names It

Use this section only when the user asked for Hermes Slim by name. It is a separate product (`talos-hq/hermes-slim`), not a variant or fallback of Hermes Agent. The settings, scrubbing and reporting rules above still apply: name "Hermes Slim" and `talos-hq/hermes-slim` before installing and in the final report, and leave an existing official install in `~/.hermes/hermes-agent` alone. Both products use `~/.hermes` for settings and provide a `hermes` command, so warn the user first when official Hermes is already installed.

### Slim on Linux

- `clud install hermes-slim` (`clud setup hermes-slim` is the same command; `--dry-run` to preview, `--no-configure` to leave out its setup), or `curl -fsSL https://raw.githubusercontent.com/talos-hq/hermes-slim/main/slim/install.sh | bash`. Supports `linux-x64`, `linux-arm64`, and `linux-x64-musl` for Alpine.

### Slim on Apple Silicon macOS (macOS 13+, `arm64`)

- **CLI / headless all-in-one bundle (`talos-hq/hermes-slim`):** pre-bundled `darwin-arm64.tar.zst` carrying Python 3.14.9, pre-installed `site-packages`, Node, npm, ripgrep, and `cua-driver` (zero compilation or client-side package resolution). If your shell is running under Rosetta 2 (`uname -m` = `x86_64` while `REAL_ARCH=arm64`), prefix with `arch -arm64` so `install.sh` picks `darwin-arm64`:
  ```bash
  arch -arm64 bash -c 'curl -fsSL https://raw.githubusercontent.com/talos-hq/hermes-slim/main/slim/install.sh | bash'
  ```
  Or install the universal signed & notarized **`Hermes-Slim.pkg`** from `talos-hq/hermes-slim` releases (its `postinstall` checks `sysctl -n hw.optional.arm64` to select `darwin-arm64` automatically, then finishes with `hermes-slim-setup`).

### Slim on Intel macOS (`x86_64`, macOS 11+)

- **Primary all-in-one fast install (`talos-hq/hermes-slim` `darwin-x64`):**
  ```bash
  curl -fsSL https://raw.githubusercontent.com/talos-hq/hermes-slim/main/slim/install.sh | bash
  ```
  This downloads `hermes-slim-*-darwin-x64.tar.zst` (or use the universal **`Hermes-Slim.pkg`**, which auto-selects `darwin-x64` on Intel Macs). Both bundle Python 3.14.9, the prebuilt `hermes-slim/wheels` Intel `cryptography` wheel (`macosx_11_0_x86_64`, statically linked against OpenSSL 3.5 LTS), Node, npm, ripgrep, and `cua-driver`.

### Slim on legacy Mac OS X (`10.x`, e.g., Catalina 10.15): "Frankenstein" mix-and-match install

Upstream `NousResearch/hermes-agent` does not support Mac OS X (`10.x`) or macOS <= 12 desktop bundles, while `talos-hq/hermes-slim` ships prebuilt Intel (`darwin-x64`) runtimes and wheels. On legacy Macs, intentionally **mix and match** upstream `NousResearch/hermes-agent` app code with our `hermes-slim` prebuilt packages (swapping only binaries that hit the `minos=11.0` dyld floor) to get the user across the line without compiling Rust/OpenSSL from source.

1. **Back up existing user config before touching anything:**
   ```bash
   STAMP="$(date +%Y%m%d-%H%M%S)"
   [ -d "$HOME/.hermes" ] && cp -a "$HOME/.hermes" "$HOME/.hermes.backup.$STAMP"
   [ -d "$HOME/.hermes-slim" ] && cp -a "$HOME/.hermes-slim" "$HOME/.hermes-slim.backup.$STAMP"
   ```
   Never delete or overwrite `~/.hermes/.env`, `config.yaml`, `auth.json`, or `state.db`.
2. **Stage `talos-hq/hermes-slim`'s `darwin-x64` runtime, packages, and wheelhouse (`--no-setup`):**
   ```bash
   curl -fsSL https://raw.githubusercontent.com/talos-hq/hermes-slim/main/slim/install.sh | bash -s -- --no-setup
   mkdir -p "$HOME/.hermes-slim/frankenstein-wheels"
   # Fetch prebuilt Intel wheels (including cryptography) from https://github.com/hermes-slim/wheels/releases/tag/latest
   ```
   Inspect `~/.hermes-slim/current/{python,site-packages,pm-store}` (on macOS, bundled site-packages sit under `~/.hermes-slim/current/python/lib/python*/site-packages`).
   - **Check the macOS `minos=11.0` boundary on 10.15 Catalina:** `hermes-slim` `darwin-x64` binaries (`python-build-standalone`, `macosx_11_0_x86_64` wheels, and bundled Node 26) target `minos=11.0`. Probe the staged Python, `cryptography` import, and Node. If `dyld` rejects `11.0`-targeted Mach-Os (or Node 26) on Catalina `10.15`, substitute a Catalina-compatible runtime — notably **Node `20.19.0`** (`https://nodejs.org/dist/v20.19.0/node-v20.19.0-darwin-x64.tar.gz`, Mach-O `minos=10.15.0`, the last Catalina-compatible LTS; SHA-256 `a8554af97d6491fdbdabe63d3a1cfb9571228d25a3ad9aed2df856facb131b20`, extracted into `~/.hermes-slim/frankenstein-node`) and a `10.15`-compatible Python if needed — while still pulling compatible wheels/packages from `hermes-slim` and `https://github.com/hermes-slim/wheels/releases/tag/latest`.
3. **Overlay upstream `NousResearch/hermes-agent` app code onto the prebuilt dependencies:**
   - Check out the target `NousResearch/hermes-agent` ref into `~/.hermes-slim/frankenstein-app` (separate from `~/.hermes`).
   - Install only missing/pure-Python requirements using `--no-deps` and `--find-links "$HOME/.hermes-slim/frankenstein-wheels"` (keeping prebuilt native extensions intact and avoiding Rust/OpenSSL source builds):
     ```bash
     HS_PY="$HOME/.hermes-slim/current/python/bin/python"
     # Point HS_PY at your Catalina-compatible Python if dyld rejected the 11.0-targeted interpreter.
     "$HS_PY" -m pip install --no-deps --find-links "$HOME/.hermes-slim/frankenstein-wheels" -e "$HOME/.hermes-slim/frankenstein-app"
     ```
   - Wire `~/.local/bin/hermes` to launch the installed entrypoint via the pinned `$HS_PY` runtime, overlaid `PYTHONPATH`, and pinned Node (`20.19.0`) ahead of system `PATH`, and guard `hermes update` inside the wrapper so accidental self-updates cannot clobber the Frankenstein stack:
     ```bash
     mkdir -p "$HOME/.local/bin"
     cat <<EOF > "$HOME/.local/bin/hermes"
     #!/bin/sh
     if [ "\${1:-}" = "update" ] && [ "\${HERMES_ALLOW_FRANKENSTEIN_UPDATE:-0}" != "1" ]; then
       echo "Blocked: Frankenstein legacy Mac OS X install. Snapshot ~/.hermes-slim before updating manually." >&2
       exit 1
     fi
     export PATH="\$HOME/.hermes-slim/frankenstein-node/bin:\$HOME/.hermes-slim/current/pm-store:\$PATH"
     SITE_PKGS="\$(printf '%s\n' "\$HOME"/.hermes-slim/current/python/lib/python*/site-packages | head -1)"
     export PYTHONPATH="\$HOME/.hermes-slim/frankenstein-app:\$SITE_PKGS"
     exec "$HS_PY" -m hermes_cli.main "\$@"
     EOF
     chmod +x "$HOME/.local/bin/hermes"
     ```
4. **Record exact provenance in `~/.hermes/.frankenstein-manifest.json`:**
   Write JSON capturing `os_version` (`sw_vers -productVersion`), `arch`, `hermes_agent_ref`, `hermes_slim_version`, `swapped_runtimes` (e.g., `node: "20.19.0"`), `pinned_wheels`, `backup_path`, and `installed_at` so future troubleshooting or recovery is deterministic.

> [!WARNING]
> **CRITICAL UPGRADE WARNING — Legacy Mac OS X "Frankenstein" Installs:**
> **Explicitly warn the user before finishing:** running `hermes update`, `uv sync`, or `pip install --upgrade` can blow out the swapped/pinned legacy dependencies (replacing Catalina-compatible Node `20.19.0` or prebuilt Intel wheels with `minos=11.0+` binaries or broken source builds) and break Hermes on their old Mac.
>
> **Mandatory guardrails:**
> - **Disable auto-updates** where applicable (keep `updateMechanism: "external"` in `install-stamp.json`, disable auto-update prompts/daemons, and keep the `hermes update` guard in `~/.local/bin/hermes`).
> - **Never run blind `hermes update`, `uv sync`, or `pip install --upgrade`** on a Frankenstein install.
> - **Snapshot before any manual update:** copy `~/.hermes-slim`, `~/.hermes-slim/frankenstein-app`, and `~/.hermes` to timestamped backups before touching any package or ref.
> - **Recovery / re-pin procedure:** if an upgrade overwrites dependencies, stop the gateway (`hermes gateway stop`), restore the pre-upgrade `~/.hermes-slim` snapshot (or re-stage the pinned `hermes-slim` bundle, re-apply `--no-deps --find-links` wheels and Node `20.19.0` per `~/.hermes/.frankenstein-manifest.json`), and leave `~/.hermes/.env`, `config.yaml`, `auth.json`, and `state.db` untouched.

### Slim on Windows 7 SP1 (`Major == 6 && Minor == 1`)

- **Why upstream Hermes fails on Windows 7**: Stock Python 3.14, `uv`, Node 26, PortableGit/MSYS2, stock Rust PyO3 wheels, and ConPTY import Windows 8+/10+ APIs (`GetSystemTimePreciseAsFileTime`, `CreateFile2`, `WaitOnAddress`, `CreatePseudoConsole`, and missing `api-ms-win-core-path-l1-1-0.dll` exports).
- **Primary path (`talos-hq/hermes-slim` Windows 7 SP1 x64 candidate)**:
  - Install from the `win32-x64-win7-candidate` `.zip` release asset using the signed `Hermes-Setup.exe` bootstrapper or `slim/install.ps1`.
  - `slim/install.ps1` detects `Major == 6 && Minor == 1`, enables TLS 1.2, selects `win32-x64-win7-candidate`, and extracts the `.zip` via `.NET` `[IO.Compression.ZipFile]::ExtractToDirectory` because Windows 7 lacks inbox `tar.exe`:
    ```powershell
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    Remove-Item Env:OPENAI_API_KEY, Env:OPENAI_BASE_URL, Env:ANTHROPIC_AUTH_TOKEN, Env:ANTHROPIC_API_KEY, Env:ANTHROPIC_BASE_URL, Env:ANTHROPIC_MODEL, Env:ANTHROPIC_DEFAULT_OPUS_MODEL, Env:ANTHROPIC_DEFAULT_SONNET_MODEL, Env:ANTHROPIC_DEFAULT_HAIKU_MODEL, Env:CLAUDE_CODE_SUBAGENT_MODEL, Env:CLAUDE_CODE_MAX_CONTEXT_TOKENS, Env:CLAUDE_CODE_AUTO_COMPACT_WINDOW, Env:CLAUDE_CONFIG_DIR, Env:ANTHROPIC_CONFIG_DIR, Env:CODEX_HOME, Env:CLUD_REMOTE_PROXY_ORIGIN, Env:CLUD_REMOTE_PROXY_TOKEN, Env:CLUD_REMOTE_PROXY_MODEL, Env:CLUD_REMOTE_PROXY_BRIDGE -ErrorAction SilentlyContinue
    powershell -ExecutionPolicy Bypass -File .\slim\install.ps1
    ```
- **Dependency-swap path for older Windows 7 systems**: If retrofitting an existing Hermes install on Windows 7 (back up the existing install and `$HERMES_HOME` first), swap in the Win7-built components from `talos-hq/hermes-slim`:
  - `PythonVista`-patched CPython `3.14.9` runtime (`python.exe` / `python314.dll`) plus the `api-ms-win-core-path-l1-1-0.dll` shim alongside `python314.dll`. <!-- python-name-lint: allow -->
  - All 9 `x86_64-win7-windows-msvc` rebuilt Rust PyO3 wheels: `pydantic-core`, `jiter`, `rpds-py`, `watchfiles`, `resvg-py`, `primp`, `nemo-relay`, `cryptography`, and `firecrawl-anydoc`.
  - Invoke `python/python.exe` via `.cmd` wrappers (`bin\hermes.cmd`) instead of `python\Scripts\*.exe` launchers.
  - For optional JS/tooling features, place Win7-compatible legacy `uv`, Node, `npm`, and system `git` substitutes on `PATH`.
- **Windows 7 boundaries & upgrade warning**:
  - **Unsupported on Win7**: No ConPTY / `pywinpty` (interactive PTY falls back to subprocess pipes), no Node 26 (browser/MCP JS helpers unavailable without a legacy Node substitute), and no `cua-driver` (desktop Computer Use requires Windows 10+). Bundled MSYS2 PortableGit, `rg.exe`, `py-spy`, and `just` also require Win8+/10+ (Hermes falls back to system `git` and Python file search).
  - **Do not run blind upgrades**: Running `hermes update` or `pip install --upgrade` can overwrite Win7-patched binaries and wheels with Win10+ upstream builds. Always back up first, pin versions, and update only via vetted `win32-x64-win7-candidate` releases.
