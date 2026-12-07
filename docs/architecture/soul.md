# Remote & Org-Scoped Souls (`clud set-soul`)

`clud set-soul` attaches portable `SOUL.md` persona definitions and structured
extra skills (`skills/<slug>/SKILL.md`, compatible with SoulSpec, OpenClaw,
Hermes, and Agent Skills) to agent launches without polluting global
`~/.claude/skills/` or `~/.codex/skills/`.

## Architecture

| Piece | Where | Role |
| --- | --- | --- |
| Registry & source validation | `crates/clud-bin/src/soul/config.rs` | `~/.clud/souls.json` (atomic writes via `fs_private::write_private_atomic`), strict scheme allowlist, HTML blob rejection |
| Forge-agnostic org detection | `crates/clud-bin/src/soul/remote_org.rs` | Pure-filesystem `.git/config` walk (including linked worktrees via `commondir`) across GitHub, GitLab, Gitea/Forgejo |
| Zero-config org auto-load | `crates/clud-bin/src/soul/auto_org.rs` | Bounded raw HTTP probe of `<org>/.github/HEAD/SOUL.md` (with 6 h negative cache on 404) + short-budget git upgrade so launch #1 loads org souls automatically |
| Immutable disk cache | `crates/clud-bin/src/soul/cache.rs` | Revisioned `~/.clud/cache/souls/<key>/revs/<rev>/` snapshots, regular-file-only `claude-plugin/` materialization, content-addressed merged plugins, safe git/HTTP fetchers |
| Dashboard projection | `crates/clud-bin/src/soul/dashboard.rs` | Read-only `SoulSessionSummary` + `DashboardSoulsView` surfaced in `/state.json`, session-scoped gear-icon `/processes/<pid>/<start>`, and the `Souls` dashboard tab |
| Resolution & CLI | `crates/clud-bin/src/soul/mod.rs` | `[default?, org?]` layering, single-line <=400-char directive, `CLUD_SOUL_*` env vars, colored stderr launch notice (`NO_COLOR`-aware), `clud set-soul` runner |
| Daemon HTTP soul cache | `crates/clud-bin/src/daemon/souls_http.rs` | Bearer-authenticated `GET /v1/souls/resolve`, `GET /v1/souls/content/<key>/<relpath>`, and single-flight non-blocking `POST /v1/souls/refresh` |

## CLI Usage

- `clud set-soul <url-or-path>` — bind the default soul (git repo URL, raw HTTP(S) `SOUL.md`, or local dir/file).
- `clud set-soul <url-or-path> --org <org>` — bind a soul that auto-attaches to every repo whose `origin` remote belongs to `<org>`.
- `clud set-soul --org <org>` — shorthand for GitHub's org-level special repo `https://github.com/<org>/.github`, binding that org's `SOUL.md` + `skills/` across all repos in `<org>`.
- `clud set-soul --auto-org true|false` — enable/disable automatic first-launch discovery of `https://github.com/<org>/.github` (enabled by default with 6 h negative caching on 404; override per process via `CLUD_SOUL_AUTO_ORG=0|1`).
- `clud set-soul --show [--json]` — show configured souls, detected `cwd` org, active layers, and discovered skills.
- `clud set-soul --refresh [--org <org>]` / `--clear [--org <org>]` — force refresh or remove a binding.
- `clud --no-soul ...` (or `CLUD_NO_SOUL=1`) — skip soul injection for one launch.

## Launch Injection & Notice

- **Colored stderr notice:** whenever a soul is active on launch (skipped under `--dry-run` / `--no-soul`), `clud` prints a colored info line to stderr (plain text under `NO_COLOR` or non-TTY) naming the active soul(s), `[org:<org>]` (or `[org:<org>, auto]`) badge, `SOUL.md` path, and injected skills.
- **Gear-icon app menu & `--antigravity` visibility:** clicking the terminal gear icon opens the authenticated dashboard (`/processes/<pid>/<start>`), which shows an **Active Soul** card for that launch plus a dedicated **Souls** tab and **Sessions** soul column. On `clud --antigravity`, interactive PTY launches wire the gear icon, a launch-time soul toast, a resting xterm window title (`agy · soul: ... · clud ui`), a `clud ui` stderr hint, and `--dry-run` JSON soul metadata so active `SOUL.md` remains visible even in terminals without a gear icon.
- **Session-scoped skills:** Claude receives `--plugin-dir` (coexisting with `clud video`), Antigravity materializes skills into its temporary `--add-dir` overlay, and Codex receives a compact single-line directive + `CLUD_SOUL_SKILLS_DIR`.
- **Environment variables:** stale `CLUD_SOUL_*` keys are stripped before injecting `CLUD_SOUL_PATH`, `CLUD_SOUL_DIR`, `CLUD_SOUL_SOURCE`, `CLUD_SOUL_ORG`, and `CLUD_SOUL_SKILLS_DIR` for the target `cwd`.
