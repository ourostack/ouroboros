# RFC 0001: Ouroboros v2 Rust Engine

- **Status:** Accepted (2026-12-07)
- **Target repository:** `ourostack/ouroboros`
- **Primary readers:** Engineering agents and maintainers implementing Ouroboros v2 crates, senses, companion surfaces, and CI gates
- **Companion audits:** [`docs/audits/2026-12-07-harness-core-audit.md`](../audits/2026-12-07-harness-core-audit.md), [`docs/audits/2026-12-07-owned-dependencies-audit.md`](../audits/2026-12-07-owned-dependencies-audit.md)

Ouroboros v2 replaces the TypeScript runtime in `src/` with a clean-sheet, multi-crate Rust Cargo workspace under `engine/`, while preserving 100% compatibility with existing `.ouro` agent bundles and moving every channel and extension behind language-agnostic protocol boundaries. Both `engine/` and `src/` coexist on `main` during the transition; `src/` accepts survival patches only and retires once shadow and replay evaluations prove v2 matches or beats v1 on every functional, resource, and reliability gate.

## 1. Why a clean Rust v2 engine

The TypeScript runtime proved the product model — portable `.ouro` bundles, digest-bound approvals, multi-channel senses, a long-lived daemon, signed agent-to-agent (A2A) messaging, and a real evaluation stack — but its implementation now fights daily reliability and maintenance. A runtime starts with its memory model, dependency tree, and process boundary, and patching around a 281.4k-line Node.js codebase cannot fix its floor:

- **Single-file bloat and split turn paths.** `cli-exec.ts` (10,391 lines), `twilio-phone.ts` (6,253), `bluebubbles/index.ts` (5,767), and `core.ts` (3,833) mix transport framing, approval checkpoints, and policy inside one file, while CLI, shared-turn senses, and approval-resume assemble turns through three different code paths.
- **Missing harness fundamentals.** Context management trims oldest messages and can wipe history to `[]` with zero non-test callers for `beforeTrim`; shell execution runs unsandboxed `exec`; MCP is stdio-only `2024-11-05` tools-only; plugins and skills clone unpinned `main` branches; `arc` uses non-atomic `writeFileSync` and swallows parse errors; and there is no user-configurable agent-turn hook API or in-process sub-agent spawn.
- **Provider and packaging drag.** The `openai` SDK shapes the internal message model across 51 files, forcing per-turn translation of Anthropic thinking blocks and deferred tools; native `better-sqlite3`, end-of-life React 17 and Ink 3, and shell-string `npm install` updates inflate install weight and break behind lagging npm mirrors.
- **Runtime noise and resource instability.** Without a deterministic core outbound router and non-LLM pause switch, provider 429 storms flood chat channels and block even pause commands; unrotated logs and unbounded private-runtime archives fill small disks; and 16 Vitest shards still carry 14+ open 5-second timeout flakes.

Building `engine/` in Rust solves all four classes together: one statically bundled SQLite WAL engine, native OS sandboxing, a single unified turn loop with provider-native message IR, <= 35 MB idle daemon memory, millisecond CLI startup, deterministic fault-injection simulation in CI, and single signed binaries with no Node.js runtime requirement for core execution.

## 2. Multi-crate Cargo workspace and acyclic dependency graph

All v2 Rust code lives in a Cargo workspace rooted at `engine/Cargo.toml`, with shared libraries under `engine/crates/` and first-party isolated sense binaries under `engine/senses/`.

### Toolchain and workspace hygiene rules

- **Edition and toolchain.** Pin Rust edition `2024` and an exact stable toolchain in `engine/rust-toolchain.toml`.
- **Safety and error lints.** Enforce `unsafe_code = "forbid"` at the workspace level; only `ouro-sandbox` may allow narrowly scoped `unsafe` FFI blocks for OS sandbox syscalls, each guarded by a safety comment and unit test. Deny `clippy::unwrap_used`, `clippy::expect_used`, and `clippy::panic` in non-test production code.
- **Zero environment-variable configuration.** Consistent with `AGENTS.md`, accept configuration through CLI arguments, `agent.json`, vault coordinates, or committed config files rather than undocumented environment variables.
- **Acyclic DAG enforcement.** CI runs a workspace dependency check over `cargo metadata` plus `cargo deny` on every pull request and rejects any cyclic dependency, upward layer import, or forbidden direct dependency (such as core crates importing a sense plugin).

### Dependency graph (layers 0 to 5)

```text
Layer 5 (CI & Verification)
  ouro-sim    ouro-eval
      │           │
      ▼           ▼
Layer 4 (Binaries & Isolated Plugins)
  ouro-daemon   ouro-cli   engine/senses/{sense-ahp, sense-teams, sense-imessage,
      │             │                     sense-telegram, sense-mail, sense-voice, sense-a2a}
      │             │ (IPC to daemon)                       │
      ▼             │                                       ▼
Layer 3 (Core Host & Sense SDKs)                 ┌──────────────────────┐
  ouro-sense-host   │                            │  ouro-chat-sense     │
      │  (IPC over Sense Protocol v1) ◄──────────┼──► ouro-voice-sense  │
      │             │                            └──► ouro-sense-sdk    │
      ├─────────────┴────────┐                              │
      ▼                      ▼                              │
Layer 2 (Tools & Protocols)                                 │
  ouro-tools             ouro-mcp                           │
      │                      │                              │
      ├─────────┬────────────┘                              │
      ▼         ▼            ▼                              │
Layer 1 (State, Mind, Providers)                            │
  ouro-arc   ouro-mind   ouro-providers                     │
      │          │              │                           │
      └──────────┼──────┬───────┴───────────────────────────┘
                 ▼      ▼
Layer 0 (Foundation & Contracts)
  ouro-core   ouro-sandbox   ouro-friends (external Rust core crate)
```

### Crate inventory and strict allowed dependencies

| Layer | Crate | Path | Allowed workspace dependencies | Owns |
|---|---|---|---|---|
| 0 | `ouro-core` | `engine/crates/ouro-core` | none | Canonical IDs, provider-native message IR, Ouro AX descriptors, turn events, errors, vault coordinates, secret redactor, deterministic `Clock`/`Rng`/`Fs`/`Net` traits, OTel and counts-only telemetry primitives, and the execution callback traits `ModelExecutor`, `SubagentSpawner`, and `ToolExecutor` (traits only, no implementations) |
| 0 | `ouro-sandbox` | `engine/crates/ouro-sandbox` | `ouro-core` | Native OS process confinement (macOS Seatbelt, Linux Landlock + seccomp-bpf, Windows Restricted Token/Job Object/AppContainer), optional OCI container backend, credential-masking proxy |
| 0 | `ouro-friends` | External crate (`ourostack/friends`, pinned in `Cargo.lock`) | `ouro-core` (schema traits only, or standalone) | Friend records, trust ladder, consent grants, DID/Ed25519/X25519 identity, signed/sealed A2A envelopes, dual-key rotation, CAS store, fail-closed imprint (also exported to TypeScript via N-API/WASM as `@ouro.bot/friends`) |
| 1 | `ouro-arc` | `engine/crates/ouro-arc` | `ouro-core` | Bundled SQLite WAL stores (`state/ouro.db`), deterministic `arc/` snapshot exporter, continuity state (obligations, cares, episodes, presence, attention), inbound/turn-attempt journals, digest-bound approval ledger, outbound notice dedup/rate-limit store, persistent background job registry, flight recorder, v1 `arc/` importer |
| 1 | `ouro-mind` | `engine/crates/ouro-mind` | `ouro-core`, `ouro-arc`, `ouro-friends` | `.ouro` bundle manifest loader/validator, `psyche/` assembly, prompt budgeting, provenance/scrutiny guards, `desk/_record/` diary/notes reader/writer, LLM summarizing compaction engine and mandatory `beforeTrim` flush coordinator (both call models only through the `ModelExecutor` trait from `ouro-core`) |
| 1 | `ouro-providers` | `engine/crates/ouro-providers` | `ouro-core` | Provider-native streaming clients (Anthropic, GitHub Copilot, OpenAI/Codex, Azure, MiniMax, generic OpenAI-compatible), dynamic `/models` catalog, prompt caching, adaptive thinking replay, `defer_loading`, opt-in failover chains |
| 2 | `ouro-mcp` | `engine/crates/ouro-mcp` | `ouro-core`, `ouro-arc` | MCP `2025-11-25` client (stdio, Streamable HTTP, OAuth 2.1, tools/resources/prompts/sampling/roots/elicitation/`list_changed`, digest checks, vault env injection) and server (`ouro mcp-serve` stdio + Streamable HTTP + MCP App Views) plus Desk MCP lifecycle |
| 2 | `ouro-tools` | `engine/crates/ouro-tools` | `ouro-core`, `ouro-arc`, `ouro-mind`, `ouro-sandbox`, `ouro-mcp`, `ouro-friends` | Built-in AX-declared tool registry, sandboxed shell and persistent background jobs, sub-agent spawn/await/cancel tool front-ends (spawning goes through the `SubagentSpawner` trait from `ouro-core`) and the `ToolExecutor` implementation for built-in tools, deterministic standing-authority/provenance/verify-before-relay gates, digest-bound approval checks, declarative user turn hooks |
| 3 | `ouro-sense-host` | `engine/crates/ouro-sense-host` | `ouro-core`, `ouro-arc`, `ouro-mind`, `ouro-providers`, `ouro-tools`, `ouro-mcp`, `ouro-friends` | Single unified turn loop, in-process sub-agent scheduler (the `SubagentSpawner` implementation), conversation locks, inbound/turn-attempt recovery, deterministic outbound notice router + non-LLM pause switch, friend adapter, mobile-safe media pipeline, Composed UI fallback, Sense Protocol v1 supervisor |
| 3 | `ouro-sense-sdk` | `engine/crates/ouro-sense-sdk` | `ouro-core` | Shared out-of-process Sense Protocol v1 client/transport library (Unix socket, Windows named pipe, stdio), framing, handshake, health, backpressure, graceful drain, plugin test harness |
| 3 | `ouro-chat-sense` | `engine/crates/ouro-chat-sense` | `ouro-core`, `ouro-sense-sdk` | Shared text-chat adapter primitives: threading/lane metadata, typing indicators, Markdown-safe chunking, reaction mapping, streaming-edit throttling, finalized-message recovery |
| 3 | `ouro-voice-sense` | `engine/crates/ouro-voice-sense` | `ouro-core`, `ouro-sense-sdk` | Shared voice-adapter primitives: `response.cancel` barge-in, calibrated speech threshold, Realtime/SIP reconnect, audio buffering, PSTN caller-ID trust ceiling, `voice_pass`/`voice_send_dtmf`/`voice_place_call` decoding, authenticated media serving, post-call summary pipeline |
| 4 | `ouro-daemon` | `engine/crates/ouro-daemon` | `ouro-core`, `ouro-arc`, `ouro-mind`, `ouro-providers`, `ouro-tools`, `ouro-mcp`, `ouro-sense-host`, `ouro-friends` | Single long-lived daemon (`launchd`/`systemd`/Windows Service), bundle discovery, habit/cron scheduler, private-runtime worker, Sense Protocol supervisor, MCP server, ACP server (`ouro acp-serve`), local IPC control plane, log rotation, archive pruning, crash tombstones, OTel export |
| 4 | `ouro-cli` | `engine/crates/ouro-cli` | `ouro-core`, `ouro-arc`, `ouro-mind`, `ouro-providers`, `ouro-mcp` | Thin Ouro AX-conformant `ouro` binary generated/validated from `ouro-actions`, IPC client to `ouro-daemon`, `ax-xray --conformance` passing, deterministic JSON non-TTY output |
| 4 | `sense-*` (7 plugins) | `engine/senses/sense-*` | `ouro-core`, `ouro-sense-sdk`, plus `ouro-chat-sense` or `ouro-voice-sense` (`sense-a2a` also uses `ouro-friends`) | Thin isolated transport adapters (no per-plugin size cap; thinness is enforced by dependency and behavior gates, see section 6): `sense-ahp`, `sense-teams`, `sense-imessage`, `sense-telegram`, `sense-mail`, `sense-voice`, `sense-a2a` |
| 5 | `ouro-sim` | `engine/crates/ouro-sim` | All workspace crates as needed (dev/CI only) | Seeded deterministic fault-injection simulator driving `ouro-sense-host`, `ouro-arc`, `ouro-providers`, and mock senses under injected clocks, crashes, 429 storms, and disk failures |
| 5 | `ouro-eval` | `engine/crates/ouro-eval` | `ouro-core`, `ouro-daemon`, `ouro-sim` (dev/CI only) | Shadow and replay evaluation harness comparing v1 and v2 on synthetic `.ouro` bundles with spend guards and cutover assertions |

