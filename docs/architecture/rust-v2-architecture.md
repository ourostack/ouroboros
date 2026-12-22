# Ouroboros Rust v2 Architecture & Capability Matrix

Ouroboros Rust v2 (`engine/`, binary `ouro-v2`) is a clean-sheet, 22-crate Rust personal-agent and coding-harness engine designed to run continuously for months on a laptop, desktop, or server with low memory overhead, durable memory, native OS sandboxing, co-equal communication senses, and deterministic verification.

- **Accepted RFC:** [`docs/rfc/0001-ouroboros-v2-rust-engine.md`](../rfc/0001-ouroboros-v2-rust-engine.md)
- **Unhobbling & Prompt Audit:** [`docs/architecture/unhobbling-audit.md`](unhobbling-audit.md)
- **v1 → v2 Cutover Runbook:** [`docs/migrations/v1-to-v2-cutover.md`](../migrations/v1-to-v2-cutover.md)
- **GitHub Copilot App (AHP) & ACP Setup:** [`docs/copilot-app-integration.md`](../copilot-app-integration.md)
- **Lived-in Release Gate:** [`engine/tools/lived-in/README.md`](../../engine/tools/lived-in/README.md)
- **Workspace Reference:** [`engine/README.md`](../../engine/README.md)

## Engineering & Layer Architecture

The workspace (`engine/Cargo.toml`, Rust edition 2024) enforces `unsafe_code = "forbid"`, zero production `unwrap`/`expect`/`panic` (`clippy`), a public `crates.io`-only lockfile, and a strictly acyclic 6-layer dependency DAG verified on every pull request by `python3 engine/tools/check-dag.py`.

Each crate's layer and job is listed once, in [`engine/README.md`](../../engine/README.md#workspace-layout-22-crates-layers-05); which organ it belongs to is in [`ARCHITECTURE.md`](../../ARCHITECTURE.md#anatomy).

## Personal-Agent & Coding-Harness Capability Matrix

Objective comparison of public harness architectures across personal-agent continuity, multi-channel presence, safety boundaries, and coding-harness capabilities:

| Capability | Ouroboros Rust v2 (`ouro-v2`) | OpenClaw | GitHub Copilot CLI / Coding Agent (GHCP) | Pi (`pi-mono`) |
|---|---|---|---|---|
| **Primary Focus** | Long-lived personal + executive assistant **and** full coding harness | Personal multi-channel assistant + gateway | Interactive terminal & cloud coding agent | Minimal, hackable coding agent harness |
| **Runtime & Footprint** | Single stripped Rust binary (**8.9 MB**), **9.9 MB** idle daemon RSS (3 senses), **15.5 ms** p95 cold start, static SQLite | Node.js / TypeScript gateway runtime | Node.js / TypeScript CLI + GitHub-hosted cloud runners | Node.js / TypeScript minimal runtime |
| **Durable Memory & Continuity** | Portable `.ouro` bundle + SQLite WAL (`state/ouro.db`, CAS generations) + `desk/_record/` diary/notes + deterministic git snapshots + checked, hashed online backups (`ouro-v2 backup`) + mandatory `beforeTrim` flush + mechanical outage fallback + FTS5 `recall_memory` (also `ouro-v2 memory search`) + per-friend episodes & promises | Workspace markdown files + session transcripts + plugin memory backends | Session transcripts + repo instructions + cloud task/PR state | Lightweight session JSONL + user-authored extensions |
| **Multi-Channel Senses** | 7 out-of-process Sense Protocol v1 plugins (**AHP 1.0.0**, Teams, iMessage, Telegram, Mail, Voice, Signed A2A) sharing one unified turn/journal pipeline, with a loopback `/health` that `ouro-v2 doctor` reads for AHP, Teams, iMessage, Mail and A2A | Broad channel adapters (WhatsApp, Telegram, Slack, Discord, iMessage, etc.) inside gateway | Terminal CLI, IDE/app integrations, GitHub issues/PRs | Terminal TUI / RPC / SDK (channels added via custom extensions) |
| **Trust Tiers & Anti-Spoofing** | 4-tier host-owned model (`Family`/`Friend`/`Acquaintance`/`Stranger`), transport ceilings (`min(friend, ceiling)`), tenant scoping, SHA-256 digest-bound single-use approvals | DM pairing / allowlists + per-channel routing policies | Repository & user auth boundaries + tool confirmation prompts | Local developer trust model (extensible via hooks) |
| **Native OS Sandboxing** | Built-in fail-closed macOS Seatbelt, Linux Landlock + `seccomp-bpf`, Windows Restricted Token/Job/AppContainer + Firewall, optional OCI fallback, startup canary probes, Family-only `shell.ownerExecution` grants on macOS | Optional Docker/container sandboxing for non-main sessions | OS/container sandboxing in cloud runners; permission prompts locally | Host execution by default; sandboxing left to extensions/OS wrapper |
| **Protocols (MCP, ACP, Plugins)** | MCP `2025-11-25` client (`agent.json` `mcpServers` + `vault:`/`vault?:`, restarts a stopped server and checks each call against its new tool list) & server (`ui://` App Views, OAuth 2.1), ACP `acp-serve` (one folder per session), SHA-pinned Agent Plugins 1.0, progressive-disclosure skills, lifecycle hooks (Claude Code and Copilot CLI hook files load too) | Skills & plugin ecosystem + MCP support via bridges/plugins | Native MCP client + custom agents + skills + plugins + ACP | Composable TypeScript extensions & skills (intentionally minimal core) |
| **Prompt Caching & Unhobbling** | 3-breakpoint prompt cache (BP1 psyche, BP2 sorted tools, BP3 rolling conversation), per-turn evidence on the user turn (`<turn_context>`), cache read/write tokens on every turn (`turn_usage`), `16,384` default output tokens clamped per model, model-aware 200k–1M+ windows, effort & adaptive thinking | Prompt/session caching + provider-specific compaction & thinking controls | Provider prompt caching + multi-model reasoning effort controls | Explicit minimal system prompt + provider prompt caching |
| **Sub-Agents & Loop Control** | In-process narrowed sub-agents (`24` steps / `160k` tokens / `300s`) that a later turn can `subagent_wait` on, parallel read-only tool calls, live steering & barge-in, mid-loop compaction, `LoopBreaker` (repeat/ping-pong/poll/step cap), verify-before-relay provenance | Multi-agent routing & spawned sub-sessions | Built-in specialized sub-agents & fleet execution | Extension-driven sub-agent delegation |
| **Habits, Autonomy & Outage Resilience** | SQLite-synced `habits/*.md` running with Family trust by default, bundle edits picked up without a restart, no-hidden-spend policy boundary, non-LLM `/pause`, notice dedup/backoff, outage replay of unanswered turns, `ouro-v2 doctor` self-healing scorecard and `--fix`, `ouro-v2 db compact`, mechanical compaction fallback | Heartbeats, cron jobs, webhook triggers | Scheduled/event-driven cloud automations & workflows | Custom scheduler/hooks via extensions |
| **Native Desktop Companions** | Native macOS SwiftUI + Windows 11 WinUI 3 Ouro HX companions over bearer-authenticated loopback Control API + `WS /v1/events`, connecting from the running daemon's `state/daemon.json`; GitHub Copilot app over AHP 1.0 (`sense-ahp`) | macOS menu-bar / web Control UI / mobile companion nodes | GitHub Copilot desktop app + IDE extensions | Terminal TUI / embeddable SDK |
| **Deterministic Verification** | Built-in `ouro-eval` (11 benchmarks, 102 assertions, RSS/startup bench, Wave-3 regression suite) + `ouro-sim` (9 seeded fault-injection scenarios, 0 sleeps) + lived-in release gate (22 scenarios against the real binaries) | Unit/integration test suites | Eval harnesses & CI test suites | Unit/integration tests |

