# Setting Up An Agent On A New Machine

This guide covers how to get an existing Ouroboros agent running on a second (or third, or fourth) machine. The agent's bundle — its identity, memory, habits, and state — lives in a git repo that syncs across machines. The agent's raw credentials live in the agent vault, which is the agent's password manager. The durable Ouro-owned story is bundle plus vault; local unlock material is recreated per machine.

## Prerequisites

You need:
- **git** on the target machine. A Linux host with no git and no package manager to install it (a BusyBox appliance, for example) can run `ouro git install`, which installs a portable git under `~/.ouro-cli/tools/git` (GitHub Desktop's dugite-native build for arm64, x64 or arm, checked against a pinned sha256; HTTPS needs the host's `libcurl.so.4`). Ouro uses it only when the host has no git of its own, and `ouro clone` installs it on its own when git is missing. `ouro git status` shows which git is in use. `ouro-v2 git install` and `ouro-v2 git status` do the same without Node.js, and each finds what the other installed; `ouro-v2 clone` names the command when git is missing and doesn't run it by itself. Without `gh` on such a host, give git its own credentials: an HTTPS remote with git's `credential.helper store` (a token in `~/.git-credentials`, mode 0600), or an SSH remote with an ECDSA or RSA key (Dropbear's client has no ed25519).
- **Node.js** (LTS recommended — install via [nvm](https://github.com/nvm-sh/nvm) or your package manager)
- **Access to the bundle's git remote** (the repo where the agent's bundle is backed up)

If you're setting up on **Windows**, you also need:
- **WSL2** — install with `wsl --install` from an admin PowerShell. v1 does not support native Windows; the v1 daemon runs inside WSL2 (for `ouro-v2` on native Windows, see [Platform support](#platform-support)).
- **Node.js installed inside WSL** (not the Windows-side Node)
- **Claude Code installed on the Windows side** if you want the agent available in Claude Code

## Step 1: Install the harness

On **macOS or Linux** (or inside WSL on Windows):

```bash
npx ouro.bot@latest
```

On first run, this installs the `@ouro.bot/cli` package, creates the `ouro` command, and adds it to your PATH. Follow the shell hint it prints (`source ~/.zshrc`, `source ~/.bash_profile`, etc.) or open a new terminal.

**On a small host** (a router or single-board computer with about 1 GB of memory and little disk), leave out the optional product packages first:

```bash
npm config set omit optional
npx ouro.bot@latest
```

The optional packages are the Teams, Azure, Stripe and mail SDKs, the terminal chat UI (`ink` and `react`) and the bundled Bitwarden CLI. Leaving them out takes the install from about 221 MB and 426 packages to about 46 MB and 42. The core harness, its providers, the vault (Ouro reads and writes it natively) and the other senses work without them, and so do later self-updates, which read the same npm setting. Without the chat UI, `ouro` chats line by line. A vault that needs `bw` (Argon2id or two-step login) uses one on PATH or installs it. A feature that needs a missing package says so (for example `the Teams sense needs @microsoft/teams.apps, an optional package this install left out`); run `npm config delete omit` and reinstall to bring them back.

## Step 2: Continue An Existing Agent Bundle

On first run with no existing agents in a human terminal, bare `ouro` opens the home deck and offers the first two moves: hatch a new agent or clone an existing bundle. Pick **clone** and enter the git remote URL for the bundle:

```
Enter the git remote URL for the agent bundle: https://github.com/you/youragent.ouro.git
```

Or run directly:

```bash
ouro clone <bundle-git-remote>
```

For example:

```bash
ouro clone https://github.com/you/youragent.ouro.git
```

The clone command:
- Checks that git is installed (with platform-specific install instructions if not)
- Verifies the remote is accessible
- Clones the bundle to `~/AgentBundles/<name>.ouro/`
- Creates a fresh machine identity (each machine gets its own)
- Enables sync in `agent.json` so changes push/pull automatically
- Tells you what to do next

The agent name is inferred from the URL. Override with `--agent <name>` if needed.

**Already cloned manually?** If you `git clone`d the bundle yourself before running `ouro up`, the daemon will detect it and offer to enable sync.

**Guided flow:** After cloning in a terminal, the CLI offers to continue with provider auth, starting the agent, and dev tool setup, all inline. You can accept each step or skip it and run the commands yourself later. Without a terminal it asks nothing and prints those commands instead.

**An agent on ouro-v2** gets the commands that work for it: `ouro vault unlock` if it has a vault, `ouro auth verify`, `ouro up --agent <name>` and `ouro chat <name>`. Starting it leaves v1's daemon alone.

**Its channels come along on a Mac.** The old Mac keeps Telegram, iMessage, mail, Teams and Voice in the agent's vault while they work, and `ouro clone` sets them up on the new one and says for each whether it works or what it still needs. Stop the agent on the old Mac first with `ouro stop --agent <name>`, and once it has moved, run `rm -f ~/Library/LaunchAgents/"bot.ouro.v2.<name>.plist" ~/Library/LaunchAgents/"bot.ouro.v2.<name>.minder.plist"` there, because it would start again at the next login and both would answer. A channel stays on a Mac that only went quiet; if that Mac is gone for good, add `--stopped-there`. [More on each channel](../engine/README.md#one-agent-on-several-machines-ouro-v2).

A clone that fails exits 1 and says why.

If you are not in an interactive terminal, run the direct command instead:

```bash
ouro clone <bundle-git-remote>
```

## Which machine runs the agent

This section is for agents on v1. An agent on ouro-v2 has no home or roster: each copy runs where it is started and the copies share the work ([One agent on several machines](../engine/README.md#one-agent-on-several-machines-ouro-v2)). For such an agent, `ouro move` and `ouro presence join`, `handoff`, `status` and `failover` change nothing and name the `ouro doctor` line that lists its copies and how each is; `ouro-v2`, asked the same, names the `ouro-v2 doctor` line.

Each agent runs on exactly one machine, its home. The home is recorded as `home` in the bundle's synced `agent.json` and names a machine by its stable id from `~/.ouro-cli/machine.json`. The daemon starts only agents whose home is this machine, so once an agent has a home, cloning its bundle onto another machine does not make it run there.

An agent with no `home` yet (every agent from before homes existed) is the exception: it keeps running on any machine that holds no home at all, so upgrading never takes an agent dark. Two such machines can run the same agent twice, and `ouro status` warns about every agent running here without a home. Once a machine is home to any agent, it runs only its own agents and leaves agents without a home alone.

To make this machine an agent's home, run:

```bash
ouro move <agent> here
```

The move refuses to start unless the bundle is exactly in step with its remote: no unpushed commits (a move never publishes a sync backlog as a side effect; fix bundle sync first) and no uncommitted change to `agent.json`. It then catches up with the remote, records this machine as the home (and the old home as `home.previous`), commits only `agent.json` and pushes. If another machine changed the home while the move was being pushed, the move is undone and says which machine won; nothing is ever silently overwritten.

Then run `ouro up` here to start the agent. The old home stops it within about a minute: each daemon checks its agents' leases on disk and on the bundle remote every minute, stops any agent homed elsewhere, reports the lease conflict in `ouro status`, and declines turns for it. Its next `ouro up` stops managing the agent at all.

### Moving existing agents onto homes

When two machines already share bundles, give each agent a home in this order so nothing goes dark or runs twice:

1. Upgrade the machine that should keep running an agent (for example, the Mac that runs `my-agent`). With no homes yet, it keeps running everything it ran before.
2. On each machine, claim the agents that belong there: `ouro move <agent> here`. From then on, that machine runs only the agents it claimed.
3. Run `ouro up` on that machine and check `ouro status`: every agent shows `home: this machine`, `home: <machine>, not run here`, or `no home` with the claim command.

`ouro` and `ouro-v2` share the same machine id. If an older `ouro-v2` left the dates out of `machine.json`, `ouro` fills them in on the next command that saves the identity. Machine-scoped settings stay under the same id.

If a machine's identity is ever replaced (a new `machine.json`), the agents homed on the old id stop running there. `ouro status` points this out when an agent's home has this machine's name but a different id; run `ouro move <agent> here` to take it back.

### One agent on several machines at once (presence)

An agent can instead be present on several machines at the same time: one named agent, one bundle synced through git, and a presence on each machine that knows exactly which machine it is on. Each machine opts in, and the bundle carries a roster. This is for agents on v1: copies of an agent on ouro-v2 need no roster, home or handoff, and `ouro doctor` lists them.

```bash
ouro presence join --agent <agent> --role always-on --name <machine name>   # on each machine
ouro up                                                                    # restart so the daemon follows the roster
ouro presence status --agent <agent>
```

`join` adds this machine to the `presence` block in `agent.json` (by the same compare-and-swap as `ouro move`) and turns presence on for this machine in `~/.ouro-cli/presence.json` (`{ "enabled": true }`, never synced; `OURO_PRESENCE=1|0` overrides it). The first join creates the roster with every shared sense owned by the agent's `home`.

- **Machine-scoped senses** (cli, shepherd, app-sessions) run on every presence and see only their own machine.
- **Shared senses** (teams, telegram, mail, bluebubbles, voice, a2a) and **habits** (with awaits) run only on the machine the roster names as their owner. Move one with `ouro presence handoff <sense> <machine> --agent <agent>`; the old owner stops it and the new owner starts it within about a minute of each pulling the change (each presence-aware daemon pulls and pushes the bundle every minute).
- **Where i am.** Every prompt carries a `## where i am` block: this machine's name, role, OS and location, each peer with its last-seen time, and the shared senses this presence owns. Each presence publishes `presence/<machineId>.json` (version, last seen, name, role, OS, location, owned senses) every 15 minutes. `ouro presence location office` records where a moving machine is now. Only agents on v1 read it; nothing on ouro-v2 does, and `ouro-v2 presence location` saves nothing. A `locationCommand` (below) replaces it whenever that command reports another place.
- **Never on two machines at once.** `home` stays in `agent.json` for daemons that know only `home`. Until every roster machine has published a presence record at or after the roster's `minVersion`, and while `home` names a machine off the roster, every shared sense stays with `home` and handoffs refuse. A new owner starts a shared sense only once the old owner's record no longer lists it (each presence republishes as soon as what it owns changes). Ownership is static: a sleeping or unreachable owner keeps its senses until it releases them or leaves the roster; automatic failover comes later, with fencing. `ouro rollback` to an `ouro` version before presence removes this machine's records, so its peers fall back to `home`; turning presence off takes effect at the next daemon start (`ouro up`), which does the same before any sense starts. A daemon with presence off, or a bundle without a roster, behaves exactly as before.
- **Teams sends from a machine without Teams.** When a presence that does not run Teams sends to a Teams friend outside a Teams turn (`send_message` from `ouro msg`, a habit or the private runtime), it writes the message to `presence/outbox/` in the bundle instead of queueing it locally, and `send_message` reports it as forwarded to the owner. The owner's Teams sense sends each forwarded message within about 30 seconds of pulling it and deletes the file; one it can never send (no routable target, unknown friend, not trusted, blocked content, or a file it cannot read) moves to `state/outbox-failed/`. With both machines syncing every minute, a forwarded message usually arrives within two or three minutes.
- **Location and arrival.** Set `"locationCommand": ["<cmd>", "<arg>", …]` in `~/.ouro-cli/presence.json` to have the daemon ask a command each minute where this machine is (it prints a location, or JSON `{ "location": … }`). Set `"onArrive": { "office": ["<cmd>", …] }` to run a command the first time each day the machine arrives somewhere; the daemon hands its output (JSON `.teams` or `.text`, else the raw text) to the agent to tell its owner, once, with a receipt in `state/presence-arrivals.json` so a restart never repeats it.
- **Keep each presence's own files out of git.** Every presence rewrites its flight recorder and `bundle-meta.json` on each turn or daemon start, so tracking them makes every sync conflict. Before a second machine joins, add these to the bundle's `.gitignore` and untrack them (`git rm -r --cached <paths>`) in one commit: `arc/flight-recorder/latest.json`, `arc/flight-recorder/events/`, `arc/flight-recorder/context-loss-sentinel/` and `bundle-meta.json`.
- **Priority.** Set `"nice": 10` in `~/.ouro-cli/presence.json` to run this machine's daemon (and everything it starts) at launchd `Nice` 10, for a machine whose foreground work comes first.

## Step 3: Unlock the agent vault

Each agent owns its own Bitwarden/Vaultwarden vault for provider credentials. Provider/model selection is stored in `agent.json` inside the bundle. See [docs/auth-and-providers.md](auth-and-providers.md) for the full story.

If this is an existing bundle, unlock its vault on this machine before starting the daemon:

```bash
ouro vault unlock --agent <agent>
```

On a headless machine with no terminal to type into (an appliance set up over a script), give the secret on standard input instead; it is read once and never appears in argv or shell history:

```bash
ouro vault unlock --agent <agent> --secret-file /dev/stdin < unlock-secret.txt
```

`ouro vault create`, `replace` and `recover` take the same `--secret-file <path>` (a file, `/dev/stdin` or `/dev/fd/<n>`); the secret must still meet the strength rules.

Ouro stores local unlock material in Keychain, DPAPI, Secret Service, a file sealed to the machine on Linux without a Secret Service, or an explicit plaintext fallback if the human chooses it. Local unlock material is a machine-local cache, not a credential source of truth.

If `ouro vault status --agent <agent>` says the vault locator is not configured in `agent.json`, this agent has not set up its vault yet. Run `ouro vault create --agent <agent>`, enter the new unlock secret twice when prompted, save it outside Ouro, then re-enter provider credentials with `ouro auth --agent <agent>`.

When bundle sync is enabled, vault setup and guided connectors that edit `agent.json` run the existing bundle sync path after the change. Watch for the `bundle sync:` line in the command output; if it reports a push failure, the local vault action still succeeded, but the bundle change needs sync repair before another machine can see it.

On v1, `ouro status` shows a pending failure right away. Sync queues one private notice for the agent with the reason and elapsed time, and one when sync recovers, even between daemon checks. A refused SSH key is flagged on the second failed push, including refusals while checking the remote before a first push. Other repeated push failures get 15 minutes to clear. Local commit errors and waiting for first-push approval don't count toward that clock. The first recorded failure time survives restarts.

If sync couldn't restore every file after an interrupted merge or rebase, `ouro status` keeps showing the Git ref that holds the saved work. The agent still gets both push notices. A successful push doesn't restore those files or clear the warning.

The first eligible private turn checks for a notice even if the grace period ended between daemon checks. A matching fetch failure doesn't repeat the warning on every turn. Unrelated errors remain visible. Notices don't wake the agent, block rest, message anyone or repair access. The agent decides whether to investigate or ask for help. A direct CLI turn still gets a short status hint without consuming the private notice, even if a stopped daemon left its socket behind.

Then refresh and verify the credentials this machine can use:

```bash
ouro repair --agent <agent>
ouro provider refresh --agent <agent>
ouro auth verify --agent <agent>
ouro vault config status --agent <agent> --scope all
```

If provider credentials are missing or stale, run:

```bash
ouro auth --agent <agent>
```

This walks you through authenticating with your model provider (Anthropic, Azure, GitHub Copilot, etc.). On WSL/Linux, vault unlock uses Linux Secret Service (`secret-tool`) by default. If no Secret Service answers, it uses a file sealed to the machine (`sealed-file`), so the file alone can't unlock the vault elsewhere. An `ouro-v2` agent's provider key is kept the same way. On an appliance that also has no readable machine identity, set `OURO_VAULT_UNLOCK_STORE=plaintext-file` for the ouro service and for every ouro command, including `ouro hatch`, so they all keep the unlock secret in a chmod 0600 file under `~/.ouro-cli`.

If this agent predates the vault-backed auth model, follow the **Old Auth-Style Agents** checklist in [docs/auth-and-providers.md](auth-and-providers.md) before relying on `ouro up`.

If the bundle already has vault coordinates but nobody ever saved an unlock secret, use the old-auth checklist instead of `ouro vault unlock`.

If the bundle already has vault coordinates but there is no local credential export because the agent predates vault-backed provider storage, create an empty agent vault and re-enter credentials:

```bash
ouro vault replace --agent <agent>
```

If the human does have a local JSON credential export, recover into the agent vault and import it once:

```bash
ouro vault recover --agent <agent> --from <json>
```

Both commands use the stable agent vault email by default, such as `<agent>@ouro.bot`. They do not invent timestamped `+replaced` or `+recovered` addresses. If that vault account already exists, unlock it if the secret exists; only use `--email <email>` when intentionally moving the agent to a different vault account.

For integrations and local senses, use the guided connector:

```bash
ouro connect --agent <agent>
ouro connect providers --agent <agent>
ouro connect perplexity --agent <agent>
ouro connect embeddings --agent <agent>
ouro connect teams --agent <agent>
ouro connect bluebubbles --agent <agent>
```

The connect bay is the easiest starting point when you do not remember the exact command. `providers`, `perplexity`, `embeddings`, and `teams` are portable agent runtime config. BlueBubbles is a local machine attachment; run the BlueBubbles connector on every Mac that should host that bridge. The connector is the complete standard setup: it saves the machine attachment and installs/verifies same-user host continuity (or emits a nonce-bound dedicated-user handoff). When Ouro is already running, connect reloads the listener and reconciles the Ouro-owned `[*]` webhook immediately; otherwise it reports saved-but-incomplete and the next `ouro up` binds the listener and performs reconciliation. It preserves unrelated BlueBubbles callbacks. If a dedicated macOS account owns BlueBubbles, run the one returned `human-required` command in that already logged-in account's Terminal, then run the returned `ouro bluebubbles host collect --request-id <id>` command from the origin account. No account password belongs in Ouro config.

Guided connectors show a short `checking current connections` preflight while they verify the selected providers live, read portable and machine-local settings, keep progress visible while they read/write the vault and reload the running agent, and do not print the entered secret. The root bay is a framed, responsive board with a recommended next move so the human can scan `Provider core`, portable capabilities, and this-machine attachments separately without getting buried in status prose. Each guided connector also opens with a short `Unlocks / What you need / Where it lives` board and closes with `What changed / Next moves`, so the human can tell at a glance whether the capability travels with the agent or only lives on this machine.

## Step 4: Start the daemon

If you skipped the guided prompt:

```bash
ouro repair --agent <agent>
ouro up
```

The daemon discovers your agent bundle, starts the private runtime worker, and begins sync. Starting the private runtime worker is process supervision, not a model turn. Denied/default private-runtime policy records or queues work with zero provider calls. Provider-readiness pings are explicit readiness checks, not private turns. You can now talk to your agent:

If `ouro up` has to replace an older or drifted daemon, it now says that plainly and keeps showing replacement progress until the new background service is actually answering.

```bash
ouro chat <name>
```

### Keeping the daemon running on Linux

On macOS, launchd keeps the daemon running and restarts it after a crash. On Linux, install a supervised service once, so the same holds:

```bash
ouro service install --init systemd   # a systemd unit: system-wide as root, a user unit otherwise
ouro service install --init sysv      # an init script with a respawn loop, for BusyBox or other non-systemd init
```

Both run the daemon in the foreground and restart it only when it fails, so `ouro stop` still stops it. Restarts back off from 5 seconds, doubling to 10 minutes; a run of 10 minutes or more resets the delay. Five crashes within 10 minutes open a circuit breaker: respawning stops until someone starts the service again.

For a small host, add any of these to `ouro service install`:

| Flag | Effect |
|------|--------|
| `--min-mem-available-mb <mb>` | Before each start, wait (without counting a crash) until `MemAvailable` in `/proc/meminfo` reaches this floor. SysV only. |
| `--max-old-space-size <mb>` | Passed to Node for the daemon and propagated to every agent and sense worker the daemon spawns. |
| `--worker-idle-minutes <min>` | Unload idle private-runtime agent workers after this many minutes without in-flight work or IPC activity, releasing their memory without recording a crash; the next message, habit, or wake starts the worker again on demand. Long-lived sense listeners stay running. |
| `--oom-score-adj <n>` | `oom_score_adj` for the daemon and its workers, so under memory pressure the kernel kills them before the rest of the device (for example 900). |
| `--alert-file <file>` | Where the circuit breaker writes its one line (default `~/.ouro-cli/service-alert.log`). With systemd, the unit's own start limit is the breaker, and `systemctl status` shows it. |

For example, on a 1 GB appliance: `ouro service install --init sysv --min-mem-available-mb 250 --max-old-space-size 160 --worker-idle-minutes 10 --oom-score-adj 900`. After installing, `ouro up` starts the daemon through the service. Add `--print` to see the file without installing it, or `--path <file>` to write it elsewhere (the SysV default is `/etc/init.d/S99ouro`, which BusyBox and Buildroot run at boot). `ouro service uninstall` removes it.

#### Memory budget on a 1 GB host

Plan a 1 GB Linux appliance around the resident memory each Node process takes plus the headroom your kernel and hardware buffers (such as video-encoder CMA on an IP-KVM) require:

| Component | Measured Linux arm64 footprint | Notes |
|-----------|-------------------------------|-------|
| Lean install (`--omit=dev --omit=optional`) | ~76 MiB disk (44 packages) | CI `edge-benchmark` (`linux-arm64`, Node 22, 1 GiB cap, `0.1.0-alpha.1400`). |
| Idle daemon (`daemon-entry.js`, 1 agent) | ~67 MiB RSS (~44 MiB PSS) | Stays resident while idle; private-runtime worker is absent until a turn runs or after `--worker-idle-minutes` unloads it. |
| Active private-runtime worker (`agent-entry.js`) | ~126 MiB RSS | Loaded on demand for turns, habits, and wakes; grows under heavy context unless capped with `--max-old-space-size` and unloaded between bursts with `--worker-idle-minutes`. |
| Short-lived CLI (`ouro --version`) | ~82 MiB peak RSS | Transient; exits when the command finishes. |
| Optional MCP servers and extra always-on senses | ~50 to 320+ MiB RSS per process | Each enabled sense or spawned MCP server adds a separate Node process. In CI `edge-benchmark`, a turn that also launched two MCP server processes peaked at ~570 MiB RSS (~411 MiB PSS) across 4 processes. Keep only the senses and MCP servers the appliance needs. |
| OS, kernel, tmpfs, and hardware buffers (CMA) | Device-dependent (commonly 250 to 400+ MiB) | Set `--min-mem-available-mb` to the headroom your appliance needs so Ouro waits instead of starving kernel or video allocations. |

Use `--max-old-space-size 160` to bound V8 heap growth in both the daemon and its workers, `--worker-idle-minutes 10` to return the private-runtime worker's memory between turns, `--min-mem-available-mb 250` (adjust upward if your device reserves larger CMA buffers) to hold starts under low memory, and `--oom-score-adj 900` so the kernel reclaims Ouro before appliance services. For hosts where the Node v1 footprint remains too tight, Rust v2 (`ouro-v2`) measures 18.6 MB idle daemon RSS on Linux with 3 connected senses and 1 bundle at [v2-2.0.7](https://github.com/ourostack/ouroboros/actions/runs/52141509017) (`cargo run --release --locked -p ouro-eval -- bench`).

The daemon rotates its own `~/.ouro-cli/daemon/logs/ouro-daemon-stdout.log` and `ouro-daemon-stderr.log` at start and every 5 minutes by copying to a backup and truncating in place, covering launchd, systemd, SysV, and manual runs. Normal disks cap each file at 20 MiB with 2 backups; volumes smaller than 2 GiB drop to 5 MiB with 1 backup (at most about 10 MiB per stream). The SysV script also keeps `ouro-daemon-stdout.log` under about 5 MiB before each start and every 5 minutes.

`ouro doctor` has a Memory section on Linux: it reports `MemAvailable` from `/proc/meminfo` and warns below the installed SysV service's `--min-mem-available-mb` floor, or 250 MB when no floor is set.

`ouro` commands keep Node's compile cache in `~/.ouro-cli/cache/node-compile` (not the OS temp directory, which is RAM-backed on small devices), so a command does not recompile the harness on every run. Node never removes old entries, so each Ouro update clears it and the next command rebuilds it. Set `NODE_COMPILE_CACHE` to put it elsewhere (an update clears what Node cached there too, and nothing else in that folder) or `NODE_DISABLE_COMPILE_CACHE=1` to turn it off. The daemon and agent processes don't use it: they start once, and a code cache would cost them more resident memory than it saves.

Unattended updates are off on Linux until you turn them on for the machine. On a 1 GB device that also runs other work, for example: `ouro self-update enable --min-mem-available-mb 250 --reserve-mb 128 --keep-versions 2`. The update then installs lean, at the lowest CPU and I/O priority, and only when memory and disk allow. Linux runs the installed `ouro up` entry directly, without a second launcher. Before the smoke test and again before switching a running daemon, the updater waits up to three minutes in total for the floor plus 80 MiB, using the smaller of host memory and what a cgroup limit leaves, not counting file cache the kernel can drop. If that won't fit, it leaves the daemon alone and tries again next pass.

After a day without progress, `ouro status` and `ouro doctor` flag the wait and the local scheduler's agent gets a private note. `ouro status` shows any disagreement between the daemon, `CurrentVersion` and `version-intent.json` without repairing it. To switch to the installed release it names, run `ouro update <installed-version>`; see [recovery](known-issues-and-recovery.md#a-machine-stays-on-an-old-ouro-version).

## Step 5: Set up dev tool integration (optional)

If you want your agent available in Claude Code (or Codex), ask the agent directly:

> "Can you make it so Claude can talk to you?"

The agent will run `ouro setup --tool claude-code --agent <name>` via its shell tool. This registers the MCP server and lifecycle hooks, then runs a bounded direct canary. Registration and canary health are reported independently. For a suspected host freeze, `ouro mcp doctor --agent <name> --json` captures timestamp, child PID, phase, duration, exit, and sanitized stderr. `ouro-bridge-healthy-at-capture` does not assign a cause to the host app; use `--host-stall-observed` only when that stall was independently observed.

Or run it yourself:

```bash
ouro setup --tool claude-code --agent <name>
```

### Windows (WSL2) specifics

When running from WSL, the setup command automatically:
- Detects the WSL environment
- Resolves the Windows-side home directory
- Calls `claude.exe` (the Windows binary) instead of `claude`
- Prefixes MCP and hook commands with `wsl` so Windows-side Claude Code spawns them through WSL
- Writes config to the Windows-side `~/.claude/` directory

After setup, open Claude Code in PowerShell — the agent is there.

Keep `~/.ouro-cli` on the WSL Linux filesystem (such as `$HOME` on ext4), because Windows mounts such as `/mnt/c` lack reliable POSIX Unix sockets, symlinks, and file permissions. To keep the daemon supervised inside WSL2, run `ouro service install --init systemd` then `ouro up` when systemd is enabled in `/etc/wsl.conf` (`[boot]` / `systemd=true`); on WSL2 distros without systemd, use `ouro service install --init sysv` or start the daemon detached with `ouro up`.

## Platform support

| Platform | Status | Notes |
|----------|--------|-------|
| macOS | Supported (v1 & [v2](../README.md#two-engines-one-bundle-format)) | v1: `ouro up` installs a `launchd` LaunchAgent (`bot.ouro.daemon`) for login auto-start and crash restart, schedules habits via `launchd`, and installs an hourly updater (`bot.ouro.updater`); `ouro dev` temporarily disables `launchd` auto-restart until `ouro up` restores it. Rust v2 (`ouro-v2`) ships `arm64`/`x86_64` binaries and a SwiftUI companion (`ouro up` [starts the agent again](../engine/README.md#daemon-lifecycle--os-supervision-ouro-v2) at login through `launchd`, with the label `bot.ouro.v2.<agent>`; if you write that job yourself, never use v1's `bot.ouro.daemon`, which v1's `ouro up` and updater rewrite unless every agent on the Mac runs on `ouro-v2`; `ouro doctor` flags both). |
| Linux | Supported (v1 & [v2](../README.md#two-engines-one-bundle-format)) | v1: supervise auto-start and crash restart via `ouro service install --init systemd` (system or user unit) or `--init sysv` (BusyBox/SysV respawn script with backoff and a 5-crash circuit breaker); see [Keeping the daemon running on Linux](#keeping-the-daemon-running-on-linux). Scheduled habits fire from the daemon's in-process timers (or `supercronic` in containers); unattended updates are opt-in via `ouro self-update enable`. `~/.ouro-cli` must be on a POSIX filesystem such as ext4: FAT and exFAT have no Unix sockets, symlinks or file permissions, so `ouro up` and the daemon refuse to start there. Rust v2 (`ouro-v2`) ships `x86_64`/`aarch64` binaries and `engine/Dockerfile.v2`, and needs [an unlocked keyring](../README.md#install-v2) to make a new agent (`ouro up` [starts the agent again](../engine/README.md#daemon-lifecycle--os-supervision-ouro-v2) through a `systemd` user service; without `systemd`, or in a container, supervise `ouro-v2 up --foreground` yourself). |
| Windows (WSL2) | Supported (v1 & v2) | Runs the Linux runtime inside WSL2 (Node 22.12+ and `~/.ouro-cli` on the WSL Linux filesystem), bridges dev tools to Windows, and supports `ouro service install --init systemd` when systemd is enabled in WSL2 (or `--init sysv` otherwise). |
| Windows (native) | v1: Not supported (use WSL2); v2: Partial | v1 requires WSL2. Rust v2 (`ouro-v2`) publishes native `x86_64` Windows binaries with `ouro-v2 up` (detached or `--foreground`), loopback HTTP/WS Control API, in-process habit scheduler, and a Windows 11 WinUI 3 companion (`engine/apps/windows/`). Plain `ouro-v2 up` starts the agent again when its person signs in. Starting before anyone signs in takes [a Task Scheduler job](../engine/README.md#start-a-windows-copy-before-anyone-signs-in). For confined foreground commands, [set up the Windows shell](../engine/README.md#windows-shell-below-family-trust) with `ouro-v2 doctor --bundle <path> --windows-shell install`. |

## What syncs vs. what stays local

| Syncs across machines | Per-machine (not synced) |
|---|---|
| Psyche (SOUL.md, IDENTITY.md, etc.) | Machine identity (`~/.ouro-cli/machine.json`) |
| Desk record diary and notes | Provider/model lane selection (`agent.json`) |
| Habits | Daemon state (pids, health, logs) |
| Friends | Dev tool registrations (MCP, hooks) |
| Tasks | Vault unlock material (Keychain/DPAPI/Secret Service) |
| Skills | |
| Agent config (`agent.json`), including its home machine | |

Provider credentials and portable runtime credentials live in the agent's Bitwarden/Vaultwarden vault (one vault per agent). Local attachments such as BlueBubbles also live in the agent vault, under a machine-scoped item keyed by this machine's stable id. The vault itself is remote and shared; vault unlock material is local to each machine. The only Ouro-owned durable credential locations are the bundle and the agent vault. See [docs/auth-and-providers.md](auth-and-providers.md).

## For agents reading this doc

If someone asks you "how do I set you up on another computer?", you don't need to ask what OS they're on — you can check `detectPlatform()` (from `src/heart/platform.ts`) or just tell them the full picture and let them skip what doesn't apply. The platform detection module returns `"macos" | "linux" | "wsl" | "windows-native"` and is available at runtime via `process.platform` plus WSL detection.

The guided flow handles platform differences automatically: `ouro clone` works on all Unix-like platforms, and `ouro setup --tool claude-code` detects WSL and bridges to Windows-side Claude Code without the user needing to know the mechanics.

## Troubleshooting

**"git is not installed"** — Install git for your platform. The error message includes instructions. On Linux arm64, x64 or arm, `ouro clone` first tries the portable git (`ouro git install`); if that fails, it says why. `ouro doctor` reports which git is in use under "Git".

**Clone fails with auth error** — Make sure you can access the remote. Run `gh auth login` or set up git credentials for the account that owns the bundle repo. If the bundle lives on an account that requires switching (for example, a managed work account distinct from your personal one), do that first with `gh auth switch` (or `gh auth login` with the work account if not yet added).

**"ouro: command not found" after install** — Open a new terminal or run the `source` command printed during install.

**Agent can't reach model provider** — Run `ouro repair --agent <name>` first. If you have the saved vault unlock secret, it will point you to `ouro vault unlock --agent <name>`, then `ouro provider refresh --agent <name>` and `ouro auth verify --agent <name>`. If the bundle has no vault locator yet, use `ouro vault create --agent <name>`. If the bundle already has vault coordinates but nobody ever saved the unlock secret, use `ouro vault replace --agent <name>`. Then re-enter credentials with `ouro auth --agent <name>`.

**WSL setup can't find `claude.exe`** — Make sure Claude Code is installed on Windows and that Windows executables are accessible from WSL (this is the default). Check that `/etc/wsl.conf` doesn't have `appendWindowsPath = false`.
