# Migrating Trips from Ouroboros v1 Core to Agent Plugin 1.0 (`trip-control` Aligned)

In Ouroboros v1, the encrypted trip ledger lived in `src/trips/{core,store}.ts` and `src/repertoire/tools-trip.ts`, duplicating `ourostack/ouro-work-substrate`'s `packages/work-protocol/src/trip.ts` and missing explicit `RSA_PKCS1_OAEP_PADDING`.

In Ouroboros v2, core `engine/` contains zero trip-ledger code. Bundles using Trips pin the standalone `trips` Agent Plugins 1.0 package aligned directly with `ouro-work-substrate`'s `apps/trip-control` and `packages/work-protocol/src/trip.ts`.

## Preserved Bundle Paths & Crypto Alignment

| Path / component | Contract |
|---|---|
| `<bundle>/trips/ledger.json` | v1 local-first keypair record (`schemaVersion: 1`, `ledger`, `privateKeyPem`) — **never silently deleted or overwritten** |
| `<bundle>/trips/records/<tripId>.json` | Encrypted `TripRecord` payloads (`trip_<id>` matching `^trip_[a-zA-Z0-9._-]{1,128}$`) — preserved untouched |
| Envelope algorithm | `RSA-OAEP-SHA256+A256GCM` with **explicit `RSA_PKCS1_OAEP_PADDING`** (`oaepHash: "sha256"`) so Cloudflare `workerd` (`apps/trip-control`) and local runtimes decrypt identically and reject PKCS1 v1.5 ciphertexts |

## Key Custody, Existing-Ledger Migration, Recovery & Conflict Handling

1. **Existing v1 local-first ledger preservation:**
   - Before enabling hosted `trip-control` sync, import the existing v1 `<bundle>/trips/ledger.json` (`keyId`, `publicKeyPem`, `privateKeyPem`) into the owning agent's vault (`runtime/config` -> `trips.ledgers[<keyId>]`).
   - Do **not** blindly call hosted `POST /v1/trip-ledgers/ensure` and overwrite local `ledger.json`: `ensure` generates a fresh keypair and returns its private key exactly once, which would orphan existing encrypted `trips/records/*.json` unless the old private key stays in vault custody!
   - Keep every historical `keyId` private key in the vault so records encrypted under v1 keys remain decryptable alongside any newly provisioned hosted key.
2. **Recovery after a lost one-time hosted key response:**
   - Because hosted `trip-control` never stores or re-emits private keys, a lost one-time key cannot decrypt blobs already encrypted to that `keyId`.
   - `trip_ledger_ensure(syncHosted=true)` fails closed with `hosted-key-mismatch` rather than silently overwriting data. An operator resolves this by rotating to a new `keyId` for future writes while preserving existing unrecoverable ciphertexts untouched for audit.
3. **Offline operation and conflict handling:**
   - Local reads (`trip_read`) and encrypted local writes (`trip_save`, `trip_leg_mutate`) continue working offline against `<bundle>/trips/records/<tripId>.json` once the vault key is loaded in memory.
   - When syncing against hosted `trip-control` (Azure Blob / local file store with optimistic ETag concurrency), any stale write returns `etag-conflict`; the caller re-reads, re-previews, and merges explicitly instead of last-write-wins clobbering.

## v1 to v2 Cutover Steps

1. Run `ouro-v2 doctor --bundle ~/AgentBundles/<agent>.ouro --json` and verify `<bundle>/trips/` is detected cleanly.
2. Pin and enable `trips` from `plugins/marketplace.json` in `plugins.lock.json` and `agent.json`.
3. Import any existing v1 `trips/ledger.json` private key into the agent's vault (`runtime/config`) and verify every existing record under `trips/records/` decrypts cleanly via `trip_read(view="list")` and `trip_read(view="record")` using `RSA_PKCS1_OAEP_PADDING`.
4. Verify a round-trip preview-then-apply edit (`trip_leg_mutate(mode="preview")` -> `mode="apply"`) and `trip_read(view="calendar")` before retiring the v1 bundle runtime.

## Rollback

Because `<bundle>/trips/records/<tripId>.json` keeps the exact `EncryptedTripPayload` JSON schema and existing v1 keys are never deleted, rolling back only requires restoring the v1 engine marker and keeping `trips/ledger.json` intact until v2 cutover is verified.
