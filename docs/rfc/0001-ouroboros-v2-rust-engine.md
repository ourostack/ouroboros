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
| 0 | `ouro-core` | `engine/crates/ouro-core` | none | Canonical IDs, provider-native message IR, Ouro AX descriptors, turn events, errors, vault coordinates, secret redactor, deterministic `Clock`/`Rng`/`Fs`/`Net` traits, OTel and counts-only telemetry primitives |
| 0 | `ouro-sandbox` | `engine/crates/ouro-sandbox` | `ouro-core` | Native OS process confinement (macOS Seatbelt, Linux Landlock + seccomp-bpf, Windows Restricted Token/Job Object/AppContainer), optional OCI container backend, credential-masking proxy |
| 0 | `ouro-friends` | External crate (`ourostack/friends`, pinned in `Cargo.lock`) | `ouro-core` (schema traits only, or standalone) | Friend records, trust ladder, consent grants, DID/Ed25519/X25519 identity, signed/sealed A2A envelopes, dual-key rotation, CAS store, fail-closed imprint (also exported to TypeScript via N-API/WASM as `@ouro.bot/friends`) |
| 1 | `ouro-arc` | `engine/crates/ouro-arc` | `ouro-core` | Bundled SQLite WAL stores (`arc.db`), continuity state (obligations, cares, intentions, episodes, presence, attention), inbound/turn-attempt journals, digest-bound approval ledger, outbound notice dedup/rate-limit store, persistent background job registry, flight recorder, v1 JSON migration |
| 1 | `ouro-mind` | `engine/crates/ouro-mind` | `ouro-core`, `ouro-arc`, `ouro-friends` | `.ouro` bundle manifest loader/validator, `psyche/` assembly, prompt budgeting, provenance/scrutiny guards, `desk/_record/` diary/notes reader/writer, LLM summarizing compaction engine, mandatory `beforeTrim` flush coordinator |
| 1 | `ouro-providers` | `engine/crates/ouro-providers` | `ouro-core` | Provider-native streaming clients (Anthropic, GitHub Copilot, OpenAI/Codex, Azure, MiniMax, generic OpenAI-compatible), dynamic `/models` catalog, prompt caching, adaptive thinking replay, `defer_loading`, multi-account pools, opt-in failover chains |
| 2 | `ouro-mcp` | `engine/crates/ouro-mcp` | `ouro-core`, `ouro-arc` | MCP `2025-11-25` client (stdio, Streamable HTTP, OAuth 2.1, tools/resources/prompts/sampling/roots/elicitation/`list_changed`, digest checks, vault env injection) and server (`ouro mcp-serve` stdio + Streamable HTTP + MCP App Views) plus Desk MCP lifecycle |
| 2 | `ouro-tools` | `engine/crates/ouro-tools` | `ouro-core`, `ouro-arc`, `ouro-mind`, `ouro-sandbox`, `ouro-mcp`, `ouro-friends` | Built-in AX-declared tool registry, sandboxed shell and persistent background jobs, sub-agent spawn/await/cancel primitives, deterministic standing-authority/provenance/verify-before-relay gates, digest-bound approval checks, declarative user turn hooks |
| 3 | `ouro-sense-host` | `engine/crates/ouro-sense-host` | `ouro-core`, `ouro-arc`, `ouro-mind`, `ouro-providers`, `ouro-tools`, `ouro-mcp`, `ouro-friends` | Single unified turn loop, in-process sub-agent scheduler, conversation locks, inbound/turn-attempt recovery, deterministic outbound notice router + non-LLM pause switch, friend adapter, mobile-safe media pipeline, Composed UI fallback, Sense Protocol v1 supervisor |
| 3 | `ouro-sense-sdk` | `engine/crates/ouro-sense-sdk` | `ouro-core` | Shared out-of-process Sense Protocol v1 client/transport library (Unix socket, Windows named pipe, stdio), framing, handshake, health, backpressure, graceful drain, plugin test harness |
| 3 | `ouro-chat-sense` | `engine/crates/ouro-chat-sense` | `ouro-core`, `ouro-sense-sdk` | Shared text-chat adapter primitives: threading/lane metadata, typing indicators, Markdown-safe chunking, reaction mapping, streaming-edit throttling, finalized-message recovery |
| 3 | `ouro-voice-sense` | `engine/crates/ouro-voice-sense` | `ouro-core`, `ouro-sense-sdk` | Shared voice-adapter primitives: `response.cancel` barge-in, calibrated speech threshold, Realtime/SIP reconnect, audio buffering, PSTN caller-ID trust ceiling, `READ_ONLY_TOOLS` trust gate, `voice_pass`/`voice_send_dtmf`, SSRF-safe audio fetch, post-call summary pipeline |
| 4 | `ouro-daemon` | `engine/crates/ouro-daemon` | `ouro-core`, `ouro-arc`, `ouro-mind`, `ouro-providers`, `ouro-tools`, `ouro-mcp`, `ouro-sense-host`, `ouro-friends` | Single long-lived daemon (`launchd`/`systemd`/Windows Service), bundle discovery, habit/cron scheduler, private-runtime worker, Sense Protocol supervisor, MCP server, ACP server (`ouro acp-serve`), local IPC control plane, log rotation, archive pruning, crash tombstones, OTel export |
| 4 | `ouro-cli` | `engine/crates/ouro-cli` | `ouro-core`, `ouro-arc`, `ouro-mind`, `ouro-providers`, `ouro-mcp` | Thin Ouro AX-conformant `ouro` binary generated/validated from `ouro-actions`, IPC client to `ouro-daemon`, `ax-xray --conformance` passing, deterministic JSON non-TTY output |
| 4 | `sense-*` (7 plugins) | `engine/senses/sense-*` | `ouro-core`, `ouro-sense-sdk`, plus `ouro-chat-sense` or `ouro-voice-sense` (`sense-a2a` also uses `ouro-friends`) | Thin isolated transport adapters (< 1,000 LOC each): `sense-ahp`, `sense-teams`, `sense-imessage`, `sense-telegram`, `sense-mail`, `sense-voice`, `sense-a2a` |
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
| `arc/` | v2 stores live continuity state in `arc/arc.db` (SQLite WAL). On first boot against a v1 bundle containing `arc/*.json`, `ouro-arc` runs an idempotent transaction importing every valid record into `arc.db`, writes a migration receipt, quarantines any corrupt JSON with a diagnostic report instead of silently dropping it, and retains the original JSON files in `arc/.v1-backup/` until operator cleanup. |
| `state/` | Stores session transcripts, bounded rotating logs (configurable size/count cap, default 50 MB total per agent), bounded private-runtime archives (default 250 MB cap with age-based pruning so multi-gigabyte disk exhaustion cannot recur), and `attachment:<source>:<id>` media metadata. |

