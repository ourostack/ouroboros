<!-- ourostack:brand:start -->
<p align="center">
  <a href="https://github.com/ourostack"><img src="https://raw.githubusercontent.com/ourostack/.github/main/brand/headers/ouroboros.webp" alt="Ouro outside its round-doored home in a flowering hillside, with letters and speech bubbles floating out of the windows and a telephone and mailbox by the door" width="100%"></a>
</p>
<!-- ourostack:brand:end -->

# Ouroboros

**A home for agents that do real work.** Each agent lives in a portable `.ouro` bundle, hears people through its senses (iMessage, Teams, mail, the GitHub Copilot app and more), keeps its promises in a durable memory, and gets things done in a real shell. Picture a person and their executive assistant, where the assistant has its own desk, inbox and keys.

[ouroboros.bot](https://ouroboros.bot/) · [v2 Architecture](docs/architecture/rust-v2-architecture.md) · [v2 Engine](engine/README.md) · [Copilot App & ACP](docs/copilot-app-integration.md) · [v1 → v2 Cutover](docs/migrations/v1-to-v2-cutover.md) · [Plugins](plugins/README.md) · [Docs Index](docs/README.md) · [`@ouro.bot/cli` on npm](https://www.npmjs.com/package/@ouro.bot/cli)

## Two engines, one bundle format

| Engine | Where | Run it | Status |
|---|---|---|---|
| **v1 (TypeScript)** | `src/`, `packages/ouro.bot/` | `npx ouro.bot@latest up` (Node 22.12+ on macOS, Linux or WSL2) | **Alpha**, for agents already on it: it takes survival fixes only during the move to v2 |
| **v2 (Rust)** | `engine/`, `plugins/` | `ouro-v2` from a [`v2-*` release](https://github.com/ourostack/ouroboros/releases?q=%22Ouroboros+v2%22&expanded=true) (macOS, Linux, Windows), from source or `engine/Dockerfile.v2` | **Beta**, and the one to pick if you're new: a Rust workspace; the [cutover runbook](docs/migrations/v1-to-v2-cutover.md) moves a v1 bundle over, and back if needed |

<!-- Every v2 release page opens with the text between these two markers (.github/workflows/rust-v2-release.yml), so its links are absolute. -->
<!-- v2-state:start -->
**v2 is in beta.** Our own agents run on it every day and you can go back a release if one breaks something, but commands and settings may still change, and a message to or from a busy agent can arrive late or get lost.

**New here? [Install v2](https://github.com/ourostack/ouroboros#install-v2)**, on a Mac, on Linux, or inside WSL2 on Windows. v1 is for agents already running on it.
<!-- v2-state:end -->

## Install v2

You need Node.js 22.12 or newer.

On Linux and in WSL2 you also need an unlocked keyring, where the agent keeps its API key: `sudo apt update && sudo apt install gnome-keyring libsecret-tools` on Ubuntu. A desktop unlocks it when you sign in. Without an unlocked keyring, a new agent is made but [doesn't start](https://github.com/ourostack/ouroboros/issues/4150).

On a server or in WSL2 with no desktop, run these before the steps below. The first keeps your agent running after you log out of a server. The second makes a keyring with the password you type, or unlocks the one you have. It asks once, doesn't show what you type and doesn't say if it's wrong, so type with care.

```sh
loginctl enable-linger
read -rsp "Keyring password: " pw && printf %s "$pw" | gnome-keyring-daemon --replace --unlock --components=secrets
```

When the machine restarts, or Windows stops WSL2, the keyring locks again. Run the second command again with the same password, then `~/.local/bin/ouro-v2 restart --agent <agent>`. If your agent then says it needs a credential, the password was wrong: run the second command and the restart again.

If no password works, you may have mistyped it the first time. Move that keyring aside with `mv ~/.local/share/keyrings/login.keyring ~/.local/share/keyrings/login.keyring.old` and run the second command with a new password. Then save your API key again, or sign in to GitHub Copilot again, with `npx ouro.bot@latest auth --agent <agent> --provider <provider>`. The provider is `anthropic`, `openai-codex`, `github-copilot` or `minimax`.

1. Download the file for your machine from the [newest v2 release](https://github.com/ourostack/ouroboros/releases?q=%22Ouroboros+v2%22&expanded=true) and unpack it. A Mac with Apple silicon is `aarch64-apple-darwin` and an Intel Mac is `x86_64-apple-darwin`. Linux and WSL2 are `x86_64-unknown-linux-gnu`, or `aarch64-unknown-linux-gnu` on Arm. On Windows, take the Linux file and work inside WSL2, because the guide in step 3 doesn't run on Windows itself. The Windows file makes an agent without that guide, [from a file of answers](engine/README.md#set-up-an-agent-for-somebody). From a terminal, copy the file's link and run `curl -LO <link>`, then `tar xzf <file>`.
2. In the unpacked folder, put `ouro-v2` where `ouro` looks for it. This fetches the newest release and checks it:

   ```sh
   ./ouro-v2 update --install-dir ~/.local/bin
   ```

   If you downloaded it with a browser on a Mac, first run `xattr -dr com.apple.quarantine .` there: the programs are signed but not notarized, so macOS blocks them.
3. Make your first agent. The guide asks who it is and which model it uses, and it runs on v2 because `ouro-v2` is there. (If this machine already runs v1 agents, a new one is made on v1 too, until you [move them](docs/migrations/v1-to-v2-cutover.md).)

   ```sh
   npx ouro.bot@latest
   ```

To try it first with no account and no API key, run `~/.local/bin/ouro-v2 up --synthetic` after step 2. With no agent yet, it makes one called `tryout` and says how to talk to it and remove it. A stand-in answers instead of an AI and repeats back what you write, so you see how ouro-v2 runs, not what an agent is like. If your terminal can't find `ouro-v2` when you run what it prints, type `~/.local/bin/ouro-v2` instead.

If an update breaks something, `~/.local/bin/ouro-v2 rollback` puts back the release you had before it.

## Try v2 from source

Try a branch from its build directory. For a shared binary, [install a published release or a checked build from `origin/main`](engine/README.md#install-a-shared-binary).

```sh
(cd engine && cargo build --release --locked --bin ouro-v2)
./engine/target/release/ouro-v2 auth --bundle ~/AgentBundles/<agent>.ouro --provider anthropic
./engine/target/release/ouro-v2 doctor --bundle ~/AgentBundles/<agent>.ouro
./engine/target/release/ouro-v2 up --bundle ~/AgentBundles/<agent>.ouro
./engine/target/release/ouro-v2 run-turn --bundle ~/AgentBundles/<agent>.ouro --message "what do I owe people this week?"
```

`up`, `run-turn`, `mcp-serve` and `acp-serve` take `--synthetic`, which answers with a stand-in instead of an AI and needs no API key. Its turns are still kept in the agent's record, so time the engine with `ouro-v2 time-turns`, which makes a throwaway agent. Add `--json` to any command for machine-readable output and `--help` for what it takes; `ouro-v2 help --json` lists every command. Measured budgets, the full CLI and release packaging are in [`engine/README.md`](engine/README.md).

## What v2 is good at

- **Hearing people where they are.** Seven out-of-process senses (the GitHub Copilot app over AHP 1.0, Teams, iMessage, Telegram, mail, voice and signed agent-to-agent) share one turn pipeline, and the host decides how far to trust each sender. iMessage replies arrive once and whole, Teams and mail find their threads again after a restart, and voice answers phone calls through Twilio and OpenAI Realtime, or refuses them and names the missing credential.
- **Taking a hint mid-thought.** Read-only tools run in parallel, a running turn picks up new guidance before its next step, and a sub-agent keeps working after the turn that started it ends.
- **Remembering who it owes what.** A family member's turn opens with who they are and what the agent is looking after for them, what they ask for is kept on desk cards, and `recall_memory` searches its notes and past moments when it wants more. When a chat nears its limit, the oldest messages drop out and the agent is told so, with their dates when they're known.
- **Minding the house.** For the owner and their family, the shell is the owner's own terminal. Everyone else's commands run in the OS sandbox (Seatbelt on macOS, Landlock with seccomp on Linux). On Windows, [set up an AppContainer](engine/README.md#windows-shell-below-family-trust) for foreground commands. Actions that need confirmation wait for a digest-bound approval.
- **Checking its own work.** `ouro-v2 doctor` reports stuck turns, unconfirmed sends and failing habits. `ouro-eval` (behavior checks and resource benchmarks) and `ouro-sim` (seeded faults, such as a crash halfway through a write) run on every pull request that touches the engine, and every release must pass the [lived-in gate](engine/tools/lived-in/README.md): a synthetic week in an agent's life, lived by the real binaries.

How each piece works, and how v2 compares with OpenClaw, GitHub Copilot and Pi: [`docs/architecture/rust-v2-architecture.md`](docs/architecture/rust-v2-architecture.md).

## Agents already on v1

```bash
cd ~
npx ouro.bot@latest up
source ~/.zshrc   # or open a new terminal, so the new ouro command is on PATH
ouro status
```

`ouro.bot` is the `npx` bootstrap wrapper (`packages/ouro.bot/`): it installs `@ouro.bot/cli` into `~/.ouro-cli/` and wires the day-to-day `ouro` command. To keep the daemon running on Linux or WSL2, or to continue an agent on another machine, see [`docs/cross-machine-setup.md`](docs/cross-machine-setup.md). The [Media Server Butler](https://github.com/ourostack/butler) is a product built on this harness, in its own repository: he looks after an Unraid server with you over Telegram.

```bash
ouro up | ouro status | ouro doctor | ouro stop   # every agent here; add --agent <name> for one
ouro logs | ouro version
ouro hatch | ouro clone <remote> [--agent <name>]
ouro chat <agent> | ouro msg --to <agent> [--from <name>] --why "<reason>" "<message>"
ouro auth --agent <name> [--provider <provider>] | ouro provider refresh --agent <name>
ouro use --agent <name> --lane <outward|inner> --provider <provider> --model <model>
ouro vault unlock --agent <name> | ouro vault status --agent <name>
ouro connect --agent <name>        # providers, mail, teams, bluebubbles, voice, perplexity, embeddings
ouro sessions --agent <agent> | ouro obligations --agent <agent>   # an agent on ouro-v2
ouro private status --agent <agent> | ouro private decisions --agent <agent>   # an agent on v1
```

**Bounded repairs.** `ouro connect bluebubbles --agent <name>` saves the machine-scoped attachment, verifies the LaunchAgent and reconciles one Ouro-owned `[*]` webhook every 180 seconds. When upstream and that webhook are healthy but nothing has arrived lately, doctor reports `quiet/unverified`: quiet is not delivery-failure proof, and Ouro does not invent a test message. `ouro mail sync-cache --agent <name>` compares read-only hosted authority against the reconstructible local cache without changing hosted mail (capped at three authority passes, at most 20 concurrent body reads, a 30-second heartbeat while stalled, and durable per-message missing-key receipts for intentionally unavailable encrypted records). `ouro logs prune --agent <name>` rotates only a validated bundle's regular log streams. What the daemon compacts on its own is in [`docs/state-retention.md`](docs/state-retention.md).

## Bundles & credentials

Every agent lives outside this repo in `~/AgentBundles/<agent>.ouro/`: `agent.json` (identity, senses, the `outward` and `inner` provider lanes, vault coordinates), `psyche/`, `arc/`, `desk/`, `habits/`, `friends/`, `skills/`, and machine-local `state/` that git never syncs.

- **An agent is its bundle plus vault.** Raw credentials live only in the agent's own Bitwarden or Vaultwarden vault, so moving or restoring an agent takes the bundle plus vault ([`docs/cross-machine-setup.md`](docs/cross-machine-setup.md)). The only local secret is the vault's unlock material, kept in the OS keychain or a plaintext fallback the person approves.
- **A vault item has no assumed use.** A freeform `vault item / credential` has a stable path, hidden secret material and optional public fields and notes, with no assumed use; `ouro connect` sets up the managed workflows that bind to vault items.
- **Lanes never quietly swap.** `outward` serves the senses people use and `inner` serves agent-facing work. The one automatic fallback, `providerFallback`, is opt-in and tells the owner. The full contract is in [`docs/auth-and-providers.md`](docs/auth-and-providers.md).

## Connect dev tools

- **Any agent:** `ouro setup --tool claude-code --agent <name>` (or `--tool codex`) registers `ouro mcp-serve --agent <name>`, and `ouro mcp doctor --agent <name>` checks it. An ACP editor launches `ouro acp-serve --agent <name>`. See [`skills/configure-dev-tools.md`](skills/configure-dev-tools.md) and [`docs/mcp-repair.md`](docs/mcp-repair.md).
- **v2 only:** [`plugins/ouroboros-agent/`](plugins/ouroboros-agent/README.md) serves an agent to Copilot CLI, Claude Code and Codex as a plugin, over stdio or `--http`. The GitHub Copilot app connects straight to `sense-ahp`: see [`docs/copilot-app-integration.md`](docs/copilot-app-integration.md).
- **v1 only:** `ouro setup --tool claude-code` also adds non-blocking lifecycle hooks.

### Reaching an agent from Orca or a script

Orca mail can't reach an Ouro agent. Orca delivers only to its own terminals, Runs, Dispatches and bots, so `orca orchestration send --to <agent>` fails with `terminal_not_found`. The `--from <agent>` on Orca mail an agent sends is only a label, so mail back to that name fails the same way. Send the message through Ouro instead, which prints the agent's reply:

```bash
ouro msg --to <agent> --session <your-name> --why "<reason>" "<message>"
```

Use `--why` to say who asked and what they said. Add `--from <name>` to label the sender. Neither proves identity or changes access. `ouro msg` passes these fields separately when the installed `ouro-v2` supports them. Older engines still get the message without unsupported fields.

`--session` keeps your conversation apart from other callers', who otherwise share the `cli` session. When the answer takes over 45 seconds, `ouro msg` stops waiting, the agent goes on, and the command it prints reads the reply later. An agent on v1 is woken with the message and answers in its own time, so `ouro msg` prints only that it was queued. An Ouro agent that sends Orca mail should end the mail with this command, filled in with its own name, so the recipient can reply.

## Work on the harness

Bootstrap a fresh worktree once (`npm run worktree:bootstrap`), then run the checks for what you touched:

```bash
# v1 TypeScript
npm test && npx tsc --noEmit && npm run test:coverage && npm run release:preflight

# v2 Rust & Agent Plugins 1.0
python3 engine/tools/check-dag.py
(cd engine && cargo fmt --all --check && cargo clippy --workspace --all-targets --locked -- -D warnings && cargo test --workspace --locked)
node scripts/validate-v2-plugins.mjs && node scripts/validate-v2-plugins.mjs --self-test
```

Repo map: `engine/` (v2: 16 crates in `engine/crates/`, 7 senses in `engine/senses/`, native companions in `engine/apps/`), `plugins/` (pinned Agent Plugins 1.0), `src/` (v1), `packages/ouro.bot/`, `actions/`, `skills/` and `docs/`. Which part does what, organ by organ, is in [`ARCHITECTURE.md`](ARCHITECTURE.md#anatomy). House rules are in [`AGENTS.md`](AGENTS.md).

## Read next

- [`docs/architecture/rust-v2-architecture.md`](docs/architecture/rust-v2-architecture.md): how v2 works, piece by piece, and how it compares.
- [`docs/copilot-app-integration.md`](docs/copilot-app-integration.md): Ouroboros in the GitHub Copilot app and in ACP editors.
- [`docs/migrations/v1-to-v2-cutover.md`](docs/migrations/v1-to-v2-cutover.md): moving a v1 bundle, its senses and its plugins to v2, with rollback.
- [`engine/README.md`](engine/README.md): the Rust workspace, measured budgets and the `ouro-v2` CLI.
- [`engine/tools/lived-in/README.md`](engine/tools/lived-in/README.md): the release gate that lives a synthetic week.
- [`engine/apps/apple/README.md`](engine/apps/apple/README.md) and [`engine/apps/windows/README.md`](engine/apps/windows/README.md): the native macOS and Windows companions.
- [`docs/rfc/0001-ouroboros-v2-rust-engine.md`](docs/rfc/0001-ouroboros-v2-rust-engine.md) and [`docs/architecture/unhobbling-audit.md`](docs/architecture/unhobbling-audit.md): the v2 RFC and the harness audit.
- [`docs/README.md`](docs/README.md): every doc. Also [`ARCHITECTURE.md`](ARCHITECTURE.md) · [`CONTRIBUTING.md`](CONTRIBUTING.md) · [`SECURITY.md`](SECURITY.md) · [ouroboros.bot](https://ouroboros.bot/) · [More from Ouro](https://github.com/ourostack)

## A note to future maintainers

If you discover a doc that lies, fix it or remove it. Accuracy is a kindness. A future agent should not have to untangle a fossil record just to understand where their hands are.
