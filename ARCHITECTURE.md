# Architecture

This document describes the runtime architecture of Ouroboros across the **TypeScript v1 runtime (`src/`)** and the **clean-sheet Rust v2 engine (`engine/`)** currently coexisting on `main`.

## Anatomy

An Ouroboros agent is built like a creature, and the code is laid out the same way, so a part's name says its job. Senses in, mind between, hands out.

| Organ | Its one job | v2 (`engine/`) | v1 (`src/`) |
|---|---|---|---|
| **senses** | What comes in: messages, calls, mail, events | `ouro-sense-sdk`, `ouro-sense-host`, `ouro-chat-sense`, `ouro-voice-sense`, `engine/senses/*`; in-process event sources that wake no one by themselves in `ouro-daemon/src/senses/` | `senses/` |
| **mind** | Thinking: the prompt, the context, the turn | `ouro-mind`, `ouro-providers`, the turn loop in `ouro-core` | `mind/` (prompt, context); the turn loop and providers are in `heart/` |
| **psyche** | Who the agent is | the bundle's `psyche/`, assembled by `ouro-mind` | the bundle's `psyche/` |
| **arc** | What it remembers and what it owes | `ouro-arc` | `arc/` |
| **hands** | Everything it does to the world: tools, skills, shell, files, web, sends | `ouro-hands`; the MCP client in `ouro-mcp`; `ouro-daemon/src/hands/` for tools that need the running daemon (the daemon's toolset, sub-agents, memory, sends) | `repertoire/` |
| **heart** | The beat, and only the beat: habits, reminders, scheduling, upkeep | `ouro-daemon/src/heart/`: the scheduler, the schedule tools, the promise sweep and upkeep | `heart/habits/` |
| **nerves** | Pain and signal, felt early: friction reports, errors, sense health checks, usage counts | `ouro-daemon/src/nerves/`; flight events in `ouro-arc` | `nerves/` |
| **reflexes** | Checks that catch a problem before the mind has to think | While running: `LoopBreaker` (`ouro-core`), the policy and approval gate, the non-LLM `/pause` (`ouro-sense-host`). Before merge: `ouro-sim`, `ouro-eval`, `engine/tools/check-dag.py`, the `provider-contract.yml` and `trust-canary` canaries | the nerves audit, `npm test` |
| **proprioception** | Its sense of its own body: which of its sessions are running and who is waiting | `ouro-daemon/src/proprioception/`: the now board every turn carries (its records in `ouro-arc` and `ouro-mind` `now.rs`), steering, which hands one session's guidance to another, and `inner`, the heartbeat's sense of what is waiting, failing or due | — |

`ouro-daemon` is what is left once the organs are named: it opens a bundle, joins the organs, keeps credentials and serves the doors (the Control API, and MCP and ACP through `ouro-mcp`). `ouro-cli` is the `ouro-v2` command. `ouro-vault` reads and writes the agent's own vault for the daemon, the command and the a2a sense. `ouro-core` and `ouro-sandbox` are the bones every organ stands on: message types, the turn loop, policy and the sandbox. v1's `heart/` also holds its turn loop, providers, daemon, MCP server and terminal UI; v2 keeps the heart to the beat.

The names describe; they never gate. `check-dag.py` checks which crate may depend on which, never an organ's name.

## Two-Engine Transition (v1 TypeScript → v2 Rust)

| Aspect | v1 TypeScript (`src/`, `@ouro.bot/cli`) | v2 Rust (`engine/`, `ouro-v2`) |
|---|---|---|
| **Distribution** | npm (`npx ouro.bot@latest`, Node >= 22.12) | GitHub releases (`v2-*` cross-platform binaries, `SHA256SUMS.txt`, SLSA provenance) and a distroless container |
| **Continuity store** | File-backed JSON under `arc/` | Bundled SQLite WAL (`state/ouro.db`) with CAS generations + deterministic git-synced `arc/` snapshots + reversible v1 import |
| **Senses** | In-repo adapters under `src/senses/` | Isolated out-of-process plugins (`engine/senses/*`) speaking **Sense Protocol v1** (`sense-ahp`, `sense-teams`, `sense-imessage`, `sense-telegram`, `sense-mail`, `sense-voice`, `sense-a2a`) |
| **Protocols & extensions** | Stdio MCP bridge + bundled skills | MCP `2025-11-25` (stdio + Streamable HTTP + App Views + OAuth 2.1), ACP (`acp-serve`), pinned Agent Plugins 1.0 (`plugins/`), native OS sandboxing (`ouro-sandbox`), in-process sub-agents |
| **Human surfaces** | Terminal CLI | Thin Ouro AX CLI (`ouro-v2`) + native Ouro HX companions ([macOS SwiftUI](engine/apps/apple/README.md) & [Windows WinUI 3](engine/apps/windows/README.md)) over loopback Control API |
| **v2 Simplifications** | — | Single-source Ouro AX CLI + native Ouro HX apps, native AHP `1.0.0` (`sense-ahp`), hosted encrypted mail (`sense-mail`, no local cleartext listener), and extracted product verticals (`plugins/`) |

[What state each engine is in, and which to pick](README.md#two-engines-one-bundle-format). For the full Rust v2 design and crate dependency graph, see [`engine/README.md`](engine/README.md) and [`docs/rfc/0001-ouroboros-v2-rust-engine.md`](docs/rfc/0001-ouroboros-v2-rust-engine.md). For step-by-step migration with lossless rollback, see [`docs/migrations/v1-to-v2-cutover.md`](docs/migrations/v1-to-v2-cutover.md).

The sections below document the v1 runtime in `@ouro.bot/cli` and the bundle/policy contracts preserved across both engines.

## Core Runtime Model

The harness is daemon-centered.

- `npx ouro.bot@latest` is the supported bootstrap entrypoint.
- `ouro` is the installed launcher used after bootstrap.
- `ouro up` starts the daemon from the installed production version, repairs stale wrapper state, installs workflow helpers, and replaces the daemon if needed.
- `ouro dev` starts the daemon from a local repo build (for development — skips update checker, always force-restarts).
- The daemon discovers bundles from `~/AgentBundles/*.ouro`.
- Enabled bundles become managed runtime participants.

The important design goal is one coherent runtime truth:

- launcher truth
- daemon truth
- bundle truth
- sense truth

## Runtime Topology

1. Human enters through `npx ouro.bot@latest` or `ouro`.
2. CLI setup verifies launcher, bundle registration, and helper installs.
3. `ouro up` starts the daemon from the installed version; `ouro dev` starts from a local repo build.
4. Daemon discovers bundles under `~/AgentBundles`.
5. Daemon reports:
   - discovered agents
   - senses
   - workers
   - runtime version
   - last updated time
6. Agent work arrives through:
   - `ouro chat`
   - `ouro msg`
   - `ouro poke`
   - daemon-managed senses like Teams, BlueBubbles, Mail, and Voice
   - MCP bridge (dev tools like Claude Code and Codex)
   - lifecycle hooks (SessionStart, Stop, PostToolUse)

## External State Layout

### Agent bundles

`~/AgentBundles/<agent>.ouro/`

Bundle contents are enforced by `src/mind/bundle-manifest.ts`.

Canonical paths:

- `agent.json`
- `bundle-meta.json`
- `psyche/SOUL.md`
- `psyche/IDENTITY.md`
- `psyche/LORE.md`
- `psyche/TACIT.md` — private notes: ouro-v2 shows a guest (anyone below family) the other four psyche files and never this one
- `psyche/ASPIRATIONS.md`
- `cares.md` — what the agent cares about, its own to write; ouro-v2 shows it on the heartbeats that are the agent's own
- `desk/_record/diary/` — durable facts and conclusions the agent chose to keep
- `desk/_record/notes/` — canonical markdown reference notes
- `habits/` — autonomous rhythms: heartbeat, reflections, check-ins (extracted from `tasks/habits/`)
- `friends/`
- `state/`
- `tasks/` — one-shots and ongoing work (habits no longer live here)
- `skills/`
- `senses/`
- `senses/teams/`

### Credentials

Each agent has one Bitwarden/Vaultwarden credential vault. Raw provider,
sense, integration, travel, and tool credentials stay in that vault. Bundle
files carry non-secret configuration, state, and vault coordinates only.

Vault unlock material is machine-local cache, not a second credential source.

### Machine-scoped runtime/test spillover

`~/.ouro-cli/...`

This is for machine-level artifacts, not bundle-owned identity.

## Bundle Truth

`agent.json` is the runtime-facing contract for:

- phrases
- context settings
- sense enablement
- vault coordinates
- provider/model lane selection

Provider/model selection is part of `agent.json`: `outward` powers CLI and human-facing senses, while `inner` powers private agent-facing model calls. The `inner` lane is a provider/model lane, not the private-runtime system name. Provider/model selection belongs to `agent.json` lanes; `privateRuntime` cannot select providers or models. There is no second local provider-selection file.

`bundle-meta.json` tracks the runtime version that last touched the bundle and supports version-aware behavior on startup.

## Human CLI Surfaces

Human-facing CLI commands share one terminal surface family instead of each command printing its own transcript.

- `src/heart/daemon/terminal-ui.ts` owns the shared Ouro masthead, board layout, wrapping, and action rendering.
- `src/heart/daemon/human-readiness.ts` owns the canonical human-readable readiness snapshot and recommended next actions.
- `src/heart/daemon/human-command-screens.ts` owns shared boards for the home deck, agent picker, and readiness screens.
- `ouro`, `ouro up`, `ouro connect`, `ouro auth verify`, `ouro repair`, `ouro help`, `ouro whoami`, and the `ouro hatch` welcome shell should read like one CLI family in a TTY.
- Non-TTY and automation paths should stay compact and deterministic.
- Long-running human flows keep visible progress on screen; replacing a daemon stays unresolved until the new background service is actually answering.

## Senses

Current v1 senses (`SenseName` in `src/heart/identity.ts`):

- `cli`
- `teams`
- `bluebubbles`
- `mail`
- `voice`

(In Rust v2, all seven first-party senses run as isolated Sense Protocol v1 plugins under `engine/senses/`: `sense-ahp` for native AHP `1.0.0`, `sense-teams`, `sense-imessage`, `sense-telegram`, `sense-mail`, `sense-voice`, and `sense-a2a`.)

Sense status model:

- `interactive`
- `disabled`
- `needs_config`
- `not_attached`
- `ready`
- `running`
- `error`

The daemon manages daemon-hosted senses (teams, bluebubbles, mail, voice) and reports them in `ouro status`. CLI remains `interactive` rather than daemon-hosted. Voice is local-machine attached today: transcript sessions are normal `voice` channel sessions, ElevenLabs TTS credentials are portable runtime config for the legacy cascade path, and Whisper.cpp paths are machine runtime config. Native Realtime phone voice is configured through `voice.openaiRealtimeVoice`; OpenAI SIP is the target phone transport once provisioned, without changing Voice session ownership.

MCP is **not** a sense — it's a bridge for developer tools (Claude Code, Codex). It's described below for completeness but lives at `src/heart/mcp/`, not under `src/senses/`. Tool calls coming through MCP route into the same agent runtime as senses do, but MCP is a transport, not a managed input channel.

### MCP Bridge

The MCP bridge is how agents talk to developer tools like Claude Code and Codex. It works like this:

- `ouro mcp-serve --agent <name>` starts a JSON-RPC 2.0 server on stdin/stdout. The dev tool launches this as a subprocess.
- The MCP server exposes tools (e.g., `send_message`, `ask`, `check_response`, `status`, `search_facts`, `delegate`) that map to daemon commands.
- Conversation-shaped tools (`send_message`, `ask`, `delegate`, `check_guidance`, `request_decision`, `report_progress`, `report_blocker`, `report_complete`) run full agent turns via `runSenseTurn()` — the agent gets their complete system prompt, Desk record, tools, everything. They are not thin read-only proxies; they are real conversation turns.
- Sessions are keyed by the dev tool's session ID (e.g., Claude Code's session ID). This means each Claude Code session gets its own conversation thread with the agent.
- Read-only tools like `status` and `search_facts` work even without the daemon running because they read the filesystem directly. `search_facts` is lookup only; missing hits are not evidence that the agent has no belief or preference. Conversation tools require the daemon.

The `ouro setup --tool <tool> --agent <name>` command handles registration automatically, including lifecycle hooks for an agent on v1. For an agent on ouro-v2, `ouro mcp-serve` and `ouro acp-serve` hand over to `ouro-v2`, which serves its own tools from the agent's running daemon.

### BlueBubbles-specific behavior

BlueBubbles now uses:

- one persisted chat trunk per chat
- current-turn lane metadata for thread awareness
- agent-chosen outbound lane targeting
- typing/read behavior coordinated through the sense transport

Threads are treated as routing/context metadata, not as separate long-lived worlds.

## Subsystems

- `src/arc/`
  Durable continuity state — obligations, cares, episodes, intentions, presence, and attention types. This is the agent's sense of ongoing story: what they owe, what they care about, what happened, and what they intend to do next. Dependency rules: arc/ may import nerves/ (events) and heart/identity (paths) and heart/sync (write tracking); arc/ must not import mind/, senses/, or repertoire/.
- `src/heart/`
  Core engine, provider runtimes, identity/config loading, daemon, bootstrap, and entrypoints. Organized into topic subdirectories:
  - `heart/daemon/` — daemon lifecycle, CLI routing, process management, health, sockets (~37 files)
  - `heart/habits/` — habit parsing, scheduling, and migration
  - `heart/hatch/` — agent creation flow, specialist orchestration, animation
  - `heart/versioning/` — version management, update checking, staged restart, wrapper publishing
  - `heart/auth/` — OAuth/auth flow
  - `heart/mcp/` — MCP server implementation
  - `heart/providers/` — provider runtime adapters
  - `heart/bridges/` — bridge state management
- `src/mind/`
  Prompt assembly, sessions, bundle manifest, Desk record diary, note search, record path migration, embedding providers, phrases, formatting, obligation steering, and friend identity.
- `src/repertoire/`
  Tool registry (split into category modules: tools-files, tools-shell, tools-notes, tools-bridge, tools-session, tools-continuity, tools-flow, tools-surface, tools-config, tools-bluebubbles, tools-teams, tools-github), coding orchestration, task tooling, skills, shared API client, and integration clients (Graph, ADO, GitHub).
- `src/senses/`
  v1 sense adapters: CLI (`senses/cli/`), Teams, BlueBubbles (`senses/bluebubbles/`), Mail (`senses/mail.ts`), Voice (`senses/voice/`), activity transport, trust gating, private-runtime worker logic, and contextual heartbeat.
- `src/nerves/`
  Structured runtime events, log rotation, and deterministic audit coverage.

## Tools

Tool access is channel-aware and trust-aware.

- CLI gets the full local harness surface.
- Trusted one-to-one remote contexts can use the feasible local tool surface.
- Shared or untrusted remote contexts stay more constrained.

The metacognitive tool vocabulary:

- **settle** — deliver a response to a friend (outer sessions)
- **ponder** — "I need to think about this" (takes thought inward, or continues thinking)
- **rest** — "I'm putting this down" (private runtime only, ends the turn)
- **surface** — share a thought outward from private runtime
- **observe** — stay quiet in group chats
- **diary_write** — record something to the Desk record diary for later use
- **search_facts** — search written Desk record facts
- **consult_diary** — inspect recent or matching Desk record diary entries
- **consult_notes** — search canonical Desk record notes

Other important tools include coding session orchestration, bridge management, and BlueBubbles reply-target selection.

### MCP Conversation Channel

The MCP bridge adds bidirectional conversation tools:

- **send_message / ask** — a dev tool sends a message or question and gets a synchronous agent response (full turn with tools, system prompt, diary — everything)
- **check_response** — polls for pending messages from the agent (e.g., after the agent ponders something and later surfaces a thought back)

This creates a natural conversation rhythm between agents and developer tools. The agent is a full participant, not a thin lookup proxy.

## Habits And Rhythms

Habits are the agent's autonomous rhythms — recurring patterns that fire independently.

- Habits live at `~/AgentBundles/<agent>.ouro/habits/` as simple markdown files.
- Each habit has: title, cadence (e.g., `"30m"`, `"1d"`), status (`active`/`paused`), created, and a body (the agent's instructions to themselves).
- The `HabitScheduler` schedules active habits with `launchd` plists on macOS, the daemon's own in-process timers on Linux hosts, and `supercronic` inside Ouro containers.
- When a cron fires, it pokes the daemon with trigger provenance (`launchd`, `cron`, `overdue`, or `poke`), which starts an explicit private habit session for the agent.
- The agent sees their own habit body as the private session prompt, with per-run `state/habit-sessions/<runId>/` paths, permission policy, return routes, and an Arc receipt.
- Runtime timestamps such as `lastRun` live in `state/habits/<habit>.json`; auditable run history lives in `arc/flight-recorder/habit-receipts/`.
- `fs.watch` + CLI notifications provide event-driven discovery (no polling).
- Daemon startup reconciles overdue habits through private-runtime policy; it does not spend merely because a habit is due.
- The policy allows a habit wake only with verified daemon provenance (`habit`, matching `habit-trigger` and `habit-occurrence` refs plus the habit scheduler, `habit.poke` or `habit.probe` source); the occurrence idempotency key keeps a restart from re-running the same overdue occurrence.
- A denied wake reserves nothing: only an executable allow anchors an idempotency key, so a habit whose first attempt was denied runs on a later fire.
- Denied/default private-runtime policy records or queues work with zero provider calls.
- Provider-readiness pings are explicit readiness checks, not private turns.

The heartbeat is just one habit among many — the agent's breathing. But agents can create any rhythm they want.

## Private Runtime

The private runtime is the policy-gated surface for private agent-facing turns:
habits, returns, awaits, and bounded background work.

Starting the private runtime worker is process supervision, not a model turn.
Denied/default private-runtime policy records or queues work with zero provider calls.
Provider-readiness pings are explicit readiness checks, not private turns.

- **ponder**: From any conversation, the agent can bookmark bounded follow-up work in private runtime with the current context. From private runtime, *ponder* schedules another private turn.
- **rest**: When private work is complete, the agent *rests*. The private turn loop stops until the next approved trigger.
- **surface**: From private runtime, the agent can *surface* results or requests outward to friends.
- **settle**: In outer conversations, the agent *settles* on a response (not available in private runtime).
- **observe**: In group chats, the agent can choose to stay quiet.

The private runtime is one private agent-facing surface. Habits are separate explicit private sessions with their own session/pending paths and Arc receipts; they are not folded into one continuous private-runtime stream.

**Cross-session truth:** When activity happens on any other channel (CLI, Teams, BlueBubbles, MCP), the harness records it in durable activity state. Ordinary channel turns do not wake private runtime solely for awareness; the next private agent-facing turn renders the current checkpoint from Arc, pulse, session state, and pending work. The agent sees their whole world without turning every external event into a hidden private loop.

## Desk Record

- **Diary** (`desk/_record/diary/`): The agent's permanent written fact/reflection record. `diary_write` saves entries with embeddings for `search_facts` and direct `consult_diary` lookup.
- **Notes** (`desk/_record/notes/`): Canonical markdown reference notes maintained by the agent and searched with `consult_notes`.

Arc owns live continuity and run receipts. Desk owns active work and the maintained record. Scratch thinking can stay in session context and disappear.

## Daemon Resilience

The daemon is designed to be unkillable under normal conditions and to leave useful evidence when something truly fatal happens.

### Error boundary and circuit breaker

The daemon's `uncaughtException` handler does NOT exit on errors. Instead:

- **EPIPE** is silently ignored (normal when the parent CLI exits and stdio pipes close).
- **Any other uncaught exception** is logged to nerves and written to the tombstone, but the daemon **continues running**.
- **Circuit breaker:** If 10+ uncaught exceptions occur within 60 seconds, the daemon exits — the process is in a bad state and needs a fresh start. launchd KeepAlive (or the next `ouro up`) restarts it.

This means a stray error from an MCP server, a bad JSON parse, or a flaky network call won't kill the daemon. Only a sustained crash loop triggers exit.

### Force-exit timeouts

`daemon.stop()` can hang if a child process or MCP server won't die. All shutdown paths have a 5-second force-exit timeout:

- SIGINT/SIGTERM signal handlers
- Startup failure catch handler
- Circuit breaker exit path

If graceful shutdown doesn't complete in 5 seconds, the process force-exits.

### Self-spawning staged restart

When the update checker finds a new version, `performStagedRestart`:

1. Installs the new version via npm
2. Resolves the new code path
3. Runs update hooks from the new code
4. Gracefully shuts down the old daemon (releases the socket)
5. **Self-spawns the new daemon** as a detached process

The daemon does NOT rely on launchd KeepAlive for restart — it spawns its own replacement. This works whether or not launchd is configured.

### OS supervision (`launchd` on macOS, `systemd` / SysV on Linux)

On macOS, `ouro up` installs a `launchd` LaunchAgent (`bot.ouro.daemon`) with `KeepAlive: true` and `RunAtLoad: true`, providing automatic restart after a crash outside a staged restart and automatic start on login. `ouro dev` explicitly uninstalls the LaunchAgent to prevent the production daemon from fighting the dev daemon, and `ouro up` reinstalls it.

On Linux (including WSL2), run `ouro service install --init systemd` (system unit as root, user unit otherwise) or `ouro service install --init sysv` (BusyBox/SysV respawn script with backoff and a 5-crash circuit breaker). Both restart the daemon only on non-zero exits, so `ouro stop` and `ouro dev` keep the supervised service stopped while `ouro up` starts through it. See [`docs/cross-machine-setup.md#keeping-the-daemon-running-on-linux`](docs/cross-machine-setup.md#keeping-the-daemon-running-on-linux).

### Crash forensics

- **Tombstone:** `~/.ouro-cli/daemon-death.json` records the reason, error, stack trace, PID, uptime, and recent crash timestamps.
- **Health file:** `~/.ouro-cli/daemon-health.json` is updated by a nerves sink with daemon status, mode, PID, and uptime.
- **Pidfile:** `~/.ouro-cli/daemon.pids` tracks all managed PIDs. On startup, the new daemon reads and kills stale PIDs before taking over.

### Process isolation

- **Agent isolation:** Each managed agent runs in its own error boundary. One agent crashing doesn't affect others.
- **MCP server isolation:** MCP servers are managed by `McpManager` with per-server crash handling and automatic restart (up to 5 retries with 1-second backoff). Servers can be added/removed at runtime via `reconcile()` without restarting the daemon. A turn that begins without a server's tools is told so before each step and takes them up once the server is running (`src/heart/turn-tool-servers.ts`).
- **Sense isolation:** Each sense (Teams, BlueBubbles, etc.) runs as a separate child process with its own crash recovery.
- **Cooldown recovery:** When a managed process crashes, the process manager schedules a cooldown recovery rather than immediately restarting.

### Log rotation

Runtime logs use an NDJSON file sink with automatic rotation. When a log file exceeds the size threshold (~50MB), it's rotated so logs don't grow unbounded.

## Scheduling And Messaging

- Task markdown supports `scheduledAt` and `cadence` for one-shot timed events.
- The daemon task scheduler reconciles those into OS jobs that call `ouro poke`.
- Habits have their own scheduler (see above) — they don't go through the task system.
- `ouro msg` routes messages through the daemon and falls back to pending delivery when needed.

## Dev Mode

`ouro dev` is the development counterpart to `ouro up`. It's designed for working on the harness itself.

- **Auto-build:** `ouro dev` always runs `npm run build` before starting the daemon, so `dist/` matches your current source.
- **Path persistence:** The repo path is saved to `~/.ouro-cli/dev-config.json`. Next time you run `ouro dev` from anywhere, it remembers where your repo is. If you run from inside the repo, it detects the CWD automatically.
- **Launchd management:** Before starting the dev daemon, `ouro dev` disables the launchd auto-restart agent for the installed production daemon. This prevents the installed version from respawning while you're running dev code. `ouro up` restores production mode and cleans up `dev-config.json`.
- **Force-restart:** Dev mode always kills any existing daemon and starts fresh. You rebuilt — you want this code running.
- **Wrapper dispatch:** The `ouro` launcher checks for `dev-config.json`. If it exists, commands are dispatched to the dev repo's entry point instead of the installed version. `ouro up` deletes `dev-config.json` to return to normal dispatch.

## Hooks

Lifecycle hooks give agents passive awareness of activity in developer tools.

- `ouro setup --tool <tool> --agent <name>` registers hooks alongside the MCP server.
- Three hook events are supported: **SessionStart**, **Stop**, and **PostToolUse**.
- Hooks fire via `ouro hook <event> --agent <name>`, which forwards the event to the daemon over the Unix socket.
- Hooks are designed to never block the dev tool — they always exit 0, even if the daemon is unavailable.
- PostToolUse hooks fire on Bash, Edit, and Write tool calls, giving the agent awareness of file changes happening in their codebase.
- The daemon records hook events so private agent-facing turns can include them in the next checkpoint without forcing a private-runtime wake.

## Harness-Level Skills

Skills are markdown files that extend an agent's capabilities. They live in two places:

- **Agent skills:** `~/AgentBundles/<agent>.ouro/skills/` — specific to one agent.
- **Harness skills:** `skills/` at the repo root — shipped with every installation, available to all agents.

When resolving skills, agent-level skills take priority. Harness skills are fallbacks. This means an agent can override a harness skill by placing their own version in their bundle. The skill loader deduplicates by name.

## Version And Update Model

- Package version comes from `package.json`.
- Runtime metadata exposes `version` and `lastUpdated`.
- `ouro up` replaces stale daemons rather than preserving split-brain launcher/runtime behavior. `ouro dev` always force-restarts.
- Dev mode suppresses the npm update checker. Production mode checks every 30 minutes.
- Update hooks run against bundles using `bundle-meta.json`.
- The bootstrap wrapper and installed launcher are designed to converge on the same runtime channel.

## Serpent Guide

`SerpentGuide.ouro/` is shipped with the package and used by `ouro hatch`.

The serpent guide:

- interviews the human
- helps define the new agent
- scaffolds a canonical bundle with `humanFacing` and `agentFacing` provider configs
- creates the hatchling's vault, stores selected provider credentials there,
  and prints the generated unlock secret once for the human to save
- hands the new agent off into the normal bundle/runtime model

## Repository Layout

Top-level repo layout:

- `engine/` — the Rust v2 multi-crate workspace (23 crates: 16 core/SDK/CLI/verification crates + 7 isolated senses, plus native Apple/Windows Ouro HX companions in `engine/apps/` and `Dockerfile.v2`)
- `plugins/` — pinned Agent Plugins 1.0 catalog (`marketplace.json`, `ouroboros-agent`, and extracted vertical packages)
- `src/` — the v1 TypeScript harness code (`arc`, `heart`, `mind`, `repertoire`, `senses`, `nerves`; see [Anatomy](#anatomy))
- `actions/` — Ouro Actions single-source door declarations and generated manifests
- `SerpentGuide.ouro/` & `RepairGuide.ouro/` — packaged specialist bundles for `ouro hatch` and repair flows
- `skills/` — harness-level skills shipped with the repo
- `docs/` — shared repo documentation (start at [`docs/README.md`](docs/README.md))
- `scripts/teams-sense/` — operator scripts for the Teams deployment path
- `packages/ouro.bot/` — `npx` bootstrap wrapper package for v1

Task docs are intentionally not part of this repo’s long-lived architecture. They live with the owning agent bundle.

## Quality Gates

- v1 TypeScript: `npm test`, `npx tsc --noEmit`, `npm run test:coverage`, `npm run release:preflight`
- v2 Rust: `python3 engine/tools/check-dag.py`, `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`, `cargo test -p ouro-sim --locked`, `node scripts/validate-v2-plugins.mjs`

Production v1 TypeScript runtime logging must go through `emitNervesEvent()`, and nerves audit rules enforce structural coverage over those events.
