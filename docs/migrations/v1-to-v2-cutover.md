# Ouroboros v1 to v2 Cutover Runbook

This runbook covers migrating an existing Ouroboros v1 (TypeScript) `.ouro` agent bundle, senses, and product verticals onto the Ouroboros v2 Rust engine (`ouro-v2`) with zero data loss and clean rollback.

Authoritative architecture reference: [`docs/rfc/0001-ouroboros-v2-rust-engine.md`](../rfc/0001-ouroboros-v2-rust-engine.md). How the shipped engine works today: [`docs/architecture/rust-v2-architecture.md`](../architecture/rust-v2-architecture.md).

## One-command migration: checked inventory and open work

The command catalogs for [#3238](https://github.com/ourostack/ouroboros/issues/3238) were checked against main `7e992d60c95a82d37dd7a5c9d77aabc47c5ec448` on 2026-12-29, not re-verified against subsequent main revisions. Caller sites below were checked on branch commit `a6db057`; cancellation and concurrency were independently read through `8645a51c` on 2026-12-30. Differences from the catalog's main snapshot are stated explicitly. **Exhaustive caller coverage and end-to-end command/flag/output compatibility remain unchecked**. This is not a removal list or a proposal to rewrite every operation in Rust. No command, installed setup, or cutover is changed here.

### Complete declared command-name catalogs

The `ouro` catalog has **251 names on that main snapshot** (parent groups included). The branch at `a6db057` has 250: main adds `time-turns`. Sources below are relative to `src/heart/daemon/cli-commands/` unless stated otherwise.

| Declaration source | All registered names |
|---|---|
| `lifecycle.ts` | `clone`, `dev`, `doctor`, `down`, `hatch`, `logs`, `repair`, `rollback`, `status`, `stop`, `sync`, `version`, `whoami`, `changelog`, `help`, `up`, `logs prune`, `update`, `self-update`, `self-update enable`, `self-update disable`, `self-update status`, `migrate-to-desk`, `service`, `service install`, `service uninstall`, `git`, `git status`, `git install`, `setup`, `hook`, `plugin`, `plugin install`, `plugin list`, `plugin remove` |
| `providers.ts` | `auth`, `auth verify`, `account ensure`, `check`, `connect`, `provider refresh`, `use`, `provider`, `account` |
| `vault.ts` | `vault config set`, `vault config status`, `vault copies-key`, `vault share`, `vault shared-login`, `vault provider-credential`, `vault a2a-key`, `vault create`, `vault item list`, `vault item set`, `vault item get`, `vault item status`, `vault ops porkbun set`, `vault ops porkbun status`, `vault recover`, `vault replace`, `vault escrow`, `vault status`, `vault unlock`, `vault`, `vault config`, `vault item`, `vault ops`, `vault ops porkbun` |
| `friends.ts` | `friend create`, `friend link`, `friend list`, `friend show`, `friend unlink`, `friend update`, `link`, `session list`, `friend`, `friend merge`, `friend dedupe`, `session` |
| `habits.ts` | `habit cancel`, `habit create`, `habit inspect`, `habit list`, `habit probe`, `habit runs`, `habit summary`, `poke`, `habit` |
| `mind.ts` | `chat`, `event submit`, `msg`, `nerves-review`, `private decisions`, `private status`, `thoughts`, `work card`, `work sentinel`, `event`, `event repair`, `private`, `work`, `work sentinel refresh`, `attention`, `attention show`, `attention history` |
| `mail.ts` | `mail backfill-indexes`, `mail sweep-orphans`, `mail`, `mail sync-cache` |
| `coding-tools.ts` | `mcp call`, `mcp doctor`, `mcp list`, `mcp`, `mcp canary`, `mcp-serve`, `acp-serve` |
| `a2a.ts` | `gateway serve`, `a2a card`, `a2a delegated-commands grant`, `a2a delegated-commands list`, `a2a delegated-commands revoke`, `a2a escalation grant`, `a2a escalation list`, `a2a escalation revoke`, `a2a identity`, `a2a message`, `a2a onboard`, `a2a outbox ack`, `a2a outbox list`, `a2a outbox resolve`, `a2a serve`, `a2a`, `a2a outbox`, `a2a escalation`, `a2a delegated-commands`, `gateway` |
| `desk.ts` | `desk task list`, `desk task new`, `desk task done`, `desk task archive`, `desk task show`, `desk`, `desk task`, `desk track`, `desk track new`, `desk track show`, `desk friction`, `desk friction add`, `desk lesson`, `desk lesson add`, `desk search`, `desk recall`, `desk status`, `desk doctor`, `desk reindex`, `desk invite`, `desk access`, `desk delete-account` |
| `presence.ts` | `voice join`, `voice leave`, `voice status`, `bluebubbles context-smoke`, `bluebubbles host`, `bluebubbles replay`, `presence`, `presence join`, `presence handoff`, `presence status`, `presence failover`, `presence failover take`, `presence failover release`, `presence location`, `move`, `voice`, `bluebubbles`, `bluebubbles host install`, `bluebubbles host status`, `bluebubbles host repair`, `bluebubbles host remove`, `bluebubbles host collect` |
| `shepherd.ts` | `shepherd`, `shepherd chat`, `shepherd status`, `shepherd inspect`, `shepherd pause`, `shepherd resume`, `shepherd mandate`, `shepherd mandate.grant`, `shepherd mandate.revoke`, `shepherd reconcile`, `shepherd maintenance` |
| `rsvp.ts` | `rsvp`, `rsvp doctor`, `rsvp incident`, `rsvp cutover`, `rsvp legacy-render`, `rsvp replay`, `rsvp config`, `rsvp config import-legacy`, `rsvp import-legacy`, `rsvp habit`, `rsvp habit stage`, `rsvp refresh`, `rsvp compare`, `rsvp smoke` |
| `dns.ts` | `dns backup`, `dns plan`, `dns apply`, `dns verify`, `dns rollback`, `dns certificate`, `dns` |
| `v2.ts` | `sessions`, `obligations`, `memory search`, `ax usage`, `bundle inspect`, `flight`, `peer-board`, `backup list`, `backup verify`, `memory`, `ax`, `bundle`, `backup`, `restart`, `mind`, `cancel`, `models`, `senses`, `approvals`, `approvals decide`, `run-turn`, `time-turns` (main only), `friction add`, `db compact`, `migrate-arc`, `mcp updates`, `connect-messages`, `friction`, `db` |
| `actions/generated/mailbox/commands.json` and `src/heart/letters/doors.ts:386–415` | `mailbox send`, `mailbox list`, `mailbox read`, `mailbox wait`, `mailbox withdraw`, `mailbox deliver`, `mailbox` |
| `mailbox-handle.ts` | `mailbox handle`, `mailbox handle set` |

`CLI_COMMANDS` in `src/heart/daemon/cli-manifest.ts:80–102` assembles these declarations. `entry-points.ts` is deliberately excluded: its programs are exposed separately as `CLI_ENTRY_POINTS`, not words following `ouro`. `mailbox answer` is not a CLI declaration in the generated commands file.

Native `ouro-v2` has **37 canonical names on the same main snapshot**, declared in `COMMANDS` in `engine/crates/ouro-cli/src/lib.rs` (36 on this branch, which lacks `time-turns`):

```text
status, up, down, restart, mind, hatch, connect-messages, cancel, flight, peer-board,
doctor, auth, models, bundle inspect, migrate-arc, ax usage, db compact, senses,
approvals, mcp-serve, acp-serve, run-turn, time-turns, chat, memory search,
obligations, sessions, mcp list, mcp updates, mcp call, friction add, backup,
backup list, backup verify, update, rollback, help
```

Native aliases are `approve` for `approvals` and `promises` for `obligations`. They are not registered `ouro` names. Ouro declares `down` as an alias of `stop` as well as a catalog name, so it is counted once. Flags such as `--version` are not counted as command names.

To reproduce the catalogs, read only the arrays spread into `CLI_COMMANDS`, add the six generated mailbox names, its parent from `mailboxCliDeclarations()`, and the two handle names; compare with the `name` and `aliases` fields of native `COMMANDS`. Do not count every `name:` in the directory: that also counts non-command entry points.

### Per-name migration disposition

The following rules assign every catalog name a disposition; runtime parity is explicitly separate from source routing:

| Names | Checked disposition | Still unchecked |
|---|---|---|
| Every native canonical name above except `help` | **Same operation routed under `ouro`, by source inspection**, not a blanket compatibility claim. On main there are 36 such names; this branch has 35. `v2.ts` declares 23 main pass-throughs (22 here, excluding the additional `approvals decide` adapter); dedicated dispatch handles `auth`, `chat`, `doctor`, `down`, `hatch`, `mcp call`, `mcp list`, `mcp-serve`, `acp-serve`, `rollback`, `status`, `up`, `update`. | Live parity of every flag, output, error, signal and exit code; main-only `time-turns` is not implemented by this branch. |
| `approvals decide` | **Already adapted under `ouro`** to native `approvals` by `parseV2Command` in `cli-parse.ts`. It is an `ouro`-only command entry, not a native alias. | Live approval round trip. |
| `help` | **Still to move/unify**: the catalogs and their help representation remain separate. | One complete help contract. |
| Every other `ouro` name in the table (213 names) | **Still to audit for migration**: absent from native `COMMANDS`. This does not imply it must move to Rust; the `ouro` implementation remains available. | Command-specific v2 behavior, callers and intended destination, except the checked sites below. |
| Native aliases `approve`, `promises` | **Still to reconcile** with the `ouro` spelling contract. | Alias compatibility; canonical `approvals` and `obligations` are routed. |
| No names | **No user: not established for any command.** | External scripts and people cannot be ruled out by repository searches. |

The canonical arithmetic on main is 251 `ouro` names = 36 shared operation routes + 1 `help` + 1 approval adapter + 213 remaining names. On this branch it is 250 = 35 + 1 + 1 + 213.

### Checked repository callers (partial)

This table records source-read dispatchers, argument builders and executable configuration, not help strings or suggested repair commands. Searches covered `src/heart/daemon`, the native CLI lifecycle files listed below, `scripts/`, `.github/workflows/`, `plugins/`, and `engine/tools/`, using executable names, `runV2Command`/`captureV2Command`, process argument builders, and scheduled `ouro poke` strings. **It is not a complete data-flow audit of the repository.** Unless a caller is listed here, its command/caller relationship is unchecked, not absent.

| Checked caller | Command / call shape | Migration significance |
|---|---|---|
| `src/heart/daemon/ouro-entry.ts`, `cli-parse.ts`, `cli-exec.ts` | Parse and dispatch all registered `ouro` names; `handToV2` calls the generic v2 runner. | Every declaration is reachable through the CLI; this does not rule out external users. |
| `src/heart/daemon/v2-daemon.ts:153–240`, `v2-lifecycle.ts:60–69` | Native `chat`; generic inherited/captured argv; lifecycle verbs with `--bundle`. | Keep native executable compatibility while `ouro` wraps it. |
| `src/heart/daemon/cli-exec.ts:1219–1279,1358–1366,7128,7788`; `connect-v2.ts:160` | Native MCP/ACP serve, generic v2 command forwarding, `models`, `doctor`, and dynamically assembled connection commands. | Literal routes checked; full dynamic argument combinations unchecked. |
| `src/heart/daemon/update-everything.ts:40`, `versions-here.ts:37,135` | Native `update`, `--version --json`, and rollback argv. | `ouro update` and version/rollback reporting still call v2. |
| `src/heart/daemon/cli-exec.ts:9832–9834,9870–9915` | Writes `ouro hook session-start`, `stop`, `post-tool-use`; builds MCP server registrations/canary arguments. | Setup has durable callers; live Claude registration remains unchecked. |
| `src/heart/daemon/task-scheduler.ts:269,283`; `src/heart/habits/habit-scheduler.ts:430`; `src/heart/awaiting/await-scheduler.ts:400` | Task scheduler emits `ouro poke … --task`; habit/await cron verification recognizes `ouro poke … --habit/--await`. | Keep old scheduled command compatibility; verification strings are not proof those forms are newly emitted. |
| `engine/crates/ouro-cli/src/ouro_update.rs:232–233` | Installed `ouro self-update --unattended`. | Explicit v2-to-v1 command dependency. |
| `engine/crates/ouro-cli/src/startup.rs:79,111`; `engine/tools/Register-OuroStartup.ps1:61` | Native `up` in startup jobs. | Do not remove or rewrite installed jobs during this work. |
| `engine/crates/ouro-cli/src/restart_cli.rs:313`; `minder.rs:609`; `auto_update.rs:926`; `sense_connect.rs:1107` | Native `restart --bundle … --replacing …`, `mind --bundle …`, `doctor --bundle … --json`, `up --bundle … --check`. | Recovery callers remain native. No `update --at-lull` invocation is inferred from comments in these files. |
| `plugins/ouroboros-agent/mcp.json` | Declares native `mcp-serve --agent default`. | Executable plugin configuration, not proof of a live connection. |
| `scripts/package-e2e.cjs:85–98,286–317` | Runs installed `ouro --version` and `ouro help` through a dynamic binary path. | Checked argument builders, not a claim that package E2E was run in this audit. |
| `scripts/release-smoke.cjs:168–189,244–253` | Published-package asset checks and `ouro --version` (also `ouro.bot --version`). | Release checks, not `help` or `self-update` callers. |
| `scripts/self-update-package-e2e.cjs:99` | Installed `ouro self-update`. | Packed-package update consumer. |
| `.github/workflows/ax-xray.yml:127–128,154–155`; `rust-v2-release.yml:128–130,194–200,460–461,549–552` | Built `ouro` entry point and `mcp-serve`; native `--version` and `help --json` release probes. | CI and release consumers; no workflow started by this audit. |
| `engine/tools/installed_a2a.py:149`; `engine/tools/test_v2_install.py:302,343` | Native `up --synthetic --foreground`, `doctor`, and `up` through built/installed paths. | Disposable integration consumers. |
| `engine/tools/lived-in/run_lived_in.py:4307`; `engine/tools/lived-in/windows_startup.ps1:99,194,208` | Dynamic native argv runner; Windows scenarios invoke `down`. | Harness callsites checked; exhaustive scenario argv enumeration unchecked. |
| `src/__tests__/heart/daemon/v2-commands.test.ts` | Stub-runner coverage of forwarding declarations and approval argument adaptation. | Source-read tests, not live parity. All other test callers remain unchecked. |

**Remaining inventory audit:** enumerate every test invocation, other source directories, generated startup arguments, indirect wrappers, and every lived-in scenario's argv. Check main-only `engine/crates/ouro-cli/src/time_turns.rs` callers separately. No completeness or “no caller” claim is made for those areas.

### Habit cancellation and remaining setup/script gaps

On this branch (`a6db057`), native v2 accepts `tune_habit` with `{"id":"<habit>","status":"cancelled"}`. This is a terminal state: `tune_habit` refuses reactivation, and `run_habit_now` refuses a manual run. Status changes are passed to connected copies; a copy that cannot confirm is reported rather than silently assumed stopped. `engine/crates/ouro-daemon/tests/copies.rs` contains isolated Git-backed two-copy pause, cancellation, and concurrent-status tests. The cancellation test checks both copies' state and that neither starts the next scheduled run. The main snapshot above does not yet include terminal cancellation.

This does **not** make the v1 evidence-grounded lifecycle workflow available on v2: `src/heart/habits/habit-cancel.ts` grounds cancellation and writes its receipt; `cli-exec.ts` still gates `habit.cancel` through `HABIT_RUNS`. There is no native `habit cancel` CLI command. Offline-copy convergence, cancellation of an already running habit, and the v1 evidence/receipt workflow on v2 remain unchecked.

- **Handle closed stdout pipes without panicking:** preserve script behavior when a reader closes stdout early. The native panic-policy test needs an independent panic trigger before broken-pipe behavior can change.
- **Coordinate sync between v1 and v2:** verify manual `ouro sync` alongside a running v2 daemon; they use different sync implementations and locks. This shared-state case remains untested.
- **Verify live Claude Code setup:** prove registration reaches a running v2 agent. Unlike Codex setup, the Claude branch does not run an MCP canary after registration; live setup remains untested.

## Actor Labels

Every step below names who runs it, consistent with Ouroboros's repair-actor contract:

- **`agent-runnable`**: The agent or operator script runs this step directly.
- **`human-required`**: Only the person may perform this step (phone MFA/passkey, irreversible external cutover, DNS/MX, live-spend promotion, or macOS Accessibility TCC approval).
- **`human-choice`**: The person decides, and the agent carries the decision out (for example, how much of the owner's machine the agent's shell may reach).

---

## Phase 1: Pre-Flight Readiness & Safety Checks

Before touching `state/ouro.db` or switching daemons:

1. **Stop the v1 daemon (`agent-runnable`).**
   Run `ouro stop --v1`. It stops every agent on v1 here and keeps them stopped until `ouro up` or the next login, so v1 and v2 never write the same bundle at once. `ouro migrate-arc` refuses an agent on v1 while v1 runs. If v1 runs the agent on another machine, make the move there, or bring the agent here first with `ouro move <agent> here`. After the move, `ouro up` starts the other agents that belong here on v1 and this one on v2.
2. **Verify `.gitignore` excludes `state/` (`agent-runnable`).**
   Live SQLite WAL files (`state/ouro.db`, `-wal`, `-shm`) are machine-local and MUST never be git-synced. Confirm `<bundle>/.gitignore` ignores `state/` and keeps `arc/` tracked.
3. **Inspect the v1 bundle without mutating it (`agent-runnable`).**
   ```bash
   ouro bundle inspect --agent <agent> --json
   ```
   This needs the v2 engine. If this computer has none, skip it: Phase 2 installs the engine. Note any legacy `humanFacing` / `agentFacing` aliases (still read-only compatible in v2; canonical v2 keys are `outward` and `inner`), any embedded SMTP listener config, and any enabled product verticals (`rsvp`, `trips`, `commerce`).
4. **Snapshot a pre-cutover bundle backup (`agent-runnable`).**
   Commit or tag the clean bundle git tree (if `sync.enabled` is true) and verify `git status` is clean before importing.

---

## Phase 2: `.ouro` Bundle v1 -> v2 SQLite WAL Import (`ouro migrate-arc`)

Run the idempotent v1 `arc/` importer:

```bash
ouro migrate-arc --agent <agent> --json
```

It installs the v2 engine first if this computer has none. From here on, `ouro` treats the agent as one on v2.

### What `ouro migrate-arc` Does

- Walks `<bundle>/arc/` recursively inside one SQLite WAL transaction per kind (`state/ouro.db`, `PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON;`).
- Maps every v1 nested directory into its v2 SQLite table:

| v1 path under `<bundle>` | v2 destination in `state/ouro.db` |
|---|---|
| `arc/obligations/<id>.json` and `arc/obligations/inner/<id>.json` | `obligations` table (`lane` = `outward` or `inner`) |
| `arc/cares/<id>.json` | `cares` table |
| `arc/intentions/<id>.json`, `arc/commitments/<id>.json` | `obligations` table, lane `inner`: they are promises |
| `arc/episodes/<id>.json` | `episodes` table |
| `arc/packets/<id>.json` | `packets` table (`state/packets/<id>/` left untouched) |
| `arc/evolution/cases/<id>.json`, `arc/evolution/traces/<case-id>.jsonl` | `evolution_cases`, `evolution_trace_lines` tables |
| `arc/flight-recorder/events/*.jsonl`, `habit-receipts/*.json`, `context-loss-sentinel/` | `flight_events`, `habit_receipts`, `context_loss_sentinel` (`latest.json` regenerated) |
| `arc/claims/`, `arc/awaiting/habits/`, `arc/history/`, `arc/friends/state/`, `arc/tasks/`, or other dirs | Generic `arc_records(kind, path, id, body, generation)` table; unknown kinds reported in receipt |
| `state/presence/self.json` | `presence` table |

- **Strict fail-loud parsing:** Any corrupt or malformed v1 file is copied to `state/quarantine/arc/<original-relative-path>` and reported in `ouro doctor` — never silently dropped.
- **Idempotency:** Each imported row records `generation = 1`, its source path, and SHA-256. Re-running `ouro migrate-arc` inserts `0` new rows and writes an identical receipt in `bundle-meta.json` and `state/ouro.db`.
- **Original files preserved:** v2 never deletes v1 `arc/` files automatically. They stay on disk until an operator explicitly runs cleanup after full verification.
- **Git sync after cutover:** `ouro-arc` exports deterministic, byte-stable JSON snapshots (plus `arc/SUMMARY.md`) back into `arc/` for git sync while keeping `state/ouro.db` git-ignored.

### Verification (`agent-runnable`)

```bash
ouro migrate-arc --agent <agent> --json   # second run: inserted counts must all be 0
ouro status --agent <agent> --json
ouro doctor --agent <agent> --json
```

Settle every finding doctor reports before you start the daemon, except that it isn't running yet; each says who fixes it and how.

Inspect `quarantined` and `unknown_kinds` in the import receipt and resolve any quarantined file before continuing.

---

## Phase 3: Starting the v2 Daemon & Native Senses

All v2 senses run out-of-process over Sense Protocol v1 (authenticated Unix domain socket / Windows named pipe / stdio) with host-owned trust ceilings. No sense plugin reads environment variables for configuration — every secret passes via `--token-file` or vault-backed files.

### 3.0 Start the Daemon (`agent-runnable`)

```bash
ouro up --agent <agent>
```

- The daemon listens for senses on `<bundle>/state/sense.sock` (`--sense-socket` overrides it) and writes a token for each sense enabled under `senses` in `agent.json` to `<bundle>/state/sense-tokens/<sense>.token` (mode `0600`). v1's `~/.ouro-cli/sockets/` and `~/.ouro-cli/tokens/` paths are not used.
- It creates `<bundle>/state/media` at startup and accepts files staged under `<bundle>/state/senses/`, so give each sense a staging folder there (`state/senses/imessage-staging`, `state/senses/teams-staging`).
- A sense started with these socket and token paths finds the bundle's `state/` folder from them and keeps its own files under `state/senses/<sense>/`; `--state-dir` sets it explicitly.
- The daemon reloads `agent.json`, the psyche files, skills and habits when they change, before the next turn or scheduler tick, without a restart. A lane edit applies from the next turn, and a turn already running finishes on the model it started with. `mcpServers` is read only at startup: run `ouro restart` after changing it (or, where no LaunchAgent runs the agent, `ouro stop` and `ouro up`).
- Each network sense answers a loopback `GET /health`. Set the address each one listens on in its `senses.<sense>` entry, as below, so `ouro doctor` can check it.
- Once the daemon is up, back up the migrated database (`agent-runnable`). The running daemon copies it without stopping, checks the copy with `PRAGMA integrity_check`, hashes it and puts it in `state/backups/`, keeping the newest 7 (`--keep` changes that). Then check the copy by the file name the backup printed:

  ```bash
  ouro backup --agent <agent>
  ouro backup verify --agent <agent> ouro-<UTC time>.db
  ```

  `backup` reports the file, its size and SHA-256, and any older backups it removed (`--json` adds `integrity_ok` and `via: "daemon"`). `backup verify` reads the copy without changing it, reports the same SHA-256 and counts the episodes, obligations, cares, intentions and habits it holds; it exits `3` for a copy that is not usable.

### 3.1 Native AHP 1.0.0 Sense (`sense-ahp`)

`sense-ahp` connects directly to AHP 1.0.0 clients (such as the GitHub Copilot desktop app) over a loopback WebSocket (`ws://127.0.0.1:<port>`):

```bash
sense-ahp \
  --sense-socket ~/AgentBundles/<agent>.ouro/state/sense.sock \
  --token-file ~/AgentBundles/<agent>.ouro/state/sense-tokens/ahp.token \
  --listen 127.0.0.1:<port> \
  --state-file ~/AgentBundles/<agent>.ouro/state/senses/ahp/state.json
```

Set `senses.ahp.listen` in `agent.json` to the same address, so `ouro doctor` checks the sense's `/health`. With the state file in `state/senses/ahp/`, files attached to prompts are staged in `state/senses/ahp-staging` (`--staging-dir` overrides it), and a steering message from the app reaches the running turn before its next step. Setup, health fields and limits are in [`docs/copilot-app-integration.md`](../copilot-app-integration.md).

Key protocol invariants:
- Non-loopback binds without TLS are refused (`NonLoopbackWithoutTls`).
- Inbound prompts arrive via `dispatchAction` (`chat/turnStarted`, `chat/pendingMessageSet`) — AHP 1.0.0 has no `chat/message` method.
- Cross-session peer envelopes in `_meta["copilot.modelText"]` are stripped to clean prompt text, validated via `ouro-friends`, and capped at the host's AHP transport ceiling.
- Outbound peer/session actions (`create_session`, `list_sessions`, `get_sessions_status`, `send_session_message`) run through tools advertised by the connected app in `activeClient.tools`.
- Streaming replies emit `chat/responsePart`, `chat/delta`, and `chat/turnComplete`. Digest-bound approvals arrive as a tool call waiting for confirmation (`chat/toolCallStart`, then `chat/toolCallReady`) and are answered with `chat/toolCallConfirmed`; `chat/inputRequested` is not used.

### 3.2 iMessage Sense (`sense-imessage`)

On a Mac, a person installs BlueBubbles there, signs in to Messages with the agent's own Apple account and turns on [BlueBubbles' Private API](https://docs.bluebubbles.app/private-api) (`human-required`). Then run `ouro connect imessage --agent <agent>` (`agent-runnable` with `--api-key-file`). It takes the password, address and port the agent used on v1, or asks for BlueBubbles' password; tests that BlueBubbles can send; keeps the password in the login keychain; turns the sense on and v1's off; writes and loads the LaunchAgent `bot.ouro.v2.<agent>.imessage`; tells BlueBubbles where to post texts; restarts the agent if it has to; and waits until it is connected. Run it again when BlueBubbles' password or address (`--server-url`) changes. A LaunchAgent you made by hand is left alone. BlueBubbles has to be open for texts to arrive, so have it start at login.

A Mac's line to Apple can die without the Mac noticing, and texts then wait up to 10 minutes. [Housesitter](https://github.com/ourostack/housesitter) has a job that finds a dead line within a minute or so. If the Mac doesn't have it, `ouro connect imessage` ends with the command that adds it, and `ouro-v2 doctor` gives the same one: run `npx --yes 'github:ourostack/housesitter#semver:*' push-line --install` in Terminal on that Mac. It needs Node 22.18 or later and git, asks for an administrator's password once, and sets up nothing else of Housesitter. A work Mac goes without it, because it sends packets of its own.

The agent holds messages from people it doesn't know. Text it, then tell the agent in `ouro chat <agent>` that it was you.

By hand, and on other systems:

```bash
sense-imessage \
  --sense-socket ~/AgentBundles/<agent>.ouro/state/sense.sock \
  --token-file ~/AgentBundles/<agent>.ouro/state/sense-tokens/imessage.token \
  --listen 127.0.0.1:<port> \
  --server-url <bluebubbles-server-url> \
  --password-file <vault-rendered-password-file> \
  --webhook-secret-file <vault-rendered-secret-file> \
  --staging-dir ~/AgentBundles/<agent>.ouro/state/senses/imessage-staging
```

Add `--allow-loopback-http` when the BlueBubbles server runs on the same machine over plain HTTP. What changes from v1:
- Each reply arrives once, whole: the sense declares `streaming_edits: false`, so nobody sees a sentence cut off by a stalled edit.
- A 1:1 chat is one session. An inline reply stays in it, and its turn opens with a quote of the message it answers.
- `send_message` can attach files (up to 25 MiB each) from Family-trust turns.
- Replies read like texts: Markdown markers come off, a link reads as `label (url)`, and a long reply splits at a paragraph, line or sentence break. A tapback is recorded on the message it reacts to without asking the model or replying.
- `ouro doctor` probes the sense's `/health` (`http://127.0.0.1:18790/health` unless `senses.imessage.listen` or `port` names another address) and warns while BlueBubbles' webhooks are being rejected or sends are failing. Requests from other programs that reach the sense's port are only logged, as `stray_request` with their `user_agent` and `peer`.

### 3.3 Thin Teams Sense (`sense-teams`)

On a Mac, run `ouro connect teams --agent <agent>` (`agent-runnable` with `--app-id`, `--tenant` and `--api-key-file`). It takes the bot, client secret and port the agent used on v1, or asks for the application ID, directory (tenant) ID and client secret of a bot made in the Azure portal; signs the bot in to Microsoft; keeps the secret in the login keychain; turns the sense on; writes and loads the LaunchAgent `bot.ouro.v2.<agent>.teams`; restarts the agent if it has to; and waits until it is connected. Then it says what is left in Azure: adding the Teams channel, and pointing the bot's messaging endpoint at an https address that leads to its port. With `--public-url <that address>` it also proves that messages sent there reach the agent. Run it again when the client secret expires or that address changes; what isn't given stays as it is. A LaunchAgent you made by hand is left alone. Stop v1's Teams first, because one address gets all the bot's messages.

Everyone in the organisation can write to the agent, as an acquaintance until a friend record says more: `ouro friend link <agent> --friend <id> --provider aad --external-id <object ID in Entra>`.

By hand, and on other systems, `sense-teams` runs on `ouro-chat-sense` and shares unified turn continuity with `sense-ahp` and every other sense through `ouro-sense-host`:

```bash
sense-teams \
  --sense-socket ~/AgentBundles/<agent>.ouro/state/sense.sock \
  --token-file ~/AgentBundles/<agent>.ouro/state/sense-tokens/teams.token \
  --listen 127.0.0.1:<port> \
  --app-id <bot-app-id> \
  --app-secret-file <vault-rendered-secret-file> \
  --staging-dir ~/AgentBundles/<agent>.ouro/state/senses/teams-staging \
  --allowed-tenant <tenant-id>
```

Name every tenant whose people may talk to the agent with `--allowed-tenant` (repeat it for more). They start as acquaintances without a friend record. With no tenant named, Teams is open: only people with a friend record above stranger get an answer.

Conversation references persist to `state/senses/teams/conversations.json` (`--conversations-file` overrides it), so replies and proactive messages reach the right chat after a restart. A chat stays one conversation, even for quoted replies. Approval cards arrive as Adaptive Cards 1.5 with one button per action. Set `senses.teams.listen` to the `--listen` address so `ouro doctor` checks the sense's `/health` (a `0.0.0.0:<port>` address is checked at `127.0.0.1:<port>`). Verify Bot Framework JWT validation, allowed-tenant filtering, streaming-edit throttling with guaranteed finalization recovery, and mobile-safe attachment delivery (`attachment:<source>:<id>`).

On v2, v1's presence owners no longer say which machine has Teams: the agent's copies tell which copy the bot's messaging endpoint points at, whether it works and which copy is ready to take over by hand ([Teams on several copies](../../engine/README.md#teams-on-several-copies)). They don't move the bot yet, so v1's tunnel controller (`bot.ouro.teams-tunnel`) is still how it moves on a machine that runs it, and a copy on such a machine can't be named to take Teams. To move a machine off it, leave it running until the machine has a stable public address and its setup file, and doctor says the address reaches sense-teams; then cut over in one sitting: point the bot at the stable address, check a message arrives, then retire the job. The copy reports ready only after that. Messages sent during the switch can be missed, and stopping the job first takes Teams down (the engine README gives the order).

### 3.4 Hosted Mail Sense (`sense-mail`) & Retiring Embedded SMTP

Ouroboros v2 **completely removes** v1's embedded `0.0.0.0` cleartext SMTP listener (`AUTH` and `STARTTLS` disabled).

1. **Check for embedded SMTP config (`agent-runnable`):** `ouro doctor` rejects any bundle still enabling the embedded SMTP listener with explicit remediation guidance.
2. **Set it up on a Mac (`agent-runnable` with `--api-key-file`):** `ouro connect mail --agent <agent>`, or `ouro account ensure --agent <agent>`, does steps 3 and 5. It takes the mail service's token, the keys that open the mailbox and the list of people the agent may write to from the v1 vault, or asks for the token and who the agent may write to; checks the token; keeps token and keys in the login keychain; makes the address, or finds the one there is; turns the sense on; writes and loads the LaunchAgent `bot.ouro.v2.<agent>.mail`; restarts the agent if it has to; and waits until it is connected. `--may-write <address or domain>`, once for each, replaces the list, and `--may-write nobody` empties it: until someone is on it, the agent can read and not write, replies included. When the mail service has a key that isn't on this Mac or in the v1 vault, `--rotate-missing-mail-keys` makes a new one; mail locked with the lost key stays unreadable. The private keys stay on the Mac that has them. A LaunchAgent written by hand is left alone and named.
3. **Provision a hosted mailbox by hand (`agent-runnable`):** Ensure `workSubstrate.mode: "hosted"`, `workSubstrate.mailControl.url`, and its bearer token are present in vault `runtime/config`, then provision `<agent>@ouro.bot` while the agent is still on v1, with `ouro account ensure --agent <agent>` (or `ouro connect mail --agent <agent>`).
4. **Verify `RSA_PKCS1_OAEP_PADDING` compatibility (`agent-runnable`):** Confirm hosted `ouro-work-substrate` (`apps/mail-ingress` / `mail-control`) and `sense-mail` both enforce explicit `RSA_PKCS1_OAEP_PADDING` (SHA-256) and fail-closed auth-failure quarantine ordering before any content parsing.
5. **Start the sense by hand (`agent-runnable`):**

   ```bash
   sense-mail \
     --sense-socket ~/AgentBundles/<agent>.ouro/state/sense.sock \
     --token-file ~/AgentBundles/<agent>.ouro/state/sense-tokens/mail.token \
     --agent-id <agent> \
     --mailbox <agent>@ouro.bot \
     --work-substrate-url <work-substrate-url> \
     --api-token-file <vault-rendered-token-file> \
     --private-key-id <key-id> --private-key-file <vault-rendered-key-file> \
     --autonomy-policy-file <autonomy-policy.json> \
     --health-listen 127.0.0.1:<port>
   ```

   Set `senses.mail.health_listen` in `agent.json` to the same address, so `ouro doctor` checks the sense's `/health` for failing mailbox reads and sends. Who is let in is kept with the hosted mailbox and read with the mail, so a decision needs no restart: `mail_sender` lets an address in or turns it away. Everyone else waits in Screener, and the owner gets a body-safe notice in the private `owner-private:mail-screener` conversation, where a reply is never emailed to the unscreened sender. Replies carry the subject, `In-Reply-To` and `References` of the message they answer, and threads are kept in `state/senses/mail/threads.json`. Without `--autonomy-policy-file`, outbound mail is not gated and the sense warns at startup.
6. **Human-confirmed production gates (`human-required`):** DNS/MX changes, SPF/DKIM/DMARC records, and enabling autonomous native-agent outbound sending (`mailroom.autonomousSendPolicy`) remain explicitly human-confirmed.

### 3.5 Agent-to-Agent Sense (`sense-a2a`) & Moving the v1 Key

On a Mac, run `ouro connect a2a --agent <agent>` (`agent-runnable`). It copies v1's key from the vault when others already know the agent by it, keeps v1's address, turns the sense on, writes and loads the LaunchAgent `bot.ouro.v2.<agent>.a2a`, restarts the agent if it has to, and prints the card to give other agents. Without `--public-url` the card is for this Mac only; for other machines, add the https address that leads here. Run it again with `--host`, `--port` or `--public-url` to change the address. A LaunchAgent you made by hand is left alone. If the key for the published DID is missing and there's no copy for v2 to restore, setup stops before changing the address or job. Restore the same key as the command explains, then try again.

Sharing a card tells another agent where to write, not whether it can. To let it write and give this agent a way to answer, run `ouro a2a onboard --agent <agent> --card-url <the other agent's card URL>`; the running sense picks it up, and the other agent adds this one the same way.

By hand, and on other systems: v2 keeps the A2A signing key in the OS keychain. v1 keeps an agent's own key in its vault, so copy it over before `sense-a2a` starts for the first time, or v2 makes a new key and peers no longer know the agent (`agent-runnable`):

```bash
ouro a2a identity --agent <agent> --copy-for-v2 --json
sense-a2a identity --agent-name <agent> --json
```

Both commands must print the same `did`. If the first one reports a different key already in the keychain, v2 has already made one: decide which DID peers should keep before you delete either. The vault keeps its copy, so v1 can still sign after a rollback. `~/.ouro-cli/a2a/client-identity.json` is a different identity, the `ouro` CLI's own. v1 moves that key into the keychain the first time it is used, where `sense-a2a` finds it as `--identity-id default`. On Linux without a Secret Service, and on Windows, v1 uses a store v2 can't read, so neither key carries over: install a Secret Service first, or have peers accept the new DID. `--plaintext-key-dir` (files only this OS user can read) is allowed only on a machine with no OS keychain. List the agents it may message in `state/senses/a2a/peers.json` (or pass `--peers-file`), then start `sense-a2a` with the daemon's socket and `a2a` token, plus `--agent-name`, `--listen`, `--public-url` and `--seen-dir`. Set `senses.a2a.listen` in `agent.json` to the `--listen` address, so `ouro doctor` checks the sense's `/health`.

To keep the key working if the login keychain is lost, run `sense-a2a identity --agent-name <agent> --keep-off-keychain <did>`. It goes into `~/.ouro-cli/a2a/identities/<agent>.identity/<agent>.sealed`, encrypted to this machine and OS user, and the keychain is not used for it again. That file does not open on another machine. To move the agent or put the key in a vault, run `sense-a2a identity --agent-name <agent> --copy-key-to <path>` on the old machine. On the new one, put the copy in that folder (mode 700) as `<agent>.json` (mode 600): it is encrypted and removed the first time the key is used.

### 3.6 Voice (`sense-voice`)

On a Mac, start a tunnel whose https address leads to port 18910, or to the port v1 took calls on, then run `ouro connect voice --agent <agent>` (`agent-runnable` with `--account-sid`, `--public-url` and `--api-key-file`, whose file has the Twilio auth token and the OpenAI key, each on its own line). It tests both, keeps them in the keychain, turns the sense on, writes and loads the LaunchAgent `bot.ouro.v2.<agent>.voice`, restarts the agent if it has to, checks that the address leads to this sense, and points the Twilio number at it. An agent that had a phone line on v1 keeps its account, keys, address, port and number while its vault can be read. A number that rings something else is left alone unless you name it with `--number`. On a new line, `gpt-4o-mini-tts` reads the agent's replies when the key can use it; when it can't, the result says so and `gpt-realtime` reads them. `--speech-model <model>` names another, or gives one to a line that has none, and `none` takes it away. Run it again to check the line; it keeps the models the line has. On a new line, `gpt-realtime-2.1` holds calls by itself when the key can use it ([which calls](../../engine/README.md)), so the other person doesn't wait seconds for each reply; its sound costs what `gpt-realtime`'s does, and its text output $24 a million tokens instead of $16. `--realtime-model <model>` names another, or gives one to a line that has none, and `none` has a turn write every reply. The command takes no Azure OpenAI key: for Azure, set the line up by hand.

By hand, and on other systems: start `sense-voice` with the daemon's socket and `voice` token, `--agent-id`, `--listen`, `--public-base-url` (the HTTPS address Twilio reaches), `--audio-root-dir`, and the agent's Twilio and OpenAI credentials from its vault: `--twilio-account-sid` (`voice.twilioAccountSid`), `--twilio-auth-token-file` (`voice.twilioAuthToken`) and `--openai-api-key-file` (an OpenAI key with Realtime access). To use Azure OpenAI instead, put that resource's key in the file and add `--azure-endpoint https://<name>.openai.azure.com`, with the names of its deployments in `--realtime-model`, `--transcription-model` and `--speech-model`. Give `--speech-model` a text-to-speech model such as `gpt-4o-mini-tts`: it reads the agent's replies as written, a sentence at a time. Without it the Realtime model reads them, and it can answer a question it was given to ask, with made-up facts. Point the Twilio number's voice webhook at `<public-base-url>/incoming`. v1's SIP route is gone: drop `--openai-webhook-secret-file` and `--sip-uri`. Without the credentials the sense refuses calls and its health names the one that is missing or refused; while a service is out of reach its health says so, and it starts again once that changes. The agent places calls with its `voice_call` tool (Family trust): they ring from the Twilio number whose voice webhook is `<public-base-url>/incoming`, and once answered they take the same path as an incoming call. v2 doesn't read v1's `voice.twilioOutboundConversationEngine`.

### 3.7 Shell Reach & Habit Trust (`human-choice`)

Family-trust turns run `shell` as the owner's own terminal would, as v1 did. Friend turns run it in the OS sandbox: the workspace only, with no network. Habits run with Family trust by default in v2, so give a habit `trust: friend` in its frontmatter when it should not reach the whole machine. See [the architecture doc](../architecture/rust-v2-architecture.md#where-the-shell-and-file-tools-reach).

### 3.8 Hooks (`human-choice`)

Off until the person turns them on:

- **Reflection** is gone from v2: nothing writes episodes, promises or psyche proposals from conversations for the agent. `ouro-v2` ignores, with a warning, the old `reflection` block and `scheduler.autoReflectIdleMinutes`.
- **Hooks** in `<bundle>/hooks.json` run at turn start, around tools, before compaction and at turn end, from the next turn after an edit, and an existing Claude Code or Copilot CLI hooks file loads too. A `hooks.json` that does not load stops every turn, so run `ouro doctor` after writing one and check `hooks_load`. The events and contract are in [the architecture doc](../architecture/rust-v2-architecture.md#hot-reload--lifecycle-hooks).

### 3.9 Telegram (`sense-telegram`)

On a Mac, get a bot token from Telegram's @BotFather (`human-required`), then run `ouro connect telegram --agent <agent>` (`agent-runnable` with `--api-key-file`). It tests the token, keeps it in the login keychain, turns the sense on, writes and loads the LaunchAgent `bot.ouro.v2.<agent>.telegram`, restarts the agent if it has to, and waits until messages get in. Run it again to change the bot. A LaunchAgent you made by hand is left alone.

The agent holds messages from people it doesn't know. Message the bot, then tell the agent in `ouro chat <agent>` that it was you.

By hand, and on other systems:

1. Get a bot token from Telegram's @BotFather and save it in a file only this OS user can read (mode 600) (`human-required`).
2. Set `"telegram": { "enabled": true }` under `senses` in `agent.json`, then run `ouro restart --agent <agent>`, which writes the sense's token (`agent-runnable`).
3. Start the sense (`agent-runnable`):

   ```bash
   sense-telegram \
     --sense-socket ~/AgentBundles/<agent>.ouro/state/sense.sock \
     --token-file ~/AgentBundles/<agent>.ouro/state/sense-tokens/telegram.token \
     --bot-token-file <file-with-the-bot-token> \
     --offset-file ~/AgentBundles/<agent>.ouro/state/senses/telegram/offset
   ```

   With `--offset-file` it asks Telegram for new messages, so nothing on the internet has to reach this machine. To have Telegram call a webhook instead, pass `--listen <addr:port> --webhook-secret-file <path> --sent-file <path>`. The last is where it records how far each message got, so a restart doesn't send any of it twice; without it, that goes beside the webhook secret or the offset file.

   Photos, voice notes, videos, stickers and files people send are kept in `staging` beside the offset file. The agent opens only what is under its bundle's `state/senses/`, so keep the offset file there, or pass `--staging-dir ~/AgentBundles/<agent>.ouro/state/senses/telegram/staging`. A webhook always needs `--staging-dir`; without it the agent is told a file came and that it couldn't be kept. Telegram gives bots files of up to 20 MB, and the agent is told when one was bigger.

   `--api-root` sends every request, files included, to another address than `https://api.telegram.org`: https anywhere, or plain http to a proxy on this computer, such as `http://127.0.0.1:8081`. The proxy can then hold the real token, and `--bot-token-file` whatever the proxy expects in its place.

   One bot token works in one place at a time: stop v1's Telegram sense, or a copy on another machine, first.
4. Message the bot, then run `ouro doctor --agent <agent>` (`agent-runnable`).

---

## Phase 4: Migrating Product Verticals to Extracted Agent Plugins 1.0

Core `engine/` contains zero RSVP, Trips, Commerce/Stripe, or Hackamore code. Every bundle that uses a vertical installs and pins its standalone Agent Plugins 1.0 package from [`plugins/marketplace.json`](../../plugins/marketplace.json) into `plugins.lock.json` (`commit` = 40-char lowercase hex SHA, `sha256` = 64-char `ouro-plugin-tree/1` digest). Unpinned branch refs (`main`, `master`, `HEAD`, `latest`) are rejected.

| Vertical | Plugin package | Preserved bundle paths | Detailed migration guide |
|---|---|---|---|
| Ouroboros Agent Persona Bridge | `plugins/ouroboros-agent/` | `<bundle>/` (exposed to Copilot CLI, Claude Code, Codex, ACP via `ouro mcp-serve` / `acp-serve`) | [`plugins/ouroboros-agent/README.md`](../../plugins/ouroboros-agent/README.md) |
| Event RSVP | `plugins/rsvp/` | `rsvp/config.json`, `state/rsvp/`, `state/senses/bluebubbles/outbound/` | [`plugins/rsvp/MIGRATION.md`](../../plugins/rsvp/MIGRATION.md) |
| Encrypted Trip Ledger | `plugins/trips/` | `trips/ledger.json`, `trips/records/<tripId>.json` (import existing v1 private key into vault; never overwrite before verifying decryption!) | [`plugins/trips/MIGRATION.md`](../../plugins/trips/MIGRATION.md) |
| Commerce / Stripe / Flights | `plugins/commerce/` | `state/commerce/checkouts/`, `state/commerce/access-log.jsonl` (enforces Ouro Actions `consequential` & `person-only` consent classes) | [`plugins/commerce/MIGRATION.md`](../../plugins/commerce/MIGRATION.md) |
| Optional macOS Computer Use | `plugins/hackamore-bridge/` | Optional macOS-only (`darwin`), pinned upstream `ourostack/hackamore` `v0.1.435` (`0913335df87920bf8a6e1945135a81a97398c42a`) | [`plugins/hackamore-bridge/MIGRATION.md`](../../plugins/hackamore-bridge/MIGRATION.md) |

> **Loader & CLI alignment note:** `plugins/hackamore-bridge/plugin.json` conforms strictly to Agent Plugins 1.0.0 (`extensions["bot.ouro.plugin"].contract = "computer-use/1"`), which `engine/crates/ouro-hands/src/plugins.rs` reads preferentially (with backwards-compatible fallback to legacy top-level `ouro.contract`) when activating `ouro_hands::hackamore::resolve()`. `ouro-v2 mcp-serve` accepts both `--agent <name>` (resolving `OURO_AGENT_HOME` / `~/AgentBundles/<name>.ouro`, matching `plugins/ouroboros-agent/mcp.json`) and explicit `--bundle <path>` (which takes precedence).

---

## Phase 5: Retiring Shepherd's Haiku Relay (`peer.mjs`)

In v1, `ourostack/shepherd`'s `src/peer.mjs` maintained a synthetic app session named `"Ouroboros"` running `claude-haiku-4.5` purely to relay `send_session_message` tool calls into other Copilot app sessions, alongside 10-second polling (`#2100`).

### Hard Gate Before Retirement

**Do NOT delete `peer.mjs` bindings or disable Shepherd app-session fallback until ALL five live end-to-end `sense-ahp` checks pass against the real desktop app** (loopback/mock tests alone do not retire it):

1. **Prompt in:** Real prompt enters `sense-ahp` via `dispatchAction` (`chat/turnStarted` and `chat/pendingMessageSet`) and produces one idempotent `sense.inbound` frame.
2. **Peer envelope:** Cross-session message arrives with `_meta["copilot.modelText"]`, is stripped to clean text, validated through `ouro-friends`, and capped at the AHP transport ceiling.
3. **Streamed reply:** Unified `ouro-sense-host` turn streams `chat/responsePart`, `chat/delta`, and `chat/turnComplete` cleanly without stranding mid-reply.
4. **Outbound peer/session action:** `sense-ahp` invokes an advertised tool from `activeClient.tools` (`send_session_message`, `create_session`, `get_sessions_status`, or `list_sessions`) and receives a verified result (or typed `unsupported_by_peer` when absent).
5. **Reconnect recovery:** Disconnecting and reconnecting the AHP WebSocket resumes cleanly with fresh session snapshots and zero duplicate turn execution.

### Post-Gate Retirement Steps

1. Disable `senses.app-sessions` and `senses.shepherd` polling/relay entries in `agent.json` (`agent-runnable`).
2. Confirm `sense-ahp` is connected in `ouro senses --json` and that `ouro doctor` prints its `ahp` line green (`agent-runnable`).
3. Archive the old `"Ouroboros"` Haiku relay session (`peer.mjs` `IDENTITY_NAME = 'Ouroboros'`, `IDENTITY_MODEL = 'claude-haiku-4.5'`) so no further Haiku relay turns or 10-second REST polling calls occur (`agent-runnable`).
4. Keep `ourostack/shepherd` installed solely as an external ops helper for `ourostack/housesitter` where needed — Ouroboros no longer calls `shepherd` for peer messaging.

---

## Phase 6: Cutover Verification & Rollback Checklist

Run every item in order and record the command output before marking a bundle cut over to v2:

| # | Check | Command / Verification | Expected Signal | Actor |
|---|---|---|---|---|
| 1 | Plugin catalog & contracts valid | `node scripts/validate-v2-plugins.mjs && node scripts/validate-v2-plugins.mjs --self-test` | Exit `0`, all 6 plugins + SHA-256 tree digests pass | `agent-runnable` |
| 2 | Bundle inspection & doctor clean | `ouro-v2 doctor --bundle ~/AgentBundles/<agent>.ouro --fix --dry-run --json`, then `--fix --json`, then `ouro doctor --agent <agent> --probe --json` | The dry run lists the safe repairs (missing `state/media` or `state/senses`, loose folder or token permissions, habit files without frontmatter) and writes nothing; `--fix` makes them and lists every finding left. Then exit `0` (zero unresolved findings, zero quarantined files, `state/` git-ignored, `self_healing.healthy` is `true`) | `agent-runnable` |
| 3 | Idempotent SQLite WAL migration | Run `ouro migrate-arc --agent <agent> --json` twice | Run 2 reports `0` inserted across every table; `state/ouro.db` in WAL mode | `agent-runnable` |
| 4 | Offline deterministic turn & approval | `ouro-v2 run-turn --bundle <path> --synthetic --message "status check" --json` | Exit `0`, valid JSON envelope, zero env vars read | `agent-runnable` |
| 5 | MCP & ACP serving smoke check | Start `ouro-v2 mcp-serve --bundle <path> --synthetic` and `ouro-v2 acp-serve --bundle <path> --synthetic` | MCP `initialize` + `tools/list` returns `send_message`, `check_response`, `status`, the read tools and the 6 `ouro_*` tools, and `resources/list` includes `ui://ouro/status`; ACP handshake succeeds | `agent-runnable` |
| 6 | Native senses healthy | `ouro senses --agent <agent> --json`, then `ouro doctor --agent <agent> --probe --json` | Every enabled sense connected; the `<sense>_sense_health` check of each enabled sense among `imessage`, `ahp`, `teams`, `mail` and `a2a` passes, and so do `hooks_load` and `runtime_self_healing`; hosted `sense-mail` with zero cleartext SMTP; shared continuity verified across senses | `agent-runnable` |
| 7 | v1 memory readable | `ouro obligations --agent <agent> --status all --json`, then `ouro memory search <a word from a known promise> --agent <agent> --json` | The imported v1 promises are listed with their status, and the search finds the promise and related episodes, cited by id | `agent-runnable` |
| 8 | Backup taken and checked | `ouro backup --agent <agent> --json`, then `ouro backup verify --agent <agent> <file> --json`, as in [Phase 3.0](#30-start-the-daemon-agent-runnable) | `integrity_ok: true` and `via: "daemon"`; `backup verify` exits `0` with the same `sha256`, and its counts include the imported v1 promises and episodes | `agent-runnable` |
| 9 | Extracted vertical proofs | Run each enabled plugin's migration verification (`rsvp`, `trips`, `commerce`, optional `hackamore`) | Existing v1 bundle data readable; `person-only` refusals return `code: "person-only"`; `consequential` calls pause for approval | `agent-runnable` + `human-required` (for live approvals) |
| 10 | Live AHP gate before Shepherd retirement | Confirm all 5 live AHP end-to-end checks in Phase 5 against real desktop app | All 5 pass; Haiku relay (`peer.mjs`) archived; zero polling storm | `human-required` (observe real app) + `agent-runnable` |
| 11 | Rollback dry-run | Switch `bundle-meta.json` marker back to v1 and move `state/ouro.db` aside on a staging copy | v1 reads untouched `arc/` files losslessly | `agent-runnable` |
| 12 | Post-soak snapshot tidy-up (optional) | `ouro migrate-arc --agent <agent> --export --prune-stale --json` | Removes only v2-exported snapshot files whose records were deleted. No command deletes v1 `arc/` originals; archiving them after a clean soak is the person's call | `agent-runnable` + `human-choice` |

### Fast Rollback Procedure

1. Stop the agent on v2 and its senses: `ouro stop --agent <agent>` (`agent-runnable`). That holds only until the next login, so also take away what starts it again. On a Mac, delete `bot.ouro.v2.<agent>.plist` and `bot.ouro.v2.<agent>.minder.plist` from `~/Library/LaunchAgents`. On Linux, disable the systemd units that start it.
2. Restore the `bundle-meta.json` engine marker to v1 and remove (or archive outside the bundle) `state/ouro.db`, `state/ouro.db-wal`, and `state/ouro.db-shm` (`agent-runnable`).
3. If the agent's folder syncs to a git remote, take ouro-v2's notes off it, so `ouro clone` on another computer doesn't take the agent for one on ouro-v2. Push the restored marker too (`agent-runnable`):

   ```sh
   cd ~/AgentBundles/<agent>.ouro &&
     git ls-remote origin 'refs/ouro/copies/*' | cut -f2 | while read -r ref; do git push origin --delete "$ref"; done
   ```

   If `sync.remote` in its `agent.json` names another remote, use that name for `origin`.
4. Note any records created exclusively on v2 from the deterministic JSON snapshots under `arc/` if manual re-import is desired (`agent-runnable`).
5. Start the v1 daemon (`ouro up`) and verify `ouro status --json` (`agent-runnable`). Because v2 never modifies or deletes original v1 `arc/`, `rsvp/`, `trips/`, `house/`, or `state/commerce/` files, rollback is lossless while those originals stay in place.
