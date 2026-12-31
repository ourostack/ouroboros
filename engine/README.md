# Ouroboros v2 Rust Engine (`engine/`)

`engine/` is the clean-sheet Rust Cargo workspace implementing the Ouroboros v2 personal and coding agent harness (`ouro-v2`). It coexists on `main` alongside the TypeScript v1 runtime (`src/`) while maintaining 100% `.ouro` bundle compatibility and an idempotent, reversible cutover path.

- **Architecture RFC:** [`docs/rfc/0001-ouroboros-v2-rust-engine.md`](../docs/rfc/0001-ouroboros-v2-rust-engine.md)
- **v1 → v2 Cutover Runbook:** [`docs/migrations/v1-to-v2-cutover.md`](../docs/migrations/v1-to-v2-cutover.md)
- **Native Ouro HX Companions:** [macOS SwiftUI](apps/apple/README.md) · [Windows WinUI 3](apps/windows/README.md)
- **Pinned Agent Plugins 1.0:** [`plugins/`](../plugins/README.md) · [`plugins/marketplace.json`](../plugins/marketplace.json)

> [What state v2 is in, and which engine to pick](../README.md#two-engines-one-bundle-format).

## Verified Resource Budgets & Engineering Bar

Measured on Linux `x86_64` release builds (`lto = "thin"`, `strip = true`, Rust `1.100.1`, edition `2024`) and enforced continuously in CI:

| Metric | Measured on `main` | RFC 0001 Target / Gate | How it is verified |
|---|---|---|---|
| **Wired idle daemon RSS** (`ouro-daemon` + `ArcStore` + `ouro-sense-host` + 3 connected senses + 1 bundle) | **9.9 MB** | `<= 35 MB` | `cargo run --release --locked -p ouro-eval -- bench` |
| **Cold startup latency (p95)** | **15.5 ms** | `<= 150 ms` daemon / `<= 25 ms` CLI | `ouro-eval bench --iterations 7 --settle-ms 500` |
| **Stripped `ouro-v2` release binary** | **20.6 MB** (x86-64 Linux) | Single static-SQLite binary | `cargo build --release --locked --bin ouro-v2` |
| **Distroless OCI container** (`Dockerfile.v2`, `nonroot`, zero exposed ports) | **13.4 MB** | Minimal non-root image | `docker build -f engine/Dockerfile.v2 engine` |
| **Deterministic fault injection (`ouro-sim`)** | **400 seeds of every scenario** | 0 failures, 0 wall-clock sleeps | `OURO_SIM_SEEDS=400 cargo test -p ouro-sim --locked` |
| **Workspace safety & DAG** | **Every crate, no cycles** | `unsafe_code = "forbid"`, 0 production `unwrap`/`expect`/`panic`, `crates.io` lockfile only | `python3 engine/tools/check-dag.py` + `cargo clippy -- -D warnings` |

## Workspace Layout (Layers 0–5)

Most crates belong to one organ of the agent (senses in, mind between, hands out); `ouro-core`, `ouro-sandbox`, `ouro-daemon` and `ouro-cli` hold them together. See [Anatomy](../ARCHITECTURE.md#anatomy). Dependencies flow strictly downward and are enforced on every pull request by [`tools/check-dag.py`](tools/check-dag.py). Sense plugins speak **Sense Protocol v1** only and can never import `ouro-core`, `ouro-arc`, `ouro-mind`, `ouro-providers`, or `ouro-daemon`.

### Core, Runtime & Verification Crates (`crates/`, 16 crates)

| Layer | Crate | Responsibility |
|---|---|---|
| 0 | `ouro-core` | Canonical message IR (`CanonicalMessage`, typed `ContentBlock`, `Thinking`, `ToolReference`), Ouro AX descriptors, digest-bound approvals, secret redactor (17 token classes + live vault values), declarative turn hooks, deterministic `Clock`/`Rng` traits, `ModelExecutor`/`ToolExecutor`/`SubagentSpawner` traits |
| 0 | `ouro-sandbox` | Fail-closed native OS process confinement (macOS Seatbelt, Linux Landlock + seccomp-bpf, [Windows AppContainer for foreground commands](#windows-shell-below-family-trust)), verified OCI container fallback (the daemon has no setting for it yet), live host capability probes |
| 1 | `ouro-arc` | Bundled SQLite WAL store (`state/ouro.db`), generation-checked CAS continuity records, inbound/turn/side-effect journals, approval ledger, notice dedup/rate limits, persistent background jobs, idempotent v1 `arc/` importer + rollback, deterministic git-synced `arc/` snapshots |
| 1 | `ouro-mind` | `.ouro` bundle manifest validation, `psyche/` prompt assembly with explicit cache breakpoints, `desk/_record/` diary & notes, and a trim that cuts a chat that measures over `context.maxTokens`, old tool output first and then the oldest messages, and never summarizes ([design](../docs/design/context.md)) |
| 1 | `ouro-providers` | Provider-native streaming adapters (Anthropic, GitHub Copilot, OpenAI/Codex, Azure, MiniMax, generic OpenAI-compatible), dynamic `/models` discovery, adaptive thinking replay, `defer_loading`, opt-in `providerFallback` |
| 1 | `ouro-vault` | v2's own client for an agent's Bitwarden-compatible vault: this machine's saved unlock (keychain, DPAPI, Secret Service, sealed or plain file, shared with `ouro`), login, sync, and the items v2 keeps there: provider credentials, the copies' key, the A2A key and logins people share |
| 2 | `ouro-mcp` | MCP `2025-11-25` client & server (`stdio`, Streamable HTTP + SSE, `ui://` MCP App Views, OAuth 2.1 PKCE, vault secret injection), ACP server (`acp-serve`) |
| 2 | `ouro-hands` | The hands: the shell & restart-surviving background jobs, filesystem tools (both reach the whole machine at Family trust and stay in the workspace below it), sub-agent tool front-ends, Agent Plugins 1.0 loader with mandatory 40-char commit SHA + `ouro-plugin-tree/1` SHA-256 tree pinning, embedded skills for managing skills and for [setting an agent up for somebody](#set-up-an-agent-for-somebody) |
| 3 | `ouro-sense-sdk` | Sense Protocol v1 client transport (Unix socket, also AF_UNIX on Windows; Windows named pipe; stdio), authenticated handshake, replay protection, heartbeats, backpressure, authorize-before-execute gate |
| 3 | `ouro-chat-sense` | Shared DRY chat adapter primitives (threading, typing keepalives, Markdown-safe chunking, reactions, throttled streaming edits with guaranteed finalization) |
| 3 | `ouro-voice-sense` | Shared DRY realtime voice primitives (`response.cancel` barge-in when the voice model hears the caller talk, socket-drop reconnect + audio buffering, host-owned PSTN caller-ID trust ceiling, path-confined authenticated media serving, call control) |
| 3 | `ouro-sense-host` | Universal turn invariants across all senses: single unified turn pipeline, per-conversation locks, durable inbound/turn/side-effect journals, deterministic outbound notice router + non-LLM `/pause`, host-owned trust ceilings (`min(friend_trust, transport_ceiling)`), mobile-safe media pipeline, Composed UI fallback |
| 4 | `ouro-daemon` | Single long-lived daemon wiring bundle, mind, arc, sandboxed tools, sub-agents, senses, MCP/ACP, OS keychain/vault credentials, debounced git-sync snapshots, and the bearer-authenticated loopback HTTP + `WS /v1/events` Control API (`127.0.0.1`) |
| 4 | `ouro-cli` | Thin Ouro AX-conformant `ouro-v2` CLI (`ax: "outcome/1"` `--json` envelopes, concrete error cards, deterministic exit codes `0`/`1`/`2`/`3`) |
| 5 | `ouro-sim` | Seeded deterministic fault-injection simulator (real-crate scenarios, among them: SQLite WAL/snapshot crash recovery, side-effect `attempted`/reconcile crash, 100% provider 429 outage + `/pause` + trimming a long chat without the model, 1,000-notice storm, adversarial plugin spoofing, concurrent turn locks & sub-agent budgets) |
| 5 | `ouro-eval` | Clean synthetic `.ouro` bundle fixtures, behavioral cutover evals, counts-only telemetry healing, and controlled-runner resource budget benchmarks (`ouro-eval bench`) |

### Where a record came from

The [continuity store](crates/ouro-arc/src/places.rs) keeps the original place beside scheduled tasks and watches. Arc snapshots carry these records under `record_sources/`. A scheduled task also carries its source in the private note exchanged between copies, separately from where it should send a reply.

`Unknown` means nobody noted where it came from, as for every record from before this and what a habit saves; a record's body is never searched for a guess. Sources are evidence only. They do not set access or change search results, and `arc_query` leaves them out.

### Isolated First-Party Sense Plugins (`senses/`, 7 crates)

| Plugin | Transport | Highlights |
|---|---|---|
| `sense-ahp` | Agent Host Protocol `1.0.0` (loopback `ws://`) | Persistent `"Ouroboros"` peer session + task sessions, `dispatchAction` turns, `_meta["copilot.modelText"]` peer envelopes, `activeClient.tools` outbound calls, streaming replies, digest-bound `chat/inputRequested` |
| `sense-teams` | Microsoft Teams Bot Framework | RS256 JWT + tenant verification, native emoji, Adaptive Cards with plain-text fallback, streaming edits, attachment staging, pictures sent in the chat |
| `sense-imessage` | BlueBubbles REST + Webhook | Constant-time webhook verification, single trunk + lane metadata, tapback reactions, typing keepalives |
| `sense-telegram` | Telegram Bot API | Webhook/long-polling, tokenized digest-bound inline approval cards (`<= 64` bytes), streaming edits, pictures and files sent after the words; photos, voice notes, videos, stickers and files people send reach the agent |
| `sense-mail` | Hosted `ouro-work-substrate` / IMAP / HEY | Canonical `RSA_PKCS1_OAEP_PADDING` (SHA-256) + AES-256-GCM, fail-closed auth quarantine; **embedded cleartext SMTP removed** |
| `sense-voice` | Twilio Media Streams bridged to OpenAI Realtime | Places calls (`voice_place_call`) onto the same media path as incoming ones, and with `--talks` lets the Realtime model hold them by itself (`voice_follow`); typed `voice_pass`, `voice_send_dtmf`, `voice_end_call`, `response.cancel`, single-use call admission tokens, PSTN trust ceiling |
| `sense-a2a` | Signed Ed25519 / X25519 A2A, direct or through a [relay](../docs/a2a-relay.md) | `did:key` + RFC 8785 JCS + XChaCha20-Poly1305 sealing, restart-safe replay seen-ledger, keys in the OS keychain or a file encrypted to the machine |

**Writing in Teams.** The agent sees the [Teams writing tips](senses/sense-teams/writing.txt) in its turn context. Type ordinary emoji. On sends and edits the sense uses [Microsoft's Teams picker](https://statics.teams.cdn.office.net/evergreen-assets/personal-expressions/v1/metadata/ec4576179210cde40ce5494513213583/en-us.json) and [skin tone IDs](https://learn.microsoft.com/en-us/microsoftteams/platform/agents-in-teams/teams-reactions-reference#skin-tones) to send native emoji with the original characters as alternative text. Unknown sequences, emoji in code and links, and card contents stay as written. History keeps the text, so searching for the original still works. To refresh the offline list, review the manifest URL and digest in [the generator](senses/sense-teams/emoji-catalogue.mjs) and run `node senses/sense-teams/emoji-catalogue.mjs` from `engine/`.

**Who rings.** Somebody the agent has a one-to-one chat with is rung only from that chat. From any other session, `voice_call` puts the number, the first words and the reason in the chat, and its turn rings, writes or leaves it. The session that asked is told `handed`. While the chat's sense is paused the call waits there, and that session is told so; while the sense is away the turn still runs and can ring. That holds however little they are trusted. The turn picks the first words, and below Family it can't change what the call is about. When several people have the number, the session has to say who the call is for (`for`), and is told so at once if it doesn't. Somebody without a chat here is rung from any session.

**Calls the voice holds by itself.** A turn takes seconds to write a reply, and people on a phone expect one in about a second. So a voice sense started with `--talks` lets its Realtime model answer once the opening of a call the agent made is over. The model knows only what `voice_call` was given (`purpose` is its whole brief: what to find out, the facts it may give, what it may agree to). It can hang up, press keys and stay quiet, and it asks the agent for anything it lacks. `voice_call` stays with the call and comes back with `asks` (a question, and what was said since the last one), which `voice_call {call_id, answer}` answers, or with `over` and everything both sides said. It can also tell the voice something it didn't ask, with `call_id` and `answer`. A call asked for again after the daemon restarted goes on where it was, and rings nobody a second time. The agent gets the words themselves, never the model's own account of them. If they hang up mid-sentence, the end waits up to 1.5 seconds for what they said last; sound that had not reached the model by then is lost. Calls made through another machine, and a sense without `--talks`, work turn by turn.

**When somebody rings the agent**, a sense with `--talks` greets them and the model takes it from there, once the host has said they may talk to the agent. A stranger never reaches the model: the host tells them so and hangs up. The host says so again with each question, and somebody it turns away during the call loses the model there and then. The model makes small talk by itself and knows nothing else. For anything about people, plans or facts, or something to be done, it asks the caller's own session, which answers at the caller's own trust. That session is told of the call as it connects, and can say who is calling. Then it gets each question as a message, with what was said since the last one, and at the end one message with everything both sides said, how long it lasted and who hung up. Each question gets a turn of its own, after the one that is running. What a turn writes goes to the model, not to the caller: the first thing it writes answers its question, and anything else is for the model to know. Text sent with `send_message` doesn't name a question. The model tells the caller if it answers what they wait for, and can ask the next one; if nothing more comes, it hears so instead of leaving them in silence. An approval card isn't delivered on such a call, since nobody there could answer it, and the model tells the caller that it can't be settled there. `rest` with `hang_up` still says its last words to the caller and ends the call; the model says nothing meanwhile. What the caller is owed is heard before the line drops, whoever hangs up. If the agent does, the line first waits until the model has said what it was just told; after ten seconds of silence `rest` fails and says what they may not have heard, and hanging up again goes ahead without it. An answer that comes during the model's own goodbye keeps the line open until it's been said. The model is also asked once whether they know what came of their question, if a message may have been the answer or it leaves in the same breath. A reply sent during the agent's last words isn't confirmed: it's tried again if the call goes on. When the call ends with something perhaps unheard, or a question that no reply answered, the last message says so, and for a call the agent made `voice_call` names what may be unheard. A sense that a restart stops sends the end of each call first, and gives the host three seconds to take it. Until then the words are only in its memory, so if it crashes, is killed outright or can't reach the host in time, the session keeps what came with its questions and the rest is lost. If the host is away when they ring, they hear the greeting, and after five seconds that the agent can't talk right now. That call is kept on disk until the host has it.

**When the host or the phone line goes away in the middle of a call.** A call the model holds goes on once the host has taken it: it answers by itself, and where it asks the agent something, it goes on without an answer after 30 seconds. On any other call, when the host has been gone for five seconds, or hasn't taken what was said for that long, the caller hears "Sorry, I can't talk right now. Please call again later." and the line ends. Nobody is cut off mid-sentence for it, for up to 30 seconds. A host that took the call and then says it is busy is waited for. A sense that stops, as an update or a restart makes it do, ends every call with the same words, and gives whoever is talking three seconds to finish. On those calls the agent is told why, and what was said is on disk until the host has it. On a call the model holds, whoever follows it is told.

The model has to be good enough to hold a conversation, such as `gpt-realtime-2.1`. On Azure, give `--azure-endpoint https://<name>.services.ai.azure.com` to use [Voice Live](https://learn.microsoft.com/en-us/azure/ai-services/speech-service/voice-live), which runs `--realtime-model` and `--transcription-model mai-transcribe-2` without a deployment. (`gpt-transcribe` there shares a small quota, and on trial calls it often refused to write down what was said.) `--speech-model` still names a deployment, and says the opening.

## Quickstart (`ouro-v2`)

### Build from source

Requires the repo-pinned Rust toolchain (`1.100.1`, auto-selected by [`rust-toolchain.toml`](rust-toolchain.toml)):

```bash
cd engine
cargo build --release --locked --bin ouro-v2
./target/release/ouro-v2 --version
./target/release/ouro-v2 help --json
```

### Install a release

On a computer without Rust, download one release and let it install the newest into `~/.local/bin`. This is for a Mac with Apple silicon. On another computer, set `TARGET` to `x86_64-apple-darwin`, `aarch64-unknown-linux-gnu` or `x86_64-unknown-linux-gnu`.

```bash
TARGET=aarch64-apple-darwin
TAG=v2-2.0.53
DIR=$(mktemp -d) &&
  curl -fsSL -o "$DIR/release.tar.gz" "https://github.com/ourostack/ouroboros/releases/download/$TAG/ouro-v2-$TAG-$TARGET.tar.gz" &&
  tar -xz --strip-components=1 -C "$DIR" -f "$DIR/release.tar.gz" &&
  "$DIR/ouro-v2" update --install-dir "$HOME/.local/bin" &&
  rm -rf "$DIR"
```

`TAG` is only the copy that does the installing, so it doesn't need to be the newest. If GitHub won't say which release is newest, that copy is what a first install gets, and an install you already have stays as it is.

If your shell doesn't find `ouro-v2` after that, use `~/.local/bin/ouro-v2`.

On Windows, run this in PowerShell instead, and use `~\.local\bin\ouro-v2.exe` if the shell doesn't find `ouro-v2`. As above, `$tag` is only the copy that does the installing:

```powershell
& {
  $ErrorActionPreference = "Stop"
  $tag = "v2-2.0.53"
  $dir = Join-Path $env:TEMP "ouro-v2-$([guid]::NewGuid())"
  New-Item -ItemType Directory $dir | Out-Null
  Invoke-WebRequest "https://github.com/ourostack/ouroboros/releases/download/$tag/ouro-v2-$tag-x86_64-pc-windows-msvc.zip" -OutFile "$dir\release.zip"
  Expand-Archive "$dir\release.zip" $dir
  & (Get-ChildItem $dir -Recurse -Filter ouro-v2.exe).FullName update --install-dir "$HOME\.local\bin"
  if ($LASTEXITCODE -ne 0) { throw "ouro-v2 update failed. The reason is above." }
  Remove-Item $dir -Recurse -Force
}
```

### Install a shared binary

Test a branch in `target/`. To install from source, run this in `engine/` from a clean checkout of a commit on `origin/main`. Choose the directory where your daemon starts `ouro-v2`:

```bash
cargo run --locked --bin ouro-v2 -- \
  update --from-main --install-dir "$HOME/.local/bin"
```

The installer verifies `github.com/ourostack/ouroboros` as the source. It builds `ouro-v2` and every sense in the [release list](crates/ouro-core/release-binaries.txt) in a private checkout. It verifies each staged copy against the build output and checks its name and commit before rechecking the inputs. Main can move on while it builds: any commit `origin/main` contains installs, and the answer names it and says how many commits behind main it is (`data.engine.commits_behind_main`). A directory that already holds that commit is left as it is. If a replacement fails, the installer rolls back earlier replacements. Add `--json` to see `data.installed_binaries`.

`ouro-v2 update --check --install-dir <directory> --json` reports `not_installed` for an empty destination without writing there. The suggested command keeps the directory and any `--repo` you chose. `update` checks the destination again just before it replaces anything, installs into an empty directory and won't automatically replace a newer or unverified build. Use `--version <tag>` to choose a release explicitly.

For `ourostack/ouroboros` release lookups, `update` uses `GITHUB_TOKEN` first, then `GH_TOKEN`. If neither is set, it asks `gh` to use your existing github.com sign-in. If `gh` fails for any reason, `update` still checks public releases anonymously.

GitHub allows 60 anonymous API requests an hour from one internet address, shared by every program behind it. When they are used up, or the API can't answer for any other reason, `update` finds the newest release in the repository's public tag list and downloads it as usual, checksum included. That needs no sign-in and no setup, so automatic updates keep working. If no newer release can be found or downloaded, a first install with `update --install-dir <directory>` installs the release it was unpacked from and says so. Any other update says why each way failed and, if GitHub says, when to try again. It says how to sign in only when `gh` is missing or signed out.

On macOS, grant the few permissions the engine needs once, up front: [macOS permissions](../docs/macos-permissions.md) lists each one, which program asks and what stops working without it.

### Set up an agent for somebody

`ouro-v2 hatch --answers <file>` makes a person their own agent on this computer and starts it. An agent on ouro-v2 can ask them the questions in a chat and, with somebody it trusts as family, run this for them, using its built-in [`set-up-an-agent`](crates/ouro-hands/skills/set-up-an-agent/SKILL.md) skill. The skill shows the answers file and says which accounts work.

The answers name the computer the person chose, and `hatch` installs nothing on any other. It makes nothing until the model account has answered a test. If something stops it after that, run the same command again and it carries on from there. Once Copilot has been shown to accept a sign-in from Ouro's own GitHub app ([#4900](https://github.com/ourostack/ouroboros/issues/4900)), somebody with GitHub Copilot can give no token: `--sign-in` prints a code they type at github.com/login/device on their phone, waits for them and then sets the agent up. On a Mac it can connect Telegram, so the person never needs a terminal. On Linux and Windows they talk to it with `ouro-v2 chat`. After the computer restarts, it [starts again by itself](#daemon-lifecycle--os-supervision-ouro-v2) when the person signs in. On a Linux computer nobody signs in to, somebody has to [unlock its keyring](../README.md#install-v2) after each restart before the agent can answer. Inside WSL2 somebody has to open it first as well, because Windows doesn't start WSL2 by itself. If starting by itself couldn't be set up, `hatch` says why.

### Check what is running

Every `ouro-v2 update`, including one that finds nothing new to install, ends by running `ouro-v2 restart` for each agent that starts from that directory and still runs an older daemon or sense. To restart one yourself, run `ouro restart --agent <agent>`. It has every running turn finish the answer or the call it is in the middle of, for up to 20 seconds, then reloads the daemon's LaunchAgent, and after it that of each sense whose code or settings changed. A sense with no such change goes on running if it reconnects and says it is well, so its phone call or app connection stays open; `--sense <name>` restarts it anyway, as after a secret changed in the keychain or its peers file was deleted. The new daemon goes on with each turn from its last saved step. A call that hadn't started waits for the new daemon. It tells a turn that left in time that nothing was cut off, and one that didn't that it was. `state/restart.log` says how many of each there were. Meanwhile the old daemon saves new messages for the new one. If the restart dies halfway, the old daemon ends by itself within a minute and launchd starts the next one. A daemon that no LaunchAgent runs, or one from before this was added, gets no such time. Nothing is stopped unless `ouro-v2 up --check` says the daemon would start again. A launchd job outside the daemon does the restart, ahead of any builds the Mac is running, and writes what it did to `state/restart.log`, and keeps at it until a daemon answers. `ouro-v2 doctor` is red while no daemon answers after a restart. An agent can run it from its own shell in a Family turn. A daemon that `up` started with no LaunchAgent is stopped and started again by the command itself, or by a process it leaves behind when the daemon is running a turn.

On a Mac, `ouro restart --agent <agent> --sense <name>` restarts one sense and leaves the daemon and the other senses running. `ouro doctor --agent <agent> --sense <name>` says whether it is back. The daemon restarts a sense by itself when it hangs, which is when it stops sending even heartbeats without exiting. After four missed beats the daemon drops its connection, and if it hasn't reconnected 30 seconds later, ends the process and has launchd start the job again. Further tries load the job afresh, after waits that double up to an hour. After three tries the agent is told, once, and the tries go on until the sense reconnects. A sense turned off in `agent.json`, and one with no loaded job here, such as one that runs on another machine, is left alone. A quiet chat whose sense still sends heartbeats needs no restart. One that hasn't connected since the daemon started, as when it was already hung, is restarted the same way after two minutes, the time it gets to start. `sense-a2a` is left alone while it waits for its key, as when the agent's vault is locked.

`ouro-v2 --version` identifies the CLI. `ouro-v2 status` and `ouro-v2 doctor` compare the running daemon with its launch file, the senses installed alongside it and the commits connected senses report. `data.build.sense_issues` in `--json` distinguishes an older installed file from a running sense that still needs a restart.

`ouro-v2 doctor` marks a connected sense `unproven` when incoming messages are unusually quiet or there is too little history to tell. It compares the silence with that sense's own past ones, over the last 60 days of messages, or the last 64 messages if those go further back. A silence more than three times the second longest is unusual, so nights and weekends count as normal and one long outage doesn't. It can't tell until messages have come on four days, a week or more apart from first to last. Replies, relays, reactions, approval answers, late transcripts, texts handed over by another machine and calls the agent placed don't count as arrivals. In `--json`, `data.senses` reports `incoming` (`usual`, `quiet` or `unproven`), `incoming_gap_ms` and `usual_gap_ms`. Silence alone never makes a sense red or triggers a repair.

On a Mac with [our two BlueBubbles fixes](https://github.com/ourostack/bluebubbles-helper/tree/ouro/ouro), `ouro-v2 doctor` has a `bluebubbles fixes` line for each agent that texts there. It turns red when BlueBubbles' Messages helper is no longer ours, as after an update, and quotes the last line of the installer's log. It doesn't check the text styles change in BlueBubbles' server.

While the daemon opens the store, `ouro-v2 status --json` reports `data.status: "starting"` and `data.ready: false`. Check again for live counts. A database lock alone means the store is busy. Retry `status` when the lock clears.

After `up` reports a sense socket, `status --json` keeps that path in `data.sense_socket` while the daemon runs. `data.daemon_addr` means the daemon answered. If it stops answering, the CLI reports local counts with `data.status: "not_answering"`, `data.ready: false` and `data.daemon_silent`. The socket path alone does not mean the daemon is ready. With no daemon running, `data.status` is `"stopped"` and `data.ready` says whether the bundle can start. For an agent on v1 it is `"on_v1"`: don't start that one here, even when `data.ready` is `true`.

`ouro-v2 status` shows the last unexpected stop (`data.last_interruption` in JSON). On restart the agent gets one private notice of each. Reading the status doesn't dismiss it. A fatal panic records its time and source line; its message goes only to the daemon's log. When `ouro-v2 mind` restarts a frozen daemon, the notice says it froze, why the minder thinks so and when it first saw that. Any other kill or a power cut leaves no reason, and the notice says so, with when the daemon was last seen running (noted every 10 seconds) and the longest it can have been down. A clean stop, restart or update sends no notice and leaves the previous interruption in place.

`doctor` flags off-main builds and older running code, naming commits it can prove are missing. A missing launch file or a daemon too old to identify its replacement shows as unverified. When the daemon runs but is too slow to give its status, the line is `unproven` and names no fix, unless it or a connected sense did name a build that is off main. If neither release tags nor the last 64 first-parent commits establish which build is newer, compare them before restarting.

`data.on_main` in `--version --json` reports ancestry at build time. It is `null` when Git history cannot answer. Use `ouro doctor --probe` to compare with main today.

### Check whether the agent can answer

`data.ready` covers mistakes in the bundle. **To learn whether the agent can answer a new message now, read `data.can_answer`:**

| `can_answer` | Meaning |
| --- | --- |
| `true` | A model answered the last call that says anything about the next one, the lane's own or a `providerFallback` one. |
| `false` | It can't, and `data.cannot_answer.reason` says why. |
| `null` | Not known: nothing was asked since the daemon started or the lane or its credential changed, the last call failed for another reason such as an outage, the daemon is starting or isn't answering, or the agent is on v1. |

| `cannot_answer.reason` | Meaning |
| --- | --- |
| `sign_in` | The provider refuses the sign-in, or none it can use is stored, and no fallback answered. It stands until a model answers or the lane or its credential changes, and `last_ms_ago` says how old the last refusal is. |
| `credential_store` | The sign-in can't be read yet, as while the vault is locked after a restart. |
| `bundle` | The bundle has a mistake that stops every turn. |
| `stopping` | The daemon is finishing its work and won't accept new messages. |
| `not_running` | No daemon runs here. |

The first two also give `provider`, `why`, `for_ms` and `last_ms_ago`. Reading the status asks no model. A pause doesn't change it, since a paused agent still replies.

`data.detached_turns` lists the turns whose client has gone. Each has a `state`: `running`, `queued` behind the turn that has its session (`waits_for_session`), or `waiting` to start. The last two give `waiting_ms` in place of `running_ms`. `since_progress_ms` is there only once a turn has made a model step.

### iPhone photos on Linux

With a sense enabled, the daemon looks for `ffmpeg` and `ffprobe` 7.1 or later together on its search path. On x86-64 and ARM64 Linux with glibc, if either program is missing or too old, it uses `curl`, `tar` and `xz` to get a [pinned FFmpeg build](https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/tag/autobuild-2026-11-30-12-45) under `~/.ouro-cli/tools`. It checks the archive's SHA-256 and runs both programs before using them. The system installation stays in place and can still open videos.

If a photo arrives during setup, its message goes ahead and the photo follows when the decoder is ready. `ouro-v2 doctor` shows progress or the last error under `tools`. It uses the daemon's last check when available, since a shell can have different programs on its `PATH`. The running daemon retries every minute. If unpacking or checking the programs fails, it keeps the archive and verifies it again on retry instead of downloading it again. On other Linux targets, put both programs together on the daemon's `PATH`.

### Updates at a lull

`ouro update` updates `ouro` and then runs `ouro-v2 update`, so both are current without waiting for a lull; `ouro update --check` changes nothing.

On a Mac, `ouro-v2 doctor` checks that this copy's own LaunchAgent is loaded, matches its plist and starts this install. The job must name the bundle with an absolute `--bundle` path and use the native `ouro` or `ouro-v2` file the updater replaces. A name or relative path can refer to another copy. The updater won't replace a symlink, and a different `Program` in the plist can start another executable on restart. If Doctor can't confirm the setup, the `update` line says `unproven` and gives the manual command for this install, `ouro update` or `ouro-v2 update`. A match confirms the setup, not that an update ran.

The daemon uses its LaunchAgent's plist to start `ouro-v2 update --at-lull`. The job looks for a newer `v2-*` release every half minute, also while one already waits, so the newest one is what installs, and downloads it as soon as it sees it. So a release runs here about a minute after it is published, and within two at most unless a phone call is on. Looking reads git's public tag list, which needs no sign-in and doesn't count towards GitHub's API limit. launchd starts the job again when it ends after an hour or an install. Neither ends it while it still updates `ouro` (below): it goes on looking, and ends when that is over. The job removes itself when updates are off or on hold, or its agents are stopped, and each daemon with `autoUpdate` on checks every minute that it's there. Run by hand, the command starts the same job, and launchd keeps it to one at a time. The job installs a release through the same SHA-256-verified path as `ouro-v2 update`, as soon as no turn runs in any agent that install starts. It looks at those agents every 5 seconds meanwhile. A message that comes while an agent restarts is read once it is back.

After half a minute of waiting, the job installs the newest release even with turns running: the restart cuts them off, and the new daemon goes on with each from its last saved step, as after `ouro-v2 restart`. A turn is given up when three restarts in a row catch it before it finishes another step, but the job's own restarts don't count towards that. Neither does any start on a build that is on trial, so a release that crashes at every start can't end a turn. A build is on trial for an agent from its install until the job has seen that agent run well on it or has put the old build back. The trial ends with the job's process however that ends, and then starts count again. A phone call, ringing or answered, is the exception. A restart would end it for good, so any release waits until the call is over. The voice sense tells the daemon within about 2 seconds that a call begins, so only one that begins in the last moments before a restart can still be cut off. A tool call that a restart cuts off comes back as one that may or may not have finished. A newer release doesn't restart the clock. A release containing a merged pull request labelled `priority`, or closing a same-repository issue with that label, is installed at the next look, without that half minute, on a Mac where `gh` is signed in to GitHub (`gh auth login`). Without a sign-in the labels can't be read, so that release waits like any other. The job checks GitHub's commit range, merged PRs and closing-issue links, not release-note wording. Missing, incomplete or unavailable priority metadata keeps the ordinary wait and is named in the waiting reason. After a release was put back, only priority changes made since that release count, so what it already had doesn't hurry the next one. A `priority` label added after the job has read a change counts from the job's next run, within about an hour. A priority release that a newer one replaces during the check isn't installed: the newer one gets its own check at the next look. Each staged binary's build record must also name the commit that was checked. An ordinary install takes the newest release there is by then. An agent whose daemon runs and doesn't answer still holds the install, and so does one that is restarting. While a release waits, doctor's `update` line names it and says since when, what held it at the last check, and from when running turns no longer hold it. After three hours the line turns red, so the agent is told. It never replaces a build that is as new or newer, such as one you install by hand while it waits.

The job waits for an agent that is restarting until the restart's own job is done, before and after that half minute. After 12 minutes it stops waiting for that agent, since a daemon that can't start may need the newer build: it installs the release, checks the other agents, and then restarts and checks that one. If that one still doesn't start, the release stays. An agent stopped with `ouro-v2 down` holds nothing.

After the install the job restarts each agent that was running. It checks that each runs the new build, as `ouro-v2 status` shows it, and that every `ouro-v2 doctor` line that was green before is still green. Lines that were already red, such as `copies` on one machine, don't count. Nor does a line that turned red for a cause other than the new build, which the job reads from the facts in doctor's `data`:

- `opening` never counts, since it grows with the chat it was counted in.
- `sync` counts once a push on the new build failed for a reason other than being cut off or running out of time, and then until the line is green. A sync that fails before it has anything to push, such as on a merge, doesn't.
- `copies` and `teams bot` don't count while a copy's note is late, once the new build has written a note of its own in the last 5 minutes. A daemon writes none before it has read the others', so that note shows it can do both, even while it isn't out yet. They do count when there is no such note, when a note can't be read, or when the facts show another cause. `teams bot` also counts when the `teams` line is red, or when the new build's own note says Teams doesn't work.

Except for `opening`, the job keeps looking for the whole check, in case a cause that counts shows later, and lets nothing through when the daemon is down at the end or went down and came back by itself meanwhile. Then the release stays, and the job's log, `state/auto-update.log` in the bundle that started it, names each such line and why. Doctor still shows the lines red. Doctor can't tell yet why a note didn't get out, so a build whose notes the remote refuses isn't put back for that alone.

If an agent fails either check, the job puts the old binaries back and restarts the agents onto them without waiting for their turns, though never during a phone call it knows of. Doctor's `update` line then turns red, says which release failed and why, and stays red until another build is installed. The job doesn't try that release again; a newer one installs at the next lull. If the old build can't be seen running again either, the red line gives the commands that put it back by hand. An urgent release restarts each agent at once, unless it's on a phone call. If the agent's voice sense isn't connected, the job can't tell whether a call is on. It waits up to 2 minutes for it, then restarts the agent unless it had seen a call before. An agent that doesn't answer at all gets the same 2 minutes, except after a release that installed at a lull: then the job waits up to an hour. When any other installs before the half minute is over, a turn that starts just after gets what is left of it. If an agent is on a phone call for an hour before the job may restart it, or doesn't answer for an hour after a release that installed at a lull, nothing says the release failed: the job puts the old build back for now, says why on doctor's `update` line, and tries the release again after another hour. During that wait it looks every half minute too: once every agent answers and none is on a call, an urgent release is installed over the one that waits, and every agent is restarted onto it at once. Meanwhile doctor's `update` line names the newer release and what holds it. If the urgent one fails, the release it replaced is put back, and each agent is checked on that one too, since some never ran it. If one doesn't run well on it, the red line says so and names the last build that did, with the command that goes back to it and holds automatic updates for 7 days. The job doesn't look while it restarts an agent and checks it. That takes up to 12 minutes for the restart and about 12 for the check, plus the time doctor needs for each of up to 72 looks at the agent. It is twice that if another restart had just started that agent on the old build. Each agent takes its turn, and again when a build is put back, where one that doesn't say which build it runs is asked for about 12 minutes first. A look that fails is repeated half a minute later, and a failed priority check after 2 minutes. An install that keeps failing is repeated after 1, 2, 4, 8 and 16 minutes, then every half hour, or as soon as looks work again after six or more failed in a row in one run. An outage while the job waits to restart a busy agent doesn't bring the next try forward. When looks work and only the download fails, the half hour stays. Each run writes what it did to `state/auto-update.log` in the bundle of the agent that started it: which agents it saw running the new build, and which it didn't.

On a Mac where every agent runs on `ouro-v2`, the job also updates `ouro` each time it starts, through `ouro self-update --unattended`, and writes none of v1's launchd jobs. Between those starts it reads `ouro`'s tags every minute, the same way as `ouro-v2`'s, and runs another pass within a minute for a priority release, or after 1, 2, 4 and up to 30 minutes when a pass failed. An ordinary `ouro` release waits for the next start, and so does a priority one where `gh` isn't signed in. It leaves `ouro` alone where a v1 agent runs or where v1's own update job, `bot.ouro.updater`, is loaded. A failed `ouro` update never stops, rolls back or restarts `ouro-v2`. Doctor's `ouro` line turns red after three consecutive slow passes in any combination: no source answered, every install attempt timed out, the installed copy's `--version` check timed out, or the whole pass reached its 45-minute limit. A failure less than 50 minutes after the last one that counted doesn't count towards the three. A successful pass resets the count. A completed error turns the line red immediately, even if another source timed out. Four days without a check also turns it red. The next pass retries a timed-out install or rechecks an installed copy. After a rejection or rollback it waits for a newer release. The last result is in `~/.ouro-cli/auto-update-ouro.json`.

Between the install and the restart, doctor's `build` line isn't red for an agent or sense still running the old build: it names the release, says when it was installed, and says the job does the restart.

`"autoUpdate": false` in `agent.json` turns this off. Agents that start one install share its binaries, so any of them turning it off holds updates for all of them, and for `ouro` on a Mac with no v1 agent. The first build with this feature has to be installed once with `ouro-v2 update`; each release after it installs itself. On Linux and Windows, `ouro-v2 status` shows `auto_update: unsupported` and updates are manual.

With `autoUpdate` off, `ouro-v2 doctor` asks `gh` for GitHub release metadata without installing anything. Its `update` line says whether the installed release is current. If a newer release is out, it names both releases and gives the publication date when known. A newer release or a comparison it couldn't make shows as `unproven`, not red: neither stops the agent nor changes the setting. A failed automatic update that still needs attention stays red.

### Going back to an earlier build

`ouro-v2 rollback` puts back the build the last install replaced and restarts each agent onto it; running it again undoes that. Every install that replaces a build keeps it in `.ouro-v2-previous` beside the binaries, one build deep. For any other release, run `ouro-v2 update --version <tag>`. With `ouro`, that is `ouro rollback` and `ouro rollback <tag>`.

After either one goes back to an older release, or `rollback` goes from a source build to a release, automatic updates wait 7 days, or until someone runs `ouro update`, which installs the newest release. Doctor's `update` line gives the date. A build from before `rollback` existed doesn't wait; the command says so, and `"autoUpdate": false` keeps it. `ouro-v2 --version --json` shows the kept build as `previous` and the wait as `hold`.

### Everyday `ouro-v2` commands

**On a computer with `ouro`, type `ouro` and add `--agent <agent>` where there are several.** It runs these for you, so nobody needs `ouro-v2` or `--bundle` there. The commands below are for a computer without Node.js, a container, a test or a script.

With no `--bundle` or `--agent`, a command is about the agent whose folder you're in, or else the only agent on `ouro-v2` in `~/AgentBundles`. With several there it names them and asks for `--agent <agent>`. It never picks an agent that runs on v1.

For one message use `ouro msg --to <agent> --why "<who asked and what they said>" "<message>"`. Scripts using `run-turn` can pass `--why` too. Both accept `--from <name>` as a label. The receiving turn quotes these values as unverified text. They do not bind a friend or change access. The trust line distinguishes the default, an explicit `--trust`, a known sender and an unknown source, such as a message saved by an older engine.

When no daemon runs, `run-turn` runs the turn itself and says so on stderr. With `--json`, `data.mode` says who ran it: `daemon` or `local`, as `chat` does.

```bash
ouro-v2 doctor --bundle ~/AgentBundles/<agent>.ouro --json
ouro-v2 bundle inspect --bundle ~/AgentBundles/<agent>.ouro --json
ouro-v2 migrate-arc --bundle ~/AgentBundles/<agent>.ouro --export --json
ouro-v2 auth --bundle ~/AgentBundles/<agent>.ouro --provider anthropic --check --json
ouro-v2 up --bundle ~/AgentBundles/<agent>.ouro --json   # for a test's throwaway agent, see tools/lived-in/README.md
ouro-v2 status --bundle ~/AgentBundles/<agent>.ouro --json
ouro-v2 sessions --agent <agent> --json
ouro-v2 sessions --agent <agent> --show <session-id>
ouro-v2 run-turn --bundle ~/AgentBundles/<agent>.ouro --message "status check" --json   # one real turn on the live model, kept in the agent's record
ouro-v2 time-turns --count 100 --json   # time the engine on a throwaway agent; no real agent, no paid model
ouro-v2 restart --agent <agent> --json   # restart the daemon, and each sense whose code or settings changed
ouro-v2 cancel --agent <agent> --session <session> --json   # stop one running turn
ouro-v2 flight XY123 2027-03-04 --agent <agent>   # where a flight stands, and the call that watches it
ouro-v2 models --agent <agent> --json   # models the agent's credential can use, and which are newer than its lanes
ouro-v2 models --agent <agent> --test --json   # ask each model the lanes have, live, and say how to fix one that doesn't answer
ouro-v2 models --agent <agent> --use <model> --json   # test a model on each lane it moves, then switch; nothing changes if the test fails
```

To time the engine, idle or while the machine is busy, use `ouro-v2 time-turns`. It times the build you run it from, so to time a change run your branch's `target/release/ouro-v2`. It sends `--count` messages, one after another, to an agent it makes and deletes, with the offline model, so what it shows is the engine's own part of a reply. A run that is interrupted leaves its folder, `ouro-time-turns-…`, among the machine's temporary files. `run-turn` uses the agent's live model and keeps every turn in its record. With `--synthetic` the model is offline, and the turn is kept all the same.

After restoring `state/ouro.db`, you can list and read conversations without starting the daemon or recreating `state/sessions`. The list uses the database history where one exists and includes histories saved only on disk. It orders stored conversations by their latest journal entry and disk-only conversations by file time. Conversations with no known time come last, in session ID order. Counts and previews exclude refused turns. If a history needs the journal to check for refusals and the journal is unavailable, the command reports an error rather than showing unchecked messages.

A running daemon checks its lane providers' listings at startup and every six hours. When one lists a later release of a lane's model, the next Family turn is told once, with the `models --use` command; `state/models-told.json` remembers what it was told.

A pause or resume holds even when the daemon froze while writing to its database: it is saved in `state/pause.json`, which the daemon reads beside the database, and the later choice stands.

```bash
ouro-v2 senses --bundle ~/AgentBundles/<agent>.ouro --pause --json
ouro-v2 approvals --bundle ~/AgentBundles/<agent>.ouro --json
ouro-v2 mcp-serve --agent <agent> --synthetic
ouro-v2 acp-serve --bundle ~/AgentBundles/<agent>.ouro --synthetic
ouro-v2 down --bundle ~/AgentBundles/<agent>.ouro --json
```

### Preview scheduled history compaction

`ouro db compact --agent <agent> --dry-run --json` previews scheduled working output without changing records. If histories qualify, the result gives the command with `--apply-history <confirmation>`. Apply needs sole access to the database and mirror writers. It checks the selection again before writing. If the database is busy or the selection changed, preview again when it is idle.

History confirmation never prunes flight events. Ordinary `db compact` continues to prune only flight events and vacuum the database. To preview that operation, include `--retain-days` or `--max-rows` with `--dry-run`. Neither option can be combined with `--apply-history`.

After [14 full days](https://github.com/ourostack/ouroboros/issues/3604#issuecomment-8115941852) from the recorded end of a local task or its last watch, whichever was later, compaction replaces what the agent's own working tools printed (files, searches, web pages and lists of its tasks), failed or not, with a short note. It keeps every message, including guidance, sent messages, replies, delivery results, receipts and outcomes, and whatever an MCP server, a sense or a shell command answered, because that may be the receipt of something it sent. A history saved before this version has no local creation record, so it stays whole. It leaves ordinary, active, ambiguous and resumable sessions alone. A task needs a local creation record and a matching receipt for every turn. A job watch also needs the same finished job recorded when the watch ended.

`state/history-custody.json` says which database file this machine writes, and holds a number that goes up in both each time a scheduled task is created or ends here, or its history is saved. A backup made by `ouro-v2` leaves the number out, a database put back from another older copy has a lower one unless none of that happened after the copy was made, and one put back as a new file or on another machine has a different identity, so the histories it brought stay whole, even after it's used again. A restart or a crash changes neither. A disk that can't identify files leaves every history whole.

The report separates changes in stored JSON and mirror lengths from reusable SQLite pages and the change in allocated bytes for the database, its WAL and SHM files and the mirrors. Allocated space may increase or be unknown. A conflicting mirror stays intact without blocking unrelated histories. A busy checkpoint, failed vacuum or pending mirror means the operation only partly succeeded. SQLite remains authoritative. The result lists what went wrong, and any old session file an interrupted run set aside in `state/sessions/.retaining-*`. Preview again to retry a matching or missing pending mirror without shortening the history twice. If a different file wins during publication, keep it and inspect any displaced copy named in the error before retrying.

Keep answered A2A messages' `transport_meta` whole. The [peer board](crates/ouro-arc/src/now.rs) still reads the newest board and the latest contact time, which can come from different messages. Answering a message does not retire that evidence.

### Daemon lifecycle & OS supervision (`ouro-v2`)

For an agent in `~/AgentBundles` or `OURO_AGENT_HOME`, plain `ouro-v2 up` sets up automatic startup. On a Mac, the LaunchAgent `bot.ouro.v2.<agent>` starts the daemon at login. On Linux, `up` enables the systemd user service `ouro-v2-daemon-<agent>.service` and asks `loginctl` to start your user services at boot and keep them running after logout. If that fails, `up` says how to enable it. On Windows, `up` adds `ouro-v2.<agent>` to the startup list of the person who ran it, so the agent starts when they sign in. Task Manager shows it under Startup apps, where they can turn it off. [Starting before anyone signs in](#start-a-windows-copy-before-anyone-signs-in) takes more setup. A locked disk, keychain or vault may still need someone to sign in. `up` changes no power or automatic login settings.

Run `up` again after an interruption. It finishes setup without replacing a running daemon. `ouro-v2 down` stops the service until the next `up` or automatic start. It also stops a daemon that is still starting, such as one waiting for a busy database. Flags that ask for a different setup, such as `--addr`, `--lane` or `--credential-stdin`, don't install a daemon service. Synthetic agents get no jobs.

If `down` reports `still_running` while a scheduled turn or final bundle sync finishes, `up` waits up to a minute for the daemon to stop. `up --foreground` refuses right away. The old daemon keeps the bundle's startup lock through final cleanup, even after its descriptor and socket are gone. While it is stopping, `status --json` reports `data.status: "stopping"`, `data.ready: false` and `data.can_answer: false`. Once `data.daemon_running` is false, you can run `up` again. The first `down` after you update by hand stops a daemon that still runs the older version, which can report that it stopped while its process goes on: wait until that process itself has exited. A leftover lock file or owner stamp does not block startup after a crash: the lock must still be held by the identified process.

Without a service, `ouro-v2 up` detaches by default (spawning `ouro-v2 up --foreground` — on Windows via PowerShell `Start-Process`) and starts the loopback Control API plus the in-process habit scheduler. Pass `--foreground` to supervise it yourself. If the daemon stops before it answers, `up` says so within seconds, with the reason the daemon left in `state/daemon.start-failed.json`. A daemon that is only slow gets the full minute. A bundle whose socket path is too long is refused before anything starts, saying by how many bytes. On native Windows, the daemon serves `<bundle>\state\sense.sock` as an AF_UNIX socket on Windows 10 1803 and later (older Windows runs without it), and a sense started with `--sense-socket <that path>` connects; a pipe name or a whole `\\.\pipe\<name>` path there opens that pipe. The socket file keeps the permissions of the bundle's `state` folder, where Unix sets `0600`. A stopping daemon removes that file only while Windows still reports it as the very file it made. After a crash or a power loss, `up` removes a file at that path only when it is an AF_UNIX socket, `state/daemon.json` records this path and this file's id for a daemon whose process is gone, and nothing answers on it. Anything else is kept, and `up` asks for a `--sense-socket` path where nothing exists.

A daemon can freeze and keep running, and launchd and systemd only start one again after it exits. For an agent kept in `~/AgentBundles` (or `OURO_AGENT_HOME`), `ouro-v2 up` writes a job that runs `ouro-v2 mind` every minute, even when a service calls `up --foreground` directly. `--check` and synthetic runs skip this job. On a Mac the job is the LaunchAgent `bot.ouro.v2.<agent>.minder`. On Linux it's the systemd user timer `ouro-v2-minder-<agent>.timer`, which runs only while you're logged in unless `loginctl enable-linger` keeps it going. Windows has no such job yet, and `mind` says so there.

Each look gives the daemon 30 seconds to answer `/v1/health` (`--wait` changes that) and checks that its scheduler went round in the last 5 minutes (`scheduler_tick_ms_ago`). Any answer counts as alive, even a 503 from a daemon with too many callers. After three failed looks in a row, each at least 45 seconds after the one before, the minder stops the daemon with SIGKILL and has it started again: by launchd where a LaunchAgent runs it, by `up` where a plain `up` did, or by the systemd service it runs in. It first checks that the process is this agent's daemon and that one of those will start it. If not, it stops nothing, and `mind` fails and says why.

A daemon short of processor time or memory can miss a look and still be working, so a look with no answer also reads `state/progress.json`. The daemon writes that file every 10 seconds: how often its loops went round, when it last answered anyone (even too late), when its scheduler last got through a step, and when it wrote this. What the look finds decides what happens, and `minder.log` says what it went by and how old the record was:

- **It moved since the look before, and did both of the others in the last 5 minutes:** the log says "slow, not frozen", and that look is look 1 of 3 again. Two more looks without a move stop it, and the log then says "frozen for 2 looks after" however many slow ones.
- **Nothing moved, or there is no record of this daemon's that can be read:** the look counts as frozen, so the third stops it.
- **It moved but had answered nobody for 5 minutes:** it is stopped at that look if at least two before it had no answer either.
- **It moved but its scheduler stood still for 5 minutes:** the look counts as frozen.

If the daemon can't write the file, its own log says so once (`progress_not_written`).

If the restart fails, `mind` says so and keeps trying until a daemon answers or someone runs `down`, even if the old process took several tries to stop. It lets systemd handle its own restarts. If the service fails with `start-limit-hit`, the minder clears that service's failure and asks the same systemd manager to start it again. It starts an inactive service only to finish a start request interrupted or refused after clearing the limit. Turns go on from their last saved step. When the same build freezes twice in ten minutes, the minder first puts back the release before it, as `ouro-v2 rollback` does, but only when that release is older.

If an agent of the same name elsewhere already has the job, `up` leaves it alone and says so. A daemon stopped with `down` stays stopped, unless a change set with `undo-later` (below) is undone. The minder writes to `state/minder.log` (the journal on Linux) only when it finds something wrong, and keeps its count in `state/minder.json`. To stop minding an agent, unload or disable that job; the next `up` puts it back.

Before a change that could cut the agent off, such as a setting, a restart or the network, set how to undo it:

```bash
cp agent.json state/agent.json.saved
ouro undo-later "cp state/agent.json.saved agent.json" --what "a new model"
# make the change and see it work, then:
ouro undo-later keep
```

Without `keep`, the change is undone after 5 minutes (`--minutes` changes that). The minder job above runs the undo, so it works with the daemon dead, and after a reboot it runs once you log in. On Linux without `loginctl enable-linger` it also stops when you log out, and `undo-later` warns of that. It uses the folder and `PATH` that `undo-later` was run with. If a daemon ran when the undo was set, the undo command can leave it out: afterwards the minder starts one if none runs, and restarts one that started with the change, trying for 10 minutes unless someone runs `down`. A `down` before the undo ran may be part of the change, so it doesn't stop that. A change set while an older one waits may build on it, so when the older one is undone, the newer one is undone first. If the newer undo fails then, it is tried again, and once it works the older undo runs once more, so write an undo that can run twice. It doesn't run once more when you have set another change since; the agent is told to look instead. `undo-later` refuses a change in the last 2 minutes before an older one is undone, and names the `keep` that clears the way. The agent gets a turn that says what was undone and when. When the undo itself fails, the agent is told why, `mind` fails with `undo_failed`, and the undo is tried again until it works or `undo-later keep` leaves the change as it is. The undo command is kept in `state/undo.json`, which only its owner can read. `undo-later` sets nothing, and says so, for an agent that has no minder: on Windows, or kept outside `~/AgentBundles` and `OURO_AGENT_HOME`.

On Unix, a foreground command of a turn runs in a process of its own (`ouro-v2 run-command`, which only the daemon starts), so it goes on when the daemon restarts, updates or crashes. The next daemon waits for it and the turn goes on with its result. `state/commands` holds what was asked and how it stands until the step is saved, or for up to an hour when the turn ended before that. `ouro-v2 down` and Ctrl+C end these commands. Those of a sub-agent, of a habit started with `run_habit_now`, or of a turn that goes on after an approval still end with the daemon.

On Windows, the daemon starts a foreground command inside a job that stops its process tree when the daemon dies. A short-lived observer watches a separate, enclosing job and records exit in `state/foreground-jobs`. A replacement daemon waits for proof of exit before the affected conversation or scheduled task runs again. `waiting_for_foreground_exit` in the daemon's status lists sessions still waiting. Other sessions and background jobs can continue.

If both the daemon and observer die before recording exit, a session can stay in doubt. A new boot counts as proof only when the same host reports a changed boot sequence and either reset uptime or newer Windows records for both a full boot and an operating system start. A missing process, elapsed time or a boot attempt alone does not count. Stopping a command cannot undo work it finished before the crash.

On a Mac, `ouro-v2 doctor --json` warns when the agent's LaunchAgent isn't loaded and its user's desktop is missing or can't be checked. `ouro-v2 restart` checks the same `gui/<uid>` domain before it unloads anything.

When a turn is cancelled or a command runs out of time on macOS or Linux, the command's process group and its identifiable descendants get a quarter of a second to clean up before they are killed. Workers that still hold the command's output open after it ends get the same. A worker that joined another group is stopped individually, leaving unrelated commands alone. What they start in that time is stopped too. A worker that left the group and lost its parent before it was found may no longer be identifiable. If the system refuses to stop any of them or they can't be listed, `shell` answers `sandbox_cleanup_failed`. A command in a container is stopped at once.

### Windows shell below Family trust

In the account that runs this copy, run `ouro-v2 doctor --bundle <path> --windows-shell install` once. It creates one AppContainer profile and adds one access entry on the bundle folder itself. `ouro-v2 doctor --bundle <path>` checks both and tests network denial against a local listener with Windows' `curl.exe`. The shell refuses if either is missing or isolation cannot be confirmed. Before removing this copy, run `ouro-v2 doctor --bundle <path> --windows-shell uninstall` in the same account to remove both.

Run foreground commands from the bundle root. Windows may prevent `cmd` from starting another program. Simple `hostname` and `curl.exe` commands run directly with the Windows `registryRead` capability for Winsock initialization. Compound commands use `cmd` with no capabilities. The folder entry permits traversal, reading the root folder's attributes and synchronizing on its handle. Nothing inside inherits it. Commands have no network capabilities and get no access to bundle contents, including `state`. Use the file tools for permitted workspace files. Other working directories and background commands stay unavailable in the native sandbox. Family commands still run as the owner.

### Start a Windows copy before anyone signs in

Windows Task Scheduler can start `ouro-v2 up --foreground` at boot, with nobody signed in. This starts the daemon. Start external senses separately. If the sandbox is unavailable, the shell stays closed at the default trust.

**1. Check the account and files.** Use a native Windows x64 install and fixed local paths. Have the machine owner provision a dedicated standard local account with **Log on as a batch job** and a non-expiring password. Task Scheduler keeps the password. The registration script does not change account rights or file permissions.

The account needs read access to the install and the lane's provider file, and write access to its bundle. Keep the provider file outside the bundle. Limit both to the account, Administrators and SYSTEM. Don't rely on a desktop keychain, EFS-encrypted files or mapped drives.

**2. Register it and try it.** Stop anything else that runs this bundle. In elevated PowerShell, run [Register-OuroStartup.ps1](tools/Register-OuroStartup.ps1) from the `engine` folder of the source your release was built from. The last line starts the daemon now.

```powershell
$exe = 'C:\Program Files\Ouro\ouro-v2.exe'
$bundle = 'C:\Ouro\keeper.ouro'
$password = Read-Host 'Password for the local Keeper account' -AsSecureString
$task = .\tools\Register-OuroStartup.ps1 -Account Keeper -Password $password -Executable $exe `
    -Bundle $bundle -CredentialFile 'C:\Ouro\provider.json'
Start-ScheduledTask -InputObject $task
```

**3. Check the copy.** Look for `data.daemon_running` and `data.ready`, both `true`. A running task alone isn't enough. The first start can take a minute while Windows sets the account up.

```powershell
Get-ScheduledTaskInfo -TaskName 'Ouro-v2-keeper.ouro'
& $exe status --bundle $bundle --json
```

**If it doesn't start:** check `LastTaskResult`. `267011` means the task has never run. Windows can accept a task even when the account can't log on as a batch job. Have the machine owner check that policy and the account's file access. Run `& $exe up --check --bundle $bundle --credential-file 'C:\Ouro\provider.json'` as the task account before retrying. Don't print `state\daemon.json`: it holds the control token.

**If it crashes:** it stays down until the next boot, or until you run `Start-ScheduledTask -TaskName 'Ouro-v2-keeper.ouro'`.

**To stop it:** run `& $exe down --bundle $bundle` as administrator. To stop it starting at boot too, run `Disable-ScheduledTask -TaskName 'Ouro-v2-keeper.ouro'`. To retire it or change its paths, stop it and run `Unregister-ScheduledTask -TaskName 'Ouro-v2-keeper.ouro'`. The files stay, and so do the account and its batch right.

**Check a real restart once on each machine.** The operations owner must restart it, leave everyone signed out and use a remote shell to confirm a new daemon since boot, the expected account in Session 0, both checks in step 3 and a provider reply. The [Windows release check](tools/lived-in/README.md#windows-startup) tests registration and starts the action on demand under the runner account. It cannot prove a real boot.

### Where a provider credential lives (`ouro-v2`)

`ouro-v2` takes a credential given at `up` with `--credential-stdin` or `--credential-file`, or reads the lane's stored credential. It checks the OS keychain first (on Windows, a file only that Windows account can open) and restores a missing copy from the agent's vault when possible ([how](../docs/auth-and-providers.md#provider-credentials-on-v2-when-the-keychain-loses-them)). It runs no `ouro` for this.

`ouro auth` replaces a credential and tells the running daemon, so the next turn uses it without a restart; `--from-vault` takes the provider's current vault copy without writing it again ([how](../docs/auth-and-providers.md#replacing-a-v2-agents-credential-while-it-runs)). `auth --check` reports only a lookup.

`ouro-v2 doctor --probe` reports missing or unreadable backups under `custody` without showing any value, and tests each Copilot backup separately against `/models`. A refusal turns `custody` red even when the lane answers. An inconclusive check is unproven, not a reason to replace the backup. For the other providers, a readable copy proves storage, not acceptance by the provider. Doctor opens the agent's vault only for the bundle at `~/AgentBundles/<agent>.ouro`.

`sense-a2a` keeps the agent's A2A key the same way: each start saves a copy in the vault, and a start that finds the key gone gets it back from there ([a v2 agent's A2A key](../docs/auth-and-providers.md#a-v2-agents-a2a-key-when-its-machine-loses-it)).

### Keep the bundle on its git remote

Before `ouro hatch` opens a new v2 agent's first chat, `up` makes one private copy of the files hatch created, including its identity, configuration and friend records. It uses the account signed in to `gh` on github.com. It checks the repository's owner and private visibility before pushing, then checks the remote commit. `state/first-backup.json` keeps the receipt. With no account, the agent still starts: run `gh auth login --hostname github.com`, then `ouro up --agent <agent>` to retry.

To restore the initial files, run `gh repo clone <owner>/<repository> ~/AgentBundles/<agent>.ouro` using the repository `up` printed, then unlock the vault or reconnect the provider. The copy excludes local state, including the live database and unlock material. It doesn't include later changes or turn on periodic sync.

With `"sync": {"enabled": true}` in `agent.json`, the running daemon commits the bundle, merges what its remote has and pushes, when it starts and every 15 minutes. `remote` and `branch` default to `origin` and `main`. If another writer commits locally or pushes first, sync retries up to three times in the same pass. A failed pass is tried again 3 minutes later. A file that disappears while Git stages it is staged again in the same pass. A file both sides changed is settled by itself when one side's copy is an earlier version of the other's, not one it went back to: the later one is kept. Any other file both sides changed waits for the agent, and sync changes no files. It never force-pushes the branch, never makes a first push to an empty remote, and leaves out files over 50 MB and git repositories inside the bundle. It pushes nothing until the bundle's `.gitignore` lists `state/`. `ouro-v2 doctor` has a `sync` line with the last push and the repository's size. One known transient failure is reported without turning red; two failed tries in a row, a conflict or another problem needing intervention turn it red. While a sync is running, the line says since when and at which step; an hour after the last one finished, that line is red, and it asks to check the daemon only when no sync is running. A push over 200 MB gets a warning. If a file is edited in place at the moment a merge replaces it, the edited copy is kept in `state/bundle-sync-kept` and `doctor` says so.

A script that is still being changed waits, because the agent's other machines run what the branch has. A changed script leaves once nobody has touched it for 30 minutes, or as soon as someone commits it in the bundle, and scripts that use each other leave together. That is a delay, so an edit left half-done for longer still goes. Meanwhile each pass saves it to `refs/ouro/unfinished/<machine id>` on the remote, which no machine checks out, and `ouro-v2 doctor` names it. After losing a machine, find its ref with `git ls-remote origin 'refs/ouro/unfinished/*'`, fetch it with `git fetch origin <ref>` and take the scripts from `FETCH_HEAD`.

If `ouro-v2 doctor` names files under `state/`, save any edits that exist only in the index before following its instructions. Removing a file in a later commit still sends the earlier commit, even on a merged branch. For unpublished commits, pause sync and fetch the configured branch. Check that `git merge-base HEAD origin/main` (substitute your remote and branch) still gives the base doctor shows and that nobody shares the commits after it. Only then use doctor's soft reset to combine those commits, untrack `state/` and resume sync. For files only staged or already on the remote, untracking them is enough. The files stay on disk and existing remote history stays intact.

If a local commit stops before it updates the branch, sync can retry the unchanged staged files on the same parent. Files still excluded from sync do not block that retry. If an interrupted update leaves changes that sync cannot safely attribute, sync stops before staging them on the next pass. Check `git status`, compare the index and working files with `HEAD`, and settle the changes. If Git reports a merge in progress, review both sides with `git diff --ours` and `git diff --theirs`, stage your resolution and commit it. If doctor says the checkout differs outside the conflicts, save any unsaved edits separately before restoring the affected paths from `HEAD`. Merge the remote branch, resolve the conflicts, reapply your edits and commit. Sync resumes once the working tree and index are clean.

### One agent on several machines (`ouro-v2`)

An agent whose bundle has `sync.enabled` in `agent.json` can run on several machines at once. Every copy can run everything, and none is in charge. For each habit, scheduled task and iMessage or mail chat, the copies work out the same order. The first acts at once; each later one waits 45 seconds longer and acts only if the work isn't done by then. A copy that is working on something holds the others off only while the work gets on: its transcript, a command's output, a sub-agent's steps, an MCP server's progress reports or the model's answer grows. After 3 minutes without growth, the next one goes ahead. A command or a wait that says nothing for longer is left alone until its own time limit, and the 3 minutes count from there. An iMessage or mail message that waits because every turn on its machine is busy holds nobody off, and that machine asks the others again before it starts it. When a copy comes back and finds a habit or recurring task it was cut off in more than a day ago, or before the start of a busy copy's note, it can't tell whether another copy finished that run. It gives the run up, `ouro-v2 doctor` says so, and the next one runs as usual. Just before a copy answers an iMessage, it reads the chat. If a newer message from the agent is there, it waits up to 3 minutes for the other copies to say whether that was the answer, and keeps quiet if it was. When a reply can come late or twice is set out next.

#### Work that belongs to one machine

A scheduled task belongs to the machine it was made on, because its files are probably there. A habit's file is the same on every machine, so it says where it belongs: `machine: <name or id>` in its frontmatter, or `tune_habit` with `machine`. A habit that names no machine runs on any copy, in the order above. `list_scheduled_tasks` shows the machine of each task and habit.

When the agent creates `habits/<id>.md` with its file tools, `habit_origin` in the frontmatter records the requester, chat and request time, or that the agent made the habit itself, during a habit or scheduled run. Editing or tuning the habit keeps that line. It travels with the file, so another copy can see the context without the original chat history. Only the agent's own and Family runs see it, and it doesn't choose or restrict who can receive a message. Older habits, files written outside the tools, and habits made in a turn from nobody the agent knows by name get no attribution.

The other copies leave that work alone while the machine's note is less than 3 minutes old, even if the machine is busy or restarting. After that any copy runs it, so a machine that is off holds nothing up. If the machine's own run stands still for 3 minutes, another copy takes that over too.

A copy that can't reach the bundle's git remote, or can't read a note because it lacks the key, can't tell whether that machine is up. It leaves the machine's work alone until it has read the notes and seen the machine go quiet, so the work runs late if the machine died meanwhile. `ouro-v2 doctor` then has a `waiting` line with the work and the reason. Work that names no machine, and messages from people, don't wait for this. With `sync` off or no remote in the bundle's git, the copy counts as the only one and runs everything.

A background job and its watch stay on the machine that started them. Another copy never acts on a copied process id: `job_kill` there says which machine it runs on.

**After a restore**, `ouro-v2 doctor` names watches and cut-off turns waiting for a machine it can't hear. A watch's turn is listed with it. A watch past its expiry is named only if it has a cut-off turn. If a watch is no longer wanted, cancel it with `cancel_scheduled_task`; its machine stops it when it is back. Work whose origin the backup can't identify is grouped under `machine unknown`. Silence never ends it. If the machine is permanently lost, a Family member can say so to the agent, or the agent can decide in a Family turn. Use `declare_machine_lost` with `machine` set to the id from Doctor, the machine's name or `machine unknown`. The answer gives the last contact and what to check and start again. Nothing restarts automatically. Habits, ordinary tasks and messages still follow the rules below.

The declaration covers work made before it, not a permanent ban on the machine. Repeating it after the machine returns and takes new watches ends those too. Copies share the declaration in their encrypted Git notes. A returning copy reads them before resuming old work. If it is running but cut off, its old watches carry on until it reconnects, so one you restart can act twice. Without a shared remote the old machine won't know.

**Pause a watch without cancelling it.** On the machine shown by `list_scheduled_tasks`, use `tune_watch {"id":"<watch-id>","status":"paused"}`. The scheduler saves the pause, stops the job and holds even an already queued wake across restarts. If a wake is running, wait for that turn to finish and try again; to load a changed script, `restart` below needs no wait. The board and task list say `paused`. Stopping a process by hand does not save a pause.

Set `status` to `watching` with the same id to resume. The watch keeps its unread output or events, pending matches, remaining wakes and original expiry. The scheduler starts a stopped command afresh under its original policy, so scripts need their own checkpoint to keep progress outside the watch. If the deadline passed while paused, the scheduler settles the watch on resume without starting the command. An expired event watch keeps confirmed matches but skips the unread event backlog, whose lines may be undated. `cancel_scheduled_task` ends a paused watch permanently.

**Change what a watch is set to.** `tune_watch {"id":"<watch-id>","max_wakes":10,"expires_in_minutes":20160}` changes only what it's given: `max_wakes` (those already used count), `expires_in_minutes` (from now), `debounce_seconds`, `portable`, or `target_sense` with `target_conversation_id`. `shell` takes the same settings when it sets the watch. A watch whose last wake is on its way has stopped its command, so give the settings with `"status":"restart"`, and the chat it wakes can't change while a wake is running.

**Load a changed script.** `tune_watch {"id":"<watch-id>","status":"restart"}` stops the watch's command and starts the same command again from the top, in one call. It works from the turn the watch woke and keeps the id, expiry, wakes used and prompt. The request is saved, so it still happens if the daemon stops first. The scheduler usually starts the new copy within seconds, even during that turn. While the agent is paused, the old copy is stopped and the new one starts once the agent is unpaused. If the old copy printed matching lines no turn has had, the latest 20 wake the agent first, after the current wake turn, and count as usual (like every wake, it says how many more matched before them); if they use the last wake, the watch ends there. Lines the new copy prints again are marked as maybe old news and use no wake. A watch whose script has ended can be restarted from the turn that tells of it, as long as it has wakes left. One that has used all its wakes or expired can't.

When `schedule_task` or `shell` with `wake_on` sets an alarm, `related_alarms` lists the other alarms that name the same work, the one that rested most often first. The same work is a card on one of the agent's desks (`track/slug`), or a GitHub issue or pull request as a link, `owner/repo#123`, `PR 123 on owner/repo` or `gh pr view 123 -R owner/repo`. `fired_24h` counts the turns the alarm started in the last 24 hours. A run started again under the same time counts once, and a match delivered inside a running turn doesn't count. `rested_24h` counts those that ended in `rest`, except after a wait for approval. The turns of an alarm made on another machine are recorded there, so its entry says the counts aren't known. Habits, paused watches, and watches another machine keeps, aren't listed. A guest sees only alarms from the same chat, and only by GitHub item. An alarm that only wakes the handed-off job that set it says so in `wakes`, here and in `list_scheduled_tasks`, and names the job to a turn that may see it. Nothing is cancelled automatically: pass an alarm's `id` to `cancel_scheduled_task` to stop it.

**Cancel a watch without losing what it found.** `cancel_scheduled_task` stops the watch's job and reads its output one last time. If lines matched that no turn has had, the answer has the latest 1,000 of them, or 100 KB, in `unsent_lines`, and nothing wakes the agent for them later. Lines that a command started again had already printed in an earlier run may be old news, so they come apart from the others, in `unsent_repeats`, with limits of their own. `unsent_left_out` says how many more matched and are left out, before those or between them. A guest's turn with less trust than the watch gets only how many there are, and why. Lines a turn is still working on when you cancel aren't among them, even if that turn then fails. A watch another machine runs answers the same way. If that machine can't be heard, the cancel is saved for it, and cancelling the watch again once it has stopped gives the lines. The lines stay saved, so if the answer is lost, cancelling the same watch again gives them again.

Commands started by `shell` get `OURO_SESSION_ID` so shared tools can group log entries by session without recording a chat ID or contact details. Foreground commands, background jobs and `wake_on` watches from the same session share one opaque value. It stays the same across restarts and agent renames as long as the agent keeps its local database. A relaunched watch keeps its starter's ID even if it wakes a different chat. Any command can change its environment, so never use this value to grant access.

They also get `OURO_TURN`, which says how far their turn is trusted, so `ouro mcp call` and `ouro-v2 mcp call` from an agent's shell do no more than a tool call in that turn could. Details that are broken, or that outlived the command's time limit, count as a friend's; with none, a person at a terminal is asking. This prevents mistakes and isn't a security wall, since a command can change its environment. A coding session `coding_spawn` starts keeps its turn's trust the same way; one in Orca, which passes no environment on, is found by its pane when it runs `ouro mcp call`.

On Unix, foreground commands, background jobs and `wake_on` watches start with `umask 022`. New files normally get `0644` and directories `0755`. A command can set a stricter mask, such as `umask 077` for private output. `write_file`, `append_file` and `apply_patch` give new files and folders the same `0644` and `0755`, except among an agent's own files, where the daemon's umask decides. Those are any agent's bundle and what this agent's bundle links to from its top folder. A git checkout inside a bundle or a linked folder still gets the usual modes, except under `state/`; the bundle's own repository doesn't count. So does a linked folder that is in a checkout, unless this agent's bundle is in that checkout too. A bundle that a project ships in its checkout is the project's. A repository of the whole home folder, or of `~/AgentBundles`, doesn't count as a checkout. A file that is written over keeps its mode, and one that a patch moves brings its mode with it, closed to other accounts when it comes from elsewhere into an agent's own files. MCP servers keep the daemon's umask.

**Long jobs, out of the chat.** `hand_off` moves a long job out of the chat it was asked for in, so the agent can go on answering there. The job is a scheduled task with a session of its own, `scheduled:<id>`, so it survives a restart. It carries what to do, what done means, the person's exact words, the chat and thread to answer in, and the plan it is part of (`part_of`), which it is told to read first. The answer names the card it is for, or says that the ask is on no card yet. A job handed off without one starts all the same, and the agent is asked to look for one. When the job ends, asks something or goes quiet, that news is put in the chat it was asked for in as an ordinary message, once each: the turn running there reads it at its next step, or it gets a turn of its own, and that turn decides what to say. What the job itself sends to a person's chat goes there the same way. A person's text goes ahead of it. A job asked for outside any chat wakes the session that asked, or is told in the turn it is already in. An answer (`hand_off` with `id` and `say`) starts the job again in the same session, and so does telling one that ended to go on. A job that stops early comes back with the reason. News that a chat's turn was refused or cut off with is still owed, as a person's text is. If the reminder of an asker with no chat is refused or keeps failing, the job stays on the now board until it is told to go on or is cancelled. What a model refused isn't put to one again: that turn is given the job's id, not its brief. It reads who said no, the provider's category, which steps were finished and that nobody is on the job now, and is asked to write what comes next on the job's card. A refused job doesn't start again by itself: what it was told while the refused turn ran is kept until it is told to go on. With `tries`, several copies do the same job, and their results come back together. A job is quiet when it finishes no step for `scheduler.detachedTurnIdleMinutes` in `agent.json`, 15 minutes unless set. `list_scheduled_tasks` shows the jobs, and `cancel_scheduled_task` stops one. A handed-off job stays with the machine it was handed off on, as a background job does.

When `answer_to.in_reply_to` names a known main-chat message, the job answers in the main chat unless someone has already started a thread under that message.
**A coding tool can do the job instead.** Name one under `codingTools` in `agent.json`, as four shell commands, and `hand_off` takes its name as `to` and a folder as `cwd`:

```json
"codingTools": {
  "kit": {
    "start": "~/bin/kit-job start",
    "status": "~/bin/kit-job status",
    "say": "~/bin/kit-job say",
    "stop": "~/bin/kit-job stop"
  }
}
```

This `~/bin/kit-job` works for any tool that reads a prompt from its input, writes its answer to its output and can go on in a session it had before. It needs `tmux` and `jq`. Put your tool's own command where it says `kit --session`:

```sh
#!/bin/sh
# kit-job start|status|say|stop
dir="$HOME/.kit-jobs/$OURO_JOB"
works() { tmux has-session -t "=$OURO_JOB" 2>/dev/null; }
case "$1" in
start | say)
  if works; then echo "it is still working; say it when it stops" >&2; exit 1; fi
  mkdir -p "$dir" && cd "$dir" || exit 1
  printf '%s' "$OURO_TEXT" > in
  rm -f code
  tmux new-session -d -s "$OURO_JOB" -c "$OLDPWD" \
    "echo x >> '$dir/turns'; kit --session $OURO_JOB < '$dir/in' > '$dir/out' 2> '$dir/log'; echo \$? > '$dir/code'"
  ;;
status)
  cd "$dir" || exit 1
  if works; then
    tail -n 5 log | jq -Rs '{state: "working", text: .}'
  else
    code=$(cat code 2>/dev/null || echo "code missing, so it was killed")
    jq -Rs --arg code "$code" --arg log "$(tail -n 5 log)" --arg turn "$(wc -l < turns)" \
      '{state: "stopped", text: ., turn: $turn} + if $code == "0" then {} else {why: "exit \($code): \($log)"} end' out
  fi
  ;;
stop) if works; then tmux kill-session -t "=$OURO_JOB"; fi ;;
esac
```

- Every command runs in `cwd` with the job's id in `OURO_JOB`, and has two minutes. The turn that hands the job off waits for it, so do slow work, such as installing packages, in what `start` leaves running. It fails by exiting with anything but 0, and what it printed last goes back to the agent as the reason. It gets the daemon's environment, so a program your login shell finds may need its full path.
- `start` gets the whole brief in `OURO_TEXT`. Pass that on in a file, as above: inside a `tmux` command line it would be run as shell code. The tool is ended with the command unless it runs somewhere that lasts, such as `tmux` or the tool's own service. If the first line `start` prints is a name for the session, the other three get it as `OURO_HANDLE`; without one they get the job's id there.
- `status` prints `{"state": "working", "text": "..."}` until the tool has replied to what it was told last. `stopped` then puts the reply in `text`, and a `why` when it stopped early. `asking` puts a question there, if your tool can tell one from a result; otherwise the agent reads it in the reply. `turn` is anything that changes with each reply, so the same words twice are told twice.
- `status` runs about every 10 seconds. The job counts as moving when it prints something new, and any other key may be in there for that.
- `say` gets an answer, or more to do after a reply, in `OURO_TEXT`. `stop` ends the session. It runs when the job is cancelled, which is also how the agent closes one that is finished, and when `start` was cut off. It may run twice, so let it succeed when nothing is left to stop.

With `tries`, all copies start in the same `cwd`, so for work on code have `start` give each a worktree named after `OURO_JOB`. The agent is woken as it is for its own jobs, and `list_scheduled_tasks` shows the last thing each tool showed. No sandbox confines these commands, so only a turn with Family trust can use them.

A task switched off (`enabled: false`) on one copy is off on that copy only. Cancelling it ends it on all of them.

**Who can read an agent's files.** Whatever umask it was started with, the daemon keeps `state/` at `0700`, which closes everything in it to other accounts, and makes its database, job logs, exit files and conversations `0600`. When it starts, it closes `state/`, the database and the folders that hold these if an older version left them open, and `ouro-v2 doctor` is red while others can still get at one. If one of them is a link to a place others can open, `doctor` names that place and leaves it to you. MCP servers keep the daemon's umask.

**A copied database.** You can set a new machine up from a copy of another's `state/ouro.db`. The database remembers the machine it was on, so the daemon that opens the copy leaves the old tasks, jobs, watches and unfinished turns to that machine. On iMessage and mail the copies settle who answers what is still owed. Elsewhere, a message the old machine was in the middle of answering, or had failed to answer, follows its sense: once that sense has been off there for 3 minutes, or that machine has been silent as long, the new machine answers, unless an answer may already have gone out. The old machine drops an answer it could not send once the new one has given one. For this to work:

- Update the first machine, and let its daemon start once, before you copy the database. An older build doesn't write down which machine it is.
- Open the copy first with a build that writes down whose jobs and turns they are, which v2-alpha.74 doesn't. Otherwise the copied jobs and turns count as the new machine's own.
- Leave `~/.ouro-cli/machine.json` out of the copy. Two machines with one id count as one copy.
- Update both machines. An older build doesn't know that work belongs anywhere, and can still run it after 45 seconds.

`cargo test -p ouro-cli --test ouro-cli two_machines -- --ignored` checks this with two real daemons on one machine. It takes about 15 minutes.

#### Sending through another machine

`send_message` and the Control API's send work on every copy, wherever the sense is connected. When it isn't connected here, this copy leaves the message for a machine that has it, sealed on the bundle's git remote under `refs/ouro/calls/`, and waits for the receipt, which comes back under `refs/ouro/answers/` with `via` naming that machine. It usually takes 10 to 20 seconds, because each machine looks for messages every 10 seconds. `sense_status` shows where each sense is connected. Files go up first, sealed too, under `refs/ouro/files/`, and may take 3 minutes more. Every ref is removed once the message has its receipt.

The answer says "Nothing was sent" only when that is certain. If the other machine hasn't answered after 3 and a half minutes, the message is taken back and the answer says it may have gone out. Until the call is settled, `refs/ouro/unconfirmed/` keeps, encrypted, which machine was asked and a digest of the message, never its words, so a copy taking over knows which machine to ask, even about a message that was taken back. The same message from the same session within 20 hours, with the same files if it had any, asks about that one again, and brings its receipt or sends it once; anything else is a new message. A machine refuses a message left more than 3 minutes ago, so one that wakes up hours later sends nothing old. This needs the machines' clocks to agree to within a minute or so.

When a turn changes machines, the copy checks both the original send and the key it would have used to send for the other machine. An outstanding call is not permission to try a message already attempted here. If the records disagree, the key was used for a different message, or an earlier attempt has no receipt, check the chat with `peek_session` before sending again. The 20-hour window is for new calls with the same words; it does not settle the original call. The copy also looks on the git remote for a send that another machine left there, even when the sense is connected here, so a third machine doesn't send it again. If the remote can't be reached, a message whose sense is connected here still goes out, unless the same chat's turn, or the same run of a habit or task, was cut off on another machine and nobody has finished it: then the answer says it may have gone out, and the same message stays held, in later turns and after a restart, until the remote has been read or 20 hours have passed. When a later turn gets the receipt of an earlier send, `receipt_of` says that it went out once in all, maybe only just now, also after a restart, and making the same call again sends it (with a new `idempotency_key` if you gave one). Each run of a habit or scheduled task sends its own message, even when its words are the same as the last run's.

When a connection closes before the first write, or iMessage confirms that nothing went out, the flight log records `side_effect.failed` with the reason. A journaled send is `cleared` with its `refused:` flag, so its key cannot send again. If the sense was already offline, the failure does not reserve the key. A lost answer, a partial send or an HTTP 500 alone leaves delivery unconfirmed. A later iMessage lookup that finds a message ID without a delivery time leaves that warning in place. When the agent wakes to check unconfirmed sends, each entry names the chat and reason if known. Check the chat before sending again.

`voice_call` goes the same way: the machine with the voice sense phones, and the call's session is there. It writes each call down before it dials, so a repeat of one brings its result and never rings twice, even after a restart. The answer says "Nobody was called" only when that is certain. A pause stops messages, not phone calls, on every machine.

`cancel_scheduled_task` goes the same way for a watch another machine runs: that machine stops the job, and the answer says so. When it can't be reached, the watch isn't cancelled and the answer says which machine it may still be running on. A watch this machine has no record of is found through the other machines' notes, or by asking them. `list_scheduled_tasks` lists the other machines' watches too, as `watching`, or `ended` once that machine's notes no longer list one that was copied here, or `unknown` while that can't be told.

`peek_session` and `steer_session` work on any session of any machine. A chat is read and steered where its sense is. Any other session, such as a scheduled, habit or MCP one, is looked for here first and then on each other machine, and `on` in the answer names the one that has it. If this machine and another both ran a session with the same id in about the last day, reading shows the one that was active last, with `last_active` and the others in `also_on`, and steering asks which is meant. Turns that only came with a copied database don't count. Pass `on` with a machine's name to choose. Part of an id, such as `stock` for `scheduled:stock`, steers a session only when it fits no other on any machine; otherwise no note is left, and the answer asks for the whole id. When a machine can't be asked, the answer says so.

When a step needs Family trust, a Friend or Own turn can leave it with `family_request {"step":"Check the repeating alert","why":"It keeps waking a turn","evidence":"The last two checks reported the same line"}`. The request stays on this machine across restarts. The scheduler starts one Family turn for it, once, at its next look, which is every 30 seconds unless the agent is paused. A request left while the engine was down gets its turn when the engine is back. The turn's prompt holds only the request's id. The original session can check the receipt with `family_request {"id":"..."}`. Repeating a step there keeps the original evidence and decision.

When a friend asks in their own chat for something only a Family turn can open, such as a file or a note of the owner's, `family_request`'s description and the refusal both say to leave it there, and the receipt says not to send them to the owner. The Family turn goes by what the owner has already said, where the owner wrote it or the agent's psyche files have it, never because the request claims it or a diary note repeats the claim. If that doesn't cover the ask, or it has a worry, it asks the owner once, in the owner's chat. Either way it answers in the chat the friend asked in: the thing itself, or a line on what it waits for or why not. That chat comes from this machine's records, as `asked_in` on the request, with its `thread` when it has one. It also says whether one person reads it. `owners_chat` is the owner's own chat, by the same records. Either counts as one-to-one only if no message kept from it says it's a group, and on Telegram and Teams only if one says it isn't. With no `owners_chat`, the turn asks only if its records clearly name one owner and their chat. An answer to a mail or topic thread goes to its chat, not into the thread. The friend's own receipt says `answer_coming` while a turn that can answer in their chat is due, running or waiting for a yes, and on leaving the request it also says how to answer them meanwhile: one short line that asks nothing. It never does on a phone call, which is over by then, or in a session no sense writes in, such as an editor's or a terminal's. Repeating a request that has ended or waits starts nothing, and the receipt says so. The refusal doesn't say this to side turns and sub-agents, because a side turn may not have the tool and a sub-agent's call is refused.

For a session handoff, include `target_session` with what the sender supplied. For example, `"target_session":{"title":"Orchard pl..."}` tells Family the partial title. Both the receipt and the review list `session_id`, `machine` and `last_activity` as missing. Include any of those fields you know inside `target_session`, with a time zone for `last_activity`. Use `{}` for the target if nothing is known. The tool never looks up a session or fills gaps from the requesting chat or the time the request arrived. Give a different session a distinct step so it gets its own decision.

Family turns can list what is pending with `family_request {}`, each with its age and state, and read a request with `family_request {"id":"..."}`. Check the evidence and authority independently. A request grants no permission: it starts a turn that judges it, and nothing else. To take it off the board, mark the work done with `family_request {"id":"...","status":"done"}` or decline with `family_request {"id":"...","status":"declined","reason":"..."}`. If someone else has it, or it must wait, `family_request {"id":"...","status":"waiting","reason":"..."}` keeps it pending with that reason beside it. The requester sees the reason. When the turn started for a request ends without any of these, every Family board says so, with how long ago the request was left.

If that turn comes to a call that needs a person's yes, the agent asks its owner in the one-to-one chat they last wrote in, never in the chat the request came from, and goes on after the answer. With no such chat, answer with `ouro approvals decide`. The board says which requests wait for a yes, which had their turn cancelled, and which were left on another machine. A copy of the database starts no turn for those and asks nobody about them, and it can't tell what came of them since. Look on that machine, then record it on the copy too. If the machine is gone, settle the request on the copy. One case can still start a turn on both machines: a request left by a version that didn't record its machine, in a database copied before the upgrade, once each copy knows which machine it's on. Settle or decline those requests on one copy before you upgrade it. Settling a request in another session, or giving it a reason to wait, drops the question: a later yes runs nothing, wherever it's given. Once anything is recorded, no further turn starts for the request.

#### One answer per message

No copy answers for the agent as a whole: there is no lease, leader or standby, and two copies can be answering two people at the same moment. A deployment that needs exactly one machine answering at a time can't get it from the copies.

What a piece of work gets depends on how it reaches the copies:

- **A habit, a scheduled task, or a message every copy hears (iMessage, mail)** is done once if every copy can read the others' notes on the bundle's git remote, each copy's note goes out before it stops, and no run stands still for 3 minutes and then gets going again. When one of those fails, the work can be done twice. With the remote out of reach, the next copy in line answers once the first has been silent for 3 minutes, and the daemon logs `acting_without_remote` once a copy has gone 3 minutes without reading the notes. A copy that acts and stops before its note goes out leaves no word of it, so the next copy in line does it again. For an iMessage, the next copy is first shown what the chat itself already has from the agent since that message, and may leave it at that if it's a full answer. It isn't shown this when it tries again after a failure of its own, so that answer can come twice. A stuck run that gets going after another copy took it over does a habit's or task's work twice; an iMessage or mail answer still goes out once if the other copy's note has reached the stuck copy, which reads the notes just before it sends.
- **A Teams or A2A message** is answered by the copy it reaches, and nothing stops a second copy it reaches from answering it too. Bot Framework posts each Teams message to the bot's one messaging address, and a peer posts each A2A message to the address it has for the agent. Copies on the same [relay](../docs/a2a-relay.md) share one inbox, so either may take a message left there, and both can if they read it at the same moment. A message keeps one id on every machine: its Teams activity id, or the id its sender signs into an A2A message. The copies never look for that id in each other's notes, so a message delivered to two copies, for example retried after the bot was pointed at another machine or at the agent's new address, can be answered by both, even after the first copy's note says it was answered. While the copy a message reached is stuck on its answer, no other copy takes it over.

**Who a reply comes from.** Teams shows a reply from the account Bot Framework named as the message's recipient, whichever copy sends it. An A2A reply is signed with the key that machine's sense-a2a holds, in the keychain or in a file kept off it, so every copy must hold the agent's key, moved there as the [cutover guide](../docs/migrations/v1-to-v2-cutover.md) says in section 3.5. A copy that holds a key of its own is another agent to peers: it can't open their messages to this one, and its replies come from a DID they don't know. Nothing compares the copies' keys yet.

**What has been checked.** `cargo test -p ouro-daemon --test ouro-daemon copies::` runs synthetic copies on one machine and counts what each receiver gets: Teams through sense-teams' own adapter and a loopback Bot Framework connector, A2A through sense-a2a itself and a loopback peer, and iMessage through a recording sense. The remote-out-of-reach and stopped-before-its-note cases are checked for iMessage. For Teams and A2A they are checked with a message delivered to both copies, which both answered there, as they did with the notes fine. Mail, real machines, a real bot and a real peer are unchecked.

The copies tell each other what they did in encrypted notes on the bundle's git remote, under `refs/ouro/copies/`. `ouro-v2 doctor` reads them and lists each copy and when it was last seen. Being listed is not proof of a complete handoff.

**Sends to other people are told before they go.** When a turn, or a sub-agent it started, messages someone outside the chat it answers, the copy puts that send in its note and publishes it before the message goes out, then says in later notes whether it has a receipt, also after it restarts. If the messaging service took it but hasn't said it arrived, the notes say that. A warning that comes while the copies are being told, such as that a copy whose run this turn took over is back, holds the message until the agent has read it. That covers a message another machine sends for it and one given to the turn running in that chat to say. The second kind has no receipt of its own, so once that turn is over the note says it may have arrived, unless it went out as written. A plain reply in the chat that asked waits for none of this. Phone calls aren't covered: the other copies don't hear of one from these notes. If the note can't be published, the message goes anyway and the tool result says the other copies don't know yet. A copy reading the note of one that went quiet shows its agent, only in the chat that asked and never to a guest, which recipients have a receipt, which may have heard, and that the rest have no record; a step marked done is not a receipt. Nothing is sent again by itself. Before it sends, `send_message` points out what another copy sent to that chat in the last day with the same words and files, or that may have arrived. It tells the agent of each such send once for a given message. When another machine has the receipt, or can still be asked for it ([above](#sending-through-another-machine)), the agent gets that instead. Once any copy knows how such a send went, the others stop calling it unsettled. The copy that went quiet is not replaced by a new turn: the agent on another copy acts on this when that chat next has a turn there.

**A refused message's words stay out on every copy.** When a model refuses a turn on a chat message, the copy's note says which message, which chat and when, without the words. The others keep that in their own database, so the chat's next turn on any copy shows that the words were left out, and isn't refused for them as well. A copy that hasn't read the note yet can still quote the message.

**Peer warnings across copies.** The peer watch and `doctor --all --tell` check the other copies' notes before waking the agent. Once a copy finishes a turn about a peer's red line, the others count the 6 hours from that warning. A different line can wake the agent right away. If a turn hasn't finished or the notes can't be read, another copy can still warn the agent. Each machine reports its own doctor separately.

**A peer whose `ouro-v2` file is gone.** Security software can kill the daemon and remove its file, and then nothing on that machine can start the agent or say why. Its a2a sense, which still runs, says so on its agent card (`metadata.ouro.daemonProgramGone`, and `daemonKilledBy` when launchd's log names what killed the daemon). An agent on another machine that watches it is woken with that within minutes, and told to find out what removed the file. Unless it has seen that something other than security software did, what happens next is for the machine's owner to decide: it tells its owner, follows what the machine's owner has already said about this removal or any later one, and otherwise asks at once. A yes to installing again means the newest published release, not taking the removed file out of quarantine or changing the security software. With no peer on another machine, nobody is told.

**Picking up a chat.** Beside its note, under `refs/ouro/words/`, a copy keeps a separately encrypted snapshot of the person's words and the agent's confirmed replies. A copy quotes them to the model only for the same chat, thread and audience, not in other sessions or in a later visitor's saved prompt. It needs a matching direct sender or the same complete group roster. A group whose sense gives no complete roster (Teams, Telegram and usually iMessage groups) gets no quotes. In a group, each quote says who wrote it. Tool steps, approvals and attachments aren't shared as conversation. Nor is a message sent to the chat from outside its own turns, such as what handed-off work came to: a copy that hasn't seen it is told that something may be missing. The snapshot holds up to 64 KiB of exchanges from at most 300 turns: the newest 10 of each chat, starting with the chat heard from last, then up to 100 of each. It names what it leaves out of any chat heard from this week. Scheduled work and habits take none of that room. While nothing changes it isn't sent again, except after a restart. Older encrypted snapshots can remain in git.

When another copy was around in the last 7 days and its notes can't be read, when a copy that was in this chat goes quiet, when it had a turn here that can't be quoted or that it left out, or when a quote is over 7 days old (corrections sent while the agent was answering are forgotten by then), the model is told that history may be missing and to say so instead of guessing. The same goes for a copy that has just started and can't read any notes yet, unless it was the only copy when it last could. A copy not heard for 7 days no longer counts, and its quotes stop. A copy that has heard no other for an hour looks for one only once a minute, so what a new copy says in that minute can be missed without a word. A message waits up to 5 seconds for the other copies' newest notes, or about 10 when git doesn't stop in time. An iMessage that is 45 seconds old or more when a copy first answers it, as one it takes over is, also waits up to 5 seconds while the copy reads the chat itself. This isn't live synchronization: a copy publishes a note as soon as a chat's turn is over, also when no other copy is up, and a reply made just before its machine stops can still be invisible. `cargo test -p ouro-daemon --test ouro-daemon copies::conversation_` checks the handoff with disposable copies, not live machines.

**What was just asked for.** What people ask for is on desk cards, and the bundle's sync brings those over only every 15 minutes. So a copy's snapshot also tells of the live cards on the agent's own desk that changed in the last day: up to 4 KiB of each and 32 KiB in all, the rest by name. It goes out as soon as a Desk tool has run, and within a minute of any other change. A copy shows the model those its own desk doesn't have yet, only in a chat that nobody but Family reads. When the notes can't be read, or the other copy went quiet in the last day, the model is told that cards may be missing. A copy whose machine could no longer reach the remote counts as quiet only after 3 minutes, so a question in those minutes gets no such warning. Work that isn't a chat, and a chat that is never quoted, go by the notes of the last beat, up to 30 seconds old, and get no warning about a card changed since. Finding out which cards its desk has can take up to 5 seconds more. Nothing is written to the desk: the card itself comes with the sync. Other desks the agent works on, and cards that only moved to an archive, aren't told of.

**If a copy's machine goes down** in the middle of a habit or scheduled task, another copy finishes that run within 4 minutes of the lost copy's last note, when the run itself takes moments; a longer run adds its own length. The 4 minutes are 3 without word from the lost copy, up to 30 seconds to read its last note and up to 30 seconds to the next scheduler tick. A copy that has heard the lost one is on the run starts it only after 3 minutes with no word of progress; one that never heard (the lost copy, alone until then, went down before it noticed company) starts it once it has settled. When the lost machine comes back, it doesn't run it again. `cargo test -p ouro-sim host_lost` and the lived-in gate's scenario V check this.

**`ouro-v2 doctor`'s `copies` line is green only while two copies are alive on two machines.** It is red when fewer than two are alive, when every live one runs on one machine, or when a copy can't say which machine it runs on. An agent with `sync` off is one copy, so its line is red too: an agent on one machine goes dark with it, and doctor says so every time. Machines are told apart by the operating system's own id for each one (macOS `IOPlatformUUID`, Linux `/etc/machine-id`, Windows `MachineGuid`), never by name, so two copies on one Mac count as one machine however they are named. A copy in a container needs the host's `/etc/machine-id` mounted read-only. Two copies that share a machine id in `~/.ouro-cli/machine.json` share one note and count as one copy.

**Anything that waits for an all-green `ouro-v2 doctor`** (an update's check after a restart, a script, a health probe) never gets one from an agent on one machine: its `copies` line stays red, and `doctor` exits 3, until a second copy runs elsewhere. Such a check should read `doctor --json`'s `lines` and judge the ones it cares about, rather than its exit code or `ok`. Doctor doesn't hide the line for it.

**To add a copy, or to move an agent**, run `ouro clone <remote>` on the new machine (`ouro-v2 clone` where there is no `ouro`) with the bundle's git remote. It fetches the bundle, turns its sync on, checks that the vault opens, starts the agent and ends with the list below (`doctor --moved`). Where it stops, for example at a vault that `ouro vault unlock` has to open first, it says so, and the same command goes on from there. It never changes a folder that came from another remote, and never makes a second copy of an agent this computer already has. When the agent's `sync` is off in its remote, `clone` stops before it keeps anything, because the computer that runs the agent wouldn't hear of the new one and both would answer: turn `sync` on there first or, if no computer runs it any more, add `--stopped-there`. A computer whose folder has no `origin`, as when only the first backup was made, can't sync with the new one, so stop the agent there for good before you add it. The copies share one key, kept in the vault: the first copy puts it there, and each later one fetches it into `state/copies.key` before it does anything. Git never carries it. For an agent without a vault, `clone` stops before it starts the agent and says where to copy that file to from the other computer; then run it again.

**After a move to a new machine**, run `ouro doctor --moved` there once the agent is up. Each copy's note says which senses, tool servers and Mac-only readers last worked on its machine, and keeps saying it after that machine stops, for as long as the bundle's remote keeps the note. The command tries each of them on this machine, with the models, and lists what works here, what doesn't and how to bring it, what another machine does for this one while it is up, and what couldn't be tried. Watches and cut-off turns waiting for a machine that can't be heard are listed as left behind. Mail, Telegram and AHP have no live test, so they always count as untried, and so do a tool server that can't say whether it is signed in, the tools' sign-ins and the programs off a Mac, and your own Messages chats read through another Mac. What only a person can give, such as a macOS permission, comes together at the end. A reader that needs a Mac can't come to Linux: the list says to keep a copy running on a Mac. It exits 3 unless everything works, here or through another machine that is up, and the other machines' records could be read, and says so when it had none to compare with, when the old machine's build was too old to say which tool servers worked, or when the notes' key was replaced while that machine was off.

**Don't start a second copy whose iMessage or mail sense is on** until someone has checked, on two real Macs, that both give one message the same id. The copies tell a message by its id, so if the ids differ, both answer it.

**An agent's channels come along through its vault.** While Telegram, iMessage, mail, Teams or Voice works on a Mac, `ouro-v2` keeps that channel's secrets and options in the agent's vault, about a minute after it was set up or changed. On the next Mac, with the vault unlocked and the agent running, `ouro senses --bring --agent <agent>` sets up every channel the agent has on, restarts it once and says which ones work. It never takes a channel another machine of the agent has: that one stays there until the agent no longer runs there. To move them, stop the agent on the old Mac with `ouro stop --agent <agent>`, wait 3 minutes and run `--bring` on the new one. If the old Mac went quiet without that, the wait is up to 20 minutes, and `--bring` says how much is left. So the agent's `sync` has to be on, because without it the new Mac can't tell. iMessage comes only to a Mac whose BlueBubbles is signed in to the same Apple account, Teams still needs its address in Azure pointed here, and Voice needs its public address to lead here and a number that already rings that address. A2A stays with its machine, because its address does. A job somebody wrote by hand isn't kept, and `ouro connect <channel>` sets it up again.

**If the key leaks**, treat every note pushed so far as read by others: they hold chat names, recent conversations, scheduled-task prompts, when each turn ran and the text and files of messages sent through another machine. Whoever has the key and can push to the remote can also have the agent send a message or phone someone. Then run this on one machine:

```bash
ouro vault copies-key --agent <agent> --new
```

The other copies fetch the new key within about 20 minutes. Until then `ouro-v2 doctor` says a copy can't be read. For an agent without a vault, put a new key in `state/copies.key` on every machine: `(umask 077; openssl rand -base64 32 > ~/AgentBundles/<agent>.ouro/state/copies.key)` on one, then copy the file.

#### Teams on several copies

A Teams bot sends every message to one address, so one copy at a time takes Teams. Each copy set up for it tells the others which copy the bot points at, whether that copy works, and which copies are ready to take Teams over by hand, and `ouro-v2 doctor` has a `teams bot` line that says so. An agent with one copy that is not set up for handoffs has no such line unless launchd there has a tunnel job loaded (below) or its setup file is there but refused. The line is green only when a live copy that proves its own address holds Teams, the copies agree on which one that is (each reads the bot every five minutes, so after a move the line may say for that long that they read different addresses), and either another live copy is ready for a handoff for the same bot or no other copy is set up for that bot. It is never green while another copy's note can't be read, since that copy may offer the same address, nor while a live copy's machine has a tunnel job loaded or its launchd can't be asked, since such a job may move the bot. A copy set up for another bot doesn't count here: a tunnel job there is taken to be that bot's, and the line says so. The copies need the bundle to sync, even for one machine: without it there is no such line.

A holder counts as lost only on proof. Its address must fail outright 3 looks in a row, 30 seconds apart: its name doesn't resolve, nothing takes the connection, or the tunnel in front of it says its machine is gone. The copy that sees this must prove its own address, read the bot and hear the other copies, the holder must not be heard proving its own address, and no other copy may reach it. A timeout, a silent copy or a copy's note is never proof. Doctor then names the copy first in the copies' order that is ready to take Teams for that bot. In the simulation a dead holder is found lost 3 minutes after its last note; on real machines the reads and answers add their own time.

**When the model provider refuses the agent's sign-in** on a copy, Teams there still answers every message with HTTP 200, and messages go unanswered. So the `teams` line in `ouro-v2 doctor` turns red and says why, and sense-teams' loopback `GET /health` returns 503 with `ok: false` and `model_login_rejected: true`, while `connected` and `teams_ok` stay true because Teams itself works. The copy counts as not ready to take Teams, and the `teams bot` line says so when it holds the bot. The news reaches `/health` with the next heartbeat, within 15 seconds. It ends when a turn's model answers again or when the sign-in is renewed (`ouro auth --agent <agent> --provider <provider>`; the `teams` line gives the whole command), which also answers a message that still waits: a turn refused with a 401 waits for the sign-in, while one that finds no sign-in, or that Copilot turns away with a 403 and no second sign-in, fails and isn't answered later. It goes by the last model call, as `can_answer` in `ouro-v2 status --json` does: a copy nobody has written to since its sign-in lapsed doesn't know yet, and one whose refused turn was stopped says so until a turn asks again. `ouro-v2 doctor --probe` asks every configured model now, on lines of its own. An HTTP 401, a missing sign-in and Copilot's two 403s that say a sign-in may not use it all count. Any other 403, an outage or a vault that can't be read doesn't show here. The bot stays where it points: moving it off such a copy is a person's call.

**One stable address with one copy behind it** is supported: set up one machine as below and point the bot at its address. The line is green while that copy holds the bot and proves its address, and says no copy can take Teams over if it goes down. If two copies offer the address the bot points at, nobody can tell which one gets a message, and the line says so; a second copy needs an address of its own (ourostack/ouroboros#2996).

**No copy moves the bot.** The interfaces that could move it document no conditional write: the Bot Service API's `Bots_Update` (2022-09-15) takes no `If-Match`, and `az bot update` reads the bot and then writes it whole, so a move could undo another made in between. Pointing the bot at the copy doctor names stays a person's decision, and automatic failover waits for a conditional write (ourostack/ouroboros#2996).

**To set a machine up**, its operator, not the agent, writes `~/.ouro-cli/teams-endpoint/<agent>.json`, outside the bundle so sync never carries it and the agent's sandboxed tools can't write it:

```json
{
  "url": "https://<this machine's stable address>/api/messages",
  "health": "http://127.0.0.1:<sense-teams' port>/health",
  "bot": {"subscription": "<id>", "resource_group": "<group>", "name": "<bot>", "app_id": "<the bot's Microsoft app id>"}
}
```

It must be a regular file, in a folder, both owned by you and writable by nobody else; on Windows it isn't trusted yet. The machine's Azure CLI must be signed in to read the bot (`az bot show`). If the CLI's own sign-in is another account, add `"azure_config_dir": "/<whole path>"` to `bot`: the copy then reads the bot with the sign-in in that folder (`AZURE_CONFIG_DIR`), and everything else on the machine keeps its own. The folder must be yours, writable by nobody else and outside the bundle, and its sign-in must see the bot's subscription, not only the bot. The address must reach this machine's sense-teams: a copy proves it by sending a fresh nonce through it and finding the nonce in sense-teams' loopback `/health`, so sense-teams must be a build that reports probe nonces. The copies' notes carry digests of the addresses and the app id, never the addresses or Azure names.

**v1's tunnel controller** (launchd's `bot.ouro.teams-tunnel`) points the bot too, so a copy on a machine where launchd has it, or any job with `teams-tunnel` in its label, or where launchd can't be asked, can't take Teams, and doctor says why. When no copy is set up yet and launchd on a live copy's machine has that job loaded, the `teams bot` line says so. A loaded job shows v1 can point the bot from there, not that the bot points there now or that Teams works; the `teams` line checks sense-teams. To move such a machine to the copies, leave v1's job as it is while you prepare, in this order:

1. Give the machine a stable public address that reaches its sense-teams. v1's quick tunnel gets a new address each time it starts, so it can't be that address.
2. Its operator writes `~/.ouro-cli/teams-endpoint/<agent>.json` with that address. The copy still can't report ready while v1's job is loaded, but it checks the address anyway, and the `teams bot` line says whether the address reaches sense-teams.
3. Cut over in one sitting, once you know v1's job moves this bot and not another agent's on the same machine:
   - Save the bot's current address, then pause the job's script and leave its tunnel running: `kill -STOP <pid>`, with the pid from `launchctl list bot.ouro.teams-tunnel`. Some versions of the script take the bot back within about 30 seconds while they run.
   - Point the bot at the stable address, wait a minute, and read the address back.
   - Check that a message arrives through it. If none does, restore the saved address and send the script `kill -CONT`.
   - Retire the job with `launchctl bootout gui/$(id -u)/bot.ouro.teams-tunnel`, send its script `kill -CONT` so it can exit, and move its plist out of `~/Library/LaunchAgents`. Only then does the copy report ready.

The cutover isn't seamless. Messages sent while the bot is switched can be missed. Stopping the job first takes Teams down while the bot still points at its tunnel, and until the job is retired it may point the bot back at its own tunnel, when it restarts or while it runs.

The line follows a move only for a copy set up for the same bot as the copy that read the bot, and only when that read has the bot on the moving copy or on no copy of that bot. A read that failed, a bot pointing at something that isn't a Teams address, an address two copies offer, a setup file that is refused, another copy's note that can't be read, or a setup that changed since the read is shown as such, never as a move in progress or as ready.

**Not proved live yet**: no real bot, tunnel or second machine has run this. The tests use a made-up registration and made-up addresses.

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

When `rustsec advisories` fails, the pull request, or in the merge queue one ahead of it, added a crate with a known vulnerability to `Cargo.lock`: take a fixed version. The check names an advisory for a crate `main` already has and passes, because ourostack/.github's hourly cargo advisories job opens the pull request that fixes it. A run by hand on a branch that is behind also passes for the ones `main` had when the branch left it. An advisory that needs a change beyond `Cargo.lock` waits in [`.cargo/audit.toml`](.cargo/audit.toml), with the reason. [`tools/audit_lock.py`](tools/audit_lock.py) is the check.

On a Mac that agents share, install [`tools/cargo`](tools/cargo) as `cargo` (its first lines say how). **Off-host runs send your code to `origin` by default.** In this public repository, anyone can still read the commit after the launcher deletes its temporary ref. It includes your uncommitted changes to tracked files and new files under `engine/`.

Public runs on standard GitHub-hosted runners are free. Private runs use the plan's included compute, then charges go to the account owner. Use `--private` only for code that must not be public yet, such as an unpublished security fix: `cargo --private test` or `cargo --remote-only --private on-macos check`. Put `--private` before the runner and Cargo command. It sends the same snapshot and runs the workflow in `ourostack/ouroboros-private-builds` without changing `origin`. You need access to that repository through `gh` and Git over HTTPS. If the launcher can't verify the private destination, it stops without uploading. `--private` chooses where an off-host run goes; add `--remote-only` to rule out a local build.

`cargo test`, `check` and `clippy` run on a GitHub runner and print the result here, usually within a minute. `cargo on-macos test …` picks a macOS runner, for code Linux doesn't compile, and `cargo on-host test …` stays on the Mac. Setting `RUSTFLAGS` or another toolchain variable keeps the run on the Mac.

When a local build is off limits, put `--remote-only` first: `cargo --remote-only check` or `cargo --remote-only on-macos test -p ouro-cli`. This mode needs `gh` and `timeout` or `gtimeout`. If the runner can't honor the request, the launcher exits without running Cargo locally. It allows 30 seconds per network call and checks status at least five minutes apart. It keeps waiting for as long as GitHub says the run is queued or in progress; four looks in a row without a usable answer stop the wait, and so does GitHub saying the run is gone or the sign-in is refused. It allows one minute to fetch the output. On timeout or interruption it requests cancellation of a known active run. A quota refusal stops further API calls, including cancellation. If GitHub didn't confirm a dispatch or cancellation, check the printed link before retrying.

Before sending anything, the launcher checks plain `-p` and `--test` names against `cargo metadata` and lists the ones that exist if a name is wrong. Patterns and versions are left to Cargo on the runner, and if the metadata can't be read the run is sent without the check.

Off-host runs need `uuidgen` and Git with command-scoped `pre-push` hooks (`git hook list pre-push`). The launcher adds its check alongside existing hooks and requires a single push destination matching the fetch URL. Each temporary `refs/run/` name points to a unique commit with the same tree as the source. Its only parent is the source commit, which the runner checks out. Cleanup removes the name only after confirmed creation and only while it points at that run's commit. Git cannot distinguish an unchanged ref from one deleted and recreated at the identical object ID. If the launcher can't verify cleanup, use the `git ls-remote` command it prints to inspect the run's destination before taking action.

```bash
# Acyclic layer & public crates.io lockfile checks
python3 engine/tools/check-dag.py

# Format, lint (zero warnings, zero production unwrap/expect/panic), and full workspace tests
cd engine
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

# Deterministic fault-injection simulator (16 seeds default; 400 seeds for the full matrix)
OURO_SIM_SEEDS=400 cargo test -p ouro-sim --locked
# Replay any single seed deterministically:
OURO_SIM_SEED=42 cargo test -p ouro-sim --locked -- --nocapture

# Behavioral cutover evals and resource budget report
cargo run --release --locked -p ouro-eval -- run --json
cargo run --release --locked -p ouro-eval -- bench --iterations 7 --settle-ms 500
```

Cross-platform release archives (macOS `arm64`/`x86_64`, Linux `x86_64`/`aarch64`, Windows `x86_64`) are packaged deterministically with [`tools/package-release.py`](tools/package-release.py) and published with `SHA256SUMS.txt` and SLSA build provenance via [`.github/workflows/rust-v2-release.yml`](../.github/workflows/rust-v2-release.yml).

Each merge to `main` that changes the engine's source is released by that workflow. The last number of `v2-X.Y.Z` goes up by one for each commit, so releases skip numbers. Most of a release is ready before the merge: the merge queue tests the very commit that will be on `main`, so [`tools/release_ahead.py`](tools/release_ahead.py) has that commit built and put through the release's checks beside its tests, and the merge only signs and publishes it. When nothing was built ahead, the merge builds it: it asks for a Mac at once, and a Mac builds the newest unreleased commit when it comes, so merges that land meanwhile share a release. Never push a `v2-*` tag by hand: it releases nothing, and the numbering skips past it. To withdraw a release, delete the release but keep its tag, so its number isn't used again.
