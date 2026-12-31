# Secret catalog (`--allow-secrets`)

`clud --allow-secrets` tells an agent which credentials exist on the machine and
where they are, without giving it their values. It is opt-in per launch; without
the flag, none of this runs. It exists because an agent that can't see a
credential will report it as missing: FastLED's issue sanitizer held every
outside issue for lack of an `OPENROUTER_API_KEY` secret while a valid key sat in
another program's environment on the same machine.

## What a launch adds

On the Claude backend, `command/builder.rs` adds two things to the launch:

- `--mcp-config=<json>`, which registers the `lokr` MCP server as the hidden
  `clud secrets-mcp` subcommand.
- `--append-system-prompt`, carrying `secrets_catalog::DIRECTIVE`, which names the
  routes and tells the agent to check before concluding that a key is missing.

On the Antigravity backend (`antigravity_cli/mcp.rs`), every session launch and
daemon turn wires the bundled `clud-secret` skill and `CREDENTIAL_DIRECTIVE`
(`clud sudo -- <cmd>` / `clud secret`) inside the session-scoped `--add-dir`
overlay by default. Opting into `clud --antigravity --allow-secrets` additionally
registers the `lokr` MCP server (`clud secrets-mcp`), appends
`SECRETS_DIRECTIVE`, and allows read-only catalog routes under `--safe`.

`clud secrets-mcp` runs the resolved `lokr mcp` executable with inherited stdio.
The lokr server starts its own daemon. It rescans every 60
seconds on a background thread, writes names and locations to
`~/.lokr/catalog.json` (mode 0600), and exits after 10 minutes without an MCP
heartbeat.

## Routes

| Route | Result |
|---|---|
| `mcp__lokr__secret_status` | Whether a named key exists, and where |
| `mcp__lokr__list_secrets` | Every known credential, by name and location |
| `mcp__lokr__request_secret` | Requires title/message and an explicit file, keyring or command sink; uses `lokr request` and returns only `stored`, `failed` or `cancelled` |

No route returns a value, and there must never be a `get_secret` route. The scan
reads values only to skip empty ones. `request_secret` hands the value straight
from the prompt to its sink; see [secret-prompt.md](secret-prompt.md).

## What gets scanned

- The environment.
- Environments of same-user processes (Linux only).
- `.env` files: `~/.env`, `~/.<tool>/.env` and `~/.config/<tool>/{.env,*.env}`.
- Known credential files, such as `~/.cargo/credentials.toml` and
  `~/.aws/credentials`.
- Known keyring entries. Keyrings can't be enumerated, so other entries aren't
  found.

## How an agent should use it

1. Call `secret_status` before saying a key is missing.
2. Ask the user before reusing a key held by another program. Seeing that a key
   exists doesn't authorize using it.
3. If the user approves, send the value over stdin to its destination. Never put
   it in chat, command arguments, printed variables or logs.
4. If the key is absent, call `request_secret`.

## sudo

`clud sudo -- <command>` is the one way an agent clud launches gets a sudo
password. Three places carry the contract to every session:

- the `clud-secret` skill, which loads automatically and leads with the recipe;
- one sentence of `TOOL_CALL_RULES` in the appended system prompt, for
  Claude and Codex (`command/builder.rs`), and `CREDENTIAL_DIRECTIVE` in
  Antigravity's `.agents/rules/AGENTS.md` overlay (`antigravity_cli/mcp.rs`);
- the `sudo-prompt` hook rule (`block_bad_cmd_sudo.rs`), which refuses any
  `sudo` invocation that would prompt and names the exact `clud sudo` command.

**Why one call per command.** An agent's shell call runs in a new session with
no controlling terminal. Without a tty, sudo keys a ticket on the parent
process: `timestamp_type=tty` falls back to `ppid`. Container runs on Debian
12 (sudo 1.9.13), Fedora 41 (1.9.17), Arch (1.9.17) and Ubuntu 25.10 (sudo-rs
0.2.8) all agreed:

- a ticket made in one call is not visible from a new session, so it never
  reaches the next call;
