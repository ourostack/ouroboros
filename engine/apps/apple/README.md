# Ouro Companion for macOS

The SwiftUI companion shows the Ouro running on this Mac and lets you talk to it, approve what it asks to do, and see how its senses are doing. It talks only to Ouro's local Control API (`ouro-daemon`, started with `ouro-v2 up`). It reads two files in the agent's bundle and nothing else there: `state/daemon.json` and `agent.json`. It never reads Ouro's database.

## Connecting

There is no token to paste. When Ouro starts, it writes the address and access token for that run to `<bundle>/state/daemon.json`, readable only by you. The companion looks in each bundle in `~/AgentBundles`, and in one bundle you opened from elsewhere, and connects to the agent that's running:

- With one agent running, it connects straight away. With several, it connects to the one you used last, or lets you choose.
- With none running, it shows the command that starts each agent, with a Copy button, and connects as soon as one is up.
- **Choose Agent…** (⇧⌘O) switches agents. **Open a Bundle…** connects to a bundle kept outside `~/AgentBundles`.
- When Ouro restarts, it has a new address and token; the companion reads them again and reconnects.

The companion remembers only the path of the bundle you used last. Earlier versions stored the token in the Keychain item `bot.ouroboros.daemon`; nothing uses it now, and you can delete it in Keychain Access.

## What it shows

- **Overview:** whether Ouro is ready, the model and reasoning effort its replies use, what Ouro's checks found and who fixes each one, its engine, uptime, address and tool servers. Facts Ouro doesn't report are left out, never shown as zero.
- **Conversations:** your conversations with Ouro, with unread counts and a filter. Write in the composer; while Ouro works on its reply, **Stop waiting** stops the companion waiting for it.
- **Approvals:** each checkpoint Ouro is waiting on, with the tool, what it wants to do, when it expires and the digest it's bound to. Approve or Deny decides it in one press. The decision carries the digest you saw, so Ouro refuses it if the request changed since.
- **Senses:** a health badge for each sense: running, ready, needs setup (such as voice before its call connection is set up), not connected, off, paused or error, with the sense's own words about it. The iMessage sense also shows send failures and webhooks it rejected, with what to do about them. Each sense can be paused and resumed.
- **Continuity, Search, Import v1 history and Composed view:** obligations, habits and episodes, and the page Ouro keeps of what it cares about, `cares.md`, which only Ouro writes; a search of Ouro's memory; the import of an agent's v1 history, which only you can start and which never copies a record twice; and views Ouro composes with Ouro HX.

## Keyboard

| Keys | Does |
| --- | --- |
| ⌘1 to ⌘6 | Overview, Conversations, Approvals, Senses, Continuity, Search |
| ⌘R | Refresh |
| ⌘F | Search Ouro's memory |
| ⇧⌘O | Choose agent |
| ⌘↩ and ⌘⌫ | Approve and deny the selected approval |

## What Ouro's API doesn't do yet

- **The model and effort.** `/v1/status` doesn't report them, so the companion reads the lanes from the bundle's `agent.json`. If that file changed after Ouro started, the companion says Ouro still runs with the settings it read at startup.
- **Live reply text.** Ouro sends a reply when the turn finishes and doesn't stream its text over `/v1/events`, so replies appear whole. The companion shows `turn_delta` events as they arrive if Ouro sends them.
- **Cancelling a turn.** There's no route for it. **Stop waiting** stops the companion waiting; Ouro still finishes the turn, and its reply appears when it does.

## Build and test

Requires macOS 15 or later and Swift 6.1 or later. From this directory:

```sh
swift test
swift run OuroCompanionApp
```

The tests run offline against a synthetic HTTP transport and synthetic bundles, so CI needs no running Ouro. The Control API's routes and the `WS /v1/events` stream are in [`engine/crates/ouro-daemon/src/control_api.rs`](../../crates/ouro-daemon/src/control_api.rs).
