# Ouroboros in the GitHub Copilot app and in ACP clients

The GitHub Copilot app talks to Ouroboros directly: `sense-ahp` is a local Agent Host Protocol (AHP) 1.0 server that the app connects to, and every prompt goes straight to the Ouroboros daemon. Editors and agent panes that speak the Agent Client Protocol (ACP) run `ouro-v2 acp-serve` over stdio instead. Neither path needs a relay session.

```mermaid
flowchart LR
    app["Copilot app<br/>(AHP client)"] -- "AHP 1.0 over ws://127.0.0.1:port" --> ahp["sense-ahp"]
    ahp -- "Sense Protocol over the bundle's sense socket" --> daemon["ouro-v2 daemon<br/>(sense host, turns, model, tools)"]
    editor["Editor or agent pane<br/>(ACP client)"] -- "ACP over stdio" --> acp["ouro-v2 acp-serve<br/>(runs turns in its own process)"]
```

## Set up the Copilot app connection

1. Turn the sense on in the bundle's `agent.json`:

   ```json
   "senses": { "ahp": { "enabled": true } }
   ```

2. Start the daemon. It opens the sense socket at `<bundle>/state/sense.sock` and writes the sense's token to `<bundle>/state/sense-tokens/ahp.token`.

   ```bash
   ouro-v2 up --bundle ~/AgentBundles/<agent>.ouro
   ```

3. Start the sense:

   ```bash
   sense-ahp \
     --sense-socket ~/AgentBundles/<agent>.ouro/state/sense.sock \
     --token-file ~/AgentBundles/<agent>.ouro/state/sense-tokens/ahp.token \
     --listen 127.0.0.1:<port> \
     --state-file ~/AgentBundles/<agent>.ouro/state/senses/ahp/state.json
   ```

   It prints the address it serves, for example `sense-ahp listening on ws://127.0.0.1:<port> (health: http://127.0.0.1:<port>/health)`.

4. Connect the app to `ws://127.0.0.1:<port>`. The app lists one persistent session, "Ouroboros", plus any task sessions Ouroboros creates.

| Flag | What it does |
|---|---|
| `--sense-socket <path>` or `--stdio` | How the sense reaches the daemon. Pass exactly one. |
| `--token-file <path>` | The token the daemon issued for the `ahp` sense. |
| `--listen 127.0.0.1:<port>` | Where the app connects. Loopback only; the default picks a free port. |
| `--state-file <path>` | Keeps sessions, chats and finished turns across restarts. Without it, nothing is saved. |
| `--working-dir <path>` | A working directory to show on the primary session. Repeat for more than one. |

The sense accepts only loopback callers: a request whose `Host` or `Origin` header names another machine is refused. It asks the app for no token, so any program running on this machine can connect to the port.

## Check that it is healthy

```bash
curl -s http://127.0.0.1:<port>/health
```

```json
{"ok":true,"connected":true,"clients":1,"host_connected":true,"active_sessions":0,"last_turn_ms":1765584000000,"failed_frames":0,"paused":false,"problem":null}
```

The status is 200 when `ok` is true and 503 when it is false. A non-loopback `Host` or `Origin` gets 403.

| Field | Meaning |
|---|---|
| `ok` | True when there is no `problem`. |
| `problem` | Why `ok` is false, in words: the sense is shutting down, it lost its link to the daemon, or it could not save its state file. `null` otherwise. |
| `host_connected` | The sense's link to the daemon is up. |
| `connected` | At least one app is connected and initialized. |
| `clients` | How many apps are connected and initialized. |
| `active_sessions` | Chats with a turn running now. |
| `last_turn_ms` | When a turn last ended, in milliseconds since 1970 (UTC). `null` until one has. |
| `failed_frames` | Messages from apps the sense could not parse or refused. A count that keeps rising means a client is sending something the sense does not understand. |
| `paused` | Ouroboros is paused, and new prompts are refused until it resumes. |

`ouro-v2 senses` shows whether the sense is connected to the daemon and whether it reported an error; `/health` adds the detail above.

## What you see in the app

**Replies stream.** Ouroboros's reply appears as it is written. When the turn ends, the app gets only text it has not been shown yet. If the final reply differs from what streamed, it arrives as a new part whose action carries `_meta["ouro.replaces"]` with the id of the part it supersedes.