## Unhobbling & Prompt Cache Stability

Rust v2 applies systematic harness unhobbling (detailed with before/after measurements in [`unhobbling-audit.md`](unhobbling-audit.md)):

- **Output & context headroom:** Default `TurnConfig` and `ModelRequest` `max_tokens` is `16,384` (safely clamped per model via `clamp_max_tokens` against discovered or static catalog ceilings). Context windows resolve per model (`model_context_window`, up to `1,048,576` for 1M-class models and `200,000` default) instead of trimming at 128k.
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
  - **Through a sense:** a follow-up steers the turn already running in its conversation when it is plain text from the same person, through the same sense and session, and nothing else from them is still waiting. Senses set nothing for this, so on Teams, iMessage, Telegram and the other chats a person's next message reaches the turn still working on their last one. A sense keeps a message out of the running turn with `transport_meta.mode = "queue"`; `sense-ahp` marks every prompt that way except a steering message from the GitHub Copilot app, which it marks `"steer"`.
  - **Unseen guidance:** a steering message the turn ended without seeing runs next as its own turn (`steer_requeued`). Guidance sent through the daemon is never run later: it is logged as `steer_undelivered`, and a turn the daemon runs itself counts it in its report's `undelivered_guidance`.
- **Barge-in stops a turn.** When a sense barges in, the host cancels the running turn, closes its mailbox, cancels the response and never delivers the reply; the next message starts a fresh turn. `sense-ahp` barges in when someone stops a turn in the GitHub Copilot app.
- **Sub-agents outlive the turn that started them.** `subagent_spawn` starts a child with a narrowed tool set and its own budget (default 24 steps, 160,000 tokens, 300,000 ms). The daemon keeps one child registry per bundle, shared by every turn in the process, so a later turn in the same conversation can `subagent_wait` (default wait 300,000 ms; a short timeout checks without blocking) or `subagent_cancel` a child an earlier turn started. A child belongs to the conversation that started it, and another conversation gets no answer for its id. Each child's record lives in `state/ouro.db`, waiters wake as soon as it reports, and a child still running when the daemon stopped is marked `interrupted` at the next start.

## Terminal Chat & Control API

`ouro-v2 chat --bundle <path>` is the owner's terminal. When a daemon is running for the bundle, the chat talks to it over the Control API and never opens the daemon's state itself, so turns and approvals cannot race the daemon's locks. With no daemon up, it runs turns in its own process.

- **In a terminal,** replies stream in as the model writes them, tool calls show as they run, and a line under each turn says what it cost, whether the turn runs in the daemon or in the chat's own process. Ctrl-C, or `/cancel` typed while a turn runs, stops the turn at its current step and keeps the chat open.
- **A message typed while a turn runs steers it,** or runs next when the turn cannot take guidance. Piped, the chat reads whole lines and prints only replies and command output, so scripts can rely on what it writes.
- **A daemon still running from before an upgrade** answers each turn whole, and Ctrl-C there only stops the chat waiting; that daemon still finishes the turn and saves the reply to the session.
- **Slash commands:** `/help`, `/status`, `/model`, `/effort`, `/sessions`, `/resume <id>`, `/new [id]`, `/skills`, `/tools`, `/habits`, `/approvals`, `/approve <id>` and `/deny <id>`, `/cancel` (stops the running turn, or with none running declines the approvals this session waits on), `/doctor`, `/quit` and `/exit`.

The Control API listens on loopback only. `ouro-v2 up` writes its address and bearer token to `<bundle>/state/daemon.json` (mode `0600`). Every route needs `Authorization: Bearer <token>` (`401` without it), and a request whose `Host` or `Origin` names another machine gets `403`.

| Route | What it does |
|---|---|
| `GET /v1/health`, `GET /v1/status` | Liveness, or readiness with the lanes, `active_turns`, senses, MCP servers and the scheduler's settings |
| `GET /v1/conversations`, `GET /v1/conversations/:id` | Saved conversations, or one conversation's messages |
| `POST /v1/conversations/:id/messages` | Runs a turn in that conversation and answers with its report |
| `POST /v1/turns/stream` | Runs a turn in the body's `session` and streams it as server-sent events: `delta`, `tool_start` and `tool_end` while it runs, then `done` with the same report, or `error` |
| `POST /v1/turns/:session/steer` | Sends guidance to the turn running in that session (`202`, or `409 not_steerable`) |
| `POST /v1/turns/:session/cancel` | Stops the turn running in that session at its current step, whether the Control API or the daemon started it (a habit, a resumed approval); `cancelled` says whether one stopped. A sense's turn cannot be stopped this way yet. `ouro-v2 cancel --agent <agent> --session <id>` calls it |
| `POST /v1/backup` | Takes an online backup of `state/ouro.db` (optional `keep`) |
| `GET /v1/obligations` | Open promises |
| `GET /v1/senses`, `POST /v1/senses/:id/send` | Connected senses, or a proactive message through one |
| `GET /v1/approvals`, `POST /v1/approvals/:id/decide` | Approvals waiting, or a decision bound to the approval's digest |
| `POST /v1/actions/restart` | Hands a restart of the daemon and its senses to a launchd job (`409 restart_unavailable` when no LaunchAgent runs them). `ouro-v2 restart --agent <agent>` calls it. The job stops every other `ouro-v2 up` on the bundle, found in the process list, and stays until a daemon answers |
| `POST /v1/actions/:name`, `GET /v1/composed-ui/:view` | Ouro Actions and Composed UI views for the companions |
| `WS /v1/events` | Live events, such as `backup_created` and `turn_cancelled` |

## Memory, Context & Cache Telemetry