## 3. Bundle compatibility contract (`.ouro`)

Ouroboros v2 must boot any existing v1 `~/AgentBundles/<agent>.ouro/` directory without manual migration or data loss. Every canonical path stays in place:

| Bundle path | v2 contract |
|---|---|
| `agent.json` | Single source of truth for identity, phrases, context settings, enabled senses, vault coordinates, `desks` map, and provider lanes (`outward` and `inner`, plus opt-in `providerFallback`). Legacy `humanFacing`/`agentFacing` keys remain read-only compatibility aliases. Never stores raw secrets. |
| `bundle-meta.json` | Records engine version (`engine: "rust-v2"`), schema revision, and idempotent migration receipts so bundles stay safe to inspect and git-sync. |
| `psyche/` | Reads `SOUL.md`, `IDENTITY.md`, `LORE.md`, `TACIT.md`, and `ASPIRATIONS.md` verbatim into the stable cached system-prompt prefix. |
| `friends/` | Reads and writes friend and grant records through `ouro-friends` with lossless v1 upgrade (adding CAS generations and validating trust enums strictly). |
| `habits/` | Parses existing habit markdown/frontmatter rhythms and schedules them through `ouro-daemon`'s persistent scheduler under strict private-runtime spend policy. |
| `skills/` | Loads bundle-local skills alongside the harness-embedded `skill-management` skill and SHA-256-pinned Agent Plugins 1.0 skills. |
| `tasks/` | Preserves existing one-shot and ongoing task markdown files untouched. |
| `desk/_record/` | Canonical location for maintained `diary/` and `notes/`, plus Desk MCP integration (`desk/` and configured `desks` in `agent.json`). |
| `arc/` | Git-synced, human-reviewable continuity record. In v2 it holds deterministic exported snapshots (JSON and Markdown) of the live store, plus the untouched v1 files until the operator cleans them up. The live SQLite WAL database does not live here. See "Arc migration and git sync" below. |
| `state/` | Holds the live SQLite WAL database `state/ouro.db` (never git-synced), session transcripts, bounded rotating logs (configurable size/count cap, default 50 MB total per agent), bounded private-runtime archives (default 250 MB cap with age-based pruning so multi-gigabyte disk exhaustion cannot recur), and `attachment:<source>:<id>` media metadata. |

### Arc migration and git sync

**What v1 actually stores.** The v1 `arc/` tree is nested, not a flat `arc/*.json` list. Each kind of record has its own directory, and most records are one JSON file named by record id:

| v1 path under the bundle | Contents | v2 destination in `state/ouro.db` |
|---|---|---|
| `arc/obligations/<id>.json` and `arc/obligations/inner/<id>.json` | Outward obligations and inner-lane return obligations (two separate stores) | `obligations` table with a `lane` column (`outward` or `inner`) |
| `arc/cares/<id>.json`, `arc/intentions/<id>.json` | Cares and intentions | `cares` table; an intention is an inner promise in `obligations` |
| `arc/episodes/<id>.json` | Episodes | `episodes` table |
| `arc/packets/<id>.json` | Work packets (their bulky working files stay under `state/packets/<id>/`) | `packets` table; `state/packets/` is left in place |
| `arc/evolution/cases/<id>.json`, `arc/evolution/traces/<case-id>.jsonl` | Evolution cases and append-only trace lines | `evolution_cases`, `evolution_trace_lines` tables, one row per JSONL line in order |
| `arc/flight-recorder/events/<YYYY-MM-DD>.jsonl`, `arc/flight-recorder/habit-receipts/<run-id>.json`, `arc/flight-recorder/context-loss-sentinel/`, `arc/flight-recorder/latest.json` | Daily event logs, habit receipts, sentinel records, latest pointer | `flight_events`, `habit_receipts`, `context_loss_sentinel` tables; `latest.json` is regenerated, not imported. v2 exports a day to `<YYYY-MM-DD>.<machine>.jsonl`, each machine its own, and imports both names |
| `arc/claims/`, `arc/awaiting/habits/`, `arc/history/`, `arc/friends/state/`, `arc/tasks/` and any other directory found under `arc/` | Smaller or older stores | Imported into a generic `arc_records(kind, path, id, body, generation)` table so nothing is dropped; unknown kinds are reported in the receipt |
| `arc/**/.mutation` | v1 lock directories | Ignored; never imported |
| `state/presence/self.json` | Presence | `presence` table |

**The importer.** `ouro-arc` walks `arc/` recursively on first boot of a v1 bundle, inside one SQLite transaction per kind:

1. Take the v1 mutation lock directories and refuse to import while a v1 daemon holds them, so v1 and v2 never write the same bundle at once.
2. Parse every file strictly. A file that does not parse, or whose fields fail validation, is copied to `state/quarantine/arc/<original-relative-path>` and listed in a diagnostic report that `ouro doctor` shows as a repair finding. It is never silently dropped.
3. Insert each valid record with `generation = 1` and its source path and SHA-256, so re-running the importer is idempotent and a second run changes nothing.
4. Write a migration receipt (counts per kind, quarantined paths, importer version) into `bundle-meta.json` and `state/ouro.db`.
5. Leave the original v1 files exactly where they are. v2 never deletes v1 files itself; `ouro migrate cleanup` removes them only on explicit operator request after a successful verification.

**Rollback contract.** Until cleanup runs, rolling back is switching the bundle's `bundle-meta.json` engine marker back to the v1 runtime and deleting `state/ouro.db`: v1 reads the untouched original files and loses nothing it had before the upgrade. Records created only in v2 are exported by the snapshot step below, so they stay reviewable and can be re-imported by hand.

**What is and is not git-synced.** The bundle's `.gitignore` already ignores `state/` and keeps `arc/` tracked, and v2 keeps that split:

- The live SQLite WAL database (`state/ouro.db`, `-wal`, `-shm`) is machine-local state. It is never committed, never synced, and never copied by a file-level sync, because syncing a live WAL file corrupts it. v2 asserts at startup that `state/` is ignored and refuses to enable bundle sync otherwise.
- What git syncs is a deterministic export. After each committed change set (debounced, and always at clean shutdown), `ouro-arc` writes snapshots into `arc/`: one JSON file per record for each kind, with stable key order, stable file names, and no timestamps that the record does not already carry, plus a Markdown summary of open obligations and cares for human review. Identical state always produces byte-identical files, so diffs show only real changes.
- On a second machine, `ouro-arc` rebuilds its local `state/ouro.db` from the synced snapshots using the same importer. Two machines that changed the same record resolve through the record's `generation` and git's normal merge, and an unresolvable conflict is quarantined with a repair finding rather than overwritten.

**Adapter and vertical transition.** Before cutover, `ouro doctor` and `ouro migrate check` inspect `agent.json` and report, per bundle, any enabled feature whose v1 implementation does not exist in v2, with an agent-runnable repair for each:

- **SMTP.** A bundle that enables the embedded cleartext SMTP listener gets a diagnostic naming the replacement path: the hosted `ouro-work-substrate` mailbox through `sense-mail` (`ouro connect mail --agent <agent>`), or a configured direct mail door. The SMTP setting is rejected with that guidance, not ignored.
- **Extracted verticals (`sanctuary`, `rsvp`, `trips`, `commerce`).** A bundle that enables one of these gets the install command for its external Agent Plugin 1.0 (pinned to a commit SHA and SHA-256), a check that the plugin's data directories in the bundle are left untouched, and a clear refusal if the plugin is missing. Bundle data for these verticals is never deleted by the migration.
- **Before cutover, `ouro-eval` runs representative enabled configs.** The synthetic bundle suite must include a bundle with SMTP enabled and one bundle for each of the four verticals, and each must produce the documented diagnostic and a working migration path.

### Credential contract (unchanged from v1)

