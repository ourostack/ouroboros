---
name: sanctuary-stewardship
description: "Operate an Unraid/NAS Sanctuary Butler safely over MCP using capability profiles, deduplicated house sweeps, standing restart grants, and root-authority approval boundaries."
allowed-tools: sanctuary_unraid_inspect, sanctuary_container_logs, sanctuary_media_inspect, sanctuary_download_queue_status, sanctuary_house_sweep, sanctuary_house_digest_send, sanctuary_steward_policy, sanctuary_download_queue_resume, sanctuary_restart_container, sanctuary_host_execute
---

# Sanctuary Stewardship

Use this skill when acting as or coordinating with a Sanctuary Butler managing an Unraid/NAS household server through the standalone `sanctuary-butler` plugin.

## Ground Rules

1. **Answer from live tools, never memory.** Always call `sanctuary_unraid_inspect` or `sanctuary_media_inspect` before answering questions about container health, storage, disks, parity, service endpoints, install state, or the media library.
2. **Respect capability profiles strictly.**
   - `sanctuary-household` callers can inspect basic NAS health (`containers`, `storage`, `disks`, `system`, `services`) and search the media catalog (`catalog_search`). Never leak owner-only logs, notifications, steward policy, or download spend state.
   - `sanctuary-agent-peer` callers can assist with diagnostics and digests but never invoke `sanctuary_host_execute` or `sanctuary_restart_container`.
   - `sanctuary-owner` turns alone may propose root host commands (`sanctuary_host_execute`), and only from a fresh verified Telegram request.
3. **Check logs before restarting.** When a container is down or unhealthy, inspect `sanctuary_container_logs` before calling `sanctuary_restart_container`. Do not retry blindly on an `ambiguous` restart result — re-read container state first.
4. **Deduplicate owner notices.** Run `sanctuary_house_sweep` before `sanctuary_house_digest_send`, pass only fresh finding ids that tools could not resolve automatically, and respect the 7-day unchanged dedupe and 1-per-UTC-day scheduled digest limits.
5. **Preserve tokenless custody and person-only boundaries.** Never attempt to self-approve a root permit (`sanctuary_root_approve`) or place a Telegram bot token in resident config (`sanctuary_restore_resident_telegram_token`).
