# Bundle State Retention

The Ouroboros daemon automatically compacts inactive legacy session archives and leftover local mail copies inside `~/AgentBundles/<agent>.ouro/state/` while keeping live session history intact for recall.

## Daemon Schedule & Telemetry

The v1 daemon schedules `runAgentStateRetention` (`src/heart/daemon/state-retention.ts`) for home-bundle agents returned by `listHomeBundleAgents`: enabled, manageable agents homed on this machine, plus unclaimed agents when the machine holds no home.

- **Schedule:** The first pass runs 10 minutes after daemon start (`STATE_RETENTION_FIRST_DELAY_MS`) so restarts stay fast, and subsequent passes run every 24 hours (`STATE_RETENTION_INTERVAL_MS`) after the prior pass finishes. The timer is unref'd and cleared when the daemon stops.
- **Fault isolation:** Retention runs one agent at a time. A failure on one agent logs an error event and lets the remaining agents run.
- **Counts-only telemetry:** Retention never logs file paths or raw error messages. Each pass emits structured nerves events:
  - `daemon.state_retention_session_archives` (`agent`, `compacted`, `skippedRecent`, `failed`, `bytesBefore`, `bytesAfter`)
  - `daemon.state_retention_mailroom` (`agent`, `store`, `compacted`, `skippedRecent`, `failed`, `bytesBefore`, `bytesAfter`)
  - `daemon.state_retention_mailroom_proven_copies` (`agent`, `checked`, `deleted`, `bytesFreed`, `notInBlob`, `mismatched`, `unconfirmed`, `localInvalid`, `changed`, `deferred`) — emitted only when the agent's mail is hosted and its Blob container opens
  - `daemon.state_retention_error` (`level: "warn"`, `agent`, `errorCode`) — logs only an errno code or `"unknown"`

## Legacy Session Archives (`state/sessions/**/*.archive.ndjson`)

Session events inside `<session>.json` replaced `.archive.ndjson` history files; nothing in the harness writes or reads `*.archive.ndjson`.

`compactLegacySessionArchives` recursively scans `state/sessions/` for regular files ending in `.archive.ndjson`:

- **Idle threshold:** Files modified within the last 7 days stay untouched (`skippedRecent`).
- **Verified compression:** Older archives stream through gzip (level 6) to `<file>.gz.tmp-<pid>` while computing the uncompressed input SHA-256 digest. Before removing the original `.archive.ndjson`, retention gunzips the new file to verify an exact SHA-256 round-trip match, confirms the source file's size and modification time are unchanged, and renames the temp file into `<file>.archive.ndjson.gz`.
- **Interrupted passes and failures:** If a previous pass already wrote `<file>.archive.ndjson.gz`, the next pass unlinks the uncompressed original only when the existing gzip decompresses to the exact SHA-256 of the unchanged source. Unreadable files, mismatched gzips, or files modified mid-compression remain untouched and increment `failed`.
- **Scope:** Compressed `.archive.ndjson.gz` files stay on disk and remain readable with `gunzip`. Live `<session>.json` files and symlinks are skipped.

## Hosted Mailroom Local File Store (`state/mailroom/`)

Retention checks the daemon's in-memory runtime config (`mailroomStoreFromRuntimeConfig`, without calling the vault per pass) to classify each agent's mail store: `"hosted"` when `mailroom.azureAccountUrl` is set, `"local"` when runtime config is loaded without an Azure account URL, and `"unknown"` when runtime config cannot be read.

When the store is `"local"` or `"unknown"`, retention leaves `state/mailroom/` untouched. When the store is `"hosted"`, each daily pass runs two steps:

1. **Compress idle local copies (`compactUnusedMailroomFileStore`):** Regular files directly inside `state/mailroom/messages/` and `state/mailroom/raw/` (excluding `.gz` and `.gz.tmp-*`) unmodified for at least 30 days are streaming-gzipped with the same SHA-256 gunzip round-trip and unchanged-source verification before removing the uncompressed original. `registry.json`, other files under `state/mailroom/`, and `state/mail-search/` stay untouched. To read the local file store again, `gunzip` those files first.
2. **Prune Blob-proven copies (`pruneProvenMailroomCopies`):** After compression, retention opens the agent's Azure Blob container read-only (`openHostedMailCopies`, using `mailroom.azureContainer` or `"mailroom"`) and checks up to 5,000 `.json.gz` files in `state/mailroom/messages/` per pass (`deferred` counts the rest for subsequent daily passes). Retention deletes a local pair (`raw/<id>.eml.gz` first, then `messages/<id>.json.gz`) only when all four checks hold:
   - the local `.json.gz` record and its referenced file inside `state/mailroom/raw/` decompress cleanly and the raw bytes match the record's `rawSha256` and `rawSize`;
   - Azure Blob contains `messages/<key>.json` under the hosted storage key (`hostedMessageStorageId`) or the local `id` with the same `rawSha256` and `rawSize`;
   - that Blob record's `rawObject` exists in Azure Blob with a size greater than 0 bytes;
   - neither local file's size nor modification time changed while the check ran.

