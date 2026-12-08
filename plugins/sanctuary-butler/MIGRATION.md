# Migrating Sanctuary / Butler from Ouroboros v1 Core to Agent Plugin 1.0

In Ouroboros v1, Sanctuary/Butler household stewardship lived across `src/products/butler.ts`, `src/repertoire/tools-unraid.ts`, `src/repertoire/tools-sanctuary-host.ts`, `src/repertoire/tools-house-care.ts`, `src/repertoire/butler-status.ts`, and `src/heart/daemon/sanctuary-*`.

In Ouroboros v2, core `engine/` contains zero Sanctuary or Unraid code. Household Butler deployments load the standalone `sanctuary-butler` Agent Plugins 1.0 package pinned by exact commit SHA and `ouro-plugin-tree/1` SHA-256 digest in `plugins.lock.json`.

## Preserved Bundle Layout (Never Deleted by Migration)

Every existing Butler `.ouro` bundle path stays untouched on disk during and after v2 cutover:

| Bundle path | Role |
|---|---|
| `house/house.json` | Household display metadata and owner display name |
| `tool-profiles.json` | Relationship capability profile versions and overrides |
| `state/policy/steward.json` | Desired container states and time-bounded standing restart grants |
| `state/house-sweep/` | Sweep ledger and 7-day finding deduplication state |
| `habits/sanctuary-health.md` | Supercronic-attested periodic health sweep habit |
| `awaiting/house-care-sweep.md` | Daily scheduled house-care sweep await |

## Security & Authority Invariants Carried Forward

1. **Tokenless Telegram custody:** The resident Butler process holds no `telegramBotToken` in `runtime/config` or `runtime/machines/<machine-id>/config`. The out-of-process root authority gateway retains sole custody of the bot token and verifies the owner's pinned chat/user identity.
2. **Root host execution isolation:** `sanctuary_host_execute` only submits a canonical proposal to the out-of-process root approval authority (`workingDirectoryProfile: "host.root.v1"`, `environmentProfile: "host.clean.v1"`). Resident execution is forbidden, and `sanctuary_root_approve` is `person-only`.
3. **Capability profiles (`contracts/capability-profiles.json`):** Enforce `sanctuary-owner`, `sanctuary-household`, `sanctuary-event`, and `sanctuary-agent-peer` tool and scope boundaries at the plugin/host policy layer.
4. **Scheduled loops:** Preserve Supercronic attestation on `sanctuary-health` (zero paid model turns on cron fire), the protective `sanctuary-usenet` spend-guard pause event source, and the daily `house-care-sweep` await with 7-day dedupe.
5. **A2A delegation audit notices:** Delegated commands from trusted `sanctuary-agent-peer` agents continue announcing directly to the owner's Telegram chat before execution.

## v1 to v2 Cutover Steps

1. **Verify bundle readiness on v2:**
   ```bash
   ouro-v2 doctor --bundle ~/AgentBundles/<butler>.ouro --json
   ouro-v2 migrate-arc --bundle ~/AgentBundles/<butler>.ouro --json
   ```
2. **Pin and enable `sanctuary-butler`:** Add the pinned `sanctuary-butler` commit + `ouro-plugin-tree/1` SHA-256 entry from `plugins/marketplace.json` to `plugins.lock.json`, configure the standalone `sanctuary-butler-mcp` binary on the NAS host, and enable the plugin in `agent.json`.
3. **Verify credentials in the agent vault:** Confirm Unraid read/restart API keys and media-service credentials live in the agent's Bitwarden/Vaultwarden vault (`runtime/config` / `runtime/machines/<machine-id>/config`) and confirm NO `telegramBotToken` exists in resident config.
4. **Prove all four capability profiles before live cutover:**
   - Run `sanctuary_unraid_inspect(scope='containers')` and `sanctuary_house_sweep` as `sanctuary-owner`.
   - Verify `sanctuary-household` is refused (`not-allowed`) on `sanctuary_container_logs`, `sanctuary_unraid_inspect(scope='notifications')`, and `sanctuary_restart_container`.
   - Verify `sanctuary-agent-peer` is refused on `sanctuary_host_execute` and `sanctuary_restart_container`.
   - Verify `sanctuary_host_execute` suspends for an owner-signed root permit and never executes inside the resident process.

## Rollback

Until `ouro migrate cleanup` runs, all v1 `arc/` files and Sanctuary bundle state remain intact. To roll back, disable the plugin entry in `agent.json`, remove `state/ouro.db`, restore the `bundle-meta.json` v1 marker, and restart the v1 Unraid container image.
