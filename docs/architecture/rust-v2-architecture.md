# Ouroboros Rust v2 Architecture & Capability Matrix

Ouroboros Rust v2 (`engine/`, binary `ouro-v2`) is a clean-sheet, 22-crate Rust personal-agent and coding-harness engine designed to run continuously for months on a laptop, desktop, or server with low memory overhead, durable memory, native OS sandboxing, co-equal communication senses, and deterministic verification.

- **Accepted RFC:** [`docs/rfc/0001-ouroboros-v2-rust-engine.md`](../rfc/0001-ouroboros-v2-rust-engine.md)
- **Unhobbling & Prompt Audit:** [`docs/architecture/unhobbling-audit.md`](unhobbling-audit.md)
- **v1 → v2 Cutover Runbook:** [`docs/migrations/v1-to-v2-cutover.md`](../migrations/v1-to-v2-cutover.md)
- **Workspace Reference:** [`engine/README.md`](../../engine/README.md)

## Engineering & Layer Architecture

The workspace (`engine/Cargo.toml`, Rust edition 2024) enforces `unsafe_code = "forbid"`, zero production `unwrap`/`expect`/`panic` (`clippy`), a public `crates.io`-only lockfile, and a strictly acyclic 6-layer dependency DAG verified on every pull request by `python3 engine/tools/check-dag.py`:

| Layer | Crates | Role |
|---|---|---|
| **0 — Foundations** | `ouro-core`, `ouro-sandbox` | Canonical message IR, unified turn loop, `LoopBreaker`, policy & digest-bound approvals, secret redactor, declarative turn hooks, in-process sub-agent runtime, fail-closed OS process confinement |
| **1 — Memory & Models** | `ouro-arc`, `ouro-mind`, `ouro-providers` | Bundled SQLite WAL store (`state/ouro.db`) + CAS continuity + journals + snapshots, `.ouro` bundle & 3-breakpoint prompt assembly + `beforeTrim` summarizing compaction, provider-native streaming adapters & opt-in single-lane failover |
| **2 — Protocols & Tools** | `ouro-mcp`, `ouro-tools` | MCP `2025-11-25` client/server + `ui://` App Views + OAuth 2.1 + ACP `acp-serve`, sandboxed shell + restart-surviving jobs, confined FS, SSRF-hardened `fetch_url`, SHA-pinned Agent Plugins 1.0 + progressive-disclosure skills |
| **3 — Senses** | `ouro-sense-sdk`, `ouro-chat-sense`, `ouro-voice-sense`, `ouro-sense-host`, `sense-{ahp,teams,imessage,telegram,mail,voice,a2a}` | Out-of-process Sense Protocol v1 plugins isolated behind one unified turn pipeline, per-conversation FIFO locks, durable inbound/side-effect journals, non-LLM `/pause`, and host-owned trust ceilings |
| **4 — Daemon & CLI** | `ouro-daemon`, `ouro-cli` | Long-lived daemon wiring bundle, tools, MCP client (`mcpServers`), sub-agents, senses, keychain/vault credentials, debounced git-sync snapshots, bearer-authenticated loopback Control API, and Ouro AX-conformant `ouro-v2` CLI |
| **5 — Verification** | `ouro-eval`, `ouro-sim` | Deterministic behavioral & harness-quality benchmarks (`ouro-eval`), counts-only telemetry healing, controlled RSS/startup budget verifier, and seeded fault-injection simulator (`ouro-sim`) |

## Personal-Agent & Coding-Harness Capability Matrix

Objective comparison of public harness architectures across personal-agent continuity, multi-channel presence, safety boundaries, and coding-harness capabilities:

| Capability | Ouroboros Rust v2 (`ouro-v2`) | OpenClaw | GitHub Copilot CLI / Coding Agent (GHCP) | Pi (`pi-mono`) |
|---|---|---|---|---|
| **Primary Focus** | Long-lived personal + executive assistant **and** full coding harness | Personal multi-channel assistant + gateway | Interactive terminal & cloud coding agent | Minimal, hackable coding agent harness |
| **Runtime & Footprint** | Single stripped Rust binary (**8.9 MB**), **9.9 MB** idle daemon RSS (3 senses), **15.5 ms** p95 cold start, static SQLite | Node.js / TypeScript gateway runtime | Node.js / TypeScript CLI + GitHub-hosted cloud runners | Node.js / TypeScript minimal runtime |
| **Durable Memory & Continuity** | Portable `.ouro` bundle + SQLite WAL (`state/ouro.db`, CAS generations) + `desk/_record/` diary/notes + deterministic git snapshots + mandatory `beforeTrim` flush + mechanical outage fallback | Workspace markdown files + session transcripts + plugin memory backends | Session transcripts + repo instructions + cloud task/PR state | Lightweight session JSONL + user-authored extensions |
| **Multi-Channel Senses** | 7 out-of-process Sense Protocol v1 plugins (**AHP 1.0.0**, Teams, iMessage, Telegram, Mail, Voice, Signed A2A) sharing one unified turn/journal pipeline | Broad channel adapters (WhatsApp, Telegram, Slack, Discord, iMessage, etc.) inside gateway | Terminal CLI, IDE/app integrations, GitHub issues/PRs | Terminal TUI / RPC / SDK (channels added via custom extensions) |
| **Trust Tiers & Anti-Spoofing** | 4-tier host-owned model (`Family`/`Friend`/`Acquaintance`/`Stranger`), transport ceilings (`min(friend, ceiling)`), tenant scoping, SHA-256 digest-bound single-use approvals | DM pairing / allowlists + per-channel routing policies | Repository & user auth boundaries + tool confirmation prompts | Local developer trust model (extensible via hooks) |
| **Native OS Sandboxing** | Built-in fail-closed macOS Seatbelt, Linux Landlock + `seccomp-bpf`, Windows Restricted Token/Job/AppContainer + Firewall, optional OCI fallback, startup canary probes | Optional Docker/container sandboxing for non-main sessions | OS/container sandboxing in cloud runners; permission prompts locally | Host execution by default; sandboxing left to extensions/OS wrapper |
| **Protocols (MCP, ACP, Plugins)** | MCP `2025-11-25` client (`agent.json` `mcpServers` + `vault:`/`vault?:`) & server (`ui://` App Views, OAuth 2.1), ACP `acp-serve`, SHA-pinned Agent Plugins 1.0, progressive-disclosure skills | Skills & plugin ecosystem + MCP support via bridges/plugins | Native MCP client + custom agents + skills + plugins + ACP | Composable TypeScript extensions & skills (intentionally minimal core) |
| **Prompt Caching & Unhobbling** | 3-breakpoint prompt cache (BP1 psyche, BP2 sorted tools, BP3 rolling conversation), per-turn evidence on the user turn (`<turn_context>`), `16,384` default output tokens clamped per model, model-aware 200k–1M+ windows, effort & adaptive thinking | Prompt/session caching + provider-specific compaction & thinking controls | Provider prompt caching + multi-model reasoning effort controls | Explicit minimal system prompt + provider prompt caching |
| **Sub-Agents & Loop Control** | In-process narrowed sub-agents (`24` steps / `160k` tokens / `300s`), dynamic per-step bound orientation, `LoopBreaker` (repeat/ping-pong/poll/step cap), verify-before-relay provenance | Multi-agent routing & spawned sub-sessions | Built-in specialized sub-agents & fleet execution | Extension-driven sub-agent delegation |
| **Habits, Autonomy & Outage Resilience** | SQLite-synced `habits/*.md`, no-hidden-spend policy boundary, non-LLM `/pause`, notice dedup/backoff, `ouro-v2 db compact`, mechanical compaction fallback | Heartbeats, cron jobs, webhook triggers | Scheduled/event-driven cloud automations & workflows | Custom scheduler/hooks via extensions |
| **Native Desktop Companions** | Native macOS SwiftUI + Windows 11 WinUI 3 Ouro HX companions over bearer-authenticated loopback Control API + `WS /v1/events` | macOS menu-bar / web Control UI / mobile companion nodes | GitHub Copilot desktop app + IDE extensions | Terminal TUI / embeddable SDK |
| **Deterministic Verification** | Built-in `ouro-eval` (11 benchmarks, 99 assertions, RSS/startup bench) + `ouro-sim` (9 seeded fault-injection scenarios, 0 sleeps) | Unit/integration test suites | Eval harnesses & CI test suites | Unit/integration tests |

## Unhobbling & Prompt Cache Stability