- a ticket made by a helper process is not visible to that helper's caller;
- a ticket made by a process is visible to that same process's next sudo
  child.

So `clud sudo` is the parent of every sudo it runs.

**Flow** (`secret_prompt/sudo.rs`):

1. `sudo -n -v` checks first. If it succeeds (NOPASSWD), clud runs
   `sudo -n <command>` and never prompts. If sudo refuses the account
   ("may not run sudo", "not in the sudoers"), clud reports that and does not
   prompt.
2. clud starts one `sudo -S -p 'clud-sudo-password-request:%p' -v` and
   discards its output. sudo prints that marker each time it reads a
   password, on every flavour, with `%p` expanded to the account it asks for
   (the root account under `targetpw`/`rootpw`). A flavour that leaves `%p`
   unexpanded gets the login user's name instead.
3. The first marker starts one `lokr request --session` (#3121 section 5.3,
   `secret_prompt/session.rs`). lokr inherits one end of a private
   `socketpair` as fd 3; clud sends `open` (command, host, account, reason,
   requester, attempts, a deadline below sudo's `passwd_timeout`) and lokr
   answers `submit` followed by the password as raw bytes in its own frame.
   Nothing is written to a file, argv or the environment, and both sides
   zeroize the buffer. clud writes the password as one line to sudo's stdin
   pipe and keeps the pipe open, so sudo runs its own retry loop. A later
   marker is a wrong password: clud sends `rejected` and the same window
   clears its field and asks again, at most three times in all. sudo's
   verdict ends the session with `accepted`, or with `rejected` and no
   attempts left, which the window shows until the user closes it. Closing
   stdin after one line would make sudo also try an empty password, and
   `pam_faillock` counts that try. On Arch, which ships `deny=3`, two typos
   then locked the account. When lokr reports that the window is not focused
   (`focused:false` or the inactive banner), clud posts a desktop
   notification (`notify-send` on Linux, `osascript` on macOS) and rings the
   terminal bell, once per prompt.
   Fallback order (section 5.4): when lokr reports no window and no terminal
   is possible, or cannot be started, Linux uses the executable named by
   `SUDO_ASKPASS`, reading one line from its stdout into memory (`Just this
   once` only); otherwise clud exits 5 naming what is missing.
4. clud runs `sudo -n <command>`, inheriting stdin and relaying output line
   by line. If sudo keeps no ticket (`timestamp_timeout=0`), clud runs
   `sudo -S -p '' <command>` with the password as the only stdin line instead,
   so the command then reads end of input, not the caller's stdin.
   Any relayed line that contains the password is redacted. sudo's own
   `-T`/`--command-timeout` passes through to bound the command.
5. clud runs `sudo -k` to drop the ticket.

**Durations** (#3121 section 6, [DD-244](../DESIGN_DECISIONS.md#dd-244-clud-sudo-remembers-authorization-per-session-through-a-leader-process-never-the-password)).
The window offers **Just this once | This session | 8 hours | 24 hours**, default
once; the last choice is never remembered. Inside a clud session the steps
above run in a per-session leader process (`secret_prompt/sudo_cache.rs`,
`platform/<os>/sudo_cache.rs`) that receives the caller's stdio by
descriptor passing and stays the parent of every `sudo`.

- *Just this once*: the command runs, then `sudo -k`, and the leader exits.
  No ticket outlives the call.
- *This session, 8 hours or 24 hours*: after sudo accepts the password, `sudo -n -v` checks
  that sudo keeps a ticket at all. If it does not (`timestamp_timeout=0`) the
  window shows Downgraded and the command still runs once. Otherwise the
  leader keeps the ticket alive (`sudo -n -v` every 60 s) until an absolute
  deadline counted from approval on `CLOCK_BOOTTIME` (Linux; macOS
  `CLOCK_MONOTONIC` also counts sleep), then runs `sudo -k` and exits. A
  follow-up `clud sudo` in the session runs without a prompt.
- What clud learns (ticket kept or not; `timestamp_type=global`, found by
  running `sudo -n true` under an intermediate shell, which only a
  user-wide ticket satisfies) is cached per host and sudo binary in
  `~/.clud/state/sudo-capabilities.json`. From the next prompt on, options
  that cannot work are disabled with the reason, and with a global ticket the
  helper line says `all of your processes on this computer` instead of `this
  clud session`.
- Caps: 24 hours for local requests, 4 hours through `clud remote` (8 and
  24 hours disabled) and as the safety ceiling for `This session` (`SESSION_CAP`,
  which also ends immediately when the clud session exits). The root-owned policy
  file (`/etc/clud/policy.toml`, macOS `/Library/Application Support/clud/policy.toml`)
  may set `[sudo] max_remember = "once" | "session" | "8h" | "24h"` (legacy `"1h"`
  remains accepted and maps to `session` while preserving its 1-hour ceiling; longer
  options show `Limited by this computer's policy.`) and `remember = "sudo-policy"`
  (never refresh: sudo's own `timestamp_timeout` ends the grant). A file not
  owned by root, or writable by group or others, is ignored with a warning;
  one that does not parse limits everything to once.
  `CLUD_SUDO_REMEMBER_SECS=0` hides the picker; a positive value caps every
  grant at that many seconds. Outside a clud session only once is offered.
  A launch inside `clud remote` keeps its `CLUD_SESSION_ID` through the proxy
  scrub (`remote_connect/proxy.rs`), so `This session` is offered there (#3705).
  When a session exists but its leader cannot take the request, clud prints the
  cause, offers only once, and the dialog says so.
- A grant ends at its deadline, on `clud sudo --forget` (this session) or
  `--forget --all` (every session of this user), when the clud session
  process that asked exits (the leader watches the `CLUD:<pid>` originator
  of the first request), or when sudo refuses a refresh. Every end runs
  `sudo -k`. `clud sudo --status` prints whether a grant is active, its
  scope and time left. The leader also writes a `0600` metadata file beside
  its socket (grant id, choice, scope, start, deadline) for `--status` and
  crash cleanup; it grants nothing.
- Notifications: one when a grant starts and one when it ends, and during
  a grant one per privileged command, at most one a minute
  (`CLUD_SUDO_NOTIFY_COMMANDS=0` turns those off). sudo's own log records
  each command.

The password is never stored. A command the leader runs keeps going if its
`clud sudo` caller is killed.

The password never appears in argv, the environment, the relayed output or
sudo's log. `-A`/`SUDO_ASKPASS` is not used because sudo-rs rejects `-A`; `-S`
works on classic sudo, sudo-rs and macOS sudo. Cancel exits 3 and runs nothing.

**Prompt text and deadlines** (#3107, #3109). Every elevation prompt uses one
template (`secret_prompt::sudo::prompt_options`): the title
`Administrator (sudo) password for <user> on <host>`, then the exact command
(`Run as root: ...`, always shown; `--reason` is added as `Reason: ...`, never
substituted), `Where:` (this computer, or a request from a remote operator
through `clud remote`), `Requested by:` (the clud session) and the attempt.
`clud remote connect`'s inline prompt reuses the same title. A prompt nobody
answers closes after 5 minutes (`CLUD_SECRET_PROMPT_TIMEOUT_SECS`) and exits 4
with "nobody answered the sudo prompt on <host>". No usable prompt exits 5 and
names what is missing (no `DISPLAY`/`WAYLAND_DISPLAY` and no terminal, or no
lokr). A sudo or PAM stall past 120 seconds is reported as a stall, not as a
password problem.
`clud sudo` refuses `-A`, `-S`, `-p`, `-k`, `-K`, `-v`, `-l`, `-e` and an
interactive root shell with no command, because it owns those options. Other
sudo options, such as `-u postgres`, pass through before the command.

**Windows** ([#3121](https://github.com/talos-hq/clud/issues/3121) section 6.2)
has no ticket and no password clud could usefully collect, so `clud sudo`
asks for consent, not a password, and elevates through UAC:

- An already elevated clud (or UAC off) runs the command directly and shows
  nothing.
- Otherwise lokr (0.1.4 or newer) opens a **consent** window: the command,
  the agent's reason and the duration picker, with no password field;
  Enter continues and Escape cancels (exit 3). An older lokr cannot draw it
  and the call exits 5 naming lokr.
- On OK, clud starts itself elevated with `ShellExecuteExW("runas")` as
  a broker (`clud sudo --internal-broker <spec>`); Windows shows UAC. No at
  UAC exits 3, a policy refusal exits 1, and nothing runs in either case.
- The broker listens on `\\.\pipe\clud-sudo-<user>-<session>`. Its DACL
  gives the calling user's SID read and write only (no
  `FILE_CREATE_PIPE_INSTANCE`, so a same-user process cannot add a rogue
  instance) and Administrators full control; remote clients are rejected.
  It serves only clients that are the same clud image and descendants of the
  requesting clud session, and the client checks the server's image too. Each
  command runs in the caller's directory and environment with the elevated
  token; stdout, stderr and the exit code are relayed back. stdin is not
  forwarded. Each command goes to the Application event log (source `clud`).
- `Just this once` serves one command and exits. `This session | 8 hours | 24
  hours` keep the broker until an absolute deadline (wall clock, so sleep
  counts), `clud sudo --forget [--all]`, or the clud session's exit. The
  record `%LOCALAPPDATA%\clud\sudo\<session>.json` is for `--status` and
  `--forget --all`; it grants nothing.
- The policy cap is `%ProgramData%\clud\policy.toml`, trusted only when owned
  by Administrators, SYSTEM or TrustedInstaller with no write ACE for anyone
  else. A standard user is asked by UAC for an administrator's credentials,
  and the window says the command runs as that account.
- sudo options (`-u ...`) are refused: there is no sudo.

**Hook table.** The rule refuses plain `sudo cmd`, `sudo -v`, `sudo -l`,
`sudo -k cmd`, `sudo -S ...` and `sudo -A ...`, including inside `bash -c`,
`$(...)` and `env`. It allows:

- `sudo -n ...`;
- `sudo -k` or `sudo -K` with no command;
- `sudo -V` and `sudo --help`;
- `clud sudo ...`.

Override one call with `CLUD_BAD_CMD_OVERRIDE="sudo-prompt:<reason>"`. The rule
never runs on a Windows host, where `sudo` elevates through UAC.
clud.bot's remote sudo ([DD-216](../DESIGN_DECISIONS.md#dd-216-remote-sudo-is-validated-by-a-clud-session-leader-inside-the-operator-pty))
is unaffected: the session leader runs sudo itself, and an operator's shell is
not an agent hook context. Rationale:
[DD-217](../DESIGN_DECISIONS.md#dd-217-an-agents-sudo-password-comes-only-from-clud-sudo).

## Limits

- This prevents accidental exposure; it is not a sandbox. An agent with shell
  access under the same account can still read these locations.
- The flag is silently ignored on the Codex backend.
- `request_secret`'s prompt window has not been exercised end to end.
- A sudo prompt passes `--elevation` to lokr 0.1.1 or newer (#3106): the
  window says "this IS your account password" instead of lokr's default "This
  is NOT your computer or login password.", and every lokr window asks to stay
  on top. clud also rings the bell and posts an OSC 9 notification on the
  controlling terminal, when there is one. A development lokr found on `PATH`
  has no known version and never gets the flag. Some desktops (Wayland
  without an activation token, Windows foreground lock) may still refuse to
  raise the window; the 5-minute prompt deadline bounds that case.
- clud's pinned, privately installed lokr supplies the MCP schema, scanner and
  prompt. Distribution and digest verification are owned by
  [secret-prompt.md](secret-prompt.md); no crates.io placeholder is used.

The scanner and MCP server live in the [lokr](https://github.com/forge-ci/lokr)
project; its `DESIGN.md` owns their internals. clud's integration is
`crates/clud-bin/src/secrets_catalog.rs`.

[forge-ci/lokr](https://github.com/forge-ci/lokr) is the secrets catalog.
Requests must name the secret and service/host so the catalog can find it later.
The clud integration delegates to the installed `lokr mcp`, `lokr daemon`, and
`lokr request` commands; lokr owns the prompt, catalog and MCP schema.
