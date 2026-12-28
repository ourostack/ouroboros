# Ouro Companion for Windows

The WinUI 3 companion shows the Ouro running on this PC and lets you talk to it, approve what it asks to do, and see how its senses are doing. It talks only to Ouro's local Control API (`ouro-daemon`, started with `ouro-v2 up`). It reads two files in the agent's bundle and nothing else there: `state\daemon.json` and `agent.json`. It never reads Ouro's database.

It comes in two parts. `OuroCompanion.Core` is the client, view model and wording, in portable .NET 8, with xUnit tests that run on Ubuntu and Windows. `OuroCompanion.WinUI` is an unpackaged Windows 11 app built with `Ouro.UI.Windows` 0.12.1, which targets .NET 10, so the app does too.

## Connecting

There is no token to paste. When Ouro starts, it writes the address and access token for that run to `<bundle>\state\daemon.json`. The companion looks in each bundle in `%USERPROFILE%\AgentBundles`, and in one bundle you opened from elsewhere, and connects to the agent that's running:

- With one agent running, it connects straight away. With several, it connects to the one you used last, or lets you choose.
- With none running, it shows the command that starts each agent, with a Copy button, and connects as soon as one is up.
- **Choose agent…** (Ctrl+Shift+O) switches agents. **Open a bundle…** connects to a bundle kept outside `AgentBundles`.
- When Ouro restarts, it has a new address and token; the companion reads them again and reconnects.

The companion remembers only the path of the bundle you used last, in `%LOCALAPPDATA%\OuroCompanion\preferences.json`. Earlier versions stored the token in Windows Credential Locker as `ouro-daemon`; nothing uses it now, and you can remove it in Credential Manager.

## What it shows

- **Overview:** whether Ouro is ready, the model and reasoning effort its replies use, what Ouro's checks found and who fixes each one, its engine, uptime, address and tool servers. Facts Ouro doesn't report are left out, never shown as zero.
- **Conversations:** your conversations with Ouro, with unread counts and a filter. Write in the composer; while Ouro works on its reply, **Stop waiting** (Esc) stops the companion waiting for it.
- **Approvals:** each checkpoint Ouro is waiting on, with the tool, what it wants to do, when it expires and the digest it's bound to. Approve or Deny decides it in one press. The decision carries the digest you saw, so Ouro refuses it if the request changed since.
- **Senses:** a health badge for each sense: running, ready, needs setup (such as voice before its call connection is set up), not connected, off, paused or error, with the sense's own words about it. The iMessage sense also shows send failures and webhooks it rejected, with what to do about them. Each sense can be paused and resumed.
- **Continuity, Search, Import v1 history and Composed view:** obligations, habits and episodes, and the page Ouro keeps of what it cares about, `cares.md`, which only Ouro writes; a search of Ouro's memory; the import of an agent's v1 history, which only you can start and which never copies a record twice; and views Ouro composes with Ouro HX, whose buttons run through the `Ouro.Actions` runtime and the same consent checks.

Narrator reads page headings, each control's name, new replies, and errors as they appear.

## Keyboard

| Keys | Does |
| --- | --- |
| Ctrl+1 to Ctrl+6 | Overview, Conversations, Approvals, Senses, Continuity, Search |
| F5 or Ctrl+R | Refresh |
| Ctrl+F | Search Ouro's memory |
| Ctrl+Shift+O | Choose agent |
| Ctrl+Enter and Ctrl+Backspace | Approve and deny the selected approval, on the Approvals page |
| Esc | Stop waiting for a reply, in a conversation |

## What Ouro's API doesn't do yet

- **The model and effort.** `/v1/status` doesn't report them, so the companion reads the lanes from the bundle's `agent.json`. If that file changed after Ouro started, the companion says Ouro still runs with the settings it read at startup.
- **Live reply text.** Ouro sends a reply when the turn finishes and doesn't stream its text over `/v1/events`, so replies appear whole. The companion shows `turn_delta` events as they arrive if Ouro sends them.
- **Cancelling a turn.** There's no route for it. **Stop waiting** stops the companion waiting; Ouro still finishes the turn, and its reply appears when it does.

## Build and test

From this directory:

```powershell
dotnet test .\OuroCompanion.Core.Tests\OuroCompanion.Core.Tests.csproj --configuration Release
dotnet build .\OuroCompanion.WinUI\OuroCompanion.WinUI.csproj --configuration Release
```

The tests need the .NET 8 SDK and run offline against a synthetic HTTP handler and synthetic bundles, so CI needs no running Ouro. Building the app needs Windows 11 with the Windows 10.0.26100 SDK and the .NET 10 SDK. The project turns on MSIX tooling so the Ouro controls' resources are included; CI builds the unpackaged app on `windows-latest`. The Control API's routes and the `WS /v1/events` stream are in [`engine/crates/ouro-daemon/src/control_api.rs`](../../crates/ouro-daemon/src/control_api.rs).
