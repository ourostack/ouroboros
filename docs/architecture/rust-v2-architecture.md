# Ouroboros Rust v2 Architecture & Capability Matrix

Ouroboros Rust v2 (`engine/`, binary `ouro-v2`) is a clean-sheet, 22-crate Rust personal-agent and coding-harness engine designed to run continuously for months on a laptop, desktop, or server with low memory overhead, durable memory, native OS sandboxing, co-equal communication senses, and deterministic verification.

- **Accepted RFC:** [`docs/rfc/0001-ouroboros-v2-rust-engine.md`](../rfc/0001-ouroboros-v2-rust-engine.md)
- **Unhobbling & Prompt Audit:** [`docs/architecture/unhobbling-audit.md`](unhobbling-audit.md)
- **v1 → v2 Cutover Runbook:** [`docs/migrations/v1-to-v2-cutover.md`](../migrations/v1-to-v2-cutover.md)
- **GitHub Copilot App (AHP) & ACP Setup:** [`docs/copilot-app-integration.md`](../copilot-app-integration.md)
- **Lived-in Release Gate:** [`engine/tools/lived-in/README.md`](../../engine/tools/lived-in/README.md)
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
| **Durable Memory & Continuity** | Portable `.ouro` bundle + SQLite WAL (`state/ouro.db`, CAS generations) + `desk/_record/` diary/notes + deterministic git snapshots + mandatory `beforeTrim` flush + mechanical outage fallback + FTS5 `recall_memory` + per-friend episodes & promises | Workspace markdown files + session transcripts + plugin memory backends | Session transcripts + repo instructions + cloud task/PR state | Lightweight session JSONL + user-authored extensions |
| **Multi-Channel Senses** | 7 out-of-process Sense Protocol v1 plugins (**AHP 1.0.0**, Teams, iMessage, Telegram, Mail, Voice, Signed A2A) sharing one unified turn/journal pipeline | Broad channel adapters (WhatsApp, Telegram, Slack, Discord, iMessage, etc.) inside gateway | Terminal CLI, IDE/app integrations, GitHub issues/PRs | Terminal TUI / RPC / SDK (channels added via custom extensions) |
| **Trust Tiers & Anti-Spoofing** | 4-tier host-owned model (`Family`/`Friend`/`Acquaintance`/`Stranger`), transport ceilings (`min(friend, ceiling)`), tenant scoping, SHA-256 digest-bound single-use approvals | DM pairing / allowlists + per-channel routing policies | Repository & user auth boundaries + tool confirmation prompts | Local developer trust model (extensible via hooks) |
| **Native OS Sandboxing** | Built-in fail-closed macOS Seatbelt, Linux Landlock + `seccomp-bpf`, Windows Restricted Token/Job/AppContainer + Firewall, optional OCI fallback, startup canary probes, Family-only `shell.ownerExecution` grants on macOS | Optional Docker/container sandboxing for non-main sessions | OS/container sandboxing in cloud runners; permission prompts locally | Host execution by default; sandboxing left to extensions/OS wrapper |
| **Protocols (MCP, ACP, Plugins)** | MCP `2025-11-25` client (`agent.json` `mcpServers` + `vault:`/`vault?:`) & server (`ui://` App Views, OAuth 2.1), ACP `acp-serve`, SHA-pinned Agent Plugins 1.0, progressive-disclosure skills | Skills & plugin ecosystem + MCP support via bridges/plugins | Native MCP client + custom agents + skills + plugins + ACP | Composable TypeScript extensions & skills (intentionally minimal core) |
| **Prompt Caching & Unhobbling** | 3-breakpoint prompt cache (BP1 psyche, BP2 sorted tools, BP3 rolling conversation), per-turn evidence on the user turn (`<turn_context>`), cache read/write tokens on every turn (`turn_usage`), `16,384` default output tokens clamped per model, model-aware 200k–1M+ windows, effort & adaptive thinking | Prompt/session caching + provider-specific compaction & thinking controls | Provider prompt caching + multi-model reasoning effort controls | Explicit minimal system prompt + provider prompt caching |
| **Sub-Agents & Loop Control** | In-process narrowed sub-agents (`24` steps / `160k` tokens / `300s`) that a later turn can `subagent_wait` on, parallel read-only tool calls, live steering & barge-in, mid-loop compaction, `LoopBreaker` (repeat/ping-pong/poll/step cap), verify-before-relay provenance | Multi-agent routing & spawned sub-sessions | Built-in specialized sub-agents & fleet execution | Extension-driven sub-agent delegation |
| **Habits, Autonomy & Outage Resilience** | SQLite-synced `habits/*.md` running with Family trust by default, no-hidden-spend policy boundary, non-LLM `/pause`, notice dedup/backoff, `ouro-v2 doctor` self-healing scorecard, `ouro-v2 db compact`, mechanical compaction fallback | Heartbeats, cron jobs, webhook triggers | Scheduled/event-driven cloud automations & workflows | Custom scheduler/hooks via extensions |
| **Native Desktop Companions** | Native macOS SwiftUI + Windows 11 WinUI 3 Ouro HX companions over bearer-authenticated loopback Control API + `WS /v1/events`, connecting from the running daemon's `state/daemon.json`; GitHub Copilot app over AHP 1.0 (`sense-ahp`) | macOS menu-bar / web Control UI / mobile companion nodes | GitHub Copilot desktop app + IDE extensions | Terminal TUI / embeddable SDK |
| **Deterministic Verification** | Built-in `ouro-eval` (11 benchmarks, 102 assertions, RSS/startup bench) + `ouro-sim` (9 seeded fault-injection scenarios, 0 sleeps) + lived-in release gate (8 scenarios against the real binaries) | Unit/integration test suites | Eval harnesses & CI test suites | Unit/integration tests |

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