If a copy fails any check (`notInBlob`, `mismatched`, `unconfirmed` on Blob errors, `localInvalid`, or `changed`), or if the Blob container cannot be opened, the local files stay on disk. Retention performs read-only lookups against Azure Blob and never writes to it.

## Live Session Recall, Daemon Logs & Rust v2 Storage

- **Live v1 sessions (`state/sessions/.../<session>.json`, including `state/sessions/self/inner/dialog.json`):** Each turn trims the active provider projection (`projection.eventIds`) to the context token budget (`maxTokens * (1 - contextMargin / 100)`) and keeps at most 20 idle rest-only heartbeat turns in the projection (`IDLE_REST_ONLY_KEEP_TURNS`). On save, individual event string content is capped at 256 KiB characters (`EVENT_CONTENT_MAX_CHARS`), and superseded text `system` prompts no longer referenced by the projection, event relations, or approval checkpoints are dropped (`dropSupersededSystemPrompts`). Non-system conversation events remain in `envelope.events` outside the projection without an age or count cap so session-tail recall (`summarizeSessionTail`) keeps conversation history available.
- **Daemon logs (`state/daemon/logs/` and `~/.ouro-cli/daemon/logs/`):** Run `ouro logs prune --agent <name>` to rotate active `.ndjson` and `.log` streams in a validated `<name>.ouro` bundle (default 25 MB threshold, 5 gzipped historical generations). The running daemon also rotates its own `~/.ouro-cli/daemon/logs/ouro-daemon-stdout.log` and `ouro-daemon-stderr.log` at start and every 5 minutes using copy-and-truncate so open `O_APPEND` descriptors stay valid under launchd, systemd, and SysV (20 MiB cap with 2 backups by default, or 5 MiB with 1 backup when the log volume is smaller than 2 GiB), emitting counts-only `daemon.stdout_log_rotated` telemetry only when a file rotates.
- **Rust v2 continuity store (`state/ouro.db`):** In Rust v2 (`ouro-v2`), operational audit rows accrue in `flight_events` inside git-ignored SQLite WAL `state/ouro.db`. Run `ouro db compact --agent <agent> --retain-days 30 --json` (optionally with `--max-rows <n>`) to prune old rows, run `VACUUM`, and truncate the WAL file.
- **Rust v2 daemon diagnostics:** `arc_query` with `{"table":"daemon_events"}` reads the newest warnings, errors and engine turn boundaries first, even after restart. `state/ouro.db` keeps the last 512 such events by insertion order, without message text, error details, tool arguments or session IDs. `turn_id` pairs a `turn_start` with its `turn_end` (warning level on error); a resume gets a new pair. The `turn_preparation` row with the same `turn_id` says in `preparation` how many milliseconds each step took before the turn started, from when its sense host or the engine took it up. The `host` step is the sense host's: waiting for a model, checking the sender and reading attachments, and on Windows waiting for a foreground command to leave the session. The `friends` step is telling the `friends` server what the person wrote, and waiting for the MCP servers to start when they aren't running. `finished` is false when the turn stopped before it started. The row is written once the turn starts or stops, so one that is still getting ready has none yet. Resumes after an approval, sub-agents and a habit another turn starts with `run_habit_now` have no such row. To find warnings alone, use `SELECT ts_ms, component, kind FROM daemon_events WHERE level = 'warn' ORDER BY seq DESC`. The daemon keeps only the latest 256 event summaries in memory and queues up to 256 diagnostics while the store opens or is in use.
- **Rust v2 usage ledger (`state/ouro.db` counters):** Each use of an agent's tools, CLI commands, MCP tools and skills, and each render of a system-prompt section, adds to day-bucketed, counts-only counters named `use:<day>:<kind>:<name>:<metric>` (no arguments, output or message text; a CLI word that isn't a command counts as `unknown-command`; a prompt section also adds its size in bytes). When a chat's silent request was sent a second time, the tokens of the one that was dropped are counted by model in `model-use:<day>:<model>:<metric>`; `ax usage` lists them under `dropped_model_requests`. How long each finished step of a turn or a sub-agent took is added up in `step-time:<day>:<who>:<part>:<metric>`, with the longest kept; `ax usage` lists it under `step_times`. Steps include waiting for sub-agents, whose own steps are counted too, so don't add the two together. What runs after an approval or a refusal is a step of its own. A step still running, or cut off by a restart, isn't counted. Day buckets older than 90 days are deleted as new days arrive. The running daemon is their one writer; `ouro ax usage --agent <agent> --json` reads them.
