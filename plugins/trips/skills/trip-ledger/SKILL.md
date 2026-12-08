---
name: trip-ledger
description: "Maintain encrypted, provenance-backed trip records aligned with ouro-work-substrate trip-control using preview-then-apply leg edits and calendar projections."
allowed-tools: trip_ledger_ensure, trip_read, trip_save, trip_leg_mutate
---

# Trip Ledger

Use this skill whenever reading, updating, or cross-checking travel itineraries through the standalone `trips` Agent Plugin 1.0.

## Rules

1. **Read from the ledger, never stale prose.** Start with `trip_read(view="list")` or `trip_read(view="calendar")` before answering dates, gaps, confirmation codes, or booking changes.
2. **Require provenance on every leg.** Every leg fact must carry `TripEvidence` (`messageId`, `reason`, `recordedAt`, `discoveryMethod`: `extracted`, `inferred`, or `operator_supplied`). Never overwrite an `extracted` booking-confirmation fact with an `inferred` guess without operator confirmation.
3. **Preview before mutating existing state.**
   - Call `trip_save(mode="preview")` before replacing an existing `TripRecord`, verify the diff, then apply with the returned `preview_token` and `write_reason`.
   - Call `trip_leg_mutate(mode="preview")` before applying `update` or `remove` on a leg. Use `attach_evidence` directly when only adding source mail proof.
4. **Never expose private key material.** Never attempt to print or export raw ledger private keys (`trip_export_private_key` is `person-only`).