### Credential contract (unchanged from v1)

- One Bitwarden/Vaultwarden vault per agent holds all raw secrets (`providers/<provider>`, `runtime/config`, `runtime/machines/<machine-id>/config`, and freeform credential items). There is no machine-wide secret pool.
- Unlock material is machine-local cache only, stored in macOS Keychain, Windows DPAPI, or Linux Secret Service (plaintext fallback only by explicit human choice with non-echoing confirmation and minimum strength rules).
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

- **Live capability discovery.** `ouro-providers` fetches `/models` (or equivalent provider discovery endpoints) with a bounded in-memory TTL cache (default 6 hours, refreshable via `ouro provider refresh`) and extracts context window, max output tokens, vision support, reasoning-effort support, tool-calling support, and API endpoint family dynamically. Static fallback metadata is used only when a provider has no discovery endpoint and is validated by schema tests.
- **Accurate endpoint routing.** GitHub Copilot routing selects Chat Completions vs. Responses API from discovered model family metadata rather than a hardcoded `/^(claude|gemini)/` regex, so GPT, Claude, Gemini, Grok, MAI, and Auto models route cleanly with full `reasoning_effort` and vision headers (`Copilot-Vision-Request: true`).
- **Streaming everywhere.** Every provider adapter — including generic OpenAI-compatible endpoints — streams responses (`stream: true`), accepts configurable base URLs from `agent.json`, supports text paired with tool calls, removes arbitrary 8-tool caps, and handles `finish_reason: "length"` cleanly via continuation or truncation signaling rather than throwing a fatal error.
- **Multi-account pools and explicit failover.** `AccountPool` manages quota cooldowns across accounts within a configured provider, and opt-in `providerFallback` transitions only when configured in `agent.json` — always logged, recorded in telemetry, and reported to the user. Silent lane fallback between `outward` and `inner` remains forbidden.

### 4.3 Summarizing compaction and mandatory `beforeTrim` memory flush

History never drops silently and never resets to `[]`:

1. **Soft threshold — mandatory `beforeTrim` memory flush.** When estimated session tokens reach `soft_compaction_ratio` (default `0.72` of model context window), `ouro-mind` runs a single silent `beforeTrim` turn with tool access restricted to durable memory writes (`desk_record_write`, `arc_upsert`, `friend_note_write`) so unrecorded decisions, file paths, commitments, and preferences persist to `desk/_record/` and `arc/` before any message leaves active context.
2. **Compaction pass — LLM summarization.** Immediately after `beforeTrim` completes (or if memory flush has nothing new to save), `ouro-mind` selects the oldest tool-coherent span (never splitting a `ToolUse` from its `ToolResult`) and summarizes it via the configured lane model into a structured `CompactionSummary` block capturing active goals, key decisions, modified files/resources, open obligations, and unresolved questions. The full raw transcript remains intact in `state/sessions/`.
3. **Hard emergency bound.** If a single turn or tool output still exceeds the hard limit (`0.92` of context window), `ouro-mind` truncates oversized tool outputs with explicit byte/line markers and runs an emergency structured compaction pass while always preserving the system prompt, latest compaction summary, and current user turn. Wiping history to `[]` is banned and enforced by unit and simulation tests.

