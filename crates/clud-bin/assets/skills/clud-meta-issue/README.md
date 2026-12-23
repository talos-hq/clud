# clud-meta-issue/

Source of the `/clud-meta-issue` skill shipped inside the `clud` binary. Triggered automatically whenever the user asks to create or organize a meta issue, parent issue, epic, umbrella issue, roll-up, or issue with sub-issues — without requiring magic phrasing.

Enforces GitHub's native Sub-Issues API (`POST repos/OWNER/REPO/issues/PARENT/sub_issues` or `gh issue create --parent`), forbids treating Markdown checkboxes or body links as a completed meta issue, documents the GitHub same-repository-owner cross-org limitation, protects against silent reparenting (`replace_parent`), and requires bidirectional verification (`GET .../issues/PARENT/sub_issues` and `GET .../issues/CHILD/parent`) before reporting completion. Cross-links to `/clud-issue` for single standalone issues.

## Files

- `SKILL.md` - Frontmatter (`name`, `description`, `triggers`) plus the native sub-issue workflow, cross-org limitations, verification gate, and scope boundaries.
- `README.md` - This file. Contributor docs; not shipped to users.

## How it ships

`SKILL.md` is embedded into the `clud` binary at compile time via `include_str!` from `crates/clud-bin/src/skills.rs` (`BUNDLED_SKILLS`) as an `AutoDiscoverable` cross-harness skill (`required_capabilities: &[]`), installed into Claude Code (`~/.claude/skills/`), Codex (`~/.codex/skills/`), and Antigravity (`~/.gemini/config/skills/`).