- **Cache use is measured on every turn.** Each turn report carries `usage.input_tokens`, `usage.output_tokens`, `usage.cache_read_tokens` and `usage.cache_write_tokens`, and the daemon logs them with the session, lane, model and step count as the `turn_usage` event. The system prompt and sorted tools stay byte-identical from turn to turn, so a drop in `cache_read_tokens` points at a real regression.
- **History is trimmed, never summarized** ([docs/design/context.md](../design/context.md)). Before each turn, while the session measures over `context.maxTokens × (1 − context.contextMargin/100)` (`maxTokens` defaults to the model's window, `contextMargin` to 20), the oldest messages are dropped, a tool call always with its result, and the history restarts at a person's message; the turn report's `trimmed_messages` counts them and the daemon logs `context_trimmed`. If the provider still rejects a step as too long for its window, the daemon drops the oldest messages before the turn once more and sends the step again (`overflow_retries`, logged as `context_overflow_retry`) instead of failing the turn. What the agent should keep, it writes down as it goes.
- **Friend context is exact.** A conversation turn's `<turn_context>` holds the context of the one friend the sender resolved to (up to 2,000 characters and 8 open items): one line naming them with their relationship and trust, then what the agent owes them (promises once they are due within two days). Notes and episodes are not injected; `recall_memory` reads them when the agent wants them.
- **Recall searches all of memory.** `recall_memory` finds stored memory with SQLite FTS5 (BM25 plus recency) and shows it newest first, or lists the newest when there is no `query`. The newest entry that matches every word always gets a place, and older days carry `newer_entry: <date>`, since they may be out of date; a diary day shows its latest matching line. When nothing matches every word, the closest matches come most relevant first. `desk_search` is newest first too, each hit with its `date`. Both are history: how something stands now comes from its live source. `recall_memory` filters by `kinds`, `status` (`open`, `closed` or an exact status such as `pending`), `friend`, `since`, `until` and `limit` (default 10, at most 25). Each hit cites its record, for example `[obligation:<id> status=pending]`. `track_promise` writes promises; the agent's other memory is the diary and friend notes (`desk_record_write`, `friend_note_write`).
- **The harness writes no memory for the agent.** Nothing distills conversations into episodes, finds promises in what was said or proposes `TACIT.md` and `LORE.md` lines. The agent keeps what it chooses with `track_promise`, the diary and friend notes (see [obligations](../design/obligations.md)), and edits its psyche itself. Episodes and proposals already on disk stay as they are.
- **The owner can read memory from a shell.** `ouro-v2 memory search <words>` ranks memory as `recall_memory` does (`--kind`, `--limit`), `ouro-v2 obligations` (alias `promises`) lists promises (`--status pending|closed|all`, `--friend`), and `ouro-v2 sessions` lists saved sessions or shows one's recent messages (`--show <session-id>`). `ouro-v2 friction add --component <c> --severity <s> <symptom>` files friction through the agent's own `report_friction` tool, so a script's record is deduplicated and reopened exactly as the agent's is. Every reply passes through the bundle's secret redactor, and each command takes `--json`.
- **Backups copy the live database without stopping it.** `ouro-v2 backup` asks the running daemon for one (`POST /v1/backup`), which copies `state/ouro.db` with SQLite's `VACUUM INTO` on a read-only connection of its own, so turns, senses and the scheduler keep writing while it runs; with no daemon up, the command makes the copy itself the same way. The copy is checked with `PRAGMA integrity_check`, flushed and hashed (SHA-256) before it is renamed to `state/backups/ouro-<UTC time>.db`, so a backup file there is always a verified one. The newest `--keep` backups stay (default 7, at most 100), and the reply names the file, its size and hash, and the backups it removed; `--out <path>` writes one copy elsewhere and removes none. `ouro-v2 backup list` lists the backups, newest first, and `ouro-v2 backup verify <file>` checks one without changing it (the integrity check, its SHA-256 and the records in the core tables) and needs no bundle, so a copy can be checked anywhere before it is restored. Copying `ouro.db` with `cp` while the daemon writes can miss the WAL or catch a page mid-write.

## MCP Servers & Vault Reference Injection (`vault:` / `vault?:`)

Ouroboros v2 acts as both an **MCP `2025-11-25` client** (consuming external tools declared in `<bundle>/agent.json`) and an **MCP `2025-11-25` / ACP server** (`ouro-v2 mcp-serve`, `ouro-v2 acp-serve`).

### Runtime `mcpServers` Client (`ouro-daemon/src/hands/mcp_client.rs`)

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
- **A server that stops is started again:** A call that finds its server's process exited, its connection closed or its HTTP endpoint unreachable starts the server again and handshakes, at most 3 restarts a minute, 2 seconds apart, so a broken server never becomes a loop of spawns. The call the server died during runs again only when its tool is read-only or idempotent; otherwise the error says what happened and that the server is back.
- **Each call is checked against the server it goes to:** A restarted server may list its tools differently, so Ouro sends nothing for a tool it no longer offers, arguments that no longer fit the tool's input schema, or a tool that now needs approval the call doesn't have, and the error says what changed. `ouro-v2 status --json` and `/v1/status` never call an exited server connected: each server's entry shows its `restarts`, last error, process id and the end of a stopped server's stderr.
- **Namespacing & policy gating:** Discovered tools expose as `mcp__<server>__<tool>` (capped at 64 chars with a deterministic SHA-256 suffix if truncated), enforce `Trust::Friend` minimum, scrub all outputs through `SecretRedactor`, and classify effects from MCP annotations:
  - `readOnlyHint: true` → `(Effect::Read, confirm: false)` (still requires `Trust::Friend` at execution).
  - `destructiveHint: true` (when not read-only) → `(Effect::Consequential, confirm: requireApproval)` (defaults `requireApproval` to `false` so Friend/Family can use routine browser/workspace MCP tools without approval spam; set `"requireApproval": true` per server to require digest-bound human approval).
  - Unannotated / non-destructive → `(Effect::Write, confirm: false)`.
- **Sampling (`"sampling": true`, off by default):** A server with this key may send `sampling/createMessage` to think with the agent's own model, without holding a provider or key of its own. Ouro answers it on the inner lane's model, at low effort when the request's `intelligencePriority` is below 0.5, and caps `maxTokens` at 8,000. Servers without the key are refused.
- **Living relationships (a server named `friends`):** When the bundle runs [@ouro.bot/friends](https://github.com/ourostack/friends) as `friends`, each sense turn is observed (the person's message before the turn, and what the agent delivered after it), and the turn's context carries friends' `perceive` picture of the room: who's here and their local time, whose turn it is, and the agent's impressions of each person. Give it `"sampling": true` so `reflect` can think with the agent's model:

  ```json
  "friends": {"command": "npx", "args": ["-y", "@ouro.bot/friends", "--dir", "friends"], "sampling": true}
  ```

  Such a bundle also has two built-in habits, unless it defines its own file for either: `friends-reflect` runs friends' quick pass on every room with new observations once people have been quiet for 15 minutes (`after_activity: 15m`), and `friends-dream` runs the deep pass (dreaming) daily, first a day after friends was set up. The agent speeds either up, slows it down or pauses it with `tune_habit`, and runs it now with `run_habit_now`.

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
| **Local Write / Outreach / Web** | `desk_record_write`, `friend_note_write`, `track_promise`, `report_friction`, `resolve_friction`, `chat_history`, `send_message`, `fetch_url` (SSRF-hardened), `mcp__*` | Allow | Allow | **Deny** | **Deny** |
| **Consequential (No Confirm)** | `shell` (OS-sandboxed), unconfirmed `destructiveHint` MCP tools | Allow | Allow | **Deny** | **Deny** |
| **Consequential (Confirm)** | Tools with `Effect::Consequential, confirm: true` (or `requireApproval: true` MCP) | **Digest-bound approval** (or standing grant) | **Digest-bound approval** (or standing grant) | **Deny** | **Deny** |

3. **Digest-bound single-use approvals:** Suspended tool calls persist an `ApprovalCheckpoint` in SQLite (`approvals` table) bound to `SHA-256(canonical_json({bundle_id, session_id, tool_id, canonical_args, nonce}))` with an expiry TTL and `min_approver_trust` (`Friend`+). Tampered digests, mutated arguments, under-trusted approvers, expired checkpoints, and nonce replays are all rejected fail-closed without executing the tool or burning valid checkpoints.
4. **Sub-agent non-escalation & secret redaction:** Sub-agents inherit `min(parent.trust, base.trust)` and a strict subset of parent tools (`SpawnError::CapabilityEscalation` otherwise). `SecretRedactor` scrubs 17 token classes plus live vault secrets (including vault-held private keys) across tool results, `PostToolUse` hook mutations, `arc_query`, `desk_search`, `desk/_friction/`, and OTLP telemetry.

### Owner-Machine Execution (`shell` in `agent.json`)

The `shell` tool runs every command inside the OS sandbox. Friend and lower trust always get the workspace only, with no network. `/tmp` is closed at every trust, so temp files go to `<bundle>/state/tmp`: `TMPDIR`, `TMP` and `TEMP` name it, and on macOS the per-user temp folder resolves to it. Family-trust turns can reach more of the owner's machine through the `shell` object in `agent.json`:

| Key | Values | What Family-trust turns get |
|---|---|---|
| `familyNetwork` | `"deny"` (default), `"loopback"`, `"allow"` | Network access from the shell |
| `extraReadRoots`, `extraWriteRoots` | Lists of paths | Folders beyond the workspace to read or write |
| `ownerExecution` | `"sandboxed"` (default), `"full"`, `"unrestricted_read"`, or an object of flags such as `{"allowProcessList": true, "inheritPath": true}` | The owner grants below |

Only the macOS Seatbelt sandbox applies `ownerExecution` today; other platforms keep the strict sandbox. Its flags:

- **`allowProcessList`:** `ps`, `pgrep` and `top` can see the machine's processes. Signals still reach only the agent's own processes.
- **`inheritPath`:** the owner's tool folders (`/opt/homebrew/bin`, `~/.local/bin`, `/usr/local/bin`) come first on `PATH` and their install roots become readable, so tools installed with Homebrew run by name.
- **`unrestrictedRead`:** the shell can read any file. Writes and network still follow `extraWriteRoots` and `familyNetwork`.
- **`allowKeychain`:** the owner's login session answers: `HOME` is set, the login Keychain hands out the secrets that tools such as `gh` and `hey` keep there, and the per-user temp folder resolves, so `/usr/bin/git` stops warning about `DARWIN_USER_TEMP_DIR`. It allows two system lookups (`com.apple.SecurityServer`, `com.apple.bsd.dirhelper`) and no new file or network rule.

`"full"` grants all four flags and `"unrestricted_read"` grants only `unrestrictedRead`. An unrecognized value keeps the strict sandbox and raises `shell_config_invalid` with the exact fix. Every sandboxed shell on macOS can read Homebrew's prefixes (`/opt/homebrew`, `/usr/local/opt`, `/usr/local/Cellar`) but never change them, so Homebrew tools and the libraries they link run by full path even without `inheritPath`.

## Habits, Autonomy & Database Hygiene (`ouro-v2 db compact`)

- **Habit sync (`ouro-arc/src/habits.rs`):** On daemon startup, and again whenever a file under `habits/` changes (checked before each turn and each scheduler tick), valid YAML-frontmatter habit definitions under `<bundle>/habits/*.md` sync idempotently into SQLite's `habits` table, so a habit paused or edited in its file stops or changes before its next run. A habit whose file is removed, or no longer defines a habit, is retired (`habit_retired`) and stops running. Operational files (`.log`, `.sh`, `*-ledger.md`, `*-receipts.md`, `README.md`, dotfiles, and plain markdown without frontmatter) are skipped automatically.
- **Habit rhythms are the agent's:** A habit runs on its `cadence` (an interval like `30m` or a UTC cron), and with `after_activity: <quiet>` it also runs once people have messaged the agent and then gone quiet that long, once per conversation. Inbound from habits, scheduled tasks and sub-agents isn't activity, so a habit never wakes itself. That gives a fast pass right after a conversation and a deep pass on a slower rhythm. The agent changes either rhythm, or pauses and resumes a habit, with `tune_habit` (Family trust). It rewrites only those keys in `habits/<id>.md`, writing a built-in habit (the AX review, friends' reflect habits) out to that file first, so the file replaces the built-in from then on, and returns when the habit runs next; `run_habit_now` runs one on demand. `ArcStore::habit_due` is the one place a habit's next run is worked out, for the scheduler and `list_scheduled_tasks` alike.
- **Habits run as their owner:** A habit is the owner's own standing instruction, so its turn runs with `Family` trust unless it sets `trust` (`friend`, `acquaintance` or `stranger`) in its frontmatter or record. When both set it, the lower trust wins, and a `trust` that names no level skips the habit (`habit_trust_invalid`) instead of guessing. Scheduled tasks run as `Family` when they are one-shot or target a sense, and as `Friend` otherwise, unless they set `trust`.
- **A scheduled task runs at its time:** Nothing holds a task or a message because someone might be asleep; phones handle do-not-disturb. A person who wants something later asks, and it is a one-shot task at that time. On its first tick, a scheduler puts back on schedule any task an older build held for quiet hours, and drops the quiet hours that build stored, logging `scheduler.quiet_hours_undone`. An old `scheduler` block in `agent.json` is not read, and `ouro-v2 doctor` says it can be removed.
- **Turns nobody waits on:** A turn keeps running when the client that asked for it goes away, for as long as it keeps making tool calls or model steps. One that makes neither for 15 minutes is stopped, its journal keeps the reason, and the agent gets one scheduled task saying where it had got to. `"scheduler": {"detachedTurnIdleMinutes": 40}` changes the 15 (11 or more, since one command may take 10). `ouro-v2 doctor` lists these turns with how long they have run and when they last made progress.
- **People's local time:** Each person's zone lives in `friends/_rhythms/<friendId>.json`, the file friends-living keeps (`timeZone`, `timeZoneBasis` `stated`/`inferred`). The agent writes it itself with `set_time_zone` as soon as someone's messages show where they are: its own judgement is `inferred`, what the person or their device says is `stated`, and a guess never overwrites what was stated. Every turn's context shows the sender's local time and part of day (`local_time:`), says when they last wrote (`previous_message:`), and falls back to the owner's time, or this machine's, when the zone isn't known yet; the now board shows the local time of the people the agent's other sessions are talking to. `schedule_task` takes `time_zone` (an IANA zone or a friend), reading `run_at` (`9am`) and `cron` (stored as `CRON_TZ=<zone> ...`) as local time, daylight saving and all.
- **No-hidden-spend autonomy & outage controls:** Provider/model selection belongs to `agent.json` lanes (`outward` and `inner`); starting a daemon or reconciling overdue habits does not silently spend provider tokens on denied/default private-runtime policy. Authorized `Friend`/`Family` callers can toggle `/pause` deterministically with **zero** provider calls (even during a 100% HTTP 429 outage), persisting `control_flags.paused` in SQLite and broadcasting `sense.pause` across senses. Outbound notice floods are bounded by persistent exponential backoff + per-channel rate limiting (`NoticeRouter`).
- **Self-diagnostics & closed-loop friction:** Agents inspect live runtime state via `sense_status`, query `state/ouro.db` safely via read-only `arc_query`, record deduplicated defect reports under `<bundle>/desk/_friction/<fingerprint>.json` via `report_friction`, and close them as `resolved` or `drained` via `resolve_friction`. `sense_status` shows how many are open.
- **SQLite compaction (`ouro-v2 db compact`):** Continuous operation appends operational audit entries to `flight_events` in `state/ouro.db`. Run `ouro-v2 db compact` to prune aged/excess rows, run `VACUUM`, and truncate the WAL file cleanly:

```bash
# Retain the last 30 days of flight_events (default) and VACUUM state/ouro.db
ouro-v2 db compact --bundle ~/AgentBundles/<agent>.ouro --retain-days 30 --json

# Also enforce an upper bound on retained flight_events rows
ouro-v2 db compact --bundle ~/AgentBundles/<agent>.ouro --retain-days 14 --max-rows 50000 --json
```

## Hot Reload & Lifecycle Hooks

- **Bundle edits apply without a restart.** Before each turn and each scheduler tick, the daemon compares a fingerprint of `agent.json`, the psyche files, `skills/*/SKILL.md`, `skills/*.md` and `habits/*.md` (sizes and modification times, plus a hash of any file changed in the last two seconds) and reloads only what changed. An edit that does not load, such as an `agent.json` that is no longer valid JSON, keeps the last good bundle with a `bundle_reload_rejected` warning, and the agent keeps running. A few settings are read only at startup: the lanes, whose provider executors are built once (`ouro-v2 doctor` shows `lane_change_needs_restart` while a lane edit waits) and `mcpServers`.
- **Hooks run at set points of a turn.** Each turn reads `<bundle>/hooks.json`, then each pinned plugin's hooks file, so a hook edit applies from the next turn. A broken `hooks.json` stops every turn until it is fixed; a plugin hooks file that does not load is skipped, and `ouro-v2 doctor`'s `hooks_load` check lists what loaded and what was skipped.

| Event | Runs | `matcher` matches | Can block |
|---|---|---|---|
| `sessionStart` | When a host opens a session for a turn | The session id | No |
| `turnStart` | Before a user turn reaches the model | The sense it came from | Yes: the turn ends with the reason |
| `preToolUse` | Before a tool runs | The tool name | Yes: the tool does not run |
| `postToolUse` | After a tool runs | The tool name | Yes: its output is replaced |
| `turnEnd` | When a turn that reached the model ends | The sense | No |
| `sessionEnd` | When a host closes a session | The session id | No |

A hook is `{"event", "matcher"?, "timeout_ms"?, "fail_policy"?, "action"}` in `{"hooks": [...]}`, where `action` is a command (`{"command", "args"?}`) or a fixed answer. The command reads one JSON object on stdin, with secrets redacted. Exit 0 with no output allows; exit 0 with a JSON object decides (`allow`, `block` or `mutate`, with `reason`, `mutated_args`, `mutated_content` or `injected_context`); exit 2 blocks with stderr as the reason. Any other exit, a timeout or unreadable output fails closed unless the hook sets `"fail_policy": "fail_open"`, and a timeout kills the hook's whole process group. A hook never widens what policy allows. Claude Code and Copilot CLI hooks files (`{"hooks": {"PreToolUse": [...]}}`) load too, with their event names as aliases (`UserPromptSubmit` is `turnStart`, `Stop` is `turnEnd`), and entries Ouro cannot run are listed instead of failing the file.

### Choosing silence

`rest({"reason":"already answered"})` ends the turn without a message. A group turn shows the likely addressee of the last open question and the agent's share of the last 20 messages. These cues never decide who may speak. Rest leaves outstanding questions in the result and the next turn. Other sessions see the reason on the Now board and in `peek_session` (Family trust).

`react` optionally names a tapback on this turn's message, for example `heart`. It needs Friend trust and a connected sense that supports reactions. If it cannot be confirmed, the result says so and no text takes its place.

History keeps a `rest` call and result together. The side-effect journal keeps the decision under `rest:<inbound key>`. The legacy `NO_REPLY` marker takes the same path. To observe a choice, match `rest` on `postToolUse` and check `tool_response.is_error` is false. The hook receives `session_id`, the bound `chat` (`sense`, `conversation_id` and the message id when available), and `tool_input.reason` with optional `tool_input.react`. A requested reaction is not a receipt. Empty model output, stopped turns and failures do not signify a choice.

`TurnReport.rest` carries `reason` and a `react` name only when the sense confirmed that reaction. A matching `postToolUse` command handles the decision instead of the room observer inferring a second rest from silence. With no matching command, the room observer sees plain rests. Confirmed tapbacks are not plain rests.

## Provider Faults & Outage Replay

- **Failures are classified.** A provider error becomes a rate limit (with the provider's `Retry-After` kept on it), spent credits or quota, an unavailable service, a context overflow (which drops the oldest messages and retries once, as above) or an invalid request. The first three are outages: a sense turn that hits one is kept for another try instead of failing.
- **A dropped stream never runs half a tool call.** A connection that drops partway through an event is an outage to retry ("stream ended mid-event: the connection dropped before the response finished"), never a malformed event to give up on, and never a partial tool call to run.
- **The sense host replays a turn the model could not answer.** The turn goes back to `pending`. Only the owner hears of it, once and privately in their own 1:1 ("couldn't reach my model ... I'll retry when it's back"); no other chat or group is told. The host replays it through the sense that brought it 15 seconds after the failed attempt, then 1 minute after the next, up to 3 attempts in all, without waiting for the sense to reconnect, and a replay that fails again stays quiet. A turn that fails every attempt raises `turn_abandoned`, and the owner is told the agent stopped trying.
- **A turn that fails without an answer gets a recovery turn.** When a failure is settled and is not an outage (a refused request, a snag that used up its attempts), the host runs one more turn in the same conversation on a clean context: none of the stored history goes to the model, in case something stored caused the failure, and what the turn says is appended to it. Its message gives what failed, where in the request the provider pointed if it said, the message that went unanswered and the agent's last few sends in that chat. It also quotes the chat's other owed messages (below). Answering is the default, in a group too: the agent replies NO_REPLY only when the moment has truly passed or a reply would be out of place, and can tell its owner or record friction with its tools. When the provider pointed at a message, the daemon names its stored history item in the error, and `chat_history` lets the agent look at it and remove it: the item stays in history marked `removed` (with why, and `restore` puts it back) and is never sent again, so the chat's next message goes through. There is no canned failure text. If the recovery turn fails too, the owner gets one private notice and the chat gets nothing.
- **A message whose turn failed stays owed until something answers it.** One query in the store (`ArcStore::owed_inbound`) says what is owed: a message received in the last 7 days whose turn failed (abandoned, or settled with an error), with no answer of its own and no recovery or later turn that answered it. Resting leaves the message owed, including on recovery or replay. Three things read it. Every turn the host runs in a chat that owes is shown the owed messages first (`[harness: owed]`), so its answer covers them. When a sense connects, the host runs one turn per chat that owes, on the chat's newest owed message with the earlier ones as context, unless this build already tried that chat or the message failed on this build for a reason no retry fixes: the turn is journaled as `owed:<build>:<newest key>`, so a daemon that starts on a new build (often the one with the fix) answers what failed before it, with no new message and no one asking, a restart on the same build never loops, and a message given up during an outage is answered at the next connect. A pause holds it until resume. When the newest owed message is over 24 hours old, the turn decides whether a reply still makes sense. The owner's turns carry an `owed answers` line in their turn context for any chat that has owed a message for more than 10 minutes, naming the chat, how many and since when.
- **Failover is opt-in and stays in its lane.** `providerFallback` in `agent.json` lists backup providers per lane (`{"outward": [{"provider": "<provider>", "model": "<model>"}]}`). A lane then moves down its own list, even mid-stream, never to the other lane, and each switch is logged with the lane, both providers and models, and whether it was mid-stream. Without it, a lane has no fallback.

## Senses: Reliable Delivery

Every sense reaches the agent through the same host pipeline (`ouro-sense-host`), and each one is built to deliver exactly what the agent meant, once:

- **The daemon mints sense credentials.** `ouro-v2 up` listens for senses on `<bundle>/state/sense.sock` (`--sense-socket` overrides it) and writes each enabled sense's token to `<bundle>/state/sense-tokens/<sense>.token` (mode `0600` in a `0700` folder). It creates `<bundle>/state/media` at startup and also accepts files staged under `<bundle>/state/senses/`, so each sense stages downloads in its own folder there, for example `state/senses/imessage-staging/`.
- **iMessage replies arrive once, whole.** `sense-imessage` declares `streaming_edits: false`, so the host sends each reply once it is final and nobody sees a sentence cut off by a stalled edit.
- **iMessage replies read like texts.** Markdown comes off for the phone, and what it meant is shown for real: bold, headings (as bold), italic, strikethrough and `<u>` underline go to BlueBubbles as `textFormatting` ranges, which survive a split. That needs an iMessage (blue) chat on macOS 15 or later and a BlueBubbles server and helper that support `textFormatting`; SMS, RCS and older servers get the same words plain. Inline-code markers go, a link reads as `label (url)`, a table becomes one `- header: value` line per row, and fenced code keeps every line. Text that only looks like markup, such as `snake_case`, stays as written. A long reply splits at a paragraph, line or sentence break, never inside a URL or an emoji, and each part sent is recorded, so a retry sends only the parts still missing. Every send clears the typing indicator, whether it lands or fails.
- **Tapbacks are recorded, not answered.** A tapback is journaled once on the message it reacts to (`transport_meta.reaction`, with its name and that message's text). It neither asks the model nor sends anything; a repeat is a duplicate, and a removed tapback is ignored.
- **Inline replies stay in their chat.** An iMessage inline reply (`threadOriginatorGuid`) runs in the chat's own session, so no thread session forks off, and its turn opens with a quote of the message it answers: `[replying to <author>: "<text>"]`, or `[replying to message <id>]` when that message is unknown.
- **Recovery is per sense.** When a sense reconnects, the host recovers only that sense's unfinished turns that no live worker holds. A turn that already has a delivery receipt is marked complete (`turn_already_answered`) instead of running again. A send whose outcome is unknown is resent only when the sense says the same idempotency key is safe to retry; otherwise it raises `outbound_unknown` and is not resent.
- **The agent can send files.** `send_message` takes `attachments`: up to 10 files of up to 25 MiB each (JPEG, PNG, GIF, WebP or HEIC images, PDF, plain text, MP3, M4A or WAV audio, MP4 video), with the type sniffed from the bytes. It needs `Family` trust and a sense that accepts media, such as iMessage. Each file must be readable from the workspace, received media or `shell.extraReadRoots`, or from anywhere when owner execution grants unrestricted reads. The daemon stages a copy under `state/media/outbound/`, and the conversation history records `[sent attachment: <name>]`.
- **Answers survive outages and restarts.** The sense host keeps each open approval, and what each answer decided, in `state/ouro.db`, as machine-local state the bundle export leaves out. A turn replayed after a model outage applies the decision its first try recorded, so an approved step runs once. A restarted host reopens the cards still open and closes the ones that expired or were replaced.
- **Teams remembers its conversations.** `sense-teams` saves each conversation reference to `state/senses/teams/conversations.json` (`--conversations-file` overrides it), so replies and proactive messages still reach the right chat after a restart. A chat stays one conversation: a quoted reply stays in it and carries what it quotes (`transport_meta.reply_to`), and a channel post and the replies under it share one session. Approval cards are Adaptive Cards 1.5 with one `Action.Submit` button per action; a press answers with that button's own decision and spends the card.
- **Mail threads like mail.** `sense-mail` replies carry the subject, `In-Reply-To` and `References` of the message they answer, and it keeps threads in `state/senses/mail/threads.json`. Mail from an unknown sender waits in Screener: the owner gets a body-safe notice in the private `owner-private:mail-screener` conversation, and a reply there is acknowledged but never emailed to the unscreened sender.
- **A2A keys live in the OS keychain.** `sense-a2a` keeps its signing key in the OS keychain (`--keychain-service`, `--identity-id`), and `sense-a2a identity --move-key-file <path>` moves a v1 key file into it. `--plaintext-key-dir` (files only the OS user can read) is allowed only on machines with no OS keychain. The agents it can message are listed in `state/senses/a2a/peers.json` (or `--peers-file`).
- **Voice answers the phone.** `sense-voice` serves Twilio Media Streams at `/media-stream` and bridges each call to an OpenAI Realtime session (voice `cedar` unless `--voice` says otherwise). The model is the call's ears and voice; the agent's turns write what it says. A reply holds the floor until Twilio's `mark` says the caller heard it, a caller who talks over it stops it on the line (`clear`) and in the model (`response.cancel`), and `voice_end_call` and cold `voice_pass` go through Twilio's REST API. The agent phones people with its `voice_call` tool: the sense dials through Twilio's REST API from the number whose webhook points at it, Twilio fetches the same `/incoming` when they pick up, and the call lands on the same media path as an incoming one. The tool hears back `answered`, `no-answer`, `busy` or `failed`; an answered call is its own session, told who was called and why so the agent speaks first and says who it is. It checks its Twilio and OpenAI credentials at start: without them it refuses calls, answers speech, hang-up and transfer with `UNSUPPORTED`, and reports `needs_config` naming the missing one (its `/health` answers `503`).
- **Each network sense reports its health on loopback.** `sense-ahp`, `sense-teams`, `sense-imessage`, `sense-mail` and `sense-a2a` answer `GET /health` with whether they are linked to the daemon and counts such as failed sends and refused requests, never a secret. All but `sense-imessage` refuse a request from another machine or through a proxy with `403`. `ouro-v2 doctor` reads each enabled one at the address `agent.json` names for it (see [the scorecard](#self-healing-scorecard-ouro-v2-doctor)).

When a sense is started with the daemon's token or socket path, it finds the bundle's `state/` folder from that path; `--state-dir` sets it explicitly.

## GitHub Copilot App (AHP 1.0) & ACP

`sense-ahp` serves the GitHub Copilot app over Agent Host Protocol 1.0 on a loopback address (`--listen 127.0.0.1:<port>`). Each app chat is an Ouroboros conversation: replies stream in, approvals arrive as tool-call confirmation cards (`chat/toolCallStart` and `chat/toolCallReady`, answered by `chat/toolCallConfirmed`), and stopping a turn in the app barges in. A steering message reaches the running turn before its next model step and stays pending in the app until the host takes it. Files attached inline to a prompt are staged for the host and reach the model as attachments. It refuses non-loopback addresses because TLS is not implemented. `ouro-v2 acp-serve` serves the same agent to ACP editors on stdio, each session working in the folder its client opened. Setup, health checks and limits are in [`docs/copilot-app-integration.md`](../copilot-app-integration.md).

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

`ouro-v2 doctor --bundle <path>` answers one question: is this agent working for the people who talk to it? It prints one line per area, green or red, and each red line says what is broken, the fix, and who makes it (`agent-runnable`, `human-required` or `human-choice`). It exits `0` when every line is green and `3` when one is red:

```text
ouroboros: 1 red
  a2a     green  connected; last message 3 min ago, last reply 3 min ago
  teams   red    the latest message came in 16 min ago and has no reply; its turn is still running. Fix (agent-runnable): ...
  lanes   green  outward github-copilot/claude-opus-5.5, inner github-copilot/claude-opus-5.5
  work    green  nothing stuck
  bundle  green  loads cleanly
```

`--json` carries the same `lines`, the per-sense verdicts under `senses`, every finding under `diagnostics`, and the checks behind them (`bundle_loads`, `outward_lane_complete`, `inner_lane_complete`, `no_blocking_diagnostics`, `plugins_and_skills_valid`, `hooks_load`, `senses_answering`, `runtime_self_healing`, and `imessage_sense_health` when iMessage is on). On macOS, when launchd runs the agent, `launchd_job` fails if the plist on disk would start something else at the next login or reboot (`launchd_plist_drift`), or if the job sits under v1's `bot.ouro.daemon` label instead of its own `bot.ouro.v2.<agent>` (`launchd_shared_label`).

- **The fleet.** `ouro-v2 doctor --all` checks every agent listed in `~/.ouro-cli/fleet.json` (`{"agents": [{"agent": "slugger"}, {"agent": "ouroboros", "ssh": "aris-mac-mini"}, {"agent": "butler", "ssh": "sanctuary", "engine": "v1"}]}`) and prints one line per agent per area. An agent with `ssh` runs its own machine's doctor (`ouro_v2`, default `~/.local/bin/ouro-v2`; `bundle`, default `~/AgentBundles/<agent>.ouro` there) over `ssh -o BatchMode=yes`; one on v1 gets one red line saying its senses aren't checked. `doctor --agent <name>` reaches a listed agent on another machine the same way. `doctor --all --tell <agent>` is the scheduled form: it sends that agent (a v2 agent on this machine) each line that turned red, once per streak, and a note when it clears, as a turn in its `mcp:local:doctor` conversation. A line's identity is its agent, its area and its words without their numbers, so "12 min ago" becoming "27 min ago" is not news. What was told lives in `~/.ouro-cli/doctor-told.json` and is recorded only after the send succeeds, so a failed send is tried again on the next run. `fleet.json` may also list `infra`, the services the agents depend on, checked in the same run as one `infra` row each: `{"name", "url"}` must answer 200 (three tries, 5 s apart), `{"name", "github_run": "owner/repo/workflow.yml"}` needs the newest completed run on `main` to have succeeded (read with `gh`), and `{"name", "dir", "newest": "prefix-*.ext", "max_hours"}` needs the newest matching file to be non-empty and fresh (default 26 h). Each entry's `fix` is what its red line says to do. The headline counts them apart: "2 of 3 agents red, infra green".
- **Senses.** Every enabled sense except the in-process `cli` gets one verdict, from the running daemon (`GET /v1/senses`) and `state/ouro.db`, in this order: no daemon (`daemon_not_running`), the agent or sense paused (`sense_paused`, `human-choice`), the sense not connected (`sense_disconnected`), the sense reporting an error or missing config (`sense_reports_error`; senses push their own problem, such as Teams or mail sends failing twice in a row, with each heartbeat), replies sent with no delivery receipt after 5 minutes (`sense_sends_unconfirmed`; for voice only until 4 hours, when any call is over and the line says it ended first), and for chat senses (`teams`, `imessage`, `bluebubbles`, `telegram`) a message over 10 minutes old with no reply after it (`sense_message_unanswered`, which names the state of its turn). Reactions and approval answers are not messages that need a reply.
- **Lanes.** Each lane's provider and model, and each provider's live `/models` (skipped when unreachable): a model the provider does not offer is `model_not_offered`.
- **Runtime self-healing** reads `state/ouro.db` through a read-only connection and warns about sense turns unfinished for over 15 minutes (`turn_stuck`), outbound sends with no receipt after 5 minutes (`outbound_send_unresolved`), habits whose last 3 runs all failed (`habit_failing_repeatedly`) and state it cannot read (`runtime_state_unreadable`). The JSON block `self_healing` (schema `ouro.self_healing.v1`) holds numbers and finding codes only, never message or error text, and `ouro-v2 status --json` carries it too.
- **`--probe`** also tries each thing live, messaging no person. Each model in each lane's chain (its own, then each `providerFallback` entry) gets a one-line, 16-token request, one call per distinct model; one that doesn't answer is `lane_model_unanswered`. Each green sense gets `sense.probe`, its own round trip to its service (Teams fetches a fresh bot token, past its cache; a2a fetches its own agent card from its public address, as a peer would, and checks it names its own `did`), and what it proved joins its line; a failure turns the line red (`sense_probe_failed`). A sense with no round trip answers `unsupported` and keeps its line. sense-imessage's round trip also checks that BlueBubbles still posts to its webhook. With `--all`, each machine runs its own probe.
- **The `build` line** says which git commit each running binary was built from: this `ouro-v2`, the daemon (its `/v1/status` or `/v1/health` `engine.commit`) and each connected sense (its heartbeat's `commit`). Every engine binary prints the same with `--version`, from the shared build script `engine/build-commit.rs`. The daemon reads the build record at its launch path without executing a replacement. `doctor` flags off-main or outdated code and says when the available history cannot establish which build is newer. `--probe` compares the running commits with main on GitHub; it flags a binary that is neither on main nor contains the newest v2 release, or predates builds carrying their commit.
- **`--fix`** also repairs senses. A sense that has dropped off the daemon gets its launchd job restarted (the job whose program is `sense-<id>` and whose `--sense-socket` is this bundle's), and doctor waits up to 20 s for it to reconnect. Each connected sense gets `sense.repair`, which puts right its own wiring and says what it found: sense-imessage registers its BlueBubbles webhook again when it is missing. `data.fix.senses` holds a receipt for each one. `--all --fix` runs each agent's own `doctor --fix`, here or over ssh.
- **iMessage** keeps its own probe of `sense-imessage`'s loopback `/health` (`senses.imessage.listen` or `port`, default `127.0.0.1:18790`), for `imessage_webhook_rejected` and `imessage_send_failing`; the scorecard holds it as `imessage_probe`.

- **`ouro-v2 doctor --fix`** makes the bundle-hygiene repairs that are safe without asking: it creates a missing `state/media` or `state/senses` folder, makes those folders and the sense tokens private on Unix (`0700` folders, `0600` tokens, without reading a token), and puts `title` and `status: paused` frontmatter in front of a habit file that has none, so it loads as a habit that does not run until someone turns it on. Every byte already there is kept. `data.fix` lists each repair and every finding left for someone else, and `--fix --dry-run` lists the repairs in `data.fix.planned` and writes nothing. Credentials, token contents and `state/ouro.db` are never read or written.

## Deterministic Verification (`ouro-eval` & `ouro-sim`)

Ouroboros Rust v2 verifies its harness invariants deterministically without live API keys or wall-clock sleeps:

- **`ouro-eval`** (`cargo run --locked -p ouro-eval -- run`) executes **9 behavioral & harness-quality benchmarks**:
  1. `digest_bound_approval_tamper_rejection` — tampered digest, mutated args, low trust, expiry, and single-use nonce replay rejection.
  2. `secret_redaction_all_token_classes` — all 17 token classes + dynamic vault values across text, JSON, and OTLP logs.
  3. `os_sandbox_enforcement` — fail-closed Landlock, Seatbelt, Windows, and container probes + deny-default policies.
  4. `v1_nested_arc_migration_fidelity` — lossless v1 `arc/` import, corrupt JSON quarantine, deterministic snapshot rebuild, rollback, and SMTP/vertical diagnostics.
  5. `unhobbling_cache_and_loop_invariants` — `16,384` default `max_tokens`, unhobbled sub-agent/breaker defaults, sorted tools, clean history, single empty-reply retry.
  6. `prompt_cache_prefix_stability_across_turns` — Breakpoint 1 & sorted tool-catalog digest 100% invariant across multi-turn + tool-use turns while the current user turn's `<turn_context>` tracks date/sense/sender/trust, BP3 advances cleanly, and on the real Anthropic wire format a second turn reuses the first turn's whole history.
  7. `trust_tier_isolation_and_anti_spoofing_matrix` — full `Family`/`Friend`/`Acquaintance`/`Stranger` matrix across PolicyEngine, live `Daemon` tools (`arc_query`, `send_message`, `fetch_url` SSRF guard, `desk_record_write`, `sense_status`), transport/tenant anti-spoofing, and sub-agent trust non-escalation.
  8. `subagent_budget_pacing_and_loop_breaker_resilience` — dynamic bounded-run orientation without BP1 drift, `Repeat`/`PingPong`/`PollNoProgress` breakers, progressing-poll tolerance, and sub-agent repeat-error + timeout termination.
  9. `secret_redaction_adversarial_tool_outputs` — bearer tokens, API keys, vault URLs, and vault-held private keys scrubbed across nested JSON, multi-line `run_turn` tool outputs, `PostToolUse` hook mutations, friction reports, `arc_query`, `desk_search`, and OTLP telemetry.
- **Wave-3 regression suite** (`cargo test --locked -p ouro-eval --test wave3_excellence`) drives the daemon end to end with scripted models, no network and no sleeps, in about a third of a second: parallel read-only calls returned in call order with a write running alone, byte-identical system and tools across turns, steering before the next step and a clean cancel, a sub-agent collected in a later turn, and the file, grep and shell-output tools through the daemon.
- **`ouro-sim`** (`cargo run --locked -p ouro-sim -- --seeds 16`, or `OURO_SIM_SEEDS=400` in CI on `main`) runs **9 deterministic seeded fault-injection scenarios** with exact single-seed replay commands (`OURO_SIM_SEED=<seed> cargo test -p ouro-sim -- --nocapture`):
  1. `sqlite_wal_crash_recovery` — mid-write transaction aborts, WAL reopen, corrupt snapshot quarantine, second-machine rebuild, v1 rollback.
  2. `side_effect_crash_reconcile` — crash between `attempted` mark and receipt across idempotent, non-idempotent (`outbound_unknown`), and reconcilable targets.
  3. `provider_outage_pause_trim` — 100% HTTP 429 outage, zero-LLM `/pause`, and trimming an overflowing session with no provider call and no summary.
  4. `notice_storm_dedup_backoff` — 50 identical rapid alerts + 1,000-notice storm dedup, persistent exponential backoff across restarts, and channel rate limits.
  5. `trust_ceiling_adversarial_spoofing` — forged handshakes, trust claim spoofing, cross-transport/tenant spoofing, and rogue `action_result` injection.
  6. `concurrent_turns_subagent_budgets` — per-conversation FIFO serialization vs cross-conversation concurrency, sub-agent step/token/depth/tool budgets, and verify-before-relay gating.
  7. `approval_crash_restart_replay` — crash-restart mid-turn with SQLite-persisted digest-bound approval, post-restart duplicate inbound webhook replay burst (0 duplicate outbound sends), tamper/low-trust rejection, exact single-use resumption.
  8. `provider_failover_multi_lane` — HTTP 429/503 cascading failover, mid-stream 503 continuation, strict `outward`/`inner` lane isolation under total outward outage, and post-cooldown primary recovery.
  9. `sense_disconnect_reconnect_queue` — mid-queue sense disconnect during active ordered conversation, reconnect recovery without lost or duplicated messages, and strict FIFO ordering across pre-disconnect and post-reconnect bursts.

## Lived-in Release Gate

Unit tests prove the parts; the lived-in gate proves what a person on the other end would see. [`engine/tools/lived-in/run_lived_in.py`](../../engine/tools/lived-in/run_lived_in.py) runs the compiled `ouro-v2`, `sense-imessage`, `sense-ahp` and `sense-a2a` through a synthetic week against a fake BlueBubbles server, a fake model and a synthetic MCP server, in a throwaway bundle with invented data. Its 22 scenarios (A–Y, without N, Q and V) cover a stalled edit, a restart with a redelivered webhook, an inline reply, a photo, a proactive text and reminder, habits, a second sense dropping mid-reply, a screenshot, a cache-stable prompt, the doctor's scorecard while work is in flight, psyche and hook edits while the agent runs, Markdown and tapbacks, a rate limit and a dropped stream, an MCP server crash, `doctor --fix` on a restored bundle, the owner's session and promise commands, a backup taken mid-turn, and `sense-a2a`'s health.

```bash
cargo build --manifest-path engine/Cargo.toml --bin ouro-v2 --bin sense-imessage --bin sense-ahp --bin sense-a2a
python3 engine/tools/lived-in/run_lived_in.py               # strict: exit 1 on any failure
python3 engine/tools/lived-in/run_lived_in.py --mode audit  # always exit 0, scorecard only
```

Exit `2` means the harness itself could not run. A release must pass the strict gate on its `aarch64-apple-darwin` and `x86_64-unknown-linux-gnu` binaries before they are packaged (`rust-v2-release.yml`), and the `lived-in` job in `rust-v2-sim.yml` runs it for every pull request that touches `engine/`, in the merge queue and on `main`. Scenarios and the scorecard format are in the [gate's README](../../engine/tools/lived-in/README.md).
