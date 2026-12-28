---
type: index
description: "Open Knowledge Format (OKF) wiki of durable engineering traps, precedents, and enforced checks in talos-hq/clud"
---

# Clud Knowledge Base

Durable engineering traps, architectural precedents, and the automated checks that enforce them. Every concept note follows the OKF discipline: *"if it can be a check, the check is the rule."*

- Root agent instructions: [`AGENTS.md`](../../AGENTS.md)
- Subsystem architecture index: [`docs/ARCHITECTURE.md`](../ARCHITECTURE.md)
- Cross-cutting registries: [`docs/architecture/registries.md`](../architecture/registries.md)
- Regenerate the concept list below after adding or editing notes: `ci-lint agent-docs --repo . --fix`

## Concepts

<!-- concepts: generated, `ci-lint agent-docs --fix` writes this list -->
- [CI Attestations, Cross-Compile & Stop-the-Line (GATE-019, PIPE-001)](ci-attestations-and-stop-the-line.md) — How per-target local lint attestations, Linux-once cross builds, PIPE-001 Stop-the-Line, and DD-256 Relaxed Merge Rules keep CI fast and green
- [Decentralized Agent Docs & OKF Knowledge Bundle (GEN-044)](decentralized-agent-docs.md) — Keep root AGENTS.md under 16 KiB / 300 lines with CLAUDE.md importing @AGENTS.md so rules never fall below harness truncation cliffs
- [Multicall Binary & Cross-Cutting Registries](multicall-and-cross-cutting-registries.md) — Why clud ships one argv[0] multicall executable and which registries must stay in lockstep when adding subcommands, skills, tools, or providers
- [Platform Boundary, Single Home Resolver & Process Execution](platform-boundary-and-home-resolver.md) — Enforced boundaries for platform/ cfg code, home::user_home(), running-process, and the unversioned python interpreter name
- [Version-Gated Ratchets, Atomic State & Scaled Test Timeouts](version-gated-ratchets-and-atomic-state.md) — SemVer-gated lint/feature-flag ratchets (GEN-046), atomic daemon/Python state writes, and CLUD_TEST_TIMEOUT_SCALE coverage
<!-- /concepts -->
