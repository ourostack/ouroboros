---
name: rsvp-triage
description: "Query event RSVP snapshots deterministically, run shadow refreshes, diagnose readiness and cutover safety without sending, and produce redacted incident bundles."
allowed-tools: rsvp_snapshot_read, rsvp_doctor, rsvp_refresh, rsvp_incident_bundle, rsvp_send_update
---

# RSVP Triage

Use this skill when inspecting or maintaining an agent's RSVP workflow through the standalone `rsvp` Agent Plugin 1.0.

## Workflow

1. **Check live readiness first.** Call `rsvp_doctor` with `strict: true` to inspect `rsvp/config.json`, AislePlanner coordinates and vault credentials, BlueBubbles attachment readiness, latest snapshot integrity, and cutover safety with zero outbound sends.
2. **Answer guest questions deterministically.** Always use `rsvp_snapshot_read` (`mode: "summary"` for totals/provenance, `mode: "query"` for guest names or status filters) instead of guessing from chat history. If the snapshot fails validation (`snapshot-invalid`), report the error and do not guess counts.
3. **Refresh before sending.** Call `rsvp_refresh` to fetch the latest AislePlanner state and compute a diff. `rsvp_refresh` never sends messages.
4. **Capture safe incident artifacts.** When diagnosing a failure, call `rsvp_incident_bundle`. Never paste raw chat GUIDs, BlueBubbles server URLs, cookies, or credentials into notes, issues, or chat.
5. **Respect cutover gates.** Only invoke `rsvp_send_update` when `rsvp/config.json` is already in `live` mode and `rsvp_doctor(strict=true)` proves no legacy sender is active. Never attempt to self-promote `shadow` mode to `live` (`rsvp_enable_live_cutover` is `person-only`).