## Agent Loop: Parallel Reads, Live Steering & Sub-Agents

- **Read-only tool calls run together.** When the model asks for several read-only tools in a row, the turn runs them at once (up to 8, `TurnConfig::max_parallel_reads`) and hands back the results in the order the model asked for them. A call that writes or has consequences runs on its own.
- **A running turn takes guidance.** Each turn's `CancelToken` is also its mailbox. Guidance queued there reaches the model as the person's words before its next model step and before any consequential tool call; a consequential call chosen before the guidance arrived is skipped with "new guidance from the user arrived before this ran; re-plan with it".
  - **Through the daemon:** `POST /v1/turns/<session>/steer` with `{"text": "..."}` answers `202` with `"state": "queued"`, or `409` `not_steerable` when nothing running in that session can take guidance, so the caller can send an ordinary message instead. It reaches sense conversations and the daemon's own turns: Control API and CLI messages, habits and scheduled tasks, and turns resumed after an approval. `/v1/status` lists `active_turns`, each with the `session_id` to steer, its transport, attempt, start time and whether it can take guidance now.
  - **Through a sense:** an inbound message with `transport_meta.mode = "steer"` steers the turn already running in its conversation when it is plain text from the same person, through the same sense and session, and nothing else from them is still waiting. No first-party sense marks messages this way yet.
  - **Unseen guidance:** a steering message the turn ended without seeing runs next as its own turn (`steer_requeued`). Guidance sent through the daemon is never run later: it is logged as `steer_undelivered`, and a turn the daemon runs itself counts it in its report's `undelivered_guidance`.
- **Barge-in stops a turn.** When a sense barges in, the host cancels the running turn, closes its mailbox, cancels the response and never delivers the reply; the next message starts a fresh turn. `sense-ahp` barges in when someone stops a turn in the GitHub Copilot app.
- **Sub-agents outlive the turn that started them.** `subagent_spawn` starts a child with a narrowed tool set and its own budget (default 24 steps, 160,000 tokens, 300,000 ms). The daemon keeps one child registry per bundle, shared by every turn in the process, so a later turn in the same conversation can `subagent_wait` (default wait 300,000 ms), `subagent_status` or `subagent_cancel` a child an earlier turn started. A child belongs to the conversation that started it, and another conversation gets no answer for its id. Each child's record lives in `state/ouro.db`, waiters wake as soon as it reports, and a child still running when the daemon stopped is marked `interrupted` at the next start.

## Memory, Compaction & Cache Telemetry

