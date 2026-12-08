# Migrating RSVP from Ouroboros v1 Core to Agent Plugin 1.0

In Ouroboros v1, the event RSVP vertical lived across `src/rsvp/*` (~5.9k LOC), `src/repertoire/tools-rsvp.ts`, and daemon CLI commands (`ouro rsvp doctor`, `refresh`, `replay`, `cutover`, `incident`).

In Ouroboros v2, core `engine/` contains zero RSVP or AislePlanner code. Bundles that use RSVP pin and enable the standalone `rsvp` Agent Plugins 1.0 package without losing existing snapshots, receipts, or habits.

## Preserved Bundle Paths & Vault Contract

| Location | Contents | Migration behavior |
|---|---|---|
| `<bundle>/rsvp/config.json` | `rsvp-config/v1` schema (`mode: "shadow" \| "live"`, `source: { kind: "aisleplanner", weddingId, eventId }`, `credentialRef`, `bluebubblesRoute`, optional `cutover.legacyRoot`) | Preserved untouched on disk |
| `<bundle>/state/rsvp/` | Native RSVP snapshots, baselines, imports, diffs, and refresh receipts | Preserved untouched on disk |
| `<bundle>/state/senses/bluebubbles/outbound/` | Outbound idempotency, route proof, and delivery receipts | Preserved untouched on disk |
| Vault `runtime/config` -> `rsvp.aisleplanner` | AislePlanner `username` and `password` | Unchanged; never copied to disk |
| Vault `runtime/machines/<machine-id>/config` -> `bluebubbles` | BlueBubbles `serverUrl` and `password` for attachment checks | Unchanged; read by host/plugin readiness check |

## Scheduled Habit & Safety Continuity

- **Shadow-first refresh:** Scheduled RSVP habits invoke `rsvp_refresh` (strictly no-send) to persist verified snapshots and diffs.
- **Cutover gate:** Outbound chat delivery (`rsvp_send_update`) requires `mode: "live"` in `rsvp/config.json`, an explicit idempotency key, and passing `rsvp_doctor(strict=true)` proving no legacy LaunchAgent, running process, or legacy send path remains active.
- **Person-only promotion:** Switching `mode` from `shadow` to `live` (`rsvp_enable_live_cutover`) remains strictly human-confirmed.
- **Replay & smoke verification:** Repo-safe replay fixtures (`searchIndex: false`, `vectorIndex: false`, no live transcripts or secrets) continue running in the standalone RSVP plugin's own test suite before any live send.

## v1 to v2 Cutover Steps

1. Run `ouro-v2 doctor --bundle ~/AgentBundles/<agent>.ouro --json` and confirm `rsvp/config.json` is detected as requiring the extracted `rsvp` plugin.
2. Add the pinned `rsvp` entry from `plugins/marketplace.json` (commit SHA + `ouro-plugin-tree/1` SHA-256) to `plugins.lock.json` and enable `rsvp` in `agent.json`.
3. Verify `rsvp_doctor(strict=true)` passes all five checks (`rsvp.native_config`, `rsvp.aisleplanner_source`, `rsvp.aisleplanner_credentials`, `rsvp.bluebubbles_route`, `rsvp.bluebubbles_attachment`).
4. Run a no-send `rsvp_refresh` and verify `rsvp_snapshot_read(mode="summary")` and `rsvp_snapshot_read(mode="query", status="pending")` return expected deterministic results before enabling any live delivery.

## Rollback

Disable the `rsvp` plugin in `agent.json` and keep `rsvp/config.json` in `shadow` mode; all v1 `state/rsvp/` baselines and snapshots remain untouched for immediate v1 fallback.