- One Bitwarden/Vaultwarden vault per agent holds all raw secrets (`providers/<provider>`, `runtime/config`, `runtime/machines/<machine-id>/config`, and freeform credential items). There is no machine-wide secret pool.
- Unlock material is machine-local cache only, stored in macOS Keychain, Windows DPAPI, or Linux Secret Service, or in a file sealed to the machine on Linux without one (plaintext fallback only by explicit human choice with non-echoing confirmation and minimum strength rules).
- `ouro-daemon` loads vault secrets into process memory at startup, auth, unlock, or `ouro provider refresh` and never writes an on-disk credential cache or queries the remote vault per model request.
- Machine-scoped state (daemon socket, crash tombstones, launcher metadata) lives under `~/.ouro-cli/`.

## 4. Harness core specification

### 4.1 Provider-native message, thinking, caching, and `defer_loading` model

`ouro-core` defines a provider-native `CanonicalMessage` IR instead of borrowing OpenAI chat completion structs:

- **Typed content blocks.** Every message holds an ordered vector of typed `ContentBlock` variants: `Text`, `ToolUse { id, name, input }`, `ToolResult { tool_use_id, content, is_error }`, `Media { handle, mime_type, alt_text }`, `Thinking { provider, opaque_payload, signature, redacted }`, and `ToolReference { tool_name }`.
- **Lossless thinking replay.** Anthropic `thinking` and `redacted_thinking` blocks round-trip without attaching ad-hoc fields to OpenAI structs. If a provider rejects a stale thinking signature, `ouro-providers` retries once with thinking blocks stripped from prior turns while emitting a structured trace event.
- **Explicit cache breakpoints.** Prompt assembly in `ouro-mind` tags cache boundaries explicitly: (1) stable system prompt (`psyche/` + static instructions), (2) tool catalog prefix, and (3) rolling conversation checkpoint before the volatile turn suffix. Provider adapters map those hints to native mechanisms (for example Anthropic `cache_control: { type: "ephemeral" }` across system, tools, and recent turns).
- **Cross-provider `defer_loading`.** Large tool catalogs mark non-core tools with `defer_loading: true` and expose `find_tools` returning `ToolReference` blocks so prompt prefixes stay cache-stable across turns on every provider that supports deferred tool resolution, with graceful eager inclusion on providers that do not.

### 4.2 Dynamic `/models` catalog and multi-provider failover

- **Live capability discovery.** `ouro-providers` fetches `/models` (or equivalent provider discovery endpoints) with a bounded in-memory TTL cache (default 6 hours, refreshable via `ouro provider refresh`) and extracts context window, max output tokens, vision support, reasoning-effort support, tool-calling support, and API endpoint family dynamically. Static fallback metadata is validated by schema tests and applies per field: when a provider has no discovery endpoint it covers every field, and when `/models` answers but omits a field (for example no `max_output_tokens` or no vision flag) only that field falls back to the static value while every field the provider did report stays authoritative. Each fallback field is marked as such in `ouro provider status` so a stale static value is visible, never silent.
- **Accurate endpoint routing.** GitHub Copilot routing selects Chat Completions vs. Responses API from discovered model family metadata rather than a hardcoded `/^(claude|gemini)/` regex, so GPT, Claude, Gemini, Grok, MAI, and Auto models route cleanly with full `reasoning_effort` and vision headers (`Copilot-Vision-Request: true`).
- **Streaming everywhere.** Every provider adapter — including generic OpenAI-compatible endpoints — streams responses (`stream: true`), accepts configurable base URLs from `agent.json`, supports text paired with tool calls, removes arbitrary 8-tool caps, and handles `finish_reason: "length"` cleanly via continuation or truncation signaling rather than throwing a fatal error.
- **A second sign-in and explicit failover.** An agent may hold a second GitHub Copilot sign-in, asked only while GitHub refuses the first, and opt-in `providerFallback` transitions only when configured in `agent.json` — always logged, recorded in telemetry, and reported to the user. Silent lane fallback between `outward` and `inner` remains forbidden.

### 4.3 Summarizing compaction and mandatory `beforeTrim` memory flush

History never drops silently and never resets to `[]`:

1. **Soft threshold — mandatory `beforeTrim` memory flush.** When estimated session tokens reach `soft_compaction_ratio` (default `0.72` of model context window), `ouro-mind` runs a single silent `beforeTrim` turn with tool access restricted to durable memory writes (`desk_record_write`, `arc_upsert`, `friend_note_write`) so unrecorded decisions, file paths, commitments, and preferences persist to `desk/_record/` and `arc/` before any message leaves active context.
2. **Compaction pass — LLM summarization.** Immediately after `beforeTrim` completes (or if memory flush has nothing new to save), `ouro-mind` selects the oldest tool-coherent span (never splitting a `ToolUse` from its `ToolResult`) and summarizes it via the configured lane model into a structured `CompactionSummary` block capturing active goals, key decisions, modified files/resources, open obligations, and unresolved questions. The full raw transcript remains intact in `state/sessions/`.
3. **Hard emergency bound.** If a single turn or tool output still exceeds the hard limit (`0.92` of context window), `ouro-mind` truncates oversized tool outputs with explicit byte/line markers and runs an emergency structured compaction pass while always preserving the system prompt, latest compaction summary, and current user turn. Wiping history to `[]` is banned and enforced by unit and simulation tests.
4. **Reserved headroom and non-LLM fallback.** Summarization itself needs room and a working provider, so the soft threshold is chosen to always leave at least the model's reserved summarization budget (`compaction_reserve_tokens`, default `max(8,000, 2 x max_output_tokens)`) free, and the summarization request is built from the span itself, never from the whole window. When the lane's provider is unavailable (outage, 429, exhausted quota), or the input already exceeds the model's limit so a summary request cannot fit, `ouro-mind` does not fail the turn and does not drop history. It runs a deterministic, non-LLM fallback: it writes the span to `state/sessions/` as already done, replaces it in active context with an explicitly marked `CompactionSummary { kind: "mechanical", model: null }` block that lists message count, time range, tool names used, file paths and obligation ids mentioned, and the pointer to the raw transcript, and truncates oversized tool outputs with byte and line markers. The marker is visible to the model and in `ouro doctor`, and the next successful compaction pass re-summarizes mechanical blocks with the LLM. The fallback spends zero provider calls and is covered by `ouro-sim` scenarios for a 429 storm during compaction and for input that already exceeds the limit.

### 4.4 Native in-process sub-agents

**Acyclic execution callbacks.** Lower layers need to run models, spawn sub-agents, and execute tools that live in higher layers (`ouro-mind` compacts with a model from `ouro-providers`; `ouro-tools` spawns sub-agents that run on the turn loop in `ouro-sense-host`). They never import those crates. `ouro-core` (layer 0) defines three small traits, and the host wires implementations in at startup by dependency injection:

- `ModelExecutor`: `complete(request: ModelRequest, cancel: CancelToken) -> Stream<ModelEvent>` over `CanonicalMessage`, honoring the lane, spend guard, and failover policy of the caller. Implemented in `ouro-daemon` on top of `ouro-providers`; consumed by `ouro-mind` (compaction, `beforeTrim`) and `ouro-sense-host`.
- `SubagentSpawner`: `spawn(spec: SubagentSpec) -> SubagentHandle`, plus `status` and `cancel`. `SubagentSpec` carries the narrowed capability set, sandbox profile, and budgets. Implemented by the turn-loop scheduler in `ouro-sense-host`; consumed by the `subagent_*` tools in `ouro-tools`.
- `ToolExecutor`: `execute(call: ToolCall, ctx: ToolContext) -> ToolOutcome`, where `ToolContext` includes the approval, standing-authority, and trust decisions already computed. Implemented by `ouro-tools` for built-ins and by `ouro-mcp` for MCP tools, composed in `ouro-daemon`; consumed by the turn loop and by sub-agents.

All dependencies point downward, the traits use only `ouro-core` types, and the existing DAG check in CI (section 2) rejects any edge that bypasses them. Tests in `ouro-mind` and `ouro-tools` use in-crate fakes of the traits, so neither needs a provider or the turn loop to run.

`ouro-sense-host` and `ouro-tools` provide first-class in-process child agents independent of external coding-agent binaries:

- **Tools.** `subagent_spawn { task, context_slice, allowed_tools, max_steps, max_tokens, timeout_ms, sandbox_profile }`, `subagent_status { id }`, and `subagent_cancel { id }`.
- **Isolation.** Each sub-agent runs on the unified turn loop with its own fresh message history, narrowed tool capability set (subset of parent's capabilities; never elevates trust or standing authority), inherited or stricter `ouro-sandbox` profile, and strict step/token/time budget.
- **Completion announce.** Sub-agents finish with a typed `SubagentResult { status, summary, artifacts, evidence_refs, usage }` persisted in `ouro-arc` and delivered back to the parent session. External coding-agent delegation (`claude`, `codex`, AHP task sessions) remains supported alongside in-process sub-agents for repo-scale coding jobs.

### 4.5 Digest-bound approvals and deterministic policy gates

Behavioral safety invariants execute in compiled Rust inside `ouro-tools` and `ouro-sense-host`, not in prompt prose:

- **Digest-bound approvals.** Every consequential tool call (determined by its Ouro AX `effect` and `confirm` metadata) computes `SHA-256(canonical_json({ bundle_id, session_id, tool_id, canonical_args, nonce }))` and suspends the turn in an atomic SQLite approval checkpoint. Approval answers from any authorized sense verify the exact digest, single-use nonce, actor trust level, and expiry before resuming. Any argument mutation invalidates the digest.
- **Standing-authority gate.** Standing grants (scoped by repository, host, tool class, and expiry) are evaluated deterministically before invoking consequential actions or asking for redundant confirmations.
- **Trust-ladder and transport ceiling gate.** Every inbound turn computes `effective_trust = min(friend_trust, transport_ceiling)` (for example, unauthenticated PSTN caller ID is capped below `friend` regardless of matched phone number; `READ_ONLY_TOOLS` cannot bypass stranger guardrails).
- **Verify-before-relay provenance gate.** Outward claims summarizing child sessions, sub-agents, or external tools carry typed provenance (`VerifiedByTool`, `DirectObservation`, `UnverifiedChildReport`). When a turn attempts to relay an unverified child completion claim as a verified outcome without matching tool/artifact evidence, `ouro-sense-host` either triggers a bounded verification probe or tags the outward report explicitly as unverified, stopping false-completion relays before they reach the user.

### 4.6 Declarative user agent-turn hooks

Bundles and SHA-256-pinned Agent Plugins 1.0 can register declarative hooks in `hooks.toml` (or `hooks.json`) executed by `ouro-tools` and `ouro-sense-host` around the agent's own turn loop:

- **Supported lifecycle events:** `sessionStart`, `beforeModelResolve`, `beforePromptBuild`, `preToolUse`, `postToolUse`, `beforeCompact`, `afterTurn`, `sessionEnd`, and `errorOccurred`.
- **Execution contract.** Each hook specifies an event filter, matcher (tool name or sense), command or WASM/MCP target, bounded timeout (default 5 s, max 30 s), and fail policy (`fail_closed` for security hooks, `fail_open` for telemetry/enrichment hooks).
- **Structured return envelope.** Hooks receive typed JSON input (redacted of raw vault secrets) and return `{ decision: "allow" | "block" | "mutate", reason?, mutated_args?, injected_context? }`. Hook invocations are recorded in the flight recorder and cannot escalate tool permissions.

### 4.7 Native OS sandbox and container backend (`ouro-sandbox`)

Every shell command, script, and local coding-tool subprocess executes through `ouro-sandbox` by default (never bare unsandboxed `exec`):

- **macOS:** Seatbelt profile (`sandbox-exec` / `sandbox_init` FFI) denying everything by default, permitting reads to system libraries and explicitly declared workspace/bundle paths, permitting writes strictly to the scoped working tree and designated scratch paths, and restricting network egress to loopback or the sandbox egress proxy.
- **Linux:** Landlock LSM filesystem rulesets combined with `seccomp-bpf` syscall filtering and unprivileged user/mount/net namespaces where available.
- **Windows:** Restricted Token paired with a Job Object (enforcing process-tree termination on cancel/timeout, memory cap, and CPU limit) and AppContainer isolation for untrusted workloads. A Job Object alone is not network isolation; network confinement comes from the AppContainer's capability set (no `internetClient` unless granted) plus a per-process Windows Firewall rule scoped to the AppContainer SID that allows only loopback and the egress proxy.
- **Capability probing and fail-closed fallback.** At daemon start and whenever a sandbox profile is first used, `ouro-sandbox` probes what the host can actually enforce and records the result in `ouro doctor`. Linux: the Landlock ABI version the kernel reports (filesystem rights, and network rights where the ABI supports them), seccomp-bpf availability, and unprivileged user/mount/net namespace availability. macOS: that the Seatbelt profile compiles and loads on this OS version and that a canary denies a read, a write, and an outbound connection as expected. Windows: that AppContainer creation, the firewall rule, and the Job Object limits all succeed, verified by canary processes. Each profile declares the guarantees it requires (filesystem scope, network scope, process-tree kill). If the probe shows any required guarantee cannot be enforced (for example a kernel with a Landlock ABI too old for the requested network rule, or Windows without the firewall rule), the run fails closed with a typed `SandboxUnavailable` error naming the missing guarantee, unless the profile allows a fallback to a verified OCI container whose own canary checks pass. There is never a silent downgrade to partial or no isolation. Probe results are cached per boot and re-run after OS upgrades.
- **OCI container backend (optional).** Configurable per bundle or tool profile (`docker` / `podman`) for isolated multi-tenant or high-risk runs, sharing the same `SandboxSpec` trait.
- **Credential-masking proxy.** When a sandboxed command needs authenticated API access, `ouro-sandbox` injects scoped proxy credentials or placeholder tokens that a host-side proxy swaps on outbound allowlisted requests, keeping raw vault secrets out of the subprocess environment.
- **Hard limits.** Every sandboxed invocation enforces wall-clock timeout, memory cap, stdout/stderr byte cap (32,000-character structured truncation with overflow saved to a bounded run artifact), and complete process-group termination on cancel or approval revocation.

### 4.8 Atomic SQLite WAL `arc` stores and persistent background jobs

- **Single SQLite WAL database per bundle (`state/ouro.db`).** It lives under the git-ignored `state/` directory; git-synced `arc/` holds deterministic exported snapshots instead (see "Arc migration and git sync"). Built with statically bundled `rusqlite` (`PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;`). Eliminates native `better-sqlite3` installs and all `writeFileSync` mid-write corruption.
- **Fail-loud integrity.** Corrupted rows or unreadable legacy JSON files are never silently swallowed; `ouro-arc` quarantines corrupt input into `arc/quarantine/` and raises an explicit repair finding in `ouro doctor`.
- **Optimistic concurrency (CAS).** All mutable records (obligations, cares, friend records, grants, approvals) carry a monotonic `generation` column checked in `WHERE id = ? AND generation = ?`, eliminating lost concurrent updates.
- **Persistent background jobs.** Long-running shell commands and background workflows persist in `state/ouro.db` (`job_id`, `pid`, `pgid`, `start_time_ns`, `command`, `sandbox_profile`, `status`, `log_path`). Daemon restarts reattach or cleanly mark orphaned jobs dead; revoking permission kills the entire process group immediately.

### 4.9 Secret redaction, OpenTelemetry, and counts-only telemetry healing

- **Comprehensive secret redactor (`ouro-core::redact`).** Runs automatically on every log event, flight-recorder frame, OTel span attribute, error message, hook input, and outbound notice. Matches structured token patterns (`sk-ant-*`, `sk-proj-*`, `sk-*`, `ghp_*`, `github_pat_*`, `gho_*`, `ghs_*`, `xox[baprs]-*`, `AKIA*`, `ASIA*`, AWS secret access keys, Azure SAS/connection strings, JWTs, `Bearer` headers, `api_key=`/`token=` URL params) **plus** exact/substring matching against every secret value currently loaded in the agent's in-memory vault cache.
- **OpenTelemetry (`OTLP`).** `ouro-daemon` exports standard OTLP traces, metrics, and structured logs when an OTLP endpoint is configured. Prompt and message content capture is **off by default** and requires explicit opt-in.
- **Counts-only telemetry healing.** Locally (in `state/ouro.db` rolling counters), `ouro-sense-host` tracks operational counts only — provider 429s, retries, notice suppressions, dropped/restarted sense turns, compaction counts, and approval latencies — with zero message text. Automated circuit breakers and `ouro doctor` read these counts to detect degradation and trigger deterministic backoff or repair guidance without spending model tokens.

### 4.10 Private runtime and habits (no-hidden-spend invariants)

Ouroboros v2 preserves every v1 private-runtime boundary verbatim:

- Starting or supervising the private-runtime worker is process supervision, not a model turn.
- Denied or default private-runtime policy records or queues work with zero provider calls.
- Provider-readiness pings are explicit readiness checks, not private turns.
- Daemon startup reconciles overdue habits through private-runtime policy without spending tokens merely because a habit is due.
- The `inner` lane is a provider/model lane in `agent.json`, never the private-runtime system name, and `privateRuntime` cannot select providers or models.

## 5. Protocols and post-CLI surfaces

### 5.1 MCP `2025-11-25` client and server (`ouro-mcp`)

- **MCP client.** Upgrades from stdio-only `2024-11-05` to full **MCP `2025-11-25`**:
  - **Transports:** stdio subprocesses and Streamable HTTP (with SSE response streaming and session resumption headers).
  - **Auth:** OAuth 2.1 client support (PKCE, dynamic client registration / Client ID Metadata Documents, vault-backed token storage and refresh).
  - **Primitives:** `tools/*`, `resources/*`, `prompts/*`, `sampling/*` (routed through policy + spend guard), `roots/*`, `elicitation/*` (bridged into Composed UI / sense prompts), and push-based `notifications/tools/list_changed`, `notifications/resources/list_changed`, and `notifications/prompts/list_changed` (fixing `"notifications/initialized"` handshake conformance as well).
  - **Hardening retained from v1:** agent ownership checks, config/generation/schema digest binding, `vault:<domain>/<field>` env injection, trusted `readOnlyHint` scoping (bundle and Desk servers only), bundle-declared AX cards, argument write guards, and bounded crash restart.
- **MCP server (`ouro mcp-serve`).** Supports both stdio and loopback Streamable HTTP, exposing conversation turns, status, search, delegation, and **MCP App Views** (`ui://` resources and tool UI metadata) so compatible hosts can render Ouroboros interactive views natively.
- **Desk MCP.** Continues running the pinned `vendor/desk` MCP server (`engine/crates/ouro-daemon/desk.lock.json` updated automatically by CI with a contract smoke check), moving immediately to Desk `>= 3.2.950` whose pure-JS `node:sqlite` pack drops ~18 MB of native `better-sqlite3` platform tarballs. To be plain about the runtime: the core `ouro` binary is Node-free, but the external Desk MCP server still runs on Node (`node:sqlite`, zero native addons) until it is bundled or ported to native code. Installs that use Desk need a Node runtime for that server only, and `ouro doctor` reports its absence as a Desk-specific finding rather than a core failure.

### 5.2 ACP server (`ouro acp-serve`)

`ouro-daemon` exposes an Agent Client Protocol (`ACP`) server over stdio and loopback transport so any ACP-compatible editor, terminal, or bring-your-own-agent chat host can drive an Ouroboros agent over an open standard with full bundle memory, tools, and approvals.

### 5.3 Native AHP `1.0.0` sense (`sense-ahp`)

`sense-ahp` implements the public **Agent Host Protocol (`AHP 1.0.0`)** directly inside the daemon's sense layer:

- **Wire and dependency pin.** `sense-ahp` is built on the public, official `microsoft/agent-host-protocol` repository, release `rust/v1.0.0`, using its `ahp-types` crate (`clients/rust/crates/ahp-types`) for every wire type. `Cargo.lock` pins the exact tag and commit, and `sense-ahp` hand-writes no AHP wire structs. Only public AHP 1.0.0 behavior is specified or relied on here.
- **Session model.** Exposes one persistent AHP peer session for continuous operator collaboration alongside on-demand AHP task sessions, advertising workspace directories so AHP clients present Ouroboros as a first-class named workspace peer.
- **App seam: what AHP 1.0.0 does and does not have.** AHP 1.0.0 has **no `chat/message` method**, and `sense-ahp` must not invent one. The seam is built from the methods and actions the protocol does define:
  - **Inbound prompts** arrive as `dispatchAction` calls carrying `chat/turnStarted` (a new user turn) or `chat/pendingMessageSet` (a queued or edited pending message). Each becomes one `sense.inbound` frame, keyed by the action's turn or message id for idempotency.
  - **Peer envelope.** When the sender is another agent, the peer envelope arrives in the message's `_meta["copilot.modelText"]` field. `sense-ahp` parses it as untrusted input, validates its signature or session binding through `ouro-friends`, and never lets it raise trust above the AHP transport ceiling.
  - **Outbound peer and session actions** (send a peer message, create or query a session, resolve a pending input) ride tools that the app advertises in `activeClient.tools`. `sense-ahp` calls one by emitting `chat/toolCallStart`, `chat/toolCallReady`, and `chat/toolCallComplete` for the advertised tool, and if the app advertises no matching tool, the action fails with a typed `unsupported_by_peer` error instead of a guess.
  - **Streaming replies** are emitted as `chat/responsePart` and `chat/delta` actions on the session, finalized by the protocol's turn-completion action, so a dropped stream is recovered by the same finalization path as the chat senses.
- **Protocol capabilities.** Handles AHP session messaging through the seam above, session creation, live session status queries, pending-input and plan-approval resolution, and structured rich chat updates — while running 100% of every turn through Ouroboros's own unified turn loop, `.ouro` memory, providers, and policy gates.
- **Continuity and simplification.** Shares live continuity across Teams (`sense-teams`), AHP (`sense-ahp`), and every other sense through `ouro-sense-host`. Eliminates intermediate LLM relay hops and the 10-second polling REST quota burn tracked in `#2100`.
- **Shepherd stays as the ops and session fallback until live integration passes.** [Shepherd](https://github.com/ourostack/shepherd) keeps reading and acting on the app's sessions through its `--json` CLI exactly as v1 does. It is removed from Ouroboros only after a live end-to-end run against the real app passes: prompt in through `dispatchAction`, peer envelope parsed, streamed reply, an outbound action through an advertised tool, and reconnect. Mock and loopback tests alone do not retire it.

### 5.4 Signed A2A via Rust-core `ouro-friends`

- **Single Rust cryptographic core.** `ouro-friends` becomes a pure-Rust crate providing DID identity (`did:key`), Ed25519 signing, X25519 sealed chat envelopes, seen-ledger replay protection, dual-key rotation proofs, trust-ladder mutations, consent grants, and CAS-protected storage — compiled to native Rust for Ouroboros v2 and exported to Node.js/TypeScript via N-API (and WASM for browser/edge) as `@ouro.bot/friends` so the entire ecosystem shares one audited implementation.
- **TypeScript compatibility facade.** `@ouro.bot/friends` keeps its published surface so existing consumers do not break: both package subpaths (`.` and `./a2a-client`) keep exporting the same names and types, the MCP CLI executable keeps its name, flags, and stdio behavior, and custom JavaScript or TypeScript `FriendStore` implementations keep working because the facade calls the store through the same interface and the Rust core accepts a store callback instead of requiring its own storage. The facade ships only when the entire existing TypeScript test suite of the package passes unchanged against the published Rust-backed N-API (and WASM) bindings, not a rewritten or reduced suite.
- **Closing all 10 remaining October 2026 audit findings.** Shipping `ouro-friends` v2 requires closing every open and partial finding documented in [`docs/audits/2026-12-07-owned-dependencies-audit.md`](../audits/2026-12-07-owned-dependencies-audit.md):
  - `#8` fail-closed first imprint (store read/write errors never promote an unknown contact to `family`).
  - `#11` compare-and-set generation check on every friend and token update.
  - `#12` least-privilege MCP dispatch (caller identity authenticated, no default `family` on `connect_to`, no unverified `tofuVerifier` trust assertion).
  - `#15`, `#16`, `#19`, `#21`, `#24` runtime enum validation in library calls, atomic grant writes, clean schema types/descriptions, accurate docs, and removal of the dead plaintext `./mailbox` transport.
  - `friends-relay` `#6` and `#23` authenticated handle updates (requiring current key proof) and unique DID constraint, per-sender credentials, constant-time auth comparisons, scheduled expired-message sweeps, and real-relay contract tests in CI.
- **Vault/keychain key custody.** A2A signing and encryption private keys move out of plaintext `~/.ouro-cli/a2a/*.json` (`#1692`) into the agent vault (for agents) and OS keychain (for CLI identities). `sense-a2a` enforces HTTP-edge body caps, rate limiting, request timeouts, and signature verification before dispatching turns.

### 5.5 Thin Ouro AX CLI (`ouro-cli`)

- **Retire the legacy TUI and parser.** End-of-life Ink 3 / React 17 TUI (`src/senses/cli/`) and the 10,391-line hand-written `cli-exec.ts` / 3,154-line `cli-parse.ts` are retired completely.
- **Single-source AX doors.** `ouro-cli` is a thin, fast Rust binary whose command tree, flags, help text, refusal codes, and next-step commands are generated from and verified against `ouro-actions` declarations (`actions/*.actions.mts`) and gated in CI by `ax-xray --conformance`. Its Rust AX doors reuse the existing `ouro-ax` crate (`rust/ouro-ax`, release `v1.14.1`, in `ourostack/ouro-ui-core`) instead of a new local implementation; anything it lacks is added there first.
- **Clean TTY and non-TTY modes.** Interactive TTY sessions render crisp line-oriented progress checklists and structured status tables; non-TTY invocations emit deterministic `--json` envelopes with zero ANSI noise and <= 25 ms p95 cold startup.

### 5.6 Ouro HX native companion surfaces

Human visual interaction moves from terminal-emulated React 17 to native companion applications built on **Ouro HX** and **Composed UI / One Action Declaration**:

- **Apple (`ouro-ui-apple`, SwiftUI)** and **Windows (`ouro-ui-windows`, WinUI 3)** companion surfaces brought to visual and functional parity with `ouro-ui` web, contributing any missing components upstream to `ouro-ui` first rather than forking local widgets.
- **Native test gates, not only visual ones.** Visual parity checks are necessary but not sufficient. Each companion surface also runs, automatically in CI: action-contract tests proving every declared action renders, invokes, and reports its result through the same `ouro-actions` contract; native accessibility checks (VoiceOver on macOS, NVDA on Windows) covering labels, roles, focus order, and keyboard-only operation; and native AX-door checks that an agent can drive the app's doors through its accessibility tree. These live alongside the visual checks in `ouro-ui-apple` and `ouro-ui-windows`, and a surface does not reach parity until all of them pass.
- **One Action Declaration.** Tools, approvals, status cards, and readiness repairs declare their structured UI surface once; `ouro-sense-host` emits Composed UI descriptors that native Apple and Windows surfaces render as native controls, chat senses degrade cleanly into platform cards or concise Markdown, and voice/CLI degrade into plain text.

## 6. DRY two-layer sense architecture and ecosystem boundary

Ouroboros v2 enforces a strict two-layer separation so every sense plugin stays a thin transport adapter with zero duplicated turn, lock, notice, or safety logic. Thinness is enforced by behavior and dependency gates (a plugin may depend only on the SDK crates, owns no conversation state, makes no model or policy decision, and passes the contract harness), not by a line count.

```text
┌──────────────────────────────────────────────────────────────────────────────┐
│ Layer 1 — Core Harness (ouro-sense-host)                                     │
│   Unified turn pipeline • Conversation locks • Inbound & turn journals       │
│   Deterministic outbound notice router + non-LLM pause switch                │
│   Standing-authority, trust-ceiling & verify-before-relay provenance gates   │
│   Digest-bound approvals • Friend adapter • Mobile-safe media pipeline       │
│   Composed UI renderer/fallback • Sense Protocol v1 supervisor               │
└────────────────────────────────────┬─────────────────────────────────────────┘
                                     │  Sense Protocol v1 (JSON-RPC 2.0 over
                                     │  Unix socket / Windows named pipe / stdio)
┌────────────────────────────────────┴─────────────────────────────────────────┐
│ Layer 2 — Thin Shared Adapter SDKs                                           │
│   ouro-sense-sdk (framing, handshake, health, backpressure, drain, tests)    │
│   ├── ouro-chat-sense  (threading, typing, chunking, reactions, stream-edit) │
│   └── ouro-voice-sense (barge-in, reconnect, audio buffer, caller-ID cap)    │
└────────────────────────────────────┬─────────────────────────────────────────┘
                                     │
┌────────────────────────────────────┴─────────────────────────────────────────┐
│ Isolated First-Party Sense Plugins (engine/senses/*)                         │
│   sense-ahp   sense-teams   sense-imessage   sense-telegram                  │
│   sense-mail  sense-voice   sense-a2a                                        │
│   (Third-party senses connect over the exact same public Sense Protocol v1)  │
└──────────────────────────────────────────────────────────────────────────────┘
```

### Layer 1: Universal invariants in `ouro-sense-host`

Every sense — first-party or third-party — inherits all nine invariants automatically:

1. **Single unified turn pipeline.** Every message from CLI, AHP, Teams, iMessage, Telegram, Mail, Voice, A2A, MCP, or ACP enters one `run_turn()` pipeline. Separate CLI, shared-turn, and approval-resume turn builders are eliminated.
2. **Inbound and turn-attempt journals, and side-effect delivery semantics.** Every inbound event persists in `state/ouro.db` with its transport idempotency key before acknowledgement; crash recovery replays incomplete turns up to a strict attempt bound and never silently drops a turn or runs a duplicate inbound event. Exactly-once delivery of an external side effect across a crash is impossible in general, so v2 does not claim it. It promises at-least-once with detection instead:
   - Before any external write (send a message, call an API, run a consequential tool), the host journals an `attempted` record holding the action, its digest, and an idempotency key, and commits it durably first. After the write, it journals the receipt.
   - Where the target supports idempotency keys (for example a provider or API idempotency header, or a transport message id), the same key is sent on every retry, so a replay is deduplicated by the target.
   - If a crash leaves an `attempted` record with no receipt, recovery does not blindly retry. For targets with idempotency keys it retries with the same key. For targets without them, it stops and reconciles: it checks the target for the effect when a read path exists, otherwise it marks the action `unknown` and asks the operator (or the approving friend) through the normal approval path before anything is sent again.
   - Receipts, `attempted` records, and `unknown` resolutions are visible in the flight recorder and `ouro doctor`.
3. **Conversation locks.** Per-conversation serialization locks prevent concurrent overlapping turns on the same thread while allowing independent conversations and sub-agents to execute concurrently.
4. **Deterministic outbound notice router with non-LLM pause switch.** All system alerts, digests, quota warnings, and error notices route through one deterministic state machine enforcing:
   - content-key deduplication windows (preventing repeated identical alerts);
   - per-channel and per-category rate limits with exponential backoff and storm suppression;
   - a **non-LLM deterministic pause switch** (`ouro pause` / exact chat control phrase / daemon IPC) intercepted before any provider call, so an operator can immediately halt noisy checks or digests even during a 100% provider 429 outage;
   - suppression of raw empty/tool-only internal fallbacks (never emitting raw internal strings like `(completed with tool calls only — no text response)` to a human).
5. **Deterministic standing-authority, trust-ceiling, and verify-before-relay gates.** Applied uniformly before tool execution and before outward reply emission.
6. **Digest-bound approval routing.** Approval prompts render through Composed UI fallback on any channel and resolve cleanly across channels against the SQLite ledger.
7. **Friend identity adapter.** One typed `FriendDirectory` trait wraps `ouro-friends`, replacing 101 raw library imports scattered across v1.
8. **Mobile-safe media pipeline.** Assigns stable `attachment:<source>:<id>` handles, generates VLM-safe normalized variants while keeping originals, and enforces platform-native attachment uploads so delivered images load reliably on mobile clients (never emitting raw repository URLs or unsupported image formats).
9. **Composed UI fallback.** Degrades One Action Declaration / Composed UI cards cleanly across native HX apps, chat platforms, CLI, and voice.

### Public Sense Protocol v1 wire contract

All first-party and third-party senses run out-of-process and communicate with `ouro-sense-host` over JSON-RPC 2.0 (newline-delimited UTF-8 frames over Unix domain socket on macOS/Linux, named pipe on Windows, or stdio for spawned plugins):

- **Handshake (`sense.handshake`).** Plugin declares `{ sense_id, protocol_version: "1.0", capabilities: { threading, typing, reactions, streaming_edits, media_upload, voice_realtime, composed_ui }, max_inflight }`. It declares no trust ceiling and no identity. Host replies with `{ agent_id, session_nonce, limits }`.
- **Authenticated connections and host-owned trust.** The host authenticates every plugin connection before the handshake is accepted: spawned plugins get a per-launch secret over an inherited descriptor, and socket or pipe plugins must present a credential issued by `ouro connect` and stored in the agent vault, on an endpoint with owner-only permissions. The host, not the plugin, owns each transport's trust ceiling, set in configuration (for example, an unauthenticated PSTN caller ID is always capped below `friend`). A plugin may report a sender's external id as evidence, but it can never assert a friend identity, a trust level, or a ceiling: the host maps `(configured transport, sender_external_id)` to a friend through `FriendDirectory`, and a plugin can only send on the transports bound to its own `sense_id` in configuration. A frame naming another transport or claiming a different sender scope is rejected and logged. The effective trust is `min(friend_trust, host_transport_ceiling)` as in section 4.5.
- **Health and supervision (`sense.health`, `sense.shutdown`).** Host polls or receives heartbeat frames; unresponsive or crashed plugins restart with capped exponential backoff and surface explicit degraded status (`needs_config`, `ready`, `running`, `error`) without bringing down the daemon or other senses. A plugin that sends nothing, not even a heartbeat, for four heartbeat intervals is dropped as a crashed one is, so a stopped or hung process reads as disconnected and `ouro-v2 doctor --fix` restarts it.
- **Inbound delivery (`sense.inbound`).** Plugin sends `{ idempotency_key, conversation_id, thread_id?, sender_external_id, sent_at, content_blocks, attachments, transport_meta }`. Host journals atomically and acknowledges before starting the model turn; backpressure credits bound in-flight queue depth.
- **Outbound delivery (`sense.outbound`, `sense.typing`, `sense.reaction`).** Host sends finalized or throttled-stream replies, typing states, reactions, and Composed UI payloads; plugin returns a delivery receipt (`external_message_id`, `delivered_at`) or a typed retryable/terminal error. Each outbound frame carries the host's idempotency key and is preceded by the durable `attempted` journal entry described above.
  - A sense that cannot tell whether an earlier try was delivered (Teams, when it stopped mid-send) answers `UNCONFIRMED`. The host doesn't send that message again: it records it as `unknown` and tells the agent, which decides whether to say it again.
  - Voice answers a repeated reply with its first receipt. If the call ended and no attempt was ever spoken, it returns `TERMINAL` with `data.reason: "call_ended"`, and the host records the reply as `cleared` without a receipt, whichever attempt was refused. While someone on the call is talking, the host offers a held reply again every second for up to a minute.
- **Media transfer (`sense.media.upload`, `sense.media.download`).** Streams media by `attachment:<source>:<id>` handle over local file descriptors or chunked paths under bounded size limits — never base64-bloating JSON-RPC control frames.
- **Deterministic control (`sense.pause`).** Host notifies plugins immediately when the non-LLM pause switch engages or clears.
- **Call-control and channel-action frames (host to plugin, and back).** Some actions are requests the host sends and the plugin must answer, so the protocol defines typed bidirectional request, result, cancellation, and authorization frames rather than overloading outbound delivery:
  - `sense.action.request { request_id, action, args, deadline }` from host to plugin, answered by `sense.action.result { request_id, status: "ok" | "error" | "cancelled", result?, error? }`. `action` is a closed, capability-declared enum: `voice_place_call { to, purpose?, opening?, key?, follow? }` (dial out; the result says whether they picked up, and with `follow` whether the voice holds the call by itself), `voice_follow { call_id, answer?: { id, text } }` (on such a call: answer its question, then wait for the next one or the end), `voice_pass` (hand the call to a human), `voice_send_dtmf { digits }`, `voice_end_call`, `response.cancel` (barge-in: stop the in-flight spoken reply), and channel actions such as `channel.react`, `channel.edit`, `channel.delete`, and `channel.pin`. A plugin that did not declare the capability rejects the request with a typed error.
  - `sense.action.cancel { request_id }` from host to plugin cancels an in-flight request (for example the caller stopped speaking, the call ended, or an approval was revoked), and the plugin acknowledges with a `cancelled` result. The reverse direction exists for plugin-originated events the host must decide on, such as `sense.barge_in { call_id }`, which the host answers with `response.cancel` or ignores.
  - `sense.probe {}` from host to plugin asks for a live round trip to the plugin's service that messages no person (a credential refresh, for one), answered `{ says }` in plain words; a plugin with none answers `UNSUPPORTED`. `ouro-v2 doctor --probe` sends it.
  - `sense.health` carries `commit`, the git commit the plugin was built from (absent from older plugins), so the host can say what each sense runs.
  - `sense.repair {}` from host to plugin asks it to put right its own wiring to its service, such as a webhook the service no longer posts to, answered `{ says }` with what it changed, or null when nothing needed it: the agent is woken with whatever it says. It must be safe to send when nothing is wrong. A plugin with nothing to repair answers `UNSUPPORTED`. `ouro-v2 doctor --fix` sends it.
  - `sense.action.authorize { request_id, decision: "granted" | "denied", approval_digest?, expires_at }` carries the host's approval verdict when an action needs a digest-bound approval (for example transferring a call). A plugin executes a consequential action only after a matching `granted` frame for that exact `request_id`, and an expired or mismatched digest is a typed refusal.
  - Every request carries the host's session nonce and a monotonically increasing sequence, so replays and out-of-order frames are rejected.

### Layer 2: Shared adapter crates

- **`ouro-sense-sdk`:** Implements the Sense Protocol v1 transport, framing, handshake, backpressure credits, health reporting, structured errors, graceful drain, and an in-memory mock-host test harness for plugin unit tests.
- **`ouro-chat-sense`:** Built on `ouro-sense-sdk` for `sense-teams`, `sense-imessage`, and `sense-telegram`. Implements thread/lane metadata propagation, Markdown-safe chunking respecting platform length limits, typing-indicator keepalives, reaction mapping, and throttled streaming edits with guaranteed finalization recovery (preventing Teams or chat streams from stranding mid-reply as "stopped").
- **`ouro-voice-sense`:** Built on `ouro-sense-sdk` for `sense-voice`. Closes every open voice audit defect by construction:
  - real `response.cancel` barge-in on the voice model's own speech detection (noise never stops or holds a reply, while real caller speech interrupts cleanly);
  - automatic Realtime/SIP socket reconnect and audio buffering without dropping active calls;
  - explicit PSTN caller-ID trust ceiling owned by the host per transport (caller ID alone never grants `friend` or `family` trust, and the plugin cannot raise it); which tools a caller's turn may use is the host policy engine's call, by trust tier, not a second voice-only list;
  - `voice_pass` and `voice_send_dtmf` call-control tools, carried by the typed `sense.action.*` request, result, cancellation, and authorization frames, plus `transcription.failed` handling, and `voice_end_call`, which hangs up as soon as the caller has heard the agent's last words (eliminating the 7.5 s fallback wait);
  - authenticated per-call media serving (eliminating unauthenticated `handleAudio` file reads); v2 never fetches audio from a URL, so v1's URL-audio fetcher has no successor.

### First-party sense plugins and ecosystem boundaries

| Surface / component | v2 home | Key change from v1 |
|---|---|---|
| `sense-ahp` | `engine/senses/sense-ahp` | Native AHP `1.0.0` sense; one persistent peer session + on-demand task sessions; replaces Shepherd polling and intermediate model relays; Shepherd stays as the ops/session fallback until live end-to-end app integration passes |
| `sense-teams` | `engine/senses/sense-teams` | Thin `ouro-chat-sense` adapter over Teams APIs; shares continuity with AHP and all other senses |
| `sense-imessage` | `engine/senses/sense-imessage` | Thin `ouro-chat-sense` BlueBubbles adapter (single trunk + lane metadata, webhook reconciliation); replaces 5.8k-line monolith |
| `sense-telegram` | `engine/senses/sense-telegram` | Thin `ouro-chat-sense` Telegram adapter; replaces 2.9k-line monolith |
| `sense-mail` | `engine/senses/sense-mail` | Consumes versioned JSON Schema / OpenAPI contract shared with `ouro-work-substrate` (Cloudflare hosted mail) + standard mail APIs/CLIs; **embedded `0.0.0.0` cleartext SMTP server is dropped completely** |
| `sense-voice` | `engine/senses/sense-voice` | Thin `ouro-voice-sense` adapter for Twilio SIP, OpenAI Realtime, and local audio; replaces 6.3k-line monolith |
| `sense-a2a` | `engine/senses/sense-a2a` | Signed Ed25519/X25519 A2A transport + offline relay client over `ouro-friends` with vault/keychain keys and HTTP-edge validation |
| `skill-management` | Embedded in `ourostack/ouroboros` | Shipped directly inside the repo and copied locally into bundles; eliminates unpinned runtime fetch from mutable `main` |
| Desk MCP | Vendored in `ourostack/ouroboros` (`vendor/desk`) | Kept with automated `engine/crates/ouro-daemon/desk.lock.json` bumps + contract smoke test; upgraded to pure-JS `node:sqlite` (`>= 3.2.950`) |
| `ouro-friends` | `ourostack/friends` (Rust core + N-API/WASM) | Replaces TS core; closes all 10 remaining Oct 2026 findings across `friends` and `friends-relay` |
| `ouro-work-substrate` mail/trip contract | Versioned JSON Schema + OpenAPI package | Single generated schema shared by Rust v2 and `ouro-work-substrate`, paired with a written behavioral specification and shared cross-language test vectors (see "Mail and trip contract: behavior, not only schema"); eliminates 25/76 mail-protocol drift and missing RSA-OAEP padding |
| Sanctuary / Butler | Extracted external plugin / repo | Finishes removing all remaining 16 static Sanctuary/Butler imports from core |
| RSVP, Trips, Commerce / Stripe | Extracted external plugins / repos | Removes 7.2k LOC of product verticals and Stripe dependency from core |
| `hackamore` | Optional Agent Plugin 1.0 | Wired cleanly as an optional macOS accessibility plugin when enabled |
| Shepherd | Kept as ops/session fallback, removed from Ouroboros only after live app integration passes | `peer.mjs` and `app-sessions` Shepherd bindings are deleted only once the live end-to-end AHP check in section 5.3 passes against the real app; Shepherd itself remains an external ops helper for Housesitter |
| `ourostack/ouroboros-skills` | Archived after dispersal | `skill-management` embedded here; workflow skills moved to `ourostack/desk`; personal skills kept private; redundant skills dropped |
| Agent Plugins 1.0 & marketplace | Pinned `ourostack` marketplace | Every product repo ships its own Agent Plugins 1.0 manifest; **every plugin and skill install requires an exact commit SHA and SHA-256 integrity hash** (unpinned `git clone --depth 1` and raw `main` URLs are forbidden) |

### Mail and trip contract: behavior, not only schema

JSON Schema and OpenAPI describe shapes, not behavior, and the drift this contract exists to end was mostly behavioral (a missing RSA padding mode, the order of failure handling). So the contract package ships three things together, and a change to any one must update the others:

1. The versioned JSON Schema and OpenAPI documents.
2. A written behavioral specification: for each operation, the required ordering of checks, the exact error and quarantine outcomes, idempotency and retry rules, and which side owns each decision.
3. Shared cross-language test vectors, as plain data files (inputs and expected outputs) in the contract package, which both the Rust crate and `ouro-work-substrate` execute in their own CI. At minimum:
   - **`RSA_PKCS1_OAEP_PADDING`.** Vectors for key unwrapping and wrapping with RSA-OAEP, including known-answer ciphertexts, wrong-padding and wrong-key rejections, and a check that a PKCS1 v1.5 ciphertext is rejected, so no implementation can silently use a different padding.
   - **Auth-failure quarantine ordering.** Vectors for a message that fails authentication in each combination with other failures (bad signature plus malformed body, expired plus replayed, unknown sender plus oversize), asserting which failure wins, that the message is quarantined and not delivered, and that no content is parsed before authentication succeeds.

A vector that passes in one language and fails in the other blocks the merge in the repository that changed last.

### External host boundaries (open standards only)

Ouroboros never hardcodes itself into external chat clients, IDEs, or operating-system surfaces. All integration with external hosts runs strictly over open, user-configured protocols: MCP `2025-11-25`, ACP, AHP `1.0.0`, standard platform chat/mail APIs, and shared open-source Ouro UI kits (`ouro-ui`, `ouro-ui-apple`, `ouro-ui-windows`).

## 7. Engineering bar, simulation, budgets, and cutover gate

### Seeded deterministic fault-injection simulation (`ouro-sim`, required in CI)

All stateful core crates inject `Clock`, `Rng`, `Fs`, and `Net` traits from `ouro-core` so `ouro-sim` executes thousands of simulated minutes in seconds with deterministic replay by seed (`ouro-sim --seed <u64>`). Wall-clock sleeps in core unit/simulation tests are forbidden, ending the 5-second shard-timeout flake class permanently.

Mandatory CI fault scenarios:

| Fault scenario | Injected condition | Pass assertion |
|---|---|---|
| Provider quota storm | Sustained HTTP 429 across 100% of provider lanes for 2 simulated hours | Outbound notice router caps user notices to configured rate limit, deduplicates identical alerts, and honors non-LLM pause command within 1 tick with 0 provider calls |
| Mid-write crash | Simulated power loss during SQLite write, approval checkpoint, and inbound journal commit | Recovery replays pending turn cleanly; zero lost obligations/approvals; every crash between an external write and its receipt leaves an `attempted` record, and recovery retries with the same idempotency key or stops for reconciliation, never a blind duplicate send |
| Duplicate inbound burst | Same webhook/message ID delivered 10x across reconnects | Exactly one turn executed; idempotency journal blocks duplicates |
| Compaction overflow | 250-turn tool-heavy session exceeding 3x model context window | `beforeTrim` memory flush executes before every trim; LLM summary preserves active file paths and obligations; history never resets to `[]` |
| Sense crash loop | Sense plugin exits with non-zero status on every 3rd message | Backoff supervisor isolates failure to that sense; other senses stay live; queued messages resume after recovery |
| Unverified child relay | Sub-agent or AHP peer reports "done" without matching tool/file evidence | Verify-before-relay gate blocks unverified "verified done" claim and triggers verification or tags output unverified |
| Approval tamper / expiry | Approval reply arrives after TTL or with mutated tool arguments | Digest mismatch or expiry rejects execution deterministically with typed refusal |
| Disk / log growth | 100,000 log lines + 500 MB simulated private-runtime output | Rotator and pruner enforce configured hard byte ceilings without crashing daemon |

### CI gates: behavior on every pull request, performance on controlled runners

Shared CI runners are too noisy for wall-clock gates, so a pull request is never failed on a timing or memory measurement taken there. Every pull request touching `engine/` is gated on deterministic, behavioral checks only:

| Gate | Hard budget | Method |
|---|---|---|
| Production `unwrap()` / `expect()` / `panic!()` count | **0** | `cargo clippy --workspace --all-targets -- -D warnings` with workspace lints |
| Workspace cycle / layer violation count | **0** | Automated `cargo metadata` DAG checker in CI |
| Sense isolation | Each plugin depends only on its allowed SDK crates, holds no conversation state, and passes the `ouro-sense-sdk` contract harness | Dependency check over `cargo metadata` plus the harness |
| Sandbox isolation | Blocked reads, writes, and egress outside the profile on each OS | Cross-platform sandbox integration tests (section 4.7) |
| No wall-clock sleeps in core tests | **0** | Lint and simulation harness |

Performance targets are measured on a controlled runner (a dedicated, pinned-hardware machine per OS, nothing else running, release builds) on a schedule and on every release candidate, and the results are stored as a trend. A regression opens an issue and blocks the release only when it exceeds the measured noise band of that runner over repeated runs, not on a single sample:

| Metric | Target | Measurement method |
|---|---|---|
| Idle daemon RSS (`ouro-daemon` + 3 connected mock senses, 1 synthetic bundle) | **<= 35 MB** | Linux `/proc/<pid>/status` `VmRSS` and macOS `ps -o rss=` after 10 s settled idle |
| CLI cold startup (`ouro --version`, `ouro status --json` against running daemon) | **<= 25 ms** p95 | Release binary benchmark harness, many runs, reporting the noise band |
| Daemon cold boot to ready IPC socket (1 synthetic bundle) | **<= 150 ms** p95 | Release binary startup timer, many runs, reporting the noise band |

### Shadow and replay evaluation cutover gate (`ouro-eval`)

`src/` cannot be retired and v2 cannot become the default user release until every criterion below passes on `main`:

1. **Bundle round-trip parity.** A suite of synthetic v1 `.ouro` bundles (covering psyche, friends, grants, habits, skills, tasks, `desk/_record/`, and v1 `arc/` trees including nested `obligations/inner`, `flight-recorder/*`, and `evolution/*`, plus bundles with SMTP and each extracted vertical enabled) boots cleanly on v2 through the documented importer and diagnostics, passes `ouro doctor`, and round-trips every non-migrated file untouched. Rollback to v1 is exercised on each bundle.
2. **Shadow / replay evaluation parity.** Running v1 and v2 side-by-side in `ouro-eval` across synthetic multi-turn scenarios (coding + sandboxed shell, compaction + `beforeTrim` memory recall, approval suspend/resume, multi-sense Teams + AHP continuity, provider 429 failover, voice barge-in/reconnect, signed A2A exchange) shows v2 meeting or beating v1 on task completion, safety refusal accuracy, token efficiency, and p95 latency.
3. **Full CI gate green.** `ouro-sim` (minimum 100 deterministic seeds per scenario), all unit/integration tests, the controlled-runner RSS/startup results within their noise bands, `ax-xray --conformance` against `ouro-cli`, the native AX-door and accessibility checks from section 8, the live end-to-end AHP check, and real-binary contract tests for `ouro-friends`, `vendor/desk`, and `ouro-work-substrate` schema compatibility all pass.

### Signed and notarized release distribution

Release CI builds and publishes native artifacts on every tagged release (native runners per architecture, zero `arm64` emulation):

- **macOS:** Universal (`arm64` + `x86_64`) signed with Developer ID and Apple-notarized tarball + Homebrew formula.
- **Windows:** Signed `x86_64` and `arm64` native binaries + `winget` / installer archive.
- **Linux:** `x86_64` and `aarch64` static/minimal tarballs + multi-arch OCI container image built natively on both architectures.
- **Supply-chain integrity and self-update.** Every artifact ships with SHA-256 checksums and SLSA provenance attestations. `ouro update` downloads and verifies the signed release archive directly and swaps an atomic symlink/launcher — replacing shell-string `npm install` and eliminating lagging npm-mirror update failures (`#2096`).

## 8. Milestone DAG and per-crate acceptance criteria

Horizontal engineering agents execute against this DAG in parallel. Every crate PR merges straight to `main` via `gh ouro-pr` once its crate acceptance gate is green.

```text
M0: Workspace scaffold + ouro-core + ouro-friends (Rust core) + ouro-work-substrate JSON Schema
 │
 ├──────────────────────┬───────────────────────┬────────────────────────┐
 ▼                      ▼                       ▼                        ▼
M1a: ouro-arc          M1b: ouro-sandbox       M1c: ouro-providers      M1d: ouro-sense-sdk
 │                      │                       │                        │
 ├──────────┐           │                       │                        ├──────────────┐
 ▼          ▼           │                       │                        ▼              ▼
M1e:       M2a:         │                       │                  M3b: ouro-chat-  M3c: ouro-voice-
ouro-mind  ouro-mcp     │                       │                       sense            sense
 │          │           │                       │                        │              │
 └────┬─────┴───────────┘                       │                        │              │
      ▼                                         │                        │              │
 M2b: ouro-tools                                │                        │              │
      │                                         │                        │              │
      └─────────────────────┬───────────────────┘                        │              │
                            ▼                                            │              │
                  M3a: ouro-sense-host + M3d: ouro-sim                   │              │
                            │                                            │              │
         ┌──────────────────┴─────────────────────┬──────────────────────┴──────────────┘
         ▼                                        ▼
   M4: First-party senses (7 parallel lanes)     M5a: ouro-daemon + M5b: ouro-cli (AX) + M5c: HX native apps
     sense-ahp, sense-teams, sense-imessage,      │
     sense-telegram, sense-mail, sense-voice,     │
     sense-a2a                                    │
         │                                        │
         └───────────────────┬────────────────────┘
                             ▼
               M6: Plugin extractions (Butler, RSVP, Trips, Commerce, hackamore)
                   + embed skill-management + remove Shepherd + archive ouroboros-skills
                             │
                             ▼
               M7: Shadow/replay eval cutover (ouro-eval) + signed/notarized releases
                   + archive v1 src/ to v1-ts-archive tag
```

### Per-crate acceptance criteria

| Milestone | Crate / deliverable | Required public contract | Merge acceptance gate |
|---|---|---|---|
| M0 | `engine/Cargo.toml` + `ouro-core` | `CanonicalMessage`, `ContentBlock`, `ThinkingBlock`, `CacheBreakpoint`, `ToolDescriptor` (Ouro AX), `TurnEvent`, `Clock`/`Rng`/`Fs`/`Net` traits, `SecretRedactor`, OTel/counts telemetry types | `cargo test`, `cargo clippy -- -D warnings`, DAG check CI workflow green; redactor unit tests cover all listed secret patterns + dynamic vault-value scrubbing |
| M0 | `ouro-friends` (`ourostack/friends`) | Rust crate + N-API/WASM `@ouro.bot/friends` bindings; Ed25519/X25519 A2A, DID rotation, trust ladder, grants, CAS store | All 1,381+ behavioral tests ported and green; explicit regression tests prove all 10 remaining Oct 2026 findings (#6, #8, #11, #12, #15, #16, #19, #21, #23, #24) are closed |
| M0 | Shared mail/trip schema contract | Versioned JSON Schema + OpenAPI contract published and consumed by `ouro-work-substrate` and `sense-mail` | Codegen/schema validation passes in both repos; the shared cross-language vectors for `RSA_PKCS1_OAEP_PADDING` and auth-failure quarantine ordering pass in both repos |
| M1a | `ouro-arc` | Bundled SQLite WAL store, continuity CRUD with CAS generations, inbound/turn-attempt journals, digest approval ledger, notice dedup/rate-limit tables, persistent background jobs, v1 `arc/` importer (nested layout), deterministic snapshot exporter | Unit + crash-recovery tests prove atomic commits, CAS conflict detection, fail-loud quarantine on corrupt JSON, importer idempotency, rollback to v1, byte-identical snapshot export for identical state, and lossless import of a synthetic v1 `arc/` tree (including `obligations/inner`, `flight-recorder/*`, `evolution/*`); `state/` is verified ignored by git sync |
| M1b | `ouro-sandbox` | `SandboxSpec`, `SandboxRunner` implementing macOS Seatbelt, Linux Landlock+seccomp, Windows Restricted Token/Job Object/AppContainer, optional OCI backend, credential-masking proxy | Cross-platform CI integration tests prove blocked reads/writes outside allowlist, blocked unauthorized egress, bounded output truncation, and full process-group kill on timeout/cancel; capability-probe tests on old and new kernels/OS versions prove fail-closed `SandboxUnavailable` or verified container fallback, never silent downgrade |
| M1c | `ouro-providers` | `ProviderRuntime` trait + Anthropic, GitHub Copilot, OpenAI/Codex, Azure, MiniMax, generic OpenAI-compatible adapters; live `/models` fetcher; explicit `providerFallback` | Recorded HTTP fixture tests verify streaming on all 6 adapters, Anthropic caching + adaptive thinking replay + stale-signature retry + `defer_loading`, Copilot dynamic `/models` + multi-family routing, and zero silent lane fallback |
| M1d | `ouro-sense-sdk` | Sense Protocol v1 transport (Unix socket, Windows named pipe, stdio), JSON-RPC 2.0 framing, handshake, health, backpressure, graceful drain, mock-host test harness | Round-trip IPC tests on macOS, Linux, and Windows verifying framing, backpressure stall/resume, clean drain, and error envelopes |
| M1e | `ouro-mind` | `.ouro` bundle manifest loader/validator, `psyche/` + `desk/_record/` loader, cached-prefix prompt builder, provenance/scrutiny guards, LLM summarizing compactor, `beforeTrim` flush coordinator | Synthetic v1 bundle boot tests; compaction tests verify `beforeTrim` fires before every trim, tool-use/result spans never split, and history never wipes to `[]` |
| M2a | `ouro-mcp` | MCP `2025-11-25` client (stdio + Streamable HTTP + OAuth 2.1 + tools/resources/prompts/sampling/roots/elicitation/`list_changed` + digest checks + vault env injection), MCP server (`ouro mcp-serve` + MCP App Views `ui://`), pinned Desk MCP (`>= 3.2.950`) | Conformance tests against mock stdio and Streamable HTTP servers covering OAuth, `notifications/tools/list_changed` push refresh, digest rejection on tampered schema, and Desk MCP smoke check |
| M2b | `ouro-tools` | AX-declared built-in tools, sandboxed shell + persistent background jobs, `subagent_spawn`/`status`/`cancel`, digest-bound approval gate, standing-authority/trust/provenance gates, declarative user turn hooks (`hooks.toml`/`hooks.json`) | Tests verify every tool declares valid AX card, tampered approval digest rejects, hook allow/block/mutate + timeout enforcement, and sub-agent capability narrowing |
| M3a + M3d | `ouro-sense-host` + `ouro-sim` | Single unified `run_turn()` pipeline, conversation locks, inbound/turn-attempt recovery, deterministic outbound notice router + non-LLM pause switch, friend adapter, mobile-safe media pipeline, Composed UI fallback, Sense Protocol supervisor | All 8 mandatory `ouro-sim` fault scenarios pass across >= 100 seeds in CI with zero wall-clock sleeps; non-LLM pause verified under 100% provider 429 outage |
| M3b | `ouro-chat-sense` | Thread/lane metadata, Markdown-safe chunking, typing keepalives, reaction mapping, streaming-edit throttling + finalization recovery | Unit and property tests verify no broken Markdown fences on chunk splits, rate-limited edit coalescing, and clean finalization after stream interruption |
| M3c | `ouro-voice-sense` | `response.cancel` barge-in with calibrated speech threshold, Realtime/SIP reconnect + audio buffer, PSTN caller-ID trust ceiling, `voice_pass`/`voice_send_dtmf`, authenticated media routes, post-call summaries | Automated regression suite proving every open voice audit finding (V-02, V-03, V-05 through V-17, NEW-01) is closed |
| M4 | `engine/senses/sense-*` (7 plugins) | Isolated thin binaries for `sense-ahp` (AHP `1.0.0`), `sense-teams`, `sense-imessage`, `sense-telegram`, `sense-mail` (contract-backed, zero SMTP server), `sense-voice`, `sense-a2a` (vault/keychain keys) | Each plugin passes `ouro-sense-sdk` contract harness + mock upstream integration tests; `sense-ahp` passes live loopback AHP `1.0.0` peer + task session handshake built on `ahp-types` `rust/v1.0.0` (prompts via `dispatchAction`, no `chat/message`), and a live end-to-end run against the real app gates Shepherd's removal; hosts authenticate plugin connections and reject plugin-asserted trust or identity; `sense-mail` verifies zero listening SMTP socket |
| M5 | `ouro-daemon`, `ouro-cli`, HX companion surfaces | Long-lived daemon (`launchd`/`systemd`/Windows Service, habits, private-runtime worker, ACP/MCP servers, log rotation, OTel), thin AX `ouro` CLI, `ouro-ui-apple` & `ouro-ui-windows` parity | Daemon idle RSS <= 35 MB, CLI startup <= 25 ms p95, daemon boot <= 150 ms p95 on the controlled runner (within the measured noise band); `ouro-cli` passes `ax-xray --conformance` and builds its AX doors on the existing Rust `ouro-ax` crate; zero Ink/React dependencies; Apple and Windows companion surfaces pass visual, action-contract, accessibility (VoiceOver and NVDA), and native AX-door checks |
| M6 | Ecosystem cleanup & extractions | `skill-management` embedded; Butler/Sanctuary, RSVP, Trips, Commerce/Stripe extracted to external plugins/repos; `hackamore` wired as optional Agent Plugin 1.0; Shepherd removed from Ouroboros once live AHP integration passes; `ourostack/ouroboros-skills` archived; SHA-256 commit pinning enforced for all plugins/skills | Zero static imports of Butler/RSVP/Trips/Commerce/Shepherd in `engine/`; plugin installer rejects unpinned git refs and mismatched SHA-256 digests |
| M7 | Cutover & release pipeline (`ouro-eval`) | Shadow/replay eval parity, signed/notarized macOS/Windows/Linux releases + SLSA provenance + direct self-update, `src/` archived to `v1-ts-archive` | `ouro-eval` v2 >= v1 on all synthetic bundles; 100% v1 bundle round-trip; signed release dry-run verified on macOS, Windows, and Linux; `src/` retired cleanly from `main` |
