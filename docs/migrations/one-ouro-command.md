# Every `ouro` and `ouro-v2` command, and what becomes of it

People will have one command, `ouro`, and it will be the Rust program that is installed as `ouro-v2` today ([#3238](https://github.com/ourostack/ouroboros/issues/3238)). Until then `ouro` is the Node program: it answers every command it has below, and hands over to `ouro-v2` where it can. This table says what each command still needs before the Rust program can take the name. It is about what each command does: nobody has checked that the two programs take the same flags, print the same things and exit with the same codes.

Each command is in one row, and the row says one of these:

- **In ouro-v2**: the Rust program has it under this name.
- **Becomes** another command: the Rust program does this job under that name, and still has to answer the old name with the new one.
- **To build**: people need it, and the Rust program doesn't do it, or not all of it.
- **Goes**: it goes with v1, for the reason given.

`src/__tests__/heart/daemon/one-command-table.test.ts` fails when either program has a command that isn't here, when a row names a command neither has, and when the rows that say a command is in ouro-v2, or becomes one that is, don't match the commands the Rust program has. The notes are for people to check. So whoever adds, moves or removes a command changes its row in the same pull request.

## In the Rust program

| Commands | What becomes of them | Notes |
|---|---|---|
| `status`, `doctor`, `up`, `down`, `restart`, `mind`, `cancel` | In ouro-v2 | |
| `hatch`, `clone`, `migrate-arc` | In ouro-v2 | |
| `chat`, `run-turn`, `time-turns`, `sessions`, `memory search`, `approvals`, `obligations` | In ouro-v2 | |
| `auth`, `models`, `senses`, `connect-messages`, `flight`, `peer-board` | In ouro-v2 | |
| `mcp-serve`, `acp-serve`, `mcp list`, `mcp call`, `mcp updates` | In ouro-v2 | |
| `mcp doctor`, `mcp canary` | In ouro-v2 | One command. `mcp canary` also fails when a sense isn't running. `--socket`, which names v1's daemon, goes with v1. |
| `plugin install`, `plugin list`, `plugin remove` | In ouro-v2 | For one agent: ouro-v2 keeps no copies for the whole machine. |
| `backup`, `backup list`, `backup verify`, `bundle inspect`, `db compact`, `ax usage`, `friction add` | In ouro-v2 | |
| `update`, `rollback`, `undo-later`, `undo-later keep` | In ouro-v2 | |
| `help` | In ouro-v2 | Each program lists its own commands. The Node program's list goes with it. |
| `approve`, `promises` | In ouro-v2 | Other words for `approvals` and `obligations`. |

## The same job under another name

| Commands | What becomes of them | Notes |
|---|---|---|
| `stop` | Becomes `down` | |
| `approvals decide` | Becomes `approvals` | |
| `use`, `check`, `auth verify` | Becomes `models` | `ouro` already runs `models --use` and `models --test` for an agent on ouro-v2. |
| `provider refresh`, `provider` | Becomes `auth` | `ouro` already runs `auth` once for each provider of an agent on ouro-v2. |
| `session`, `session list` | Becomes `sessions` | |
| `attention`, `attention show`, `attention history` | Becomes `obligations` | With `--show` and `--status all`. |
| `self-update`, `self-update enable`, `self-update disable`, `self-update status` | Becomes `update` | They keep the Node program up to date. `ouro-v2` runs `self-update --unattended` until the Node program goes. |
| `logs`, `logs prune` | Becomes `doctor` | Doctor says what is wrong. On a Mac the daemon's own output is in `state/daemon.log` in the agent's folder. |
| `a2a serve`, `voice status` | Becomes `senses` | ouro-v2 runs a program of its own for each sense. |
| `poke` | Becomes `run-turn` | ouro-v2 runs its own habits, so nothing outside wakes one. Send the agent a message instead. |
| `ax`, `bundle`, `db`, `friction`, `memory`, `mcp`, `plugin` | Becomes `help` | Alone, these words list the commands under them. |

## Still to build in the Rust program

| Commands | What becomes of them | Notes |
|---|---|---|
| `version`, `whoami`, `changelog` | To build | Which builds are here, which agent this is, and what changed. `ouro-v2 --version` gives its own build alone. |
| `msg` | To build | `run-turn` does the job. People, scripts and other programs already type `msg`, so the name stays. |
| `event`, `event submit` | To build | Adds an outside event to the agent's events, where a watch it set can match it. |
| `connect`, `account`, `account ensure` | To build | On a Mac, `senses --connect` sets up each channel, and `auth` stores a search key. What is missing is the guided choice, the questions it asks, the test of a search key before it is saved, and setup on other systems. |
| `repair` | To build | `doctor --fix` mends what needs no person. What is missing is the guided part: the vault and the provider's sign-in. |
| `setup`, `hook` | To build | Connects Claude Code or Codex. `hook` only has to keep answering settings written while the agent was on v1; it does nothing for an agent on ouro-v2. |
| `bluebubbles`, `bluebubbles host`, `bluebubbles host install`, `bluebubbles host status`, `bluebubbles host repair`, `bluebubbles host remove`, `bluebubbles host collect` | To build | They keep the BlueBubbles app running on the Mac, which ouro-v2's iMessage sense needs too. |
| `vault`, `vault status`, `vault unlock`, `vault create`, `vault recover`, `vault replace`, `vault escrow`, `vault share` | To build | ouro-v2 already opens the agent's vault itself. What is missing is the commands. |
| `vault config`, `vault config set`, `vault config status`, `vault item`, `vault item list`, `vault item set`, `vault item get`, `vault item status` | To build | |
| `friend`, `friend list`, `friend show`, `friend create`, `friend update`, `friend link`, `friend unlink`, `friend merge`, `friend dedupe`, `link` | To build | `link` is the older word for `friend link`. |
| `habit`, `habit list`, `habit create` | To build | |
| `git`, `git status`, `git install` | To build | `ouro-v2 clone` needs git, and sends people on Linux to `ouro git install` when it is missing. |
| `sync` | To build | The agent syncs its own bundle as it runs. This does it at once, on request. |
| `a2a`, `a2a message`, `a2a card`, `a2a identity`, `a2a onboard`, `a2a outbox`, `a2a outbox list`, `a2a outbox ack`, `a2a outbox resolve`, `a2a relay`, `a2a relay join`, `a2a relay leave` | To build | |
| `desk`, `desk task`, `desk task list`, `desk task new`, `desk task done`, `desk task archive`, `desk task show`, `desk track`, `desk track new`, `desk track show` | To build | `ouro` already sends these to the Desk server of an agent on ouro-v2. |
| `desk friction`, `desk friction add`, `desk lesson`, `desk lesson add`, `desk search`, `desk recall`, `desk status`, `desk doctor`, `desk reindex` | To build | As above. |
| `desk invite`, `desk access`, `desk delete-account` | To build | Run by whoever looks after Hosted Desk. They need no agent. |

## Goes with v1

| Commands | What becomes of them | Notes |
|---|---|---|
| `vault provider-credential`, `vault shared-login`, `vault copies-key`, `vault a2a-key` | Goes | Only older builds of ouro-v2 call these. First check that no build a machine can roll back to still does. |
| `dev`, `nerves-review` | Goes | For work on v1 itself. |
| `service`, `service install`, `service uninstall` | Goes | `ouro-v2 up` writes its own startup job, except on Linux without systemd, where nothing takes their place yet. |
| `migrate-to-desk`, `event repair` | Goes | One-time repairs of v1's files. |
| `private`, `private status`, `private decisions`, `thoughts` | Goes | ouro-v2 has no private runtime. `sessions` shows what the agent has been doing. |
| `work`, `work card`, `work sentinel`, `work sentinel refresh` | Goes | ouro-v2 keeps no work card or sentinel. `obligations` shows its open promises. |
| `habit cancel`, `habit probe`, `habit runs`, `habit inspect`, `habit summary` | Goes | They read v1's habit runs. An agent on ouro-v2 stops or explains its own habit when asked. |
| `presence`, `presence join`, `presence handoff`, `presence status`, `presence location`, `presence failover`, `presence failover take`, `presence failover release`, `move` | Goes | Copies of an agent on ouro-v2 need no roster. `doctor` lists them and how each is. |
| `mailbox`, `mailbox send`, `mailbox list`, `mailbox read`, `mailbox wait`, `mailbox withdraw`, `mailbox deliver`, `mailbox handle`, `mailbox handle set` | Goes | An agent on ouro-v2 files no letters: its person answers in a chat. |
| `a2a escalation`, `a2a escalation grant`, `a2a escalation list`, `a2a escalation revoke`, `a2a delegated-commands`, `a2a delegated-commands grant`, `a2a delegated-commands list`, `a2a delegated-commands revoke` | Goes | What another agent can get done follows from how far the agent trusts that friend. |
| `shepherd`, `shepherd chat`, `shepherd status`, `shepherd inspect`, `shepherd pause`, `shepherd resume`, `shepherd mandate`, `shepherd mandate.grant`, `shepherd mandate.revoke`, `shepherd reconcile`, `shepherd maintenance` | Goes | ouro-v2 keeps none of this. Ask the agent about its coding sessions. |
| `voice`, `voice join`, `voice leave` | Goes | They join a call through this Mac's audio. ouro-v2's voice is phone calls. |
| `mail`, `mail sync-cache`, `mail backfill-indexes`, `mail sweep-orphans` | Goes | `sync-cache` refreshes v1's local copy of hosted mail. `sweep-orphans` cleans the hosted store, which ouro-v2's mail uses too: first decide what does that instead. |
| `bluebubbles context-smoke`, `bluebubbles replay` | Goes | For v1's iMessage sense. |
| `rsvp`, `rsvp doctor`, `rsvp incident`, `rsvp cutover`, `rsvp legacy-render`, `rsvp replay`, `rsvp config`, `rsvp config import-legacy`, `rsvp import-legacy`, `rsvp habit`, `rsvp habit stage`, `rsvp refresh`, `rsvp compare`, `rsvp smoke` | Goes | The rsvp plugin is to do this job. First check that it does wherever these still run. |
| `dns`, `dns backup`, `dns plan`, `dns apply`, `dns verify`, `dns rollback`, `dns certificate`, `vault ops`, `vault ops porkbun`, `vault ops porkbun set`, `vault ops porkbun status` | Goes | They set up a domain. First check that no certificate is renewed with them. |
| `gateway`, `gateway serve` | Goes | The credit gateway for agents on v1. First check that none still runs. |
