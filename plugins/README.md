# Ouroboros v2 Agent Plugins 1.0 (`plugins/`)

This directory holds the pinned [Agent Plugins 1.0](https://agent-plugins.org/) catalog for Ouroboros v2 ([`marketplace.json`](marketplace.json)), separating optional product verticals and host bridges cleanly from the core Rust engine (`engine/`).

## Integrity & Pinning Policy

Every plugin and skill loaded by Ouroboros v2 requires cryptographic pinning — unpinned mutable branch refs (`main`, `master`, `HEAD`, `latest`, `next`, `canary`) are rejected by both `ouro-tools` and CI:

- **In-repo verification:** Each package in [`marketplace.json`](marketplace.json) is checked against its deterministic `ouro-plugin-tree/1` SHA-256 tree digest, strict path containment (§4.1), and Ouro Actions consent contracts (`read`, `write`, `consequential`, `person-only`).
- **Remote installation (`plugins.lock.json`):** Remote git sources must pin both an exact **40-character commit SHA** and a **64-character `sha256` tree digest**.

## Plugin Catalog

| Plugin | Category | Contract | Purpose | Guide |
|---|---|---|---|---|
| [`ouroboros-agent`](ouroboros-agent/) | `agent-bridge` | `ouroboros-agent/1` | Expose any Ouroboros v2 agent persona to Copilot CLI, Claude Code, Codex, or ACP hosts over MCP `2025-11-25` (`send_message`, `check_response`, `status`, `ouro_status` + `ui://ouro/status` App View, `ouro_search`, `ouro_delegate`) | [`ouroboros-agent/README.md`](ouroboros-agent/README.md) |
| [`sanctuary-butler`](sanctuary-butler/) | `extracted-vertical` | `sanctuary-butler/1` | Standalone Unraid/NAS authority and Butler household deployment contract, capability profiles, and migration guide | [`sanctuary-butler/MIGRATION.md`](sanctuary-butler/MIGRATION.md) |
| [`rsvp`](rsvp/) | `extracted-vertical` | `rsvp/1` | Standalone event RSVP snapshot querying, shadow refresh, and triage skill | [`rsvp/MIGRATION.md`](rsvp/MIGRATION.md) |
| [`trips`](trips/) | `extracted-vertical` | `trips/1` | Standalone encrypted trip ledger aligned with `ouro-work-substrate` trip-control | [`trips/MIGRATION.md`](trips/MIGRATION.md) |
| [`commerce`](commerce/) | `extracted-vertical` | `commerce/1` | Standalone digest-bound purchase mandates, Stripe Issuing virtual cards, and travel bookings with `consequential` & `person-only` consent refusals | [`commerce/MIGRATION.md`](commerce/MIGRATION.md) |
| [`hackamore-bridge`](hackamore-bridge/) | `optional-bridge` (`darwin`) | `computer-use/1` | Optional macOS accessibility-tree computer use wrapping pinned `ourostack/hackamore` (`v0.1.435`) | [`hackamore-bridge/MIGRATION.md`](hackamore-bridge/MIGRATION.md) |

## Validating Plugins Locally

```bash
node scripts/validate-v2-plugins.mjs
node scripts/validate-v2-plugins.mjs --self-test
```

For full cutover steps from v1 in-core verticals to these plugins, see [`docs/migrations/v1-to-v2-cutover.md`](../docs/migrations/v1-to-v2-cutover.md).