**Approvals are tool calls.** When Ouroboros needs approval before acting, the app shows a tool call waiting for confirmation, with the card's title, details and its Approve and Deny options. The choice goes back to the daemon with the digest the daemon issued for that approval, so an answer can only approve the exact action it was shown. An answer whose approve-or-deny flag disagrees with the option picked, or that names an option the card does not have, is refused. The answered card ends its turn, and Ouroboros's continued reply arrives as a turn of its own. A card still waiting when the app disconnects stays open, so the app can answer it after it reconnects.

**Stop works mid-turn.** Stopping a turn tells the daemon at once, and the daemon stops the model and its tools. A new prompt sent right after a stop reaches the daemon after the stop, and any late text from the stopped turn is dropped.

**Messages queue and steer.** A message sent while a turn runs waits in the queue, which the app can reorder; queued messages start in the order shown. A steering message skips the queue and goes to Ouroboros while the turn runs.

**History survives restarts.** With `--state-file`, the session and chat links the app holds keep working after a restart, and each chat keeps reaching the same Ouroboros conversation. A chat shows its latest 50 turns, and the app pages in older ones (`fetchTurns`).

**A slow app never holds anything up.** Each connection has its own outgoing queue. Streamed text still waiting to be sent merges into one message, so a slow app gets fewer, larger updates. An app that falls more than 4,096 messages or 32 MiB behind is disconnected, and it catches up from a fresh snapshot when it reconnects. Its stop requests, the daemon and other apps are never kept waiting.

## Use Ouroboros from an ACP client

Point the client at this command:

```bash
ouro-v2 acp-serve --bundle ~/AgentBundles/<agent>.ouro --trust family
```

`--trust` sets the trust level the client's prompts run at (default `friend`), and `--lane` picks the provider lane (default `outward`).

- **Replies stream** as `agent_message_chunk` updates, and the end of the turn adds only text not yet sent.
- **`session/cancel` stops the turn's model and tools**, and the prompt answers `cancelled`. No more text is sent after the cancel.
- **Approvals show the tool call first.** The client gets a `tool_call` with the tool's name and input, then a permission request for it. Allowing it moves the call to `in_progress`, then `completed`; rejecting it marks it `failed` with "Not approved", and the tool does not run. If the client cancels instead of answering, the tool does not run, and the session's next prompt declines the approval before the turn starts, so the conversation carries on.
- **Each ACP session is its own conversation**, kept by the daemon as session `acp:<sessionId>`.

| What happened | `stopReason` | What the client is shown |
|---|---|---|
| The turn finished. | `end_turn` | The reply. |
| The reply hit the model's output limit, or the turn used its token budget. | `max_tokens` | The reply so far, and "Stopped: this turn reached its token budget." for the budget. |
| The turn ran out of time, or was stopped for repeating itself. | `end_turn` | The reply so far and why it stopped. |
| The client cancelled. | `cancelled` | Nothing more. |
| The turn failed before finishing a step, for example because the provider rejected the request. | `refusal` | "The turn could not run: …" |
| The turn failed after finishing a step. | `end_turn` | The reply so far and "The turn stopped partway: …" |

ACP defines `refusal` as a turn whose prompt is left out of everything the agent sees next, and asks clients to show that. The daemon saves a turn after each step it finishes, so `acp-serve` answers `refusal` only for a turn that failed before the daemon saved any of it. Every other outcome stays in the daemon's history.

## Limits

- **`ouro-v2 doctor` does not check this sense yet.** A check that reads `/health` needs a change in the daemon; until then, use `ouro-v2 senses` and `/health`.
- **ACP clients cannot resume a session.** `acp-serve` does not offer `session/load`, so reopening a client starts a new conversation. Offering it needs a change in the ACP server.
- **ACP tool progress covers approval-gated tools only.** The daemon does not yet report each tool call to `acp-serve` while a turn runs.
- **`acp-serve` runs turns in its own process** against the bundle. It does not attach to a running daemon, so the daemon's status does not show its turns.
- **Loopback `ws://` only.** `wss://` is not implemented, and non-loopback addresses are refused.
- **No replay log.** A reconnecting app gets fresh snapshots of the sessions and chats it was subscribed to instead of the actions it missed.
- **A stop can race a reply.** A reply the daemon began before the stop reached it can still arrive, as a separate turn.