### 4.4 Native in-process sub-agents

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
- **Windows:** Restricted Token paired with a Job Object (enforcing process-tree termination on cancel/timeout, memory cap, and CPU limit) and AppContainer isolation for untrusted workloads.
- **OCI container backend (optional).** Configurable per bundle or tool profile (`docker` / `podman`) for isolated multi-tenant or high-risk runs, sharing the same `SandboxSpec` trait.
- **Credential-masking proxy.** When a sandboxed command needs authenticated API access, `ouro-sandbox` injects scoped proxy credentials or placeholder tokens that a host-side proxy swaps on outbound allowlisted requests, keeping raw vault secrets out of the subprocess environment.
- **Hard limits.** Every sandboxed invocation enforces wall-clock timeout, memory cap, stdout/stderr byte cap (32,000-character structured truncation with overflow saved to a bounded run artifact), and complete process-group termination on cancel or approval revocation.

### 4.8 Atomic SQLite WAL `arc` stores and persistent background jobs

- **Single SQLite WAL database per bundle (`arc/arc.db`).** Built with statically bundled `rusqlite` (`PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;`). Eliminates native `better-sqlite3` installs and all `writeFileSync` mid-write corruption.
- **Fail-loud integrity.** Corrupted rows or unreadable legacy JSON files are never silently swallowed; `ouro-arc` quarantines corrupt input into `arc/quarantine/` and raises an explicit repair finding in `ouro doctor`.
- **Optimistic concurrency (CAS).** All mutable records (obligations, cares, friend records, grants, approvals) carry a monotonic `generation` column checked in `WHERE id = ? AND generation = ?`, eliminating lost concurrent updates.
- **Persistent background jobs.** Long-running shell commands and background workflows persist in `arc.db` (`job_id`, `pid`, `pgid`, `start_time_ns`, `command`, `sandbox_profile`, `status`, `log_path`). Daemon restarts reattach or cleanly mark orphaned jobs dead; revoking permission kills the entire process group immediately.

### 4.9 Secret redaction, OpenTelemetry, and counts-only telemetry healing

- **Comprehensive secret redactor (`ouro-core::redact`).** Runs automatically on every log event, flight-recorder frame, OTel span attribute, error message, hook input, and outbound notice. Matches structured token patterns (`sk-ant-*`, `sk-proj-*`, `sk-*`, `ghp_*`, `github_pat_*`, `gho_*`, `ghs_*`, `xox[baprs]-*`, `AKIA*`, `ASIA*`, AWS secret access keys, Azure SAS/connection strings, JWTs, `Bearer` headers, `api_key=`/`token=` URL params) **plus** exact/substring matching against every secret value currently loaded in the agent's in-memory vault cache.
- **OpenTelemetry (`OTLP`).** `ouro-daemon` exports standard OTLP traces, metrics, and structured logs when an OTLP endpoint is configured. Prompt and message content capture is **off by default** and requires explicit opt-in.
- **Counts-only telemetry healing.** Locally (in `arc.db` rolling counters), `ouro-sense-host` tracks operational counts only — provider 429s, retries, notice suppressions, dropped/restarted sense turns, compaction counts, and approval latencies — with zero message text. Automated circuit breakers and `ouro doctor` read these counts to detect degradation and trigger deterministic backoff or repair guidance without spending model tokens.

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
- **Desk MCP.** Continues running the pinned `vendor/desk` MCP server (`desk.lock.json` updated automatically by CI with a contract smoke check), moving immediately to Desk `>= 3.2.950` whose pure-JS `node:sqlite` pack drops ~18 MB of native `better-sqlite3` platform tarballs.

### 5.2 ACP server (`ouro acp-serve`)

`ouro-daemon` exposes an Agent Client Protocol (`ACP`) server over stdio and loopback transport so any ACP-compatible editor, terminal, or bring-your-own-agent chat host can drive an Ouroboros agent over an open standard with full bundle memory, tools, and approvals.

### 5.3 Native AHP `1.0.0` sense (`sense-ahp`)

`sense-ahp` implements the public **Agent Host Protocol (`AHP 1.0.0`)** directly inside the daemon's sense layer:

