<!-- ourostack:brand:start -->
<p align="center">
  <a href="https://github.com/ourostack"><img src="https://raw.githubusercontent.com/ourostack/.github/main/brand/headers/ouroboros.webp" alt="Ouro outside its round-doored home in a flowering hillside, with letters and speech bubbles floating out of the windows and a telephone and mailbox by the door" width="100%"></a>
</p>
<!-- ourostack:brand:end -->

# Ouroboros

**A personal and coding agent harness with durable memory, co-equal pluggable senses, native OS sandboxing, and a clean-sheet Rust v2 engine.**

[ouroboros.bot](https://ouroboros.bot/) · [Rust v2 Architecture & Matrix](docs/architecture/rust-v2-architecture.md) · [Unhobbling Audit](docs/architecture/unhobbling-audit.md) · [Rust v2 Engine (`engine/`)](engine/README.md) · [RFC 0001](docs/rfc/0001-ouroboros-v2-rust-engine.md) · [v1 → v2 Cutover](docs/migrations/v1-to-v2-cutover.md) · [Plugins (`plugins/`)](plugins/README.md) · [Docs Index](docs/README.md) · [`@ouro.bot/cli` on npm](https://www.npmjs.com/package/@ouro.bot/cli)

```sh
# 1. Install / build Rust v2 (`ouro-v2`, single static-SQLite binary)
(cd engine && cargo build --release --locked --bin ouro-v2)

# 2. Store a provider credential, verify the bundle, and run
./engine/target/release/ouro-v2 auth --bundle ~/AgentBundles/<agent>.ouro --provider anthropic
./engine/target/release/ouro-v2 doctor --bundle ~/AgentBundles/<agent>.ouro --json
./engine/target/release/ouro-v2 up --bundle ~/AgentBundles/<agent>.ouro --json
./engine/target/release/ouro-v2 run-turn --bundle ~/AgentBundles/<agent>.ouro --message "status check" --json

# Or install the shipping TypeScript v1 alpha (Node 22+)
npx ouro.bot@latest up
```

## Install, Configure & Run Rust v2 (`ouro-v2`)

### 1. Install

- **Build from source** (uses the repo-pinned Rust toolchain in `engine/rust-toolchain.toml`):
  ```bash
  cd engine && cargo build --release --locked --bin ouro-v2
  # Binary: engine/target/release/ouro-v2 (stripped ~8.9 MB, static SQLite)
  ```
- **Prebuilt binaries:** Download a `v2-*` GitHub prerelease archive (macOS `arm64`/`x86_64`, Linux `x86_64`/`aarch64`, Windows `x86_64`) with `SHA256SUMS.txt` and SLSA provenance.
- **Distroless OCI container** (13.4 MB, non-root, zero exposed ports):
  ```bash
  docker build -f engine/Dockerfile.v2 -t ouro-v2:local engine
  docker run --rm ouro-v2:local help --json
  ```

### 2. Configure (`~/AgentBundles/<agent>.ouro/agent.json`)

Every agent lives in a portable `.ouro` bundle (`agent.json`, `psyche/`, `arc/`, `desk/`, `habits/`, `friends/`, `skills/`). Configure provider lanes (`outward` for human-facing senses, `inner` for agent-facing turns), optional `effort`/`thinking`/`maxTokens`, and external `mcpServers` with vault secret injection (`vault:<item>/<field>` required, `vault?:<item>/<field>` optional):

```json
{
  "name": "atlas",
  "outward": { "provider": "anthropic", "model": "claude-sonnet-4-6", "effort": "high" },
  "inner": { "provider": "anthropic", "model": "claude-sonnet-4-6", "effort": "medium" },
  "senses": { "cli": { "enabled": true }, "ahp": { "enabled": true } },
  "mcpServers": {
    "playwright": {
      "command": "npx",
      "args": ["@playwright/mcp@latest"],
      "env": { "OPTIONAL_PROXY": "vault?:services/playwright/proxy" }
    }
  }
}
```

### 3. Run & Operate

```bash
ouro-v2 auth --bundle ~/AgentBundles/<agent>.ouro --provider anthropic --check --json
ouro-v2 doctor --bundle ~/AgentBundles/<agent>.ouro --json
ouro-v2 migrate-arc --bundle ~/AgentBundles/<agent>.ouro --export --json
ouro-v2 up --bundle ~/AgentBundles/<agent>.ouro --json
ouro-v2 status --bundle ~/AgentBundles/<agent>.ouro --json
ouro-v2 run-turn --bundle ~/AgentBundles/<agent>.ouro --message "summarize open obligations" --json
ouro-v2 senses --bundle ~/AgentBundles/<agent>.ouro --pause --json
ouro-v2 approvals --bundle ~/AgentBundles/<agent>.ouro --json
ouro-v2 db compact --bundle ~/AgentBundles/<agent>.ouro --retain-days 30 --json
ouro-v2 mcp-serve --agent <agent>                                   # MCP 2025-11-25 (stdio or --http)
ouro-v2 acp-serve --bundle ~/AgentBundles/<agent>.ouro              # ACP server for IDEs
ouro-v2 down --bundle ~/AgentBundles/<agent>.ouro --json
```

For offline smoke tests without API keys, pass `--synthetic` to `up`, `run-turn`, `mcp-serve`, or `acp-serve`. To migrate an existing v1 `.ouro` bundle with lossless rollback, see [`docs/migrations/v1-to-v2-cutover.md`](docs/migrations/v1-to-v2-cutover.md).

## Two Engines on `main`: Honest Transition Status

Ouroboros is transitioning from its shipping TypeScript runtime (`src/`) to a clean-sheet, 22-crate Rust v2 engine (`engine/`, binary `ouro-v2`). Both coexist on `main` and share the same portable `.ouro` agent bundle format (`~/AgentBundles/<agent>.ouro/`):

| Track | Where it lives | How to run it | Status |
|---|---|---|---|
| **v2 (Rust Engine)** | `engine/`, `plugins/` | `ouro-v2` from source, `v2-*` GitHub prereleases (macOS `arm64`/`x86_64`, Linux `x86_64`/`aarch64`, Windows `x86_64`), or `engine/Dockerfile.v2` | **Preview on `main`** — feature-complete 22-crate workspace, native Apple & Windows companions, reversible `.ouro` cutover via [`docs/migrations/v1-to-v2-cutover.md`](docs/migrations/v1-to-v2-cutover.md) |
| **v1 (TypeScript)** | `src/`, `packages/ouro.bot/` | `npx ouro.bot@latest up` (`@ouro.bot/cli`, Node >= 22, macOS / Linux / WSL2) | **Shipping alpha** — day-to-day npm release; survival fixes only during transition |

## What Makes Ouroboros Different

See [`docs/architecture/rust-v2-architecture.md`](docs/architecture/rust-v2-architecture.md) for the full personal-agent & coding-harness capability matrix comparing Ouroboros Rust v2 against OpenClaw, GHCP, and Pi.

- **Durable memory & continuity (`ouro-arc`).** Agents live in portable `.ouro` bundles backed in v2 by a statically bundled SQLite WAL store (`state/ouro.db`) with generation-checked CAS records, deterministic git-synced `arc/` snapshots, SQLite-synced YAML-frontmatter `habits/*.md`, read-only `arc_query` + `ouro-v2 db compact`, a maintained Desk record (`desk/_record/` + deduplicated `desk/_friction/`), mandatory `beforeTrim` memory flushes before summarizing compaction (with mechanical non-LLM outage fallback so history never wipes to `[]`), and lossless v1 `arc/` import with rollback.
- **Co-equal pluggable senses (Sense Protocol v1).** Every channel runs out-of-process behind one authenticated protocol and inherits the same unified turn loop, per-conversation FIFO locks, durable inbound/turn/side-effect journals, deterministic outbound notice router with non-LLM `/pause`, digest-bound approvals, and host-owned 4-tier trust ceilings (`Family` / `Friend` / `Acquaintance` / `Stranger`):
  - **AHP `1.0.0`** (`sense-ahp`) — native loopback WebSocket peer & task sessions for AHP clients
  - **Teams** (`sense-teams`) — Bot Framework RS256 JWT + tenant verification, Adaptive Cards, streaming edits
  - **iMessage** (`sense-imessage`) — BlueBubbles single trunk + lane metadata, reactions, typing keepalives
  - **Telegram** (`sense-telegram`) — Bot API with tokenized digest-bound inline approval cards
  - **Mail** (`sense-mail`) — hosted `ouro-work-substrate` (`RSA_PKCS1_OAEP_PADDING` + AES-256-GCM, fail-closed auth quarantine) / IMAP / HEY, with zero embedded cleartext SMTP
  - **Voice** (`sense-voice`) — Twilio Media Streams & OpenAI Realtime SIP, calibrated `response.cancel` barge-in, PSTN caller-ID trust ceiling, typed call control (`voice_pass`, `voice_send_dtmf`, `voice_end_call`)
  - **Signed A2A** (`sense-a2a`) — Ed25519 / X25519 `did:key` sealed envelopes, restart-safe replay seen-ledger, OS keychain/vault key custody, and offline `friends-relay` support
- **Unhobbled modern coding-harness parity.**
  - **Prompt cache & unhobbling** ([`docs/architecture/unhobbling-audit.md`](docs/architecture/unhobbling-audit.md)): 3-breakpoint prompt caching (BP1 psyche, BP2 sorted tools, BP3 rolling conversation), uncached `volatile_context`, `16,384` default output tokens clamped per model, model-aware 200k–1M+ context windows, and unified `effort`/adaptive thinking negotiation
  - **MCP `2025-11-25` + App Views + OAuth 2.1** (`ouro-mcp` & `ouro-daemon`): runtime `agent.json` `mcpServers` stdio/HTTP client with `vault:` / `vault?:` secret injection and `mcp__<server>__<tool>` namespacing, plus `ouro-v2 mcp-serve` (`ui://` MCP App Views, PKCE OAuth)
  - **ACP** (`ouro-v2 acp-serve`): Agent Client Protocol server on stdio for IDEs and agent panes
  - **Agent Plugins 1.0 & progressive-disclosure skills** (`plugins/`, `list_skills`/`load_skill`): standalone persona bridge (`plugins/ouroboros-agent/`) and extracted product verticals (`sanctuary-butler`, `rsvp`, `trips`, `commerce`, optional macOS `hackamore-bridge`) cataloged in [`plugins/marketplace.json`](plugins/marketplace.json) with mandatory 40-char commit SHA & `ouro-plugin-tree/1` SHA-256 tree pinning (mutable branch refs rejected), plus embedded `skill-management`
  - **Native OS sandboxing** (`ouro-sandbox`): macOS Seatbelt, Linux Landlock + `seccomp-bpf`, Windows Restricted Token / Job Object / AppContainer + Firewall, optional verified OCI container fallback, SSRF-hardened `fetch_url`, and fail-closed startup capability probes
  - **In-process sub-agents & declarative turn hooks**: `subagent_spawn` / `status` / `cancel` with narrowed capabilities, sandbox inheritance, `24`-step / `160k`-token / `300s` budgets, dynamic per-step bound orientation, `LoopBreaker`, and verify-before-relay provenance, alongside `hooks.json` lifecycle hooks and 17-class + live-vault secret redaction
- **Native Ouro HX companions & Ouro AX CLI.**
  - **Native desktop apps** built on Ouro HX and Composed UI (`ouroboros.companion/1`), connecting only to `ouro-daemon`'s bearer-authenticated loopback Control API (`127.0.0.1`, `/v1/*` + `WS /v1/events`): [macOS SwiftUI (`engine/apps/apple/README.md`)](engine/apps/apple/README.md) and [Windows WinUI 3 (`engine/apps/windows/README.md`)](engine/apps/windows/README.md).
  - **Every door gets a sign, for the agent inside.** Each in-turn tool, CLI command, and MCP tool carries an [Ouro AX](https://ui.ouroboros.bot/ax/) card naming when to use it, its consent class, and concrete error fixes. [CI counts every door](.github/workflows/ax-xray.yml) on every pull request with `--conformance`; the legacy baseline [`ax/census.baseline.json`](ax/census.baseline.json) is empty.
- **Errors go back to the agent, not to you.** When a model request or tool call fails, structured diagnostics return to the agent so it can recover in-turn; only what requires a person (MFA/passkey, payment, irreversible consent, or a real outage) surfaces to you.

## Verified Rust v2 Resource Budgets, Evals & Simulation

Measured on Linux `x86_64` release builds (`engine/`, Rust `1.100.1`, edition `2024`, `unsafe_code = "forbid"`, zero production `unwrap`/`expect`/`panic`, 22 acyclic crates verified by `engine/tools/check-dag.py`):

| Metric | Verified on `main` | RFC 0001 Target / Gate | Verification Command |
|---|---|---|---|
| **Wired idle daemon RSS** (`ouro-daemon` + `ArcStore` + `ouro-sense-host` + 3 connected senses + 1 bundle) | **9.9 MB** | `<= 35 MB` | `cargo run --release --locked -p ouro-eval -- bench` |
| **Cold startup latency (p95)** | **15.5 ms** | `<= 150 ms` daemon / `<= 25 ms` CLI | `ouro-eval bench --iterations 7 --settle-ms 500` |
| **Stripped `ouro-v2` binary** | **8.9 MB** | Single static-SQLite binary | `cargo build --release --locked --bin ouro-v2` |
| **Distroless OCI container** (`engine/Dockerfile.v2`, non-root, zero exposed ports) | **13.4 MB** | Minimal non-root image | `docker build -f engine/Dockerfile.v2 engine` |
| **Behavioral & harness-quality benchmarks (`ouro-eval`)** | **11 evals / 99 assertions** | Cache stability, trust matrix, pacing/loop-breaker, adversarial redaction, multi-tool compaction, sandbox, migration | `cargo run --locked -p ouro-eval -- run` |
| **Deterministic fault injection (`ouro-sim`)** | **9 fault scenarios** (16 seeds on PR / 400 seeds on `main`) | 0 failures, 0 wall-clock sleeps, exact seed replay | `cargo run --locked -p ouro-sim -- --seeds 16` |

See [`engine/README.md`](engine/README.md) for the complete 22-crate architecture, `ouro-v2` CLI reference, and release packaging workflow.

## Shipping v1 Quickstart & Unraid Butler

### 1. Shipping v1 Runtime (`npx ouro.bot@latest`)

Needs Node 22 or later (macOS, Linux, or Windows via WSL2; see [`docs/cross-machine-setup.md`](docs/cross-machine-setup.md)):

```bash
cd ~
npx ouro.bot@latest -v
npx ouro.bot@latest up
source ~/.zshrc   # or open a new terminal, so the new ouro command is on PATH
ouro -v
ouro status
```

`ouro.bot` is the `npx` bootstrap wrapper (`packages/ouro.bot/`): it installs `@ouro.bot/cli` into `~/.ouro-cli/` and wires the day-to-day `ouro` command.

### 2. Ouro Butler on Unraid

Ouro Butler looks after an Unraid 7.2+ server with you over Telegram (alpha). Read [`deploy/unraid/INSTALL.md`](deploy/unraid/INSTALL.md) first, then install from the Unraid web terminal:

```bash
curl -fsSLo /tmp/ouro-butler-install.sh https://github.com/ourostack/ouroboros/releases/latest/download/install.sh
bash /tmp/ouro-butler-install.sh
```

## Daemon Lifecycle & Platform Support

| Platform | Shipping v1 (`ouro`) | Rust v2 preview (`ouro-v2`) | Auto-start, scheduling & supervision |
|---|---|---|---|
| **macOS** | Full support | Preview (`arm64` / `x86_64`, SwiftUI companion) | **v1:** `ouro up` installs a `launchd` LaunchAgent (`bot.ouro.daemon`) for login auto-start and crash restart, schedules habits via `launchd`, and installs an hourly updater (`bot.ouro.updater`). `ouro dev` temporarily disables `launchd` auto-restart while running from a checkout; `ouro up` restores it. **v2:** `ouro-v2 up` detaches by default or runs with `--foreground` under your own `launchd` plist (no built-in `ouro-v2` service installer yet). |
| **Linux** | Full support | Preview (`x86_64` / `aarch64`, `engine/Dockerfile.v2`) | **v1:** Install a supervised service with `ouro service install --init systemd` (system unit as root, user unit otherwise) or `--init sysv` (BusyBox/SysV respawn script with backoff and a 5-crash circuit breaker). Scheduled habits fire from the daemon's in-process timers (or `supercronic` in containers); enable unattended updates with `ouro self-update enable`. `~/.ouro-cli` requires a POSIX filesystem such as ext4. **v2:** `ouro-v2 up` detaches by default or runs with `--foreground` under your own `systemd` unit or container supervisor. |
| **Windows (WSL2)** | Supported | Supported (runs Linux binary in WSL2) | Runs the Linux runtime inside WSL2 (install Node 22+ in WSL2 and keep `~/.ouro-cli` on the WSL Linux filesystem). `ouro setup --tool claude-code` bridges Windows-side Claude Code through `wsl`. Use `ouro service install --init systemd` when systemd is enabled in WSL2 (`/etc/wsl.conf`), or `--init sysv` otherwise. |
| **Windows (native)** | Not supported (use WSL2) | Partial preview (`x86_64`, WinUI 3 companion) | **v1:** Requires WSL2. **v2:** Publishes native `ouro-v2.exe` with `ouro-v2 up` (detached or `--foreground`), loopback HTTP/WS Control API, in-process habit scheduler, and a Windows 11 WinUI 3 companion. Current native Windows gaps in v2: no built-in Windows Service installer yet (supervise `ouro-v2 up --foreground` via Task Scheduler or a service wrapper), `SenseSocketServer` for out-of-process sense plugins is Unix sockets only today, CLI keychain writes require a vault backend or `--credential-file`/`--credential-stdin`, and confined sandbox profiles require the container backend. |

To run the shipping v1 daemon as a supervised Linux background service:

```bash
ouro service install --init systemd   # system unit as root, user unit otherwise (or --init sysv)
ouro up                               # starts the daemon through the installed service
ouro self-update enable               # optional: turn on unattended updates on Linux
```

See [`docs/cross-machine-setup.md#keeping-the-daemon-running-on-linux`](docs/cross-machine-setup.md#keeping-the-daemon-running-on-linux) for small-host memory flags, log rotation, SysV options, and WSL2 setup.

## Repository Shape

- **`engine/`** — Rust v2 multi-crate workspace (22 crates: 15 core/SDK/CLI/verification crates under `engine/crates/`, 7 isolated sense plugins under `engine/senses/`), native Ouro HX companions (`engine/apps/apple/`, `engine/apps/windows/`), `engine/actions/`, `engine/Dockerfile.v2`, and `engine/tools/`. See [`engine/README.md`](engine/README.md).
- **`plugins/`** — Pinned Agent Plugins 1.0 catalog (`plugins/marketplace.json`), `ouroboros-agent`, and extracted vertical packages (`sanctuary-butler`, `rsvp`, `trips`, `commerce`, optional macOS `hackamore-bridge`). See [`plugins/README.md`](plugins/README.md).
- **`src/`** — Shipping TypeScript v1 runtime during transition (`arc/`, `heart/`, `mind/`, `repertoire/`, `senses/`, `nerves/`, and `__tests__/`).
- **`packages/ouro.bot/`** — `npx` bootstrap wrapper package for `@ouro.bot/cli` (v1).
- **`actions/`** — Single-source Ouro Actions door declarations and generated CLI/MCP/in-turn manifests.
- **`SerpentGuide.ouro/` & `RepairGuide.ouro/`** — Packaged specialist bundles for `ouro hatch` and repair flows.
- **`skills/`** — Harness-level fallback skills shipped with the repo; agent-specific skills live inside each bundle at `~/AgentBundles/<agent>.ouro/skills/`.
- **`docs/`** — Shared architecture, contract, operations, and cutover docs. Start at [`docs/README.md`](docs/README.md).

## Bundle Contract (`.ouro`)

Every agent lives outside this repo in a portable bundle at `~/AgentBundles/<agent>.ouro/`:

- `agent.json` — single source of truth for identity, phrase pools, context settings, enabled senses, vault coordinates, `desks` map, and provider lanes (`outward` and `inner`, plus opt-in `providerFallback`; legacy `humanFacing`/`agentFacing` keys remain read-only aliases)
- `bundle-meta.json` — runtime version, engine marker, and idempotent migration receipts
- `psyche/` — `SOUL.md`, `IDENTITY.md`, `LORE.md`, `TACIT.md`, `ASPIRATIONS.md`
- `arc/` — live continuity, obligations, cares, intentions, and resume state (in Rust v2, live queries run against git-ignored SQLite WAL `state/ouro.db` with deterministic byte-stable snapshots exported to `arc/` for git sync)
- `desk/` — the agent's Desk for durable work (`mcp__desk__*`) plus the maintained record under `desk/_record/` (`diary/` and `notes/`); `agent.json`'s `desks` map can mount additional desks (e.g. `{ "personal": "~/desk" }`). `desk.lock.json` pins the Desk release (`npm run desk:update`).
- `habits/` — autonomous rhythms (heartbeat, reflections, check-ins)
- `friends/`, `state/`, `tasks/`, `skills/`, `senses/`

For how the daemon automatically compacts legacy `state/sessions/**/*.archive.ndjson` archives and leftover hosted `state/mailroom/` copies while preserving live session recall (`<session>.json` in v1, `state/ouro.db` and `ouro-v2 db compact` in v2) and log rotation (`ouro logs prune --agent <name>`), see [`docs/state-retention.md`](docs/state-retention.md).

Task docs live inside the owning bundle at `~/AgentBundles/<agent>.ouro/tasks/one-shots/`, not in this repo.

## Credentials, Auth & Runtime Truths

- **Bundle plus vault.** Credentials live in the owning agent's Bitwarden/Vaultwarden vault — the agent's password manager (`providers/<provider>`, `runtime/config`, `runtime/machines/<machine-id>/config`, and freeform vault items). The only Ouro-owned durable credential locations are the bundle and the agent vault. Local unlock material is a machine-local cache, not a credential source of truth. Store unlock material in macOS Keychain, Windows DPAPI / Credential Locker, or Linux Secret Service (plaintext fallback only by explicit human choice).
- **Generic secret primitive.** A freeform `vault item / credential` has a stable item path, hidden secret material, optional public fields, notes, and timestamps/provenance with no assumed use. `ouro connect` handles harness-managed workflows that bind to vault items.
- **No silent lane fallback.** `outward` powers user-facing senses; `inner` is a provider/model lane for private agent-facing turns, not the private-runtime system name, and `privateRuntime` cannot select providers or models. Creating or replacing a vault asks for the unlock secret twice without echoing it (8+ characters with upper, lower, number, and special). Credentials stay in process memory after startup/auth/unlock/refresh and are never queried from the remote vault per model turn.
- **No-hidden-spend private runtime.** Starting the private runtime worker is process supervision, not a model turn. Denied/default private-runtime policy records or queues work with zero provider calls. Provider-readiness pings are explicit readiness checks, not private turns.
- **Bundle sync & voice.** CLI commands that mutate bundle config run bundle sync when `sync.enabled` is true and report a compact `bundle sync:` line. Voice is transcript-first (`state/sessions/<friend>/voice/<key>.json`), supporting Twilio Media Streams, OpenAI Realtime SIP (`voice.twilioConversationEngine=openai-sip`), and local audio under one `voice` sense (see [`docs/voice-architecture.md`](docs/voice-architecture.md)).
- **Explicit sense availability & forensics.** Senses report `interactive`, `disabled`, `not_attached`, `needs_config`, `ready`, `running`, or `error`; daemon crashes write a tombstone to `~/.ouro-cli/daemon-death.json`.

For the full locked credential, provider, and repair-actor contract, see [`docs/auth-and-providers.md`](docs/auth-and-providers.md). For cloning an existing agent onto another machine (bundle plus vault), see [`docs/cross-machine-setup.md`](docs/cross-machine-setup.md).

## Connecting With Dev Tools (MCP & ACP)

- **Rust v2 (MCP `2025-11-25` & ACP):** Use [`plugins/ouroboros-agent/`](plugins/ouroboros-agent/README.md) with `ouro-v2 mcp-serve --agent <name>` (stdio or `--http` Streamable HTTP with `ui://ouro/status` MCP App View) or `ouro-v2 acp-serve --bundle ~/AgentBundles/<name>.ouro` for ACP editors.
- **Shipping v1 (MCP bridge & lifecycle hooks):** Register with Claude Code or Codex in one command:

```bash
ouro setup --tool claude-code --agent <name>
ouro setup --tool codex --agent <name>
ouro mcp doctor --agent <name> --json
```

This registers `ouro mcp-serve --agent <name>` (`send_message`, `ask`, `check_response`, `status`, `search_facts`, `delegate`), installs non-blocking lifecycle hooks (`SessionStart`, `Stop`, `PostToolUse` via `ouro hook <event> --agent <name>`), and runs a bounded canary. See [`skills/configure-dev-tools.md`](skills/configure-dev-tools.md) and [`docs/mcp-repair.md`](docs/mcp-repair.md).

### Reaching an agent from Orca or a script

Orca mail can't reach an Ouro agent. Orca delivers only to its own terminals, Runs, Dispatches and bots, so `orca orchestration send --to <agent>` fails with `terminal_not_found`. The `--from <agent>` on Orca mail an agent sends is only a label, so mail back to that name fails the same way. Send the message through Ouro instead. This runs one turn and prints the agent's reply:

```bash
ouro-v2 run-turn --bundle ~/AgentBundles/<agent>.ouro --session <your-name> --message "<message>"
```

`--session` keeps your conversation apart from other callers', who otherwise share the `cli` session. On v1, `ouro msg --to <agent> --why "<reason>" "<message>"` queues the message and wakes the agent; for an agent that `ouro-v2` serves, `ouro msg` refuses with `runs-on-v2` and prints the `ouro-v2 run-turn` command that reaches it. An Ouro agent that sends Orca mail should end the mail with this command, filled in with its own name, so the recipient can reply.

## Common v1 Commands & Bounded Repairs

```bash
ouro                                                   # interactive home deck (TTY)
ouro up | ouro up --latest | ouro rollback <version>   # daemon lifecycle & version pinning
ouro service install --init <systemd|sysv>             # install supervised Linux service (uninstall removes it)
ouro self-update [enable | disable | status]           # update CLI; enable or disable unattended updates on Linux
ouro dev [--repo-path /path]                           # build & run daemon from local checkout
ouro status | ouro logs | ouro stop | ouro versions
ouro hatch | ouro clone <remote> [--agent <name>]
ouro chat <agent> | ouro msg --to <agent> <message>
ouro auth --agent <name> [--provider <provider>]
ouro auth verify --agent <name> | ouro provider refresh --agent <name>
ouro use --agent <name> --lane <outward|inner> --provider <provider> --model <model>
ouro vault unlock --agent <name> | ouro vault status --agent <name>
ouro connect --agent <name>                            # providers, mail, teams, bluebubbles, voice, perplexity, embeddings
ouro habit list --agent <agent> | ouro habit create --agent <agent> <name> --cadence <interval>
ouro private status --agent <agent>
ouro private decisions --agent <agent>
ouro attention --agent <agent>
ouro mail sync-cache --agent <name>
ouro logs prune --agent <name>
ouro bluebubbles host status --json
```

- **Standard BlueBubbles setup (`ouro connect bluebubbles --agent <name>`):** Saves the machine-scoped attachment, verifies the LaunchAgent, and reconciles one Ouro-owned `[*]` webhook every 180 seconds. Doctor separates transport proof from conversation activity: when upstream and the exact owned webhook are healthy with no recent inbound event, the result is `quiet/unverified` — quiet is not delivery-failure proof, and Ouro does not invent a test message.
- **Bounded doctor repairs:** `ouro mail sync-cache --agent <name>` compares read-only hosted authority against the reconstructible local cache without mutating hosted mail (capped at three authority passes, at most 20 concurrent body reads, a 30-second heartbeat while stalled, and durable per-message missing-key receipts for intentionally unavailable encrypted records). `ouro logs prune --agent <name>` rotates only a validated `<name>.ouro` bundle's regular log streams when `agent.json` is present.

## Working On The Harness

Bootstrap dependencies once in a fresh worktree (`npm run worktree:bootstrap`), then run the relevant checks:

```bash
# v1 TypeScript
npm test && npx tsc --noEmit && npm run test:coverage && npm run release:preflight

# v2 Rust & Agent Plugins 1.0
python3 engine/tools/check-dag.py
(cd engine && cargo fmt --all --check && cargo clippy --workspace --all-targets --locked -- -D warnings && cargo test --workspace --locked)
node scripts/validate-v2-plugins.mjs && node scripts/validate-v2-plugins.mjs --self-test
```

## Where To Read Next

- [`docs/architecture/rust-v2-architecture.md`](docs/architecture/rust-v2-architecture.md) — Personal-agent & coding-harness capability matrix (Ouroboros Rust v2 vs OpenClaw, GHCP, Pi), unhobbling, `mcpServers` + `vault?:`, trust tiers, habits/autonomy, `ouro-v2 db compact`, and native companions.
- [`docs/architecture/unhobbling-audit.md`](docs/architecture/unhobbling-audit.md) — H1–H4 harness unhobbling & prompt audit with verified before/after metrics.
- [`engine/README.md`](engine/README.md) — Rust v2 22-crate workspace, verified budgets, `ouro-v2` CLI, `ouro-sim`, and `ouro-eval`.
- [`docs/rfc/0001-ouroboros-v2-rust-engine.md`](docs/rfc/0001-ouroboros-v2-rust-engine.md) — Accepted Ouroboros v2 architecture RFC.
- [`docs/migrations/v1-to-v2-cutover.md`](docs/migrations/v1-to-v2-cutover.md) — Step-by-step v1-to-v2 bundle, sense, and plugin cutover runbook with rollback.
- [`plugins/README.md`](plugins/README.md) — Pinned Agent Plugins 1.0 catalog and extracted verticals (`plugins/marketplace.json`).
- [`engine/apps/apple/README.md`](engine/apps/apple/README.md) & [`engine/apps/windows/README.md`](engine/apps/windows/README.md) — Native SwiftUI and WinUI 3 Ouro HX companions.
- [`docs/README.md`](docs/README.md) — Full documentation index.
- [`ARCHITECTURE.md`](ARCHITECTURE.md) · [`CONTRIBUTING.md`](CONTRIBUTING.md) · [`SECURITY.md`](SECURITY.md) · [`AGENTS.md`](AGENTS.md)
- [ouroboros.bot](https://ouroboros.bot/) · [More from Ouro](https://github.com/ourostack)

## A Note To Future Maintainers

If you discover a doc that lies, fix it or remove it. Accuracy is a kindness. A future agent should not have to untangle a fossil record just to understand where their hands are.
