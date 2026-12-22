# Ouroboros v2 Rust Engine (`engine/`)

`engine/` is the clean-sheet, 22-crate Rust Cargo workspace implementing the Ouroboros v2 personal and coding agent harness (`ouro-v2`). It coexists on `main` alongside the shipping TypeScript v1 runtime (`src/`) while maintaining 100% `.ouro` bundle compatibility and an idempotent, reversible cutover path.

- **Architecture RFC:** [`docs/rfc/0001-ouroboros-v2-rust-engine.md`](../docs/rfc/0001-ouroboros-v2-rust-engine.md)
- **v1 → v2 Cutover Runbook:** [`docs/migrations/v1-to-v2-cutover.md`](../docs/migrations/v1-to-v2-cutover.md)
- **Native Ouro HX Companions:** [macOS SwiftUI](apps/apple/README.md) · [Windows WinUI 3](apps/windows/README.md)
- **Pinned Agent Plugins 1.0:** [`plugins/`](../plugins/README.md) · [`plugins/marketplace.json`](../plugins/marketplace.json)

> **Status:** Preview on `main` (`ouro-v2`, `v2-*` GitHub prereleases). The shipping npm release (`npx ouro.bot@latest`) continues to serve v1 (`@ouro.bot/cli`) until live shadow/replay cutover gates complete.

## Verified Resource Budgets & Engineering Bar

Measured on Linux `x86_64` release builds (`lto = "thin"`, `strip = true`, `panic = "abort"`, Rust `1.100.1`, edition `2024`) and enforced continuously in CI:

| Metric | Measured on `main` | RFC 0001 Target / Gate | How it is verified |
|---|---|---|---|
| **Wired idle daemon RSS** (`ouro-daemon` + `ArcStore` + `ouro-sense-host` + 3 connected senses + 1 bundle) | **9.9 MB** | `<= 35 MB` | `cargo run --release --locked -p ouro-eval -- bench` |
| **Cold startup latency (p95)** | **15.5 ms** | `<= 150 ms` daemon / `<= 25 ms` CLI | `ouro-eval bench --iterations 7 --settle-ms 500` |
| **Stripped `ouro-v2` release binary** | **8.9 MB** | Single static-SQLite binary | `cargo build --release --locked --bin ouro-v2` |
| **Distroless OCI container** (`Dockerfile.v2`, `nonroot`, zero exposed ports) | **13.4 MB** | Minimal non-root image | `docker build -f engine/Dockerfile.v2 engine` |
| **Deterministic fault injection (`ouro-sim`)** | **400 seeds × 6 scenarios = 2,400 runs** | 0 failures, 0 wall-clock sleeps | `OURO_SIM_SEEDS=400 cargo test -p ouro-sim --locked` |
| **Workspace safety & DAG** | **22 acyclic crates** | `unsafe_code = "forbid"`, 0 production `unwrap`/`expect`/`panic`, `crates.io` lockfile only | `python3 engine/tools/check-dag.py` + `cargo clippy -- -D warnings` |

## Workspace Layout (22 Crates, Layers 0–5)

