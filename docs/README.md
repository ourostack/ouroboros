# Ouroboros Documentation

Documentation index for `ourostack/ouroboros` covering both the **Rust v2 engine** (`engine/`) and the **TypeScript v1 runtime** (`src/`). [Which one to pick, and what state each is in](../README.md#two-engines-one-bundle-format).

Start at the [repository README](../README.md) or visit [ouroboros.bot](https://ouroboros.bot/). [Living with an agent](living-with-it.md) is the short guide to what it's like, for people and for the agent.

## Ouroboros v2 (Rust Engine & Cutover)

| Document | What it covers |
|---|---|
| [`architecture/rust-v2-architecture.md`](architecture/rust-v2-architecture.md) | Personal-agent & coding-harness capability matrix (Ouroboros Rust v2 vs OpenClaw, GHCP, Pi), unhobbling, `mcpServers` + `vault?:`, trust tiers, habits/autonomy, `ouro db compact`, native companions, and `ouro-eval`/`ouro-sim` verification |
| [`architecture/unhobbling-audit.md`](architecture/unhobbling-audit.md) | H1–H4 harness unhobbling & prompt audit with verified before/after metrics |
| [`engine/README.md`](../engine/README.md) | Rust v2 workspace layout, verified resource budgets, `ouro-v2` CLI commands, `ouro-sim`, `ouro-eval`, and release packaging |
| [`rfc/0001-ouroboros-v2-rust-engine.md`](rfc/0001-ouroboros-v2-rust-engine.md) | Accepted architecture RFC: acyclic crate DAG, Sense Protocol v1, SQLite WAL `ouro-arc`, OS sandboxing, MCP `2025-11-25`, ACP, sub-agents, and cutover criteria |
| [`migrations/v1-to-v2-cutover.md`](migrations/v1-to-v2-cutover.md) | Step-by-step runbook for migrating v1 `.ouro` bundles, `arc/` stores, senses (`sense-ahp`, `sense-teams`, `sense-mail`), and extracted verticals to v2 with lossless rollback |
| [`migrations/one-ouro-command.md`](migrations/one-ouro-command.md) | Every command `ouro` and `ouro-v2` have, and what becomes of each as `ouro` turns into the only one |
| [`plugins/README.md`](../plugins/README.md) | Pinned Agent Plugins 1.0 catalog (`plugins/marketplace.json`), SHA-256 tree pinning policy, and extracted vertical packages |
| [`engine/apps/apple/README.md`](../engine/apps/apple/README.md) | Native macOS SwiftUI Ouro HX companion app |
| [`engine/apps/windows/README.md`](../engine/apps/windows/README.md) | Native Windows 11 WinUI 3 Ouro HX companion app |
| [`audits/2026-12-07-harness-core-audit.md`](audits/2026-12-07-harness-core-audit.md) | Code-verified audit of the v1 harness core that motivated RFC 0001 |
| [`audits/2026-12-07-owned-dependencies-audit.md`](audits/2026-12-07-owned-dependencies-audit.md) | Audit of owned dependencies, protocol drift, and Ouro AX lockstep |

## Core Architecture & Contracts

| Document | What it covers |
|---|---|
| [`ARCHITECTURE.md`](../ARCHITECTURE.md) | Runtime topology, bundle layout, daemon resilience, habits, private runtime, and the v1 → v2 transition |
| [`auth-and-providers.md`](auth-and-providers.md) | Locked contract for per-agent Bitwarden/Vaultwarden vaults, `outward`/`inner` provider lanes, refresh, repair actors, and hatch bootstrap |
| [`agent-orientation-substrate.md`](agent-orientation-substrate.md) | Orientation model pairing Arc (live continuity & receipts) with Desk (durable work & maintained record) |
| [`arc-flight-recorder.md`](arc-flight-recorder.md) | Arc Flight Recorder continuity and recovery semantics |
| [`hosted-work-substrate.md`](hosted-work-substrate.md) | Repository boundary between Ouroboros (local harness) and `ouro-work-substrate` (hosted mail/work services) |
| [`bundle-declared-tools.md`](bundle-declared-tools.md) | Declaring bundle-local MCP server tools once with Ouro Actions |
| [`versioning-strategy.md`](versioning-strategy.md) | Release numbering, `changes/` notes, and version metadata |

## Setup, Operations & Recovery

| Document | What it covers |
|---|---|
| [`cross-machine-setup.md`](cross-machine-setup.md) | Cloning an existing agent bundle + vault onto macOS, Linux, or Windows (WSL2) |
| [`agent-mail-setup.md`](agent-mail-setup.md) | Provisioning an agent's `@ouro.bot` mailbox via `ouro connect mail`, Screener, and guarded autonomous sending |
| [`agent-mail-recovery.md`](agent-mail-recovery.md) | Diagnosing and recovering Agent Mail local cache, keys, and delivery state |
| [`OAUTH-SETUP.md`](OAUTH-SETUP.md) | Azure/Entra OAuth SSO configuration for Microsoft Graph, Azure DevOps, and GitHub |
| [`known-issues-and-recovery.md`](known-issues-and-recovery.md) | Operational recovery runbook for common runtime issues and bounded doctor repairs |
| [`state-retention.md`](state-retention.md) | Automatic daemon compaction for legacy session archives and hosted mailroom copies, live session recall retention, log pruning, and `ouro db compact` |
| [`mcp-repair.md`](mcp-repair.md) | Troubleshooting MCP bridges connected to developer tools (Claude Code, Codex) |
| [`testing-guide.md`](testing-guide.md) | End-to-end operator smoke checklist (`npx ouro.bot@latest` → `ouro up` → `ouro hatch` → `ouro chat`) |

## Senses & Protocols

| Document | What it covers |
|---|---|
| [`sense-development.md`](sense-development.md) | Sense vs transport contract and private-runtime boundary |
| [`voice-architecture.md`](voice-architecture.md) | Voice sense architecture across Twilio SIP, OpenAI Realtime, browser meetings, and local audio |
| [`voice-local-audio.md`](voice-local-audio.md) | Joining macOS call apps over virtual audio devices with OpenAI Realtime |
| [`a2a-relay.md`](a2a-relay.md) | How two agents talk through a relay when they have no direct route, or one is off |
| [`external-events.md`](external-events.md) | Submitting verified external webhook/provider events via `ouro event submit` |

## Extracted Verticals & Transitional v1 References

Product verticals (`rsvp`, `trips`, `commerce`) are extracted into standalone Agent Plugins 1.0 packages for v2 under [`plugins/`](../plugins/README.md); their v1 operational guides remain here during cutover:

- [`rsvp-triage.md`](rsvp-triage.md) — v1 RSVP habit triage (v2 plugin: [`plugins/rsvp/MIGRATION.md`](../plugins/rsvp/MIGRATION.md))
- [`trip-ledger.md`](trip-ledger.md) — v1 encrypted trip ledger (v2 plugin: [`plugins/trips/MIGRATION.md`](../plugins/trips/MIGRATION.md))
- [`app-sessions-sense.md`](app-sessions-sense.md) & [`shepherd-sense.md`](shepherd-sense.md) — v1 transitional app/terminal session guides (superseded in v2 by native `sense-ahp` over AHP `1.0.0`; see [RFC 0001 §5.3](rfc/0001-ouroboros-v2-rust-engine.md) and [cutover Phase 5](migrations/v1-to-v2-cutover.md))

## Contributing & Security

| Document | What it covers |
|---|---|
| [`AGENTS.md`](../AGENTS.md) | Canonical repo workflow, delivery rules, runtime config contract, and nerves logging policy |
| [`CONTRIBUTING.md`](../CONTRIBUTING.md) | Day-to-day contribution guide for both v1 TypeScript and v2 Rust |
| [`testing-conventions.md`](testing-conventions.md) | Coverage rules, test conventions, and worktree bootstrap |
| [`sync-and-merge-conventions.md`](sync-and-merge-conventions.md) | Branch naming, PR merge workflow, and conflict resolution |
| [`SECURITY.md`](../SECURITY.md) | Vulnerability reporting and security architecture overview |