- **Session model.** Exposes one persistent AHP peer session for continuous operator collaboration alongside on-demand AHP task sessions, advertising workspace directories so AHP clients present Ouroboros as a first-class named workspace peer.
- **Protocol capabilities.** Handles bidirectional AHP session messaging, session creation, live session status queries, pending-input and plan-approval resolution, and structured rich chat updates — while running 100% of every turn through Ouroboros's own unified turn loop, `.ouro` memory, providers, and policy gates.
- **Continuity and simplification.** Shares live continuity across Teams (`sense-teams`), AHP (`sense-ahp`), and every other sense through `ouro-sense-host`. Eliminates intermediate LLM relay hops and removes Shepherd completely from Ouroboros (stopping the 10-second polling REST quota burn tracked in `#2100`).

### 5.4 Signed A2A via Rust-core `ouro-friends`

- **Single Rust cryptographic core.** `ouro-friends` becomes a pure-Rust crate providing DID identity (`did:key`), Ed25519 signing, X25519 sealed chat envelopes, seen-ledger replay protection, dual-key rotation proofs, trust-ladder mutations, consent grants, and CAS-protected storage — compiled to native Rust for Ouroboros v2 and exported to Node.js/TypeScript via N-API (and WASM for browser/edge) as `@ouro.bot/friends` so the entire ecosystem shares one audited implementation.
- **Closing all 10 remaining October 2026 audit findings.** Shipping `ouro-friends` v2 requires closing every open and partial finding documented in [`docs/audits/2026-12-07-owned-dependencies-audit.md`](../audits/2026-12-07-owned-dependencies-audit.md):
  - `#8` fail-closed first imprint (store read/write errors never promote an unknown contact to `family`).
  - `#11` compare-and-set generation check on every friend and token update.
  - `#12` least-privilege MCP dispatch (caller identity authenticated, no default `family` on `connect_to`, no unverified `tofuVerifier` trust assertion).
  - `#15`, `#16`, `#19`, `#21`, `#24` runtime enum validation in library calls, atomic grant writes, clean schema types/descriptions, accurate docs, and removal of the dead plaintext `./mailbox` transport.
  - `friends-relay` `#6` and `#23` authenticated handle updates (requiring current key proof) and unique DID constraint, per-sender credentials, constant-time auth comparisons, scheduled expired-message sweeps, and real-relay contract tests in CI.
- **Vault/keychain key custody.** A2A signing and encryption private keys move out of plaintext `~/.ouro-cli/a2a/*.json` (`#1692`) into the agent vault (for agents) and OS keychain (for CLI identities). `sense-a2a` enforces HTTP-edge body caps, rate limiting, request timeouts, and signature verification before dispatching turns.

### 5.5 Thin Ouro AX CLI (`ouro-cli`)

- **Retire the legacy TUI and parser.** End-of-life Ink 3 / React 17 TUI (`src/senses/cli/`) and the 10,391-line hand-written `cli-exec.ts` / 3,154-line `cli-parse.ts` are retired completely.
- **Single-source AX doors.** `ouro-cli` is a thin, fast Rust binary whose command tree, flags, help text, refusal codes, and next-step commands are generated from and verified against `ouro-actions` declarations (`actions/*.actions.mts`) and gated in CI by `ax-xray --conformance`.
- **Clean TTY and non-TTY modes.** Interactive TTY sessions render crisp line-oriented progress checklists and structured status tables; non-TTY invocations emit deterministic `--json` envelopes with zero ANSI noise and <= 25 ms p95 cold startup.

### 5.6 Ouro HX native companion surfaces

Human visual interaction moves from terminal-emulated React 17 to native companion applications built on **Ouro HX** and **Composed UI / One Action Declaration**:

- **Apple (`ouro-ui-apple`, SwiftUI)** and **Windows (`ouro-ui-windows`, WinUI 3)** companion surfaces brought to visual and functional parity with `ouro-ui` web, contributing any missing components upstream to `ouro-ui` first rather than forking local widgets.
- **One Action Declaration.** Tools, approvals, status cards, and readiness repairs declare their structured UI surface once; `ouro-sense-host` emits Composed UI descriptors that native Apple and Windows surfaces render as native controls, chat senses degrade cleanly into platform cards or concise Markdown, and voice/CLI degrade into plain text.

## 6. DRY two-layer sense architecture and ecosystem boundary