Most crates belong to one organ of the agent (senses in, mind between, hands out); `ouro-core`, `ouro-sandbox`, `ouro-daemon` and `ouro-cli` hold them together. See [Anatomy](../ARCHITECTURE.md#anatomy). Dependencies flow strictly downward and are enforced on every pull request by [`tools/check-dag.py`](tools/check-dag.py). Sense plugins speak **Sense Protocol v1** only and can never import `ouro-core`, `ouro-arc`, `ouro-mind`, `ouro-providers`, or `ouro-daemon`.

### Core, Runtime & Verification Crates (`crates/`, 15 crates)

| Layer | Crate | Responsibility |
|---|---|---|
| 0 | `ouro-core` | Canonical message IR (`CanonicalMessage`, typed `ContentBlock`, `Thinking`, `ToolReference`), Ouro AX descriptors, digest-bound approvals, secret redactor (17 token classes + live vault values), declarative turn hooks, deterministic `Clock`/`Rng` traits, `ModelExecutor`/`ToolExecutor`/`SubagentSpawner` traits |
| 0 | `ouro-sandbox` | Fail-closed native OS process confinement (macOS Seatbelt, Linux Landlock + seccomp-bpf, Windows Restricted Token/Job Object/AppContainer + Firewall), optional verified OCI container fallback, live host capability probes |
| 1 | `ouro-arc` | Bundled SQLite WAL store (`state/ouro.db`), generation-checked CAS continuity records, inbound/turn/side-effect journals, approval ledger, notice dedup/rate limits, persistent background jobs, idempotent v1 `arc/` importer + rollback, deterministic git-synced `arc/` snapshots |
| 1 | `ouro-mind` | `.ouro` bundle manifest validation, `psyche/` prompt assembly with explicit cache breakpoints, `desk/_record/` diary & notes, mandatory `beforeTrim` memory flush + LLM summarizing compaction with mechanical non-LLM outage fallback |
| 1 | `ouro-providers` | Provider-native streaming adapters (Anthropic, GitHub Copilot, OpenAI/Codex, Azure, MiniMax, generic OpenAI-compatible), dynamic `/models` discovery, adaptive thinking replay, `defer_loading`, `AccountPool`, opt-in `providerFallback` |
| 2 | `ouro-mcp` | MCP `2025-11-25` client & server (`stdio`, Streamable HTTP + SSE, `ui://` MCP App Views, OAuth 2.1 PKCE, vault secret injection), ACP server (`acp-serve`), Desk MCP lifecycle |
| 2 | `ouro-hands` | The hands: sandboxed shell & restart-surviving background jobs, path-contained filesystem tools, sub-agent tool front-ends, Agent Plugins 1.0 loader with mandatory 40-char commit SHA + `ouro-plugin-tree/1` SHA-256 tree pinning, embedded `skill-management` skill |
| 3 | `ouro-sense-sdk` | Sense Protocol v1 client transport (Unix socket, Windows named pipe, stdio), authenticated handshake, replay protection, heartbeats, backpressure, authorize-before-execute gate |
| 3 | `ouro-chat-sense` | Shared DRY chat adapter primitives (threading, typing keepalives, Markdown-safe chunking, reactions, throttled streaming edits with guaranteed finalization) |
| 3 | `ouro-voice-sense` | Shared DRY realtime voice primitives (calibrated `response.cancel` barge-in, socket-drop reconnect + audio buffering, host-owned PSTN caller-ID trust ceiling, path-confined authenticated media serving, call control, post-call summaries) |
| 3 | `ouro-sense-host` | Universal turn invariants across all senses: single unified turn pipeline, per-conversation locks, durable inbound/turn/side-effect journals, deterministic outbound notice router + non-LLM `/pause`, host-owned trust ceilings (`min(friend_trust, transport_ceiling)`), mobile-safe media pipeline, Composed UI fallback |
| 4 | `ouro-daemon` | Single long-lived daemon wiring bundle, mind, arc, sandboxed tools, sub-agents, senses, MCP/ACP, OS keychain/vault credentials, debounced git-sync snapshots, and the bearer-authenticated loopback HTTP + `WS /v1/events` Control API (`127.0.0.1`) |
| 4 | `ouro-cli` | Thin Ouro AX-conformant `ouro-v2` CLI (`ax: "outcome/1"` `--json` envelopes, concrete error cards, deterministic exit codes `0`/`1`/`2`/`3`) |
| 5 | `ouro-sim` | Seeded deterministic fault-injection simulator (6 real-crate scenarios: SQLite WAL/snapshot crash recovery, side-effect `attempted`/reconcile crash, 100% provider 429 outage + `/pause` + mechanical compaction, 1,000-notice storm, adversarial plugin spoofing, concurrent turn locks & sub-agent budgets) |
| 5 | `ouro-eval` | Clean synthetic `.ouro` bundle fixtures, 5 behavioral cutover evals, counts-only telemetry healing, and controlled-runner resource budget benchmarks (`ouro-eval bench`) |

### Isolated First-Party Sense Plugins (`senses/`, 7 crates)

| Plugin | Transport | Highlights |
|---|---|---|
| `sense-ahp` | Agent Host Protocol `1.0.0` (loopback `ws://`) | Persistent `"Ouroboros"` peer session + task sessions, `dispatchAction` turns, `_meta["copilot.modelText"]` peer envelopes, `activeClient.tools` outbound calls, streaming replies, digest-bound `chat/inputRequested` |
| `sense-teams` | Microsoft Teams Bot Framework | RS256 JWT + tenant verification, Adaptive Cards with plain-text fallback, streaming edits, attachment staging |
| `sense-imessage` | BlueBubbles REST + Webhook | Constant-time webhook verification, single trunk + lane metadata, tapback reactions, typing keepalives |
| `sense-telegram` | Telegram Bot API | Webhook/long-polling, tokenized digest-bound inline approval cards (`<= 64` bytes), streaming edits |
| `sense-mail` | Hosted `ouro-work-substrate` / IMAP / HEY | Canonical `RSA_PKCS1_OAEP_PADDING` (SHA-256) + AES-256-GCM, fail-closed auth quarantine; **embedded cleartext SMTP removed** |
| `sense-voice` | Twilio Media Streams bridged to OpenAI Realtime | Places calls (`voice_place_call`) onto the same media path as incoming ones; typed `voice_pass`, `voice_send_dtmf`, `voice_end_call`, `response.cancel`, single-use call admission tokens, PSTN trust ceiling |
| `sense-a2a` | Signed Ed25519 / X25519 A2A + `friends-relay` | `did:key` + RFC 8785 JCS + XChaCha20-Poly1305 sealing, restart-safe replay seen-ledger, OS keychain/vault key custody |

## Quickstart (`ouro-v2`)

### Build from source

Requires the repo-pinned Rust toolchain (`1.100.1`, auto-selected by [`rust-toolchain.toml`](rust-toolchain.toml)):

```bash
cd engine
cargo build --release --locked --bin ouro-v2
./target/release/ouro-v2 --version
./target/release/ouro-v2 help --json
```

### Install a shared binary

Test a branch in `target/`. To install from source, run this in `engine/` from a clean checkout at the freshly fetched `origin/main` tip. Choose the directory where your daemon starts `ouro-v2`:

```bash
cargo run --locked --bin ouro-v2 -- \
  update --from-main --install-dir "$HOME/.local/bin"
```

The installer verifies `github.com/ourostack/ouroboros` as the source. It builds a fresh copy of that commit in a private directory and rechecks the inputs and remote tip before replacing `ouro-v2`. Only one installer can update a directory at a time.

`ouro-v2 update --check --install-dir <directory> --json` reports `not_installed` for an empty destination without writing there. The suggested command keeps the directory and any `--repo` you chose. `update` checks the destination again under the lock, installs into an empty directory and won't automatically replace a newer or unverified build. Use `--version <tag>` to choose a release explicitly.

For `ourostack/ouroboros` release lookups, `update` uses `GITHUB_TOKEN` first, then `GH_TOKEN`. If neither is set, it asks `gh` to use your existing github.com sign-in. If `gh` is unavailable or signed out, `update` still checks public releases anonymously.

### Check what is running

Restart the daemon after installing. `ouro-v2 --version` identifies the CLI. `ouro-v2 status` and `ouro-v2 doctor` compare the running daemon with the binary now at its launch path.

`doctor` flags off-main builds and older running code, naming commits it can prove are missing. A missing launch file or a daemon too old to identify its replacement shows as unverified. If neither release tags nor the last 64 first-parent commits establish which build is newer, compare them before restarting.

`data.on_main` in `--version --json` reports ancestry at build time. It is `null` when Git history cannot answer. Use `ouro-v2 doctor --probe` to compare with main today.

### Everyday `ouro-v2` commands

```bash
ouro-v2 doctor --bundle ~/AgentBundles/<agent>.ouro --json
ouro-v2 bundle inspect --bundle ~/AgentBundles/<agent>.ouro --json
ouro-v2 migrate-arc --bundle ~/AgentBundles/<agent>.ouro --export --json
ouro-v2 auth --bundle ~/AgentBundles/<agent>.ouro --provider anthropic --check --json
ouro-v2 up --bundle ~/AgentBundles/<agent>.ouro --json
ouro-v2 status --bundle ~/AgentBundles/<agent>.ouro --json
ouro-v2 run-turn --bundle ~/AgentBundles/<agent>.ouro --synthetic --message "status check" --json
ouro-v2 senses --bundle ~/AgentBundles/<agent>.ouro --pause --json
ouro-v2 approvals --bundle ~/AgentBundles/<agent>.ouro --json
ouro-v2 mcp-serve --agent <agent> --synthetic
ouro-v2 acp-serve --bundle ~/AgentBundles/<agent>.ouro --synthetic
ouro-v2 down --bundle ~/AgentBundles/<agent>.ouro --json
```

### Daemon lifecycle & OS supervision (`ouro-v2`)

`ouro-v2 up` detaches by default (spawning `ouro-v2 up --foreground` — on Windows via PowerShell `Start-Process`) and starts the loopback Control API plus the in-process habit scheduler. `ouro-v2` does not yet ship a built-in OS service installer; pass `--foreground` to supervise it under `launchd`, `systemd`, a container runtime, or Windows Task Scheduler / a service wrapper. On native Windows today, `SenseSocketServer` for out-of-process sense plugins is Unix sockets only, CLI keychain writes require a vault backend or `--credential-file`/`--credential-stdin`, and confined sandbox profiles require the container backend.

### Keep the bundle on its git remote

With `"sync": {"enabled": true}` in `agent.json`, the running daemon commits the bundle, merges what its remote has and pushes, when it starts and every 15 minutes. `remote` and `branch` default to `origin` and `main`. It never force-pushes, never makes a first push to an empty remote, and leaves out files over 50 MB and git repositories inside the bundle. It pushes nothing until the bundle's `.gitignore` lists `state/`, and it merges only while no turn is running. `ouro-v2 doctor` has a `sync` line with the last push and the repository's size: red when a conflict, a refused push or anything else keeps the bundle from its remote, and with a warning after a push over 200 MB.

### Run one agent on several machines

An agent can have standbys. One machine runs it at a time and is the only one that writes its state; if that machine goes down, a standby takes over within minutes with a copy at most a few minutes old, and hands back once the home machine is up and in sync. On the machine that should become a standby:

```bash
ouro-v2 lease join --agent me --from mac-mini   # copy the bundle, check it can run here, enroll, stand by
ouro-v2 lease --agent me                        # who runs it, how level each copy is, what each can't serve
ouro-v2 lease move studio --agent me            # move it by hand
```

- **What it needs:** ssh both ways without a password, git access to the bundle's `origin` from every machine, this build on both, and the agent's vault or provider sign-in on the standby. `join` checks each one and says what is missing.
- **Which machine runs it:** `ouro-v2 up --foreground`, which launchd keeps running on every machine, asks for the lease before it opens the bundle. The lease is the ref `refs/ouro/lease` on the bundle's git remote, moved only by compare-and-swap. A standby has no daemon, so no sense, habit or write happens there.
- **Settings** are in `agent.json` under `presence`: `machines` (home first; the order is the preference), `takeoverSeconds` (180) and `handbackSeconds` (300). A machine's `cannot` names the senses, MCP servers and other work it can't do, with the reason: they are off while it runs the agent, and the agent is told.
- **What can go wrong:** a machine that can't reach the git remote keeps running the agent if it already was, so an outage there takes nothing down. If it can't reach any standby either, a standby may take over while it still runs, until it sees the lease again. What it had that the others lack is kept in `state/superseded/` when it comes back.
- **Stopping it for good:** `ouro-v2 down` on the machine that runs it only moves it: a standby takes over three minutes later. Stop it on the standbys first.

### Run via distroless container

```bash
docker build -f engine/Dockerfile.v2 -t ouro-v2:local engine
docker run --rm ouro-v2:local --version
docker run --rm ouro-v2:local help --json
```

## Native Ouro HX Companion Apps

Both native desktop companions share one action declaration ([`actions/ouro-v2.actions.mts`](actions/ouro-v2.actions.mts)) and connect exclusively to `ouro-daemon`'s bearer-authenticated loopback Control API (`127.0.0.1`, `/v1/*` + `WS /v1/events`, Composed UI catalog `ouroboros.companion/1`):

- **Apple (macOS 15+, SwiftUI, Keychain bearer storage):** [`apps/apple/README.md`](apps/apple/README.md)
- **Windows (Windows 11, WinUI 3 + portable .NET 8 Core, Credential Locker bearer storage):** [`apps/windows/README.md`](apps/windows/README.md)

## Verification & Release Packaging

```bash
# Acyclic layer & public crates.io lockfile checks
python3 engine/tools/check-dag.py

# Format, lint (zero warnings, zero production unwrap/expect/panic), and full workspace tests
cd engine
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

# Deterministic fault-injection simulator (16 seeds default; 400 seeds / 2,400 runs full matrix)
OURO_SIM_SEEDS=400 cargo test -p ouro-sim --locked
# Replay any single seed deterministically:
OURO_SIM_SEED=42 cargo test -p ouro-sim --locked -- --nocapture

# Behavioral cutover evals and resource budget report
cargo run --release --locked -p ouro-eval -- run --json
cargo run --release --locked -p ouro-eval -- bench --iterations 7 --settle-ms 500
```

Cross-platform release archives (macOS `arm64`/`x86_64`, Linux `x86_64`/`aarch64`, Windows `x86_64`) are packaged deterministically with [`tools/package-release.py`](tools/package-release.py) and published on `v2-*` tags with `SHA256SUMS.txt` and SLSA build provenance via [`.github/workflows/rust-v2-release.yml`](../.github/workflows/rust-v2-release.yml).