Rust v2 applies systematic harness unhobbling (detailed with before/after measurements in [`unhobbling-audit.md`](unhobbling-audit.md)):

- **Output & context headroom:** Default `TurnConfig` and `ModelRequest` `max_tokens` is `16,384` (safely clamped per model via `clamp_max_tokens` against discovered or static catalog ceilings). Context windows resolve per model (`model_context_window`, up to `1,048,576` for 1M-class models and `200,000` default) instead of prematurely compacting at 128k.
- **Unified effort & adaptive thinking:** `agent.json` lanes (`outward`, `inner`) accept optional `effort` (`low | medium | high | xhigh | max`), `thinking` (`true | false | "adaptive" | {type, budgetTokens}`), and `maxTokens`, negotiated gracefully per provider (`Anthropic`, `OpenAI Chat/Azure`, `Responses`, and all `GitHub Copilot` routes).
- **3-breakpoint prompt cache (`ouro-mind` + `ouro-core`):**
  1. **Breakpoint 1 (`system[0]`, `CacheControl::ephemeral()`):** Verbatim ordered `psyche/` files (`SOUL.md`, `IDENTITY.md`, `LORE.md`, `TACIT.md`, `ASPIRATIONS.md`) + concise static instructions, plus the fixed turn-context contract on conversation turns. Never contains dates, sender names, or run bounds.
  2. **Breakpoint 2 (`tools`):** Tool descriptors sorted alphabetically (`sort_tool_descriptors`) with a deterministic SHA-256 prefix digest.
  3. **Breakpoint 3 (rolling conversation checkpoint):** Applied in-memory on the pre-suffix boundary (`apply_conversation_cache_checkpoint`) on every turn and tool step without mutating persisted `state/sessions/<session>.history.json`.
  4. **Turn context (`<turn_context source="harness">`, the first block of the turn's user message):** Carries deterministic UTC ISO-8601 time, active sense (`cli`, `teams`, `imessage`, etc.), bound sender identity, effective trust, the sender's friend context and optional `sessionStart` hook context. It is saved with the turn, so every earlier turn goes out again byte-identical and the next turn reuses the whole cached history. Sub-agents and habits started by `run_habit_now` keep this evidence in an uncached `system[1]` (`SystemBlock::plain`), with dynamic per-step `Run bounds:` orientation for tightly bounded runs (`deadline_ms`, `token_budget`, or `max_steps <= 24`).
- **Loop & reply resilience:** Default `LoopBreaker` bounds (`max_steps: 100`, `repeat_limit: 5`, `pingpong_cycles: 3`, `poll_limit: 8`) stop infinite error loops and stuck polls while tolerating progressing polls. Sub-agents default to `24` steps / `160,000` tokens / `300,000 ms`. A blank step-1 `EndTurn` with zero tool calls triggers one bounded retry (`empty_end_turn_retry`) without pushing empty messages to history.

## MCP Servers & Vault Reference Injection (`vault:` / `vault?:`)

Ouroboros v2 acts as both an **MCP `2025-11-25` client** (consuming external tools declared in `<bundle>/agent.json`) and an **MCP `2025-11-25` / ACP server** (`ouro-v2 mcp-serve`, `ouro-v2 acp-serve`).

### Runtime `mcpServers` Client (`ouro-daemon/src/mcp_client.rs`)

Add an `"mcpServers"` object to `<bundle>/agent.json` for stdio or HTTP MCP servers:

```json
{
  "mcpServers": {
    "playwright": {
      "command": "npx",
      "args": ["@playwright/mcp@latest"],
      "env": {
        "API_TOKEN": "vault:services/playwright/token",
        "OPTIONAL_PROXY": "vault?:services/playwright/proxy"
      },
      "requireApproval": false
    },
    "internal-api": {
      "url": "https://mcp.example.test/v1",
      "headers": {
        "Authorization": "vault:services/internal-api/bearer"
      },
      "requireApproval": true
    }
  }
}
```

Key runtime guarantees:
- **Required vs. optional vault references:** `vault:<item>/<field>` resolves through `CredentialManager` and fails that server slot cleanly (recording a diagnostic) if missing; `vault?:<item>/<field>` omits the environment variable or header silently when absent instead of blocking startup. Every resolved secret is immediately registered with `SecretRedactor`.
- **Parallel, lazy, non-blocking startup:** Spawn errors, missing required vault references, and handshake timeouts surface in `mcp_diagnostics` (`ouro-v2 doctor`, `sense_status`) without crashing daemon boot or blocking healthy servers.
- **Namespacing & policy gating:** Discovered tools expose as `mcp__<server>__<tool>` (capped at 64 chars with a deterministic SHA-256 suffix if truncated), enforce `Trust::Friend` minimum, scrub all outputs through `SecretRedactor`, and classify effects from MCP annotations:
  - `readOnlyHint: true` → `(Effect::Read, confirm: false)` (still requires `Trust::Friend` at execution).
  - `destructiveHint: true` (when not read-only) → `(Effect::Consequential, confirm: requireApproval)` (defaults `requireApproval` to `false` so Friend/Family can use routine browser/workspace MCP tools without approval spam; set `"requireApproval": true` per server to require digest-bound human approval).
  - Unannotated / non-destructive → `(Effect::Write, confirm: false)`.

### Serving MCP & ACP

- `ouro-v2 mcp-serve --agent <name>` (stdio, or `--http 127.0.0.1:<port>` with bearer auth) serves tools, resources, prompts, and `ui://ouro/status` Composed UI App Views.
- `ouro-v2 acp-serve --bundle ~/AgentBundles/<name>.ouro` exposes the agent over the Agent Client Protocol on stdio for IDEs and agent panes.

## Trust Tiers, Approvals & Anti-Spoofing

Every inbound turn and tool call is governed by a host-owned 4-tier trust lattice (`Family` > `Friend` > `Acquaintance` > `Stranger`):

1. **Host-owned identity & transport ceilings (`ouro-sense-host`):** Sense plugins authenticate over `sense.sock` with per-sense tokens and can only emit frames for transports registered to them (`code::FORBIDDEN` on cross-transport spoofing). Effective trust is computed exclusively by the host as `min(friend_trust, transport_ceiling)`, with tenant-scoped AAD matching (`tenant_id`/`tenantId`) failing closed to `Stranger` on mismatch or omission. Untrusted `transport_meta` claims are ignored.
2. **Tool policy & defense-in-depth:**

| Tool Category | Examples | `Family` | `Friend` | `Acquaintance` | `Stranger` |
|---|---|---|---|---|---|
| **Public Read / Introspection** | `desk_search`, `sense_status`, `list_skills` | Allow | Allow | Allow | Allow |
| **Sensitive DB Read** | `arc_query` (`SQLITE_OPEN_READ_ONLY` + `query_only`) | Allow (redacted) | Allow (redacted) | **Deny** | **Deny** |
| **Local Write / Outreach / Web** | `desk_record_write`, `arc_upsert`, `report_friction`, `send_message`, `fetch_url` (SSRF-hardened), `mcp__*` | Allow | Allow | **Deny** | **Deny** |
| **Consequential (No Confirm)** | `shell` (OS-sandboxed), unconfirmed `destructiveHint` MCP tools | Allow | Allow | **Deny** | **Deny** |
| **Consequential (Confirm)** | Tools with `Effect::Consequential, confirm: true` (or `requireApproval: true` MCP) | **Digest-bound approval** (or standing grant) | **Digest-bound approval** (or standing grant) | **Deny** | **Deny** |

3. **Digest-bound single-use approvals:** Suspended tool calls persist an `ApprovalCheckpoint` in SQLite (`approvals` table) bound to `SHA-256(canonical_json({bundle_id, session_id, tool_id, canonical_args, nonce}))` with an expiry TTL and `min_approver_trust` (`Friend`+). Tampered digests, mutated arguments, under-trusted approvers, expired checkpoints, and nonce replays are all rejected fail-closed without executing the tool or burning valid checkpoints.
4. **Sub-agent non-escalation & secret redaction:** Sub-agents inherit `min(parent.trust, base.trust)` and a strict subset of parent tools (`SpawnError::CapabilityEscalation` otherwise). `SecretRedactor` scrubs 17 token classes plus live vault secrets (including vault-held private keys) across tool results, `PostToolUse` hook mutations, `arc_query`, `desk_search`, `desk/_friction/`, and OTLP telemetry.

## Habits, Autonomy & Database Hygiene (`ouro-v2 db compact`)

- **Habit sync (`ouro-arc/src/habits.rs`):** On daemon startup, valid YAML-frontmatter habit definitions under `<bundle>/habits/*.md` sync idempotently into SQLite's `habits` table. Operational files (`.log`, `.sh`, `*-ledger.md`, `*-receipts.md`, `README.md`, dotfiles, and plain markdown without frontmatter) are skipped automatically.
- **No-hidden-spend autonomy & outage controls:** Provider/model selection belongs to `agent.json` lanes (`outward` and `inner`); starting a daemon or reconciling overdue habits does not silently spend provider tokens on denied/default private-runtime policy. Authorized `Friend`/`Family` callers can toggle `/pause` deterministically with **zero** provider calls (even during a 100% HTTP 429 outage), persisting `control_flags.paused` in SQLite and broadcasting `sense.pause` across senses. Outbound notice floods are bounded by persistent exponential backoff + per-channel rate limiting (`NoticeRouter`).
- **Self-diagnostics & closed-loop friction:** Agents inspect live runtime state via `sense_status`, query `state/ouro.db` safely via read-only `arc_query`, and record deduplicated defect reports under `<bundle>/desk/_friction/<fingerprint>.json` via `report_friction`.
- **SQLite compaction (`ouro-v2 db compact`):** Continuous operation appends operational audit entries to `flight_events` in `state/ouro.db`. Run `ouro-v2 db compact` to prune aged/excess rows, run `VACUUM`, and truncate the WAL file cleanly:

```bash
# Retain the last 30 days of flight_events (default) and VACUUM state/ouro.db
ouro-v2 db compact --bundle ~/AgentBundles/<agent>.ouro --retain-days 30 --json

# Also enforce an upper bound on retained flight_events rows
ouro-v2 db compact --bundle ~/AgentBundles/<agent>.ouro --retain-days 14 --max-rows 50000 --json
```

## Native Apple & Windows Ouro HX Companions

Both native desktop companion apps follow [Ouro HX](https://ui.ouroboros.bot/) and share a single Ouro Actions contract ([`engine/actions/ouro-v2.actions.mts`](../../engine/actions/ouro-v2.actions.mts)):

| Companion | Location & Stack | Token Custody | Control API Surface |
|---|---|---|---|
| **macOS** | [`engine/apps/apple/`](../../engine/apps/apple/README.md) — macOS 15+, Swift 6.1, SwiftUI + Ouro HX controls | macOS Keychain (verified against `/v1/health` before storing) | `http://127.0.0.1:<port>/v1/*` + `WS /v1/events` |
| **Windows** | [`engine/apps/windows/`](../../engine/apps/windows/README.md) — Windows 11 WinUI 3 (`Ouro.UI.Windows`) + portable .NET 8 `OuroCompanion.Core` | Windows Credential Locker (never stored in app settings) | `http://127.0.0.1:4318/v1/*` + `WS /v1/events` |

Architectural guarantees enforced across both companions:
- **Zero direct file or SQLite access:** Companions communicate solely over `ouro-daemon`'s bearer-authenticated loopback Control API (`/v1/health`, `/v1/status`, `/v1/conversations`, `/v1/obligations`, `/v1/senses`, `/v1/approvals`, `/v1/composed-ui/:view`, `/v1/actions/:name`, `WS /v1/events`).
- **Composed UI (`ouroboros.companion/1`) & local consent guards:** Approval decisions are checked locally against the checkpoint digest reviewed by the human before calling `/v1/approvals/:id/decide`; composed actions cannot bypass the dedicated approval route, and `.ouro` bundle migration is strictly person-started and confirmed.

## Deterministic Verification (`ouro-eval` & `ouro-sim`)

Ouroboros Rust v2 verifies its harness invariants deterministically without live API keys or wall-clock sleeps:

- **`ouro-eval`** (`cargo run --locked -p ouro-eval -- run`) executes **11 behavioral & harness-quality benchmarks (99 assertions)**:
  1. `compaction_before_trim_vs_trim_only` — `beforeTrim` memory flush + LLM summary vs trim-only baseline loss.
  2. `digest_bound_approval_tamper_rejection` — tampered digest, mutated args, low trust, expiry, and single-use nonce replay rejection.
  3. `secret_redaction_all_token_classes` — all 17 token classes + dynamic vault values across text, JSON, and OTLP logs.
  4. `os_sandbox_enforcement` — fail-closed Landlock, Seatbelt, Windows, and container probes + deny-default policies.
  5. `v1_nested_arc_migration_fidelity` — lossless v1 `arc/` import, corrupt JSON quarantine, deterministic snapshot rebuild, rollback, and SMTP/vertical diagnostics.
  6. `unhobbling_cache_and_loop_invariants` — `16,384` default `max_tokens`, unhobbled sub-agent/breaker defaults, sorted tools, clean history, single empty-reply retry.
  7. `prompt_cache_prefix_stability_across_turns` — Breakpoint 1 & sorted tool-catalog digest 100% invariant across multi-turn + tool-use turns while the current user turn's `<turn_context>` tracks date/sense/sender/trust, BP3 advances cleanly, and on the real Anthropic wire format a second turn reuses the first turn's whole history.
  8. `trust_tier_isolation_and_anti_spoofing_matrix` — full `Family`/`Friend`/`Acquaintance`/`Stranger` matrix across PolicyEngine, live `Daemon` tools (`arc_query`, `send_message`, `fetch_url` SSRF guard, `desk_record_write`, `sense_status`), transport/tenant anti-spoofing, and sub-agent trust non-escalation.
  9. `subagent_budget_pacing_and_loop_breaker_resilience` — dynamic bounded-run orientation without BP1 drift, `Repeat`/`PingPong`/`PollNoProgress` breakers, progressing-poll tolerance, and sub-agent repeat-error + timeout termination.
  10. `secret_redaction_adversarial_tool_outputs` — bearer tokens, API keys, vault URLs, and vault-held private keys scrubbed across nested JSON, multi-line `run_turn` tool outputs, `PostToolUse` hook mutations, friction reports, `arc_query`, `desk_search`, and OTLP telemetry.
  11. `compaction_fidelity_and_continuity_retention` — atomic transcript-sink failure guard, parallel multi-tool `ToolUse`/`ToolResult` pairing integrity across LLM, mechanical outage fallback, and post-recovery passes, oversized output truncation, and obligation/commitment/decision retention.
- **`ouro-sim`** (`cargo run --locked -p ouro-sim -- --seeds 16`, or `OURO_SIM_SEEDS=400` in CI on `main`) runs **9 deterministic seeded fault-injection scenarios** with exact single-seed replay commands (`OURO_SIM_SEED=<seed> cargo test -p ouro-sim -- --nocapture`):
  1. `sqlite_wal_crash_recovery` — mid-write transaction aborts, WAL reopen, corrupt snapshot quarantine, second-machine rebuild, v1 rollback.
  2. `side_effect_crash_reconcile` — crash between `attempted` mark and receipt across idempotent, non-idempotent (`outbound_unknown`), and reconcilable targets.
  3. `provider_outage_pause_compaction` — 100% HTTP 429 outage, zero-LLM `/pause`, mechanical compaction fallback, and LLM recovery re-summarization.
  4. `notice_storm_dedup_backoff` — 50 identical rapid alerts + 1,000-notice storm dedup, persistent exponential backoff across restarts, and channel rate limits.
  5. `trust_ceiling_adversarial_spoofing` — forged handshakes, trust claim spoofing, cross-transport/tenant spoofing, and rogue `action_result` injection.
  6. `concurrent_turns_subagent_budgets` — per-conversation FIFO serialization vs cross-conversation concurrency, sub-agent step/token/depth/tool budgets, and verify-before-relay gating.
  7. `approval_crash_restart_replay` — crash-restart mid-turn with SQLite-persisted digest-bound approval, post-restart duplicate inbound webhook replay burst (0 duplicate outbound sends), tamper/low-trust rejection, exact single-use resumption.
  8. `provider_failover_multi_lane` — HTTP 429/503 cascading failover, mid-stream 503 continuation, strict `outward`/`inner` lane isolation under total outward outage, and post-cooldown primary recovery.
  9. `sense_disconnect_reconnect_queue` — mid-queue sense disconnect during active ordered conversation, reconnect recovery without lost or duplicated messages, and strict FIFO ordering across pre-disconnect and post-reconnect bursts.