Ouroboros v2 enforces a strict two-layer separation so every sense plugin stays a thin transport adapter under ~1,000 lines of code with zero duplicated turn, lock, notice, or safety logic.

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
│ Isolated First-Party Sense Plugins (engine/senses/*, each < 1,000 LOC)       │
│   sense-ahp   sense-teams   sense-imessage   sense-telegram                  │
│   sense-mail  sense-voice   sense-a2a                                        │
│   (Third-party senses connect over the exact same public Sense Protocol v1)  │
└──────────────────────────────────────────────────────────────────────────────┘
```

### Layer 1: Universal invariants in `ouro-sense-host`

Every sense — first-party or third-party — inherits all nine invariants automatically:

1. **Single unified turn pipeline.** Every message from CLI, AHP, Teams, iMessage, Telegram, Mail, Voice, A2A, MCP, or ACP enters one `run_turn()` pipeline. Separate CLI, shared-turn, and approval-resume turn builders are eliminated.
2. **Inbound and turn-attempt journals.** Every inbound event persists in `arc.db` with its transport idempotency key before acknowledgement; crash recovery replays incomplete turns up to a strict attempt bound and never silently drops or double-runs a turn.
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

- **Handshake (`sense.handshake`).** Plugin declares `{ sense_id, protocol_version: "1.0", transport_trust_ceiling, capabilities: { threading, typing, reactions, streaming_edits, media_upload, voice_realtime, composed_ui }, max_inflight }`. Host replies with `{ agent_id, session_nonce, limits }`.
- **Health and supervision (`sense.health`, `sense.shutdown`).** Host polls or receives heartbeat frames; unresponsive or crashed plugins restart with capped exponential backoff and surface explicit degraded status (`needs_config`, `ready`, `running`, `error`) without bringing down the daemon or other senses.
- **Inbound delivery (`sense.inbound`).** Plugin sends `{ idempotency_key, conversation_id, thread_id?, sender_external_id, sent_at, content_blocks, attachments, transport_meta }`. Host journals atomically and acknowledges before starting the model turn; backpressure credits bound in-flight queue depth.
- **Outbound delivery (`sense.outbound`, `sense.typing`, `sense.reaction`).** Host sends finalized or throttled-stream replies, typing states, reactions, and Composed UI payloads; plugin returns a delivery receipt (`external_message_id`, `delivered_at`) or a typed retryable/terminal error.
- **Media transfer (`sense.media.upload`, `sense.media.download`).** Streams media by `attachment:<source>:<id>` handle over local file descriptors or chunked paths under bounded size limits — never base64-bloating JSON-RPC control frames.
- **Deterministic control (`sense.pause`).** Host notifies plugins immediately when the non-LLM pause switch engages or clears.

### Layer 2: Shared adapter crates

- **`ouro-sense-sdk`:** Implements the Sense Protocol v1 transport, framing, handshake, backpressure credits, health reporting, structured errors, graceful drain, and an in-memory mock-host test harness for plugin unit tests.
- **`ouro-chat-sense`:** Built on `ouro-sense-sdk` for `sense-teams`, `sense-imessage`, and `sense-telegram`. Implements thread/lane metadata propagation, Markdown-safe chunking respecting platform length limits, typing-indicator keepalives, reaction mapping, and throttled streaming edits with guaranteed finalization recovery (preventing Teams or chat streams from stranding mid-reply as "stopped").
- **`ouro-voice-sense`:** Built on `ouro-sense-sdk` for `sense-voice`. Closes every open voice audit defect by construction:
  - real `response.cancel` barge-in with calibrated speech-energy thresholds (preventing weak noise from cancelling replies while letting real caller speech interrupt cleanly);
  - automatic Realtime/SIP socket reconnect and audio buffering without dropping active calls;
  - explicit PSTN caller-ID trust ceiling (caller ID alone never grants `friend` or `family` trust) and `READ_ONLY_TOOLS` trust gating;
  - `voice_pass` and `voice_send_dtmf` call-control tools, `transcription.failed` handling, and deterministic `voice_end_call` teardown (eliminating the 7.5 s fallback wait);
  - SSRF-safe audio fetch (private-IP blocking + strict timeout) and authenticated per-call media serving (eliminating unauthenticated `handleAudio` file reads);
  - automatic post-call transcript summarization into `desk/_record/` and `arc/`.

### First-party sense plugins and ecosystem boundaries

| Surface / component | v2 home | Key change from v1 |
|---|---|---|
| `sense-ahp` | `engine/senses/sense-ahp` | Native AHP `1.0.0` sense; one persistent peer session + on-demand task sessions; replaces Shepherd polling and intermediate model relays |
| `sense-teams` | `engine/senses/sense-teams` | Thin `ouro-chat-sense` adapter over Teams APIs; shares continuity with AHP and all other senses |
| `sense-imessage` | `engine/senses/sense-imessage` | Thin `ouro-chat-sense` BlueBubbles adapter (single trunk + lane metadata, webhook reconciliation); replaces 5.8k-line monolith |
| `sense-telegram` | `engine/senses/sense-telegram` | Thin `ouro-chat-sense` Telegram adapter; replaces 2.9k-line monolith |
| `sense-mail` | `engine/senses/sense-mail` | Consumes versioned JSON Schema / OpenAPI contract shared with `ouro-work-substrate` (Cloudflare hosted mail) + standard mail APIs/CLIs; **embedded `0.0.0.0` cleartext SMTP server is dropped completely** |
| `sense-voice` | `engine/senses/sense-voice` | Thin `ouro-voice-sense` adapter for Twilio SIP, OpenAI Realtime, and local audio; replaces 6.3k-line monolith |
| `sense-a2a` | `engine/senses/sense-a2a` | Signed Ed25519/X25519 A2A transport + offline relay client over `ouro-friends` with vault/keychain keys and HTTP-edge validation |
| `skill-management` | Embedded in `ourostack/ouroboros` | Shipped directly inside the repo and copied locally into bundles; eliminates unpinned runtime fetch from mutable `main` |
| Desk MCP | Vendored in `ourostack/ouroboros` (`vendor/desk`) | Kept with automated `desk.lock.json` bumps + contract smoke test; upgraded to pure-JS `node:sqlite` (`>= 3.2.950`) |
| `ouro-friends` | `ourostack/friends` (Rust core + N-API/WASM) | Replaces TS core; closes all 10 remaining Oct 2026 findings across `friends` and `friends-relay` |
| `ouro-work-substrate` mail/trip contract | Versioned JSON Schema + OpenAPI package | Single generated schema shared by Rust v2 and `ouro-work-substrate`; eliminates 25/76 mail-protocol drift and missing RSA-OAEP padding |
| Sanctuary / Butler | Extracted external plugin / repo | Finishes removing all remaining 16 static Sanctuary/Butler imports from core |
| RSVP, Trips, Commerce / Stripe | Extracted external plugins / repos | Removes 7.2k LOC of product verticals and Stripe dependency from core |
| `hackamore` | Optional Agent Plugin 1.0 | Wired cleanly as an optional macOS accessibility plugin when enabled |
| Shepherd | Removed 100% from Ouroboros | `peer.mjs` and `app-sessions` Shepherd bindings deleted once `sense-ahp` lands; Shepherd remains solely as an external ops helper for Housesitter |
| `ourostack/ouroboros-skills` | Archived after dispersal | `skill-management` embedded here; workflow skills moved to `ourostack/desk`; personal skills kept private; redundant skills dropped |
| Agent Plugins 1.0 & marketplace | Pinned `ourostack` marketplace | Every product repo ships its own Agent Plugins 1.0 manifest; **every plugin and skill install requires an exact commit SHA and SHA-256 integrity hash** (unpinned `git clone --depth 1` and raw `main` URLs are forbidden) |

### External host boundaries (open standards only)

Ouroboros never hardcodes itself into external chat clients, IDEs, or operating-system surfaces. All integration with external hosts runs strictly over open, user-configured protocols: MCP `2025-11-25`, ACP, AHP `1.0.0`, standard platform chat/mail APIs, and shared open-source Ouro UI kits (`ouro-ui`, `ouro-ui-apple`, `ouro-ui-windows`).

## 7. Engineering bar, simulation, budgets, and cutover gate

### Seeded deterministic fault-injection simulation (`ouro-sim`, required in CI)

All stateful core crates inject `Clock`, `Rng`, `Fs`, and `Net` traits from `ouro-core` so `ouro-sim` executes thousands of simulated minutes in seconds with deterministic replay by seed (`ouro-sim --seed <u64>`). Wall-clock sleeps in core unit/simulation tests are forbidden, ending the 5-second shard-timeout flake class permanently.

Mandatory CI fault scenarios:

| Fault scenario | Injected condition | Pass assertion |
|---|---|---|
| Provider quota storm | Sustained HTTP 429 across 100% of provider lanes for 2 simulated hours | Outbound notice router caps user notices to configured rate limit, deduplicates identical alerts, and honors non-LLM pause command within 1 tick with 0 provider calls |
| Mid-write crash | Simulated power loss during SQLite write, approval checkpoint, and inbound journal commit | Recovery replays pending turn cleanly; zero lost obligations/approvals; zero duplicate tool side effects |
| Duplicate inbound burst | Same webhook/message ID delivered 10x across reconnects | Exactly one turn executed; idempotency journal blocks duplicates |
| Compaction overflow | 250-turn tool-heavy session exceeding 3x model context window | `beforeTrim` memory flush executes before every trim; LLM summary preserves active file paths and obligations; history never resets to `[]` |
| Sense crash loop | Sense plugin exits with non-zero status on every 3rd message | Backoff supervisor isolates failure to that sense; other senses stay live; queued messages resume after recovery |
| Unverified child relay | Sub-agent or AHP peer reports "done" without matching tool/file evidence | Verify-before-relay gate blocks unverified "verified done" claim and triggers verification or tags output unverified |
| Approval tamper / expiry | Approval reply arrives after TTL or with mutated tool arguments | Digest mismatch or expiry rejects execution deterministically with typed refusal |
| Disk / log growth | 100,000 log lines + 500 MB simulated private-runtime output | Rotator and pruner enforce configured hard byte ceilings without crashing daemon |

### CI-enforced resource and startup budgets

Measured on release builds in CI on every PR touching `engine/` (hard failure on regression):

| Metric | Hard CI budget | Measurement method |
|---|---|---|
| Idle daemon RSS (`ouro-daemon` + 3 connected mock senses, 1 synthetic bundle) | **<= 35 MB** | Linux `/proc/<pid>/status` `VmRSS` and macOS `ps -o rss=` after 10 s settled idle |
| CLI cold startup (`ouro --version`, `ouro status --json` against running daemon) | **<= 25 ms** (p95 over 20 runs) | Release binary hyperfine/harness benchmark in CI |
| Daemon cold boot to ready IPC socket (1 synthetic bundle) | **<= 150 ms** (p95 over 10 runs) | Release binary startup timer in CI |
| Production `unwrap()` / `expect()` / `panic!()` count | **0** | `cargo clippy --workspace --all-targets -- -D warnings` with workspace lints |
| Workspace cycle / layer violation count | **0** | Automated `cargo metadata` DAG checker in CI |

### Shadow and replay evaluation cutover gate (`ouro-eval`)

`src/` cannot be retired and v2 cannot become the default user release until every criterion below passes on `main`:

1. **Bundle round-trip parity.** A suite of synthetic v1 `.ouro` bundles (covering psyche, friends, grants, habits, skills, tasks, `desk/_record/`, and v1 `arc/*.json`) boots cleanly on v2, passes `ouro doctor`, and round-trips every non-migrated file untouched.
2. **Shadow / replay evaluation parity.** Running v1 and v2 side-by-side in `ouro-eval` across synthetic multi-turn scenarios (coding + sandboxed shell, compaction + `beforeTrim` memory recall, approval suspend/resume, multi-sense Teams + AHP continuity, provider 429 failover, voice barge-in/reconnect, signed A2A exchange) shows v2 meeting or beating v1 on task completion, safety refusal accuracy, token efficiency, and p95 latency.
3. **Full CI gate green.** `ouro-sim` (minimum 100 deterministic seeds per scenario), all unit/integration tests, RSS/startup budgets, `ax-xray --conformance` against `ouro-cli`, and real-binary contract tests for `ouro-friends`, `vendor/desk`, and `ouro-work-substrate` schema compatibility all pass.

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
| M0 | Shared mail/trip schema contract | Versioned JSON Schema + OpenAPI contract published and consumed by `ouro-work-substrate` and `sense-mail` | Codegen/schema validation passes in both repos; explicit RSA-OAEP padding and auth-failure quarantine precedence verified |
| M1a | `ouro-arc` | Bundled SQLite WAL store, continuity CRUD with CAS generations, inbound/turn-attempt journals, digest approval ledger, notice dedup/rate-limit tables, persistent background jobs, v1 JSON idempotent importer | Unit + crash-recovery tests prove atomic commits, CAS conflict detection, fail-loud quarantine on corrupt JSON, and lossless import of synthetic v1 `arc/*.json` |
| M1b | `ouro-sandbox` | `SandboxSpec`, `SandboxRunner` implementing macOS Seatbelt, Linux Landlock+seccomp, Windows Restricted Token/Job Object/AppContainer, optional OCI backend, credential-masking proxy | Cross-platform CI integration tests prove blocked reads/writes outside allowlist, blocked unauthorized egress, bounded output truncation, and full process-group kill on timeout/cancel |
| M1c | `ouro-providers` | `ProviderRuntime` trait + Anthropic, GitHub Copilot, OpenAI/Codex, Azure, MiniMax, generic OpenAI-compatible adapters; live `/models` fetcher; `AccountPool`; explicit `providerFallback` | Recorded HTTP fixture tests verify streaming on all 6 adapters, Anthropic caching + adaptive thinking replay + stale-signature retry + `defer_loading`, Copilot dynamic `/models` + multi-family routing, and zero silent lane fallback |
| M1d | `ouro-sense-sdk` | Sense Protocol v1 transport (Unix socket, Windows named pipe, stdio), JSON-RPC 2.0 framing, handshake, health, backpressure, graceful drain, mock-host test harness | Round-trip IPC tests on macOS, Linux, and Windows verifying framing, backpressure stall/resume, clean drain, and error envelopes |
| M1e | `ouro-mind` | `.ouro` bundle manifest loader/validator, `psyche/` + `desk/_record/` loader, cached-prefix prompt builder, provenance/scrutiny guards, LLM summarizing compactor, `beforeTrim` flush coordinator | Synthetic v1 bundle boot tests; compaction tests verify `beforeTrim` fires before every trim, tool-use/result spans never split, and history never wipes to `[]` |
| M2a | `ouro-mcp` | MCP `2025-11-25` client (stdio + Streamable HTTP + OAuth 2.1 + tools/resources/prompts/sampling/roots/elicitation/`list_changed` + digest checks + vault env injection), MCP server (`ouro mcp-serve` + MCP App Views `ui://`), pinned Desk MCP (`>= 3.2.950`) | Conformance tests against mock stdio and Streamable HTTP servers covering OAuth, `notifications/tools/list_changed` push refresh, digest rejection on tampered schema, and Desk MCP smoke check |
| M2b | `ouro-tools` | AX-declared built-in tools, sandboxed shell + persistent background jobs, `subagent_spawn`/`status`/`cancel`, digest-bound approval gate, standing-authority/trust/provenance gates, declarative user turn hooks (`hooks.toml`/`hooks.json`) | Tests verify every tool declares valid AX card, tampered approval digest rejects, hook allow/block/mutate + timeout enforcement, and sub-agent capability narrowing |
| M3a + M3d | `ouro-sense-host` + `ouro-sim` | Single unified `run_turn()` pipeline, conversation locks, inbound/turn-attempt recovery, deterministic outbound notice router + non-LLM pause switch, friend adapter, mobile-safe media pipeline, Composed UI fallback, Sense Protocol supervisor | All 8 mandatory `ouro-sim` fault scenarios pass across >= 100 seeds in CI with zero wall-clock sleeps; non-LLM pause verified under 100% provider 429 outage |
| M3b | `ouro-chat-sense` | Thread/lane metadata, Markdown-safe chunking, typing keepalives, reaction mapping, streaming-edit throttling + finalization recovery | Unit and property tests verify no broken Markdown fences on chunk splits, rate-limited edit coalescing, and clean finalization after stream interruption |
| M3c | `ouro-voice-sense` | `response.cancel` barge-in with calibrated speech threshold, Realtime/SIP reconnect + audio buffer, PSTN caller-ID trust ceiling, `READ_ONLY_TOOLS` trust gate, `voice_pass`/`voice_send_dtmf`, SSRF-safe audio fetch, authenticated media routes, post-call summaries | Automated regression suite proving every open voice audit finding (V-02, V-03, V-05 through V-17, NEW-01) is closed |
| M4 | `engine/senses/sense-*` (7 plugins) | Isolated thin binaries (< 1,000 LOC each) for `sense-ahp` (AHP `1.0.0`), `sense-teams`, `sense-imessage`, `sense-telegram`, `sense-mail` (contract-backed, zero SMTP server), `sense-voice`, `sense-a2a` (vault/keychain keys) | Each plugin passes `ouro-sense-sdk` contract harness + mock upstream integration tests; `sense-ahp` passes live loopback AHP `1.0.0` peer + task session handshake; `sense-mail` verifies zero listening SMTP socket |
| M5 | `ouro-daemon`, `ouro-cli`, HX companion surfaces | Long-lived daemon (`launchd`/`systemd`/Windows Service, habits, private-runtime worker, ACP/MCP servers, log rotation, OTel), thin AX `ouro` CLI, `ouro-ui-apple` & `ouro-ui-windows` parity | Daemon idle RSS <= 35 MB, CLI startup <= 25 ms p95, daemon boot <= 150 ms p95; `ouro-cli` passes `ax-xray --conformance`; zero Ink/React dependencies; Apple and Windows companion visual checks pass |
| M6 | Ecosystem cleanup & extractions | `skill-management` embedded; Butler/Sanctuary, RSVP, Trips, Commerce/Stripe extracted to external plugins/repos; `hackamore` wired as optional Agent Plugin 1.0; Shepherd removed from Ouroboros; `ourostack/ouroboros-skills` archived; SHA-256 commit pinning enforced for all plugins/skills | Zero static imports of Butler/RSVP/Trips/Commerce/Shepherd in `engine/`; plugin installer rejects unpinned git refs and mismatched SHA-256 digests |
| M7 | Cutover & release pipeline (`ouro-eval`) | Shadow/replay eval parity, signed/notarized macOS/Windows/Linux releases + SLSA provenance + direct self-update, `src/` archived to `v1-ts-archive` | `ouro-eval` v2 >= v1 on all synthetic bundles; 100% v1 bundle round-trip; signed release dry-run verified on macOS, Windows, and Linux; `src/` retired cleanly from `main` |
