---
type: concept
title: "Decentralized Agent Docs & OKF Knowledge Bundle (GEN-044)"
description: "Keep root AGENTS.md under 16 KiB / 300 lines with CLAUDE.md importing @AGENTS.md so rules never fall below harness truncation cliffs"
---

# Decentralized Agent Docs & OKF Knowledge Bundle

## Trap

Root `CLAUDE.md` grew to 44.3 KiB (533 lines), exceeding Antigravity (~22 KiB), Codex (32 KiB), and Claude Code (~40 KiB) prompt-truncation cliffs and silently dropping bottom rules at turn 0.

## Rule & Check

- `AGENTS.md` is the canonical root instruction file (`<= 16,384` bytes and `<= 300` lines).
- `CLAUDE.md` is a single-line `@AGENTS.md` include (`GEN-044b`).
- Deep architecture and cross-cutting checklists live in [`docs/architecture/`](../ARCHITECTURE.md) and this OKF wiki (`docs/knowledge/`).
- Every note under `docs/knowledge/` carries flat YAML frontmatter (`type`, `title`, `description`) with any ` #` quoted, and `docs/knowledge/index.md` stays synced via `ci-lint agent-docs --repo . --fix`.