- **Cache use is measured on every turn.** Each turn report carries `usage.input_tokens`, `usage.output_tokens`, `usage.cache_read_tokens` and `usage.cache_write_tokens`, and the daemon logs them with the session, lane, model and step count as the `turn_usage` event. The system prompt and sorted tools stay byte-identical from turn to turn, so a drop in `cache_read_tokens` points at a real regression.
- **Long tool loops compact mid-turn.** Before a step whose session has crossed the soft threshold (`context.softCompactionRatio` in `agent.json`, default `0.72`; the hard threshold defaults to `0.92`), the turn compacts the session and carries on (`mid_loop_compactions` in the turn report). The summary keeps an Active Work Frame: the objective, the latest request, the last verified state, decisions, open questions, what the agent is waiting for, promises, active jobs and the next action, so the loop resumes the same work. If the provider still rejects a step as too long for its window, the daemon compacts once and sends the step again (`overflow_retries`, logged as `context_overflow_retry`) instead of failing the turn. The raw transcript is stored before every compaction.
- **Friend context is exact.** A conversation turn's `<turn_context>` holds the context of the one friend the sender resolved to (up to 2,000 characters and 8 open items): what the agent owes them comes first, then the past episodes most relevant to what they just wrote, ranked by full-text match and recency, under `relevant_episodes:` and cited as `[episode:<id> <date>]`. When nothing matches, the most recent episodes are shown.
- **Recall searches all of memory.** `recall_memory` ranks stored memory with SQLite FTS5 (BM25 plus recency), or lists the newest first when there is no `query`, and filters by `kinds`, `status` (`open`, `closed` or an exact status such as `pending`), `friend`, `since`, `until` and `limit` (default 10, at most 25). Each hit cites its record, for example `[obligation:<id> status=pending]`. `record_episode` and `track_promise` write episodes and promises.
- **Reflection is grounded, and runs when called or once a conversation goes quiet.** `POST /v1/sessions/<id>/reflect` reflects on a conversation's saved history without a model call. It saves the episodes worth keeping, opens an obligation for each promise the agent made (with its due date and the turn it came from), marks an obligation fulfilled once a later `Promise kept:` line keeps it, and returns proposed `TACIT.md` and `LORE.md` lines without writing them. Reflecting on the same conversation again stores nothing twice. When `agent.json` sets `scheduler.autoReflectIdleMinutes`, the daemon's background scheduler also reflects on each conversation once it has been quiet that many minutes.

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
- `ouro-v2 acp-serve --bundle ~/AgentBundles/<name>.ouro` exposes the agent over the Agent Client Protocol on stdio for IDEs and agent panes. Setup and limits are in [`docs/copilot-app-integration.md`](../copilot-app-integration.md#use-ouroboros-from-an-acp-client).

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

### Owner-Machine Execution (`shell` in `agent.json`)

The `shell` tool runs every command inside the OS sandbox. Friend and lower trust always get the workspace only, with no network. Family-trust turns can reach more of the owner's machine through the `shell` object in `agent.json`:

| Key | Values | What Family-trust turns get |
|---|---|---|
| `familyNetwork` | `"deny"` (default), `"loopback"`, `"allow"` | Network access from the shell |
| `extraReadRoots`, `extraWriteRoots` | Lists of paths | Folders beyond the workspace to read or write |
| `ownerExecution` | `"sandboxed"` (default), `"full"`, `"unrestricted_read"`, or an object of flags such as `{"allowProcessList": true, "inheritPath": true}` | The owner grants below |

Only the macOS Seatbelt sandbox applies `ownerExecution` today; other platforms keep the strict sandbox. Its flags:

- **`allowProcessList`:** `ps`, `pgrep` and `top` can see the machine's processes. Signals still reach only the agent's own processes.
- **`inheritPath`:** the owner's tool folders (`/opt/homebrew/bin`, `~/.local/bin`, `/usr/local/bin`) come first on `PATH` and their install roots become readable, so tools installed with Homebrew run by name.
- **`unrestrictedRead`:** the shell can read any file. Writes and network still follow `extraWriteRoots` and `familyNetwork`.

`"full"` grants all three flags and `"unrestricted_read"` grants only the last. An unrecognized value keeps the strict sandbox and raises `shell_config_invalid` with the exact fix. Every sandboxed shell on macOS can read Homebrew's prefixes (`/opt/homebrew`, `/usr/local/opt`, `/usr/local/Cellar`) but never change them, so Homebrew tools and the libraries they link run by full path even without `inheritPath`.

## Habits, Autonomy & Database Hygiene (`ouro-v2 db compact`)

- **Habit sync (`ouro-arc/src/habits.rs`):** On daemon startup, valid YAML-frontmatter habit definitions under `<bundle>/habits/*.md` sync idempotently into SQLite's `habits` table. Operational files (`.log`, `.sh`, `*-ledger.md`, `*-receipts.md`, `README.md`, dotfiles, and plain markdown without frontmatter) are skipped automatically.
- **Habits run as their owner:** A habit is the owner's own standing instruction, so its turn runs with `Family` trust unless it sets `trust` (`friend`, `acquaintance` or `stranger`) in its frontmatter or record. When both set it, the lower trust wins, and a `trust` that names no level skips the habit (`habit_trust_invalid`) instead of guessing. Scheduled tasks run as `Family` when they are one-shot or target a sense, and as `Friend` otherwise, unless they set `trust`.
- **Quiet hours and idle reflection (`scheduler` in `agent.json`):** Both are off unless set, as in `"scheduler": {"quietHours": {"startHour": 22, "endHour": 7, "utcOffsetMinutes": -480}, "autoReflectIdleMinutes": 15}`. During the quiet hours, given in the owner's local time at a fixed offset from UTC, the scheduler holds a due scheduled task that can wait until they end. `schedule_task`'s `urgency` says which tasks can wait: `now` runs on time and is the default for one-shot reminders, `today` waits only when quiet hours end the same day, and `batch` waits and is the default for recurring tasks. `autoReflectIdleMinutes` reflects on a conversation once it has been quiet that many minutes, with no model call. Each key may also be written in snake_case, and `"enabled": false` in `quietHours` turns the hours off while keeping them. A setting the daemon can't use stays off, and `ouro-v2 doctor` shows a `scheduler_settings_invalid` warning that says why. The scheduler reads the block when `ouro-v2 up` starts, and `ouro-v2 status` shows the settings it is running with.
- **No-hidden-spend autonomy & outage controls:** Provider/model selection belongs to `agent.json` lanes (`outward` and `inner`); starting a daemon or reconciling overdue habits does not silently spend provider tokens on denied/default private-runtime policy. Authorized `Friend`/`Family` callers can toggle `/pause` deterministically with **zero** provider calls (even during a 100% HTTP 429 outage), persisting `control_flags.paused` in SQLite and broadcasting `sense.pause` across senses. Outbound notice floods are bounded by persistent exponential backoff + per-channel rate limiting (`NoticeRouter`).
- **Self-diagnostics & closed-loop friction:** Agents inspect live runtime state via `sense_status`, query `state/ouro.db` safely via read-only `arc_query`, and record deduplicated defect reports under `<bundle>/desk/_friction/<fingerprint>.json` via `report_friction`.
- **SQLite compaction (`ouro-v2 db compact`):** Continuous operation appends operational audit entries to `flight_events` in `state/ouro.db`. Run `ouro-v2 db compact` to prune aged/excess rows, run `VACUUM`, and truncate the WAL file cleanly:

```bash
# Retain the last 30 days of flight_events (default) and VACUUM state/ouro.db
ouro-v2 db compact --bundle ~/AgentBundles/<agent>.ouro --retain-days 30 --json

# Also enforce an upper bound on retained flight_events rows
ouro-v2 db compact --bundle ~/AgentBundles/<agent>.ouro --retain-days 14 --max-rows 50000 --json
```

## Senses: Reliable Delivery

Every sense reaches the agent through the same host pipeline (`ouro-sense-host`), and each one is built to deliver exactly what the agent meant, once:

- **The daemon mints sense credentials.** `ouro-v2 up` listens for senses on `<bundle>/state/sense.sock` (`--sense-socket` overrides it) and writes each enabled sense's token to `<bundle>/state/sense-tokens/<sense>.token` (mode `0600` in a `0700` folder). It creates `<bundle>/state/media` at startup and also accepts files staged under `<bundle>/state/senses/`, so each sense stages downloads in its own folder there, for example `state/senses/imessage-staging/`.
- **iMessage replies arrive once, whole.** `sense-imessage` declares `streaming_edits: false`, so the host sends each reply once it is final and nobody sees a sentence cut off by a stalled edit.
- **Inline replies stay in their chat.** An iMessage inline reply (`threadOriginatorGuid`) runs in the chat's own session, so no thread session forks off, and its turn opens with a quote of the message it answers: `[replying to <author>: "<text>"]`, or `[replying to message <id>]` when that message is unknown.
- **Recovery is per sense.** When a sense reconnects, the host recovers only that sense's unfinished turns that no live worker holds. A turn that already has a delivery receipt is marked complete (`turn_already_answered`) instead of running again. A send whose outcome is unknown is resent only when the sense says the same idempotency key is safe to retry; otherwise it raises `outbound_unknown` and is not resent.
- **The agent can send files.** `send_message` takes `attachments`: up to 10 files of up to 25 MiB each (JPEG, PNG, GIF, WebP or HEIC images, PDF, plain text, MP3, M4A or WAV audio, MP4 video), with the type sniffed from the bytes. It needs `Family` trust and a sense that accepts media, such as iMessage. Each file must be readable from the workspace, received media or `shell.extraReadRoots`, or from anywhere when owner execution grants unrestricted reads. The daemon stages a copy under `state/media/outbound/`, and the conversation history records `[sent attachment: <name>]`.
- **Teams remembers its conversations.** `sense-teams` saves each conversation reference to `state/senses/teams/conversations.json` (`--conversations-file` overrides it), so replies and proactive messages still reach the right chat after a restart.
- **Mail threads like mail.** `sense-mail` replies carry the subject, `In-Reply-To` and `References` of the message they answer, and it keeps threads in `state/senses/mail/threads.json`. Mail from an unknown sender waits in Screener: the owner gets a body-safe notice in the private `owner-private:mail-screener` conversation, and a reply there is acknowledged but never emailed to the unscreened sender.
- **A2A keys live in the OS keychain.** `sense-a2a` keeps its signing key in the OS keychain (`--keychain-service`, `--identity-id`), and `sense-a2a identity --move-key-file <path>` moves a v1 key file into it. `--plaintext-key-dir` (files only the OS user can read) is allowed only on machines with no OS keychain. The agents it can message are listed in `state/senses/a2a/peers.json` (or `--peers-file`).
- **Voice refuses calls it cannot hold.** The `sense-voice` binary ships no live media bridge, so it refuses inbound Twilio and SIP calls, answers speech, hang-up and transfer with `UNSUPPORTED` ("no live voice media actuator configured"), and reports `needs_config` (its `/health` answers `503`).

When a sense is started with the daemon's token or socket path, it finds the bundle's `state/` folder from that path; `--state-dir` sets it explicitly.

## GitHub Copilot App (AHP 1.0) & ACP

`sense-ahp` serves the GitHub Copilot app over Agent Host Protocol 1.0 on a loopback address (`--listen 127.0.0.1:<port>`). Each app chat is an Ouroboros conversation: replies stream in, approvals arrive as tool-call confirmation cards (`chat/toolCallStart` and `chat/toolCallReady`, answered by `chat/toolCallConfirmed`), and stopping a turn in the app barges in. It refuses non-loopback addresses because TLS is not implemented. `ouro-v2 acp-serve` serves the same agent to ACP editors on stdio. Setup, health checks and limits are in [`docs/copilot-app-integration.md`](../copilot-app-integration.md).

## Native Apple & Windows Ouro HX Companions

Both native desktop companion apps follow [Ouro HX](https://ui.ouroboros.bot/) and share a single Ouro Actions contract ([`engine/actions/ouro-v2.actions.mts`](../../engine/actions/ouro-v2.actions.mts)):

| Companion | Location & Stack | Connection |
|---|---|---|
| **macOS** | [`engine/apps/apple/`](../../engine/apps/apple/README.md) — macOS 15+, Swift 6.1, SwiftUI + Ouro HX controls | Reads the running daemon's address and token from `<bundle>/state/daemon.json`; nothing to paste or store |
| **Windows** | [`engine/apps/windows/`](../../engine/apps/windows/README.md) — Windows 11 WinUI 3 (`Ouro.UI.Windows`) + portable .NET 8 `OuroCompanion.Core` | Same: reads `<bundle>/state/daemon.json` and talks to `http://127.0.0.1:<port>/v1/*` + `WS /v1/events` |

Architectural guarantees enforced across both companions:
- **Zero direct file or SQLite access:** Companions communicate solely over `ouro-daemon`'s bearer-authenticated loopback Control API (`/v1/health`, `/v1/status`, `/v1/conversations`, `/v1/obligations`, `/v1/senses`, `/v1/approvals`, `/v1/composed-ui/:view`, `/v1/actions/:name`, `WS /v1/events`).
- **Composed UI (`ouroboros.companion/1`) & local consent guards:** Approval decisions are checked locally against the checkpoint digest reviewed by the human before calling `/v1/approvals/:id/decide`; composed actions cannot bypass the dedicated approval route, and `.ouro` bundle migration is strictly person-started and confirmed.

## Self-Healing Scorecard (`ouro-v2 doctor`)

`ouro-v2 doctor --bundle <path>` runs non-destructive checks and exits `0` when clean or `3` with findings. Each finding names what to run to fix it. The checks: `bundle_loads`, `outward_lane_complete`, `inner_lane_complete`, `no_blocking_diagnostics`, `plugins_and_skills_valid`, `imessage_sense_health` and `ahp_sense_health` (when those senses are enabled), and `runtime_self_healing`.

- **Runtime self-healing** reads `state/ouro.db` through a read-only connection and warns about sense turns unfinished for over 15 minutes (`turn_stuck`), outbound sends with no receipt after 5 minutes (`outbound_send_unresolved`), habits whose last 3 runs all failed (`habit_failing_repeatedly`) and state it cannot read (`runtime_state_unreadable`). The JSON block `self_healing` (schema `ouro.self_healing.v1`) holds numbers only, never message or error text, and `ouro-v2 status --json` carries it too.
- **iMessage health** probes `sense-imessage`'s loopback `/health` and turns rejected webhooks or failing sends into warnings.
- **Copilot app health** probes `sense-ahp`'s `/health` at the address `senses.ahp.listen` names and reports `ahp_sense_unreachable`, `ahp_sense_disconnected`, `ahp_sense_unhealthy` or `ahp_frames_failing`; without a fixed `listen` address it reports `ahp_health_unconfigured`.

## Deterministic Verification (`ouro-eval` & `ouro-sim`)

Ouroboros Rust v2 verifies its harness invariants deterministically without live API keys or wall-clock sleeps:

- **`ouro-eval`** (`cargo run --locked -p ouro-eval -- run`) executes **11 behavioral & harness-quality benchmarks (102 assertions)**:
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

## Lived-in Release Gate

Unit tests prove the parts; the lived-in gate proves what a person on the other end would see. [`engine/tools/lived-in/run_lived_in.py`](../../engine/tools/lived-in/run_lived_in.py) runs the compiled `ouro-v2`, `sense-imessage` and `sense-ahp` through a synthetic week against a fake BlueBubbles server and a fake model, in a throwaway bundle with invented data: a stalled edit, a restart with a redelivered webhook, an inline reply, a photo, a proactive text and reminder, a habit run alone and while a sense connects, and a second sense dropping mid-reply (scenarios A–H).

```bash
cargo build --manifest-path engine/Cargo.toml --bin ouro-v2 --bin sense-imessage --bin sense-ahp
python3 engine/tools/lived-in/run_lived_in.py               # strict: exit 1 on any failure
python3 engine/tools/lived-in/run_lived_in.py --mode audit  # always exit 0, scorecard only
```

Exit `2` means the harness itself could not run. A release must pass the strict gate on its `aarch64-apple-darwin` and `x86_64-unknown-linux-gnu` binaries before they are packaged (`rust-v2-release.yml`), and the `lived-in` job in `rust-v2-sim.yml` runs it for every pull request that touches `engine/`, in the merge queue and on `main`. Scenarios and the scorecard format are in the [gate's README](../../engine/tools/lived-in/README.md).
